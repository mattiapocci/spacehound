//! Real user, data paths, root-mode filesystem identity and access token
//! (port of `_real_user`, `DATA_DIR` and the token logic of the Python original).

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use nix::fcntl::OFlag;
use nix::unistd::{geteuid, setfsgid, setfsuid, Gid, Uid, User};
use rand::RngCore;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::marker::PhantomData;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct RealUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

impl RealUser {
    fn from_nix(u: User) -> Self {
        RealUser {
            name: u.name,
            uid: u.uid.as_raw(),
            gid: u.gid.as_raw(),
            home: u.dir,
        }
    }
}

/// Under sudo (euid 0 and SUDO_USER set, not root) the invoking user; otherwise the current user.
pub fn real_user() -> RealUser {
    if geteuid().is_root() {
        if let Ok(su) = std::env::var("SUDO_USER") {
            if !su.is_empty() && su != "root" {
                if let Ok(Some(u)) = User::from_name(&su) {
                    return RealUser::from_nix(u);
                }
            }
        }
    }
    if let Ok(Some(u)) = User::from_uid(nix::unistd::getuid()) {
        return RealUser::from_nix(u);
    }
    RealUser {
        name: std::env::var("USER").unwrap_or_default(),
        uid: nix::unistd::getuid().as_raw(),
        gid: nix::unistd::getgid().as_raw(),
        home: std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/")),
    }
}

#[derive(Debug, Clone)]
pub struct Paths {
    pub data_dir: PathBuf,
    pub db: PathBuf,
    pub db_tmp: PathBuf,
    pub token: PathBuf,
    pub log: PathBuf,
    /// Set when root works for a normal user: every operation on the data
    /// directory and the files in it must run with that user's filesystem
    /// identity (see [`FsOwner::enter`]).
    pub owner: Option<FsOwner>,
}

pub fn paths(user: &RealUser) -> Paths {
    let data_dir = match std::env::var_os("SPACEHOUND_DATA_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => user.home.join(".cache").join("spacehound"),
    };
    Paths {
        db: data_dir.join("index.db"),
        db_tmp: data_dir.join("index.db.new"),
        token: data_dir.join("token"),
        log: data_dir.join("server.log"),
        data_dir,
        owner: data_owner(geteuid().as_raw(), user),
    }
}

impl Paths {
    /// Enter the data owner's filesystem identity on this thread (no-op when
    /// there is none). See [`FsOwner::enter`].
    pub fn as_owner(&self) -> Option<FsGuard> {
        self.owner.map(FsOwner::enter)
    }
}

/// The filesystem identity the data files are handled with in root mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsOwner {
    pub uid: u32,
    pub gid: u32,
}

/// Root (`euid` 0) acting for a normal user: the data directory lives in that
/// user's home and is under their control, so root must not touch it with its
/// own privileges.
pub fn data_owner(euid: u32, user: &RealUser) -> Option<FsOwner> {
    (euid == 0 && user.uid != 0).then_some(FsOwner {
        uid: user.uid,
        gid: user.gid,
    })
}

impl FsOwner {
    /// Switch the calling thread's fsuid/fsgid to the owner until the guard is
    /// dropped. Path lookups, opens, creates, renames and unlinks then get the
    /// owner's permissions (the kernel also drops CAP_DAC_OVERRIDE, CAP_CHOWN,
    /// CAP_FOWNER... from the effective set while fsuid != 0), so symlinks or
    /// hardlinks planted in the data directory can never reach a file the user
    /// could not already write, and every file created is the user's.
    ///
    /// fsuid/fsgid are per-thread on Linux (glibc does not broadcast them), so
    /// other threads keep root. A new thread or process inherits the creating
    /// thread's ids: never spawn one while the guard is alive. The guard is
    /// `!Send` so it cannot cross an `.await`.
    ///
    /// Panics if the switch does not take effect (only possible without
    /// CAP_SETUID/CAP_SETGID): carrying on with root's identity is not safe.
    pub fn enter(self) -> FsGuard {
        let prev = current_fs_ids();
        if let Err(e) = set_fs_ids(self.uid, self.gid) {
            let _ = set_fs_ids(prev.0, prev.1);
            panic!("cannot switch to the identity of uid {}: {e}", self.uid);
        }
        FsGuard {
            prev,
            _not_send: PhantomData,
        }
    }
}

/// Restores the thread's previous fsuid/fsgid on drop (nesting is fine).
pub struct FsGuard {
    prev: (u32, u32),
    _not_send: PhantomData<*const ()>,
}

impl Drop for FsGuard {
    fn drop(&mut self) {
        if set_fs_ids(self.prev.0, self.prev.1).is_err() {
            // Cannot happen with the privileges that made the switch possible;
            // a thread stuck with the wrong identity must not keep running.
            std::process::abort();
        }
    }
}

/// Invalid id: setfsuid/setfsgid then change nothing and just report the current value.
const NO_ID: u32 = u32::MAX;

fn current_fs_ids() -> (u32, u32) {
    (
        setfsuid(Uid::from_raw(NO_ID)).as_raw(),
        setfsgid(Gid::from_raw(NO_ID)).as_raw(),
    )
}

/// setfsuid/setfsgid never report failure: read the ids back to check.
pub(crate) fn set_fs_ids(uid: u32, gid: u32) -> io::Result<()> {
    setfsgid(Gid::from_raw(gid));
    setfsuid(Uid::from_raw(uid));
    if current_fs_ids() == (uid, gid) {
        Ok(())
    } else {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    }
}

/// Root mode: the data directory (lstat) must be a real directory owned by the user.
pub fn check_data_dir(meta: &std::fs::Metadata, owner: FsOwner) -> Result<(), String> {
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err("is a symlink".into());
    }
    if !ft.is_dir() {
        return Err("not a directory".into());
    }
    if meta.uid() != owner.uid {
        return Err(format!(
            "owned by uid {}, not by uid {}",
            meta.uid(),
            owner.uid
        ));
    }
    Ok(())
}

/// Create the data directory if needed; in root mode do it as the user and
/// refuse a data directory that is a symlink or belongs to someone else.
pub fn prepare_data_dir(p: &Paths) -> io::Result<()> {
    let _fs = p.as_owner();
    std::fs::create_dir_all(&p.data_dir)?;
    if let Some(o) = p.owner {
        let m = std::fs::symlink_metadata(&p.data_dir)?;
        check_data_dir(&m, o).map_err(|e| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{}: {e}", p.data_dir.display()),
            )
        })?;
    }
    Ok(())
}

fn new_token() -> String {
    let mut b = [0u8; 18];
    rand::thread_rng().fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

/// Read the token, or create it (0600). In root mode everything happens with
/// the user's filesystem identity, so the token is created owned by the user.
pub fn load_or_create_token(p: &Paths, regenerate: bool) -> io::Result<String> {
    prepare_data_dir(p)?;
    let _fs = p.as_owner();
    if !regenerate {
        match OpenOptions::new()
            .read(true)
            .custom_flags(OFlag::O_NOFOLLOW.bits())
            .open(&p.token)
        {
            Ok(mut f) => {
                let mut s = String::new();
                f.read_to_string(&mut s)?;
                let t = s.trim();
                if !t.is_empty() {
                    return Ok(t.to_string());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let t = new_token();
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(&p.token)?;
    // Tighten a pre-existing looser file; operate on the handle, not the path.
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(t.as_bytes())?;
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_ids_switch_to_self_and_back() {
        let me = FsOwner {
            uid: nix::unistd::getuid().as_raw(),
            gid: nix::unistd::getgid().as_raw(),
        };
        let before = current_fs_ids();
        {
            let _g = me.enter();
            assert_eq!(current_fs_ids(), (me.uid, me.gid));
            let _nested = me.enter();
        }
        assert_eq!(current_fs_ids(), before);
    }

    #[test]
    fn fs_ids_switch_failure_is_detected() {
        if geteuid().is_root() {
            return;
        }
        let before = current_fs_ids();
        let other = nix::unistd::getuid().as_raw() + 1;
        assert!(set_fs_ids(other, before.1).is_err());
        assert_eq!(current_fs_ids(), before);
    }
}
