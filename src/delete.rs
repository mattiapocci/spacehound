//! Safe deletion: path validation, recursive delete with per-entry error
//! collection, and index updates.

use crate::index::Index;
use crate::util::is_normalized_abs;
use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{open, AtFlags, OFlag};
use nix::sys::stat::{fstat, fstatat, Mode, SFlag};
use nix::unistd::{unlinkat, UnlinkatFlags};
use serde::Serialize;
use std::ffi::{CStr, CString, OsStr};
use std::fmt;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const PROTECTED: &[&str] = &[
    "/",
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/home",
    "/lib",
    "/lib32",
    "/lib64",
    "/libx32",
    "/media",
    "/mnt",
    "/opt",
    "/proc",
    "/root",
    "/run",
    "/sbin",
    "/srv",
    "/sys",
    "/tmp",
    "/usr",
    "/var",
    "/var/lib",
    "/var/lib/dpkg",
    "/var/lib/apt",
    "/var/cache",
    "/var/log",
    "/var/tmp",
    "/var/spool",
    "/usr/bin",
    "/usr/lib",
    "/usr/sbin",
    "/usr/share",
    "/usr/local",
    "/usr/include",
    "/usr/lib32",
    "/usr/lib64",
    "/usr/libexec",
    "/snap",
    "/var/lib/snapd",
    "/boot/efi",
];

pub struct DeleteCtx {
    pub home: PathBuf,
    pub root: PathBuf,
    pub data_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteError {
    Invalid,
    Protected,
    ContainsIndex,
    Gone,
}

impl DeleteError {
    pub fn code(&self) -> &'static str {
        match self {
            DeleteError::Invalid => "invalid_path",
            DeleteError::Protected => "protected",
            DeleteError::ContainsIndex => "contains_index",
            DeleteError::Gone => "gone",
        }
    }
}

impl fmt::Display for DeleteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DeleteError::Invalid => "percorso non valido",
            DeleteError::Protected => "percorso protetto (di sistema / home)",
            DeleteError::ContainsIndex => "contiene l'indice di spacehound",
            DeleteError::Gone => "non esiste piu'",
        })
    }
}

impl std::error::Error for DeleteError {}

fn literal_checks(pp: &Path, home: &Path, root: &Path, data_dir: &Path) -> Result<(), DeleteError> {
    let parent_is_home_dir = pp.parent() == Some(Path::new("/home"));
    if pp.to_str().is_some_and(|s| PROTECTED.contains(&s))
        || pp == home
        || parent_is_home_dir
        || pp == root
    {
        return Err(DeleteError::Protected);
    }
    if data_dir == pp || data_dir.starts_with(pp) {
        return Err(DeleteError::ContainsIndex);
    }
    Ok(())
}

/// `realpath(dirname(p)) + basename(p)`: the parent is resolved, the final
/// component is never followed.
fn resolve_parent(p: &Path) -> Option<PathBuf> {
    let parent = fs::canonicalize(p.parent()?).ok()?;
    Some(parent.join(p.file_name()?))
}

/// Identity of a validated deletion target, captured at check time. Deletion
/// acts only on this (never re-resolving the path) and refuses if the entry
/// is no longer the same dev/ino.
pub(crate) struct Target {
    /// O_PATH fd of the parent directory: every later step is relative to it.
    pdir: OwnedFd,
    base: CString,
    path: PathBuf,
    dev: u64,
    ino: u64,
    is_dir: bool,
}

pub(crate) fn checked_target(
    p: &str,
    home: &Path,
    root: &Path,
    data_dir: &Path,
) -> Result<Target, DeleteError> {
    if !is_normalized_abs(p) {
        return Err(DeleteError::Invalid);
    }
    let pp = Path::new(p);
    literal_checks(pp, home, root, data_dir)?;
    // Symlinked parents must not be a way around the protected set. The
    // parent is opened once and everything (path used for the checks, entry
    // identity, later deletion) is derived from that fd, so no swap of an
    // intermediate directory can desynchronize check and action.
    let resolved = resolve_parent(pp).ok_or(DeleteError::Gone)?;
    let base = CString::new(resolved.file_name().ok_or(DeleteError::Invalid)?.as_bytes())
        .map_err(|_| DeleteError::Invalid)?;
    let pflags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let pdir = match open(
        resolved.parent().ok_or(DeleteError::Invalid)?,
        pflags,
        Mode::empty(),
    ) {
        // SAFETY: open() just returned this fd and nothing else owns it.
        Ok(fd) => unsafe { OwnedFd::from_raw_fd(fd) },
        Err(_) => return Err(DeleteError::Gone),
    };
    let pfd = pdir.as_raw_fd();
    // Authoritative path of the parent as the kernel sees the fd; fail closed
    // if /proc is unavailable.
    let auth_parent =
        fs::read_link(format!("/proc/self/fd/{pfd}")).map_err(|_| DeleteError::Protected)?;
    if !auth_parent.is_absolute() {
        return Err(DeleteError::Protected);
    }
    let canon = |x: &Path| fs::canonicalize(x).unwrap_or_else(|_| x.to_path_buf());
    let auth = auth_parent.join(OsStr::from_bytes(base.to_bytes()));
    literal_checks(&auth, &canon(home), &canon(root), &canon(data_dir))?;
    let st = match fstatat(Some(pfd), base.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(_) => return Err(DeleteError::Gone),
    };
    Ok(Target {
        pdir,
        base,
        path: pp.to_path_buf(),
        dev: st.st_dev as u64,
        ino: st.st_ino as u64,
        is_dir: SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR,
    })
}

pub fn check_deletable(
    p: &str,
    home: &Path,
    root: &Path,
    data_dir: &Path,
) -> Result<(), DeleteError> {
    checked_target(p, home, root, data_dir).map(|_| ())
}

#[derive(Debug, Clone, Serialize)]
pub struct DeleteResult {
    pub path: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Vec<String>>,
}

impl DeleteResult {
    fn fail(path: &str, error: String, code: &'static str) -> Self {
        DeleteResult {
            path: path.into(),
            ok: false,
            error: Some(error),
            code: Some(code),
            details: None,
        }
    }
}

fn errno_msg(e: Errno) -> String {
    std::io::Error::from_raw_os_error(e as i32).to_string()
}

const MAX_DEPTH: usize = 1000;

/// Remove the directory entry `name` of `parent`, walking only through open
/// directory fds (openat with O_NOFOLLOW, fstatat/unlinkat relative to the
/// fd), so a symlink swapped in during the walk is never followed. Entries on
/// a different device than the top-level dir (`dev`) are skipped: a bind mount
/// inside the tree must not get its contents deleted.
fn remove_entry(
    parent: RawFd,
    name: &CStr,
    path: &Path,
    dev: Option<u64>,
    depth: usize,
    errs: &mut Vec<String>,
) {
    let st = match fstatat(Some(parent), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(e) => return errs.push(format!("{}: {}", path.display(), errno_msg(e))),
    };
    let is_dir = SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT == SFlag::S_IFDIR;
    if let Some(d) = dev {
        if st.st_dev as u64 != d {
            return errs.push(format!("{}: altro filesystem, saltato", path.display()));
        }
    }
    if !is_dir {
        if let Err(e) = unlinkat(Some(parent), name, UnlinkatFlags::NoRemoveDir) {
            errs.push(format!("{}: {}", path.display(), errno_msg(e)));
        }
        return;
    }
    if depth >= MAX_DEPTH {
        return errs.push(format!("{}: directory troppo profonda", path.display()));
    }
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    match Dir::openat(Some(parent), name, flags, Mode::empty()) {
        Err(e) => errs.push(format!("{}: {}", path.display(), errno_msg(e))),
        Ok(mut dir) => {
            let fd = dir.as_raw_fd();
            match fstat(fd) {
                Ok(s2) if s2.st_dev == st.st_dev && s2.st_ino == st.st_ino => {
                    let names: Vec<CString> = dir
                        .iter()
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_owned())
                        .filter(|n| n.to_bytes() != b"." && n.to_bytes() != b"..")
                        .collect();
                    let d = Some(dev.unwrap_or(st.st_dev as u64));
                    for n in names {
                        let child = path.join(OsStr::from_bytes(n.to_bytes()));
                        remove_entry(fd, &n, &child, d, depth + 1, errs);
                    }
                }
                Ok(_) => {
                    return errs.push(format!(
                        "{}: la directory e' cambiata durante la cancellazione",
                        path.display()
                    ))
                }
                Err(e) => return errs.push(format!("{}: {}", path.display(), errno_msg(e))),
            }
        }
    }
    if let Err(e) = unlinkat(Some(parent), name, UnlinkatFlags::RemoveDir) {
        errs.push(format!("{}: {}", path.display(), errno_msg(e)));
    }
}

fn free_bytes(root: &Path) -> Option<i64> {
    let s = nix::sys::statvfs::statvfs(root).ok()?;
    Some((s.blocks_available() as u64).saturating_mul(s.fragment_size() as u64) as i64)
}

fn delete_one(p: &str, ctx: &DeleteCtx, index: Option<&Index>) -> DeleteResult {
    match checked_target(p, &ctx.home, &ctx.root, &ctx.data_dir) {
        Ok(t) => delete_target(&t, index),
        Err(e) => DeleteResult::fail(p, e.to_string(), e.code()),
    }
}

pub(crate) fn delete_target(t: &Target, index: Option<&Index>) -> DeleteResult {
    let p = t.path.to_str().unwrap_or_default();
    let pp = t.path.as_path();
    let base_c = &t.base;
    let pfd = t.pdir.as_raw_fd();
    // The entry must still be exactly the one that was checked.
    // Casts are no-ops on 64-bit Linux but needed on other targets (st_dev/st_ino widths vary).
    #[allow(clippy::unnecessary_cast)]
    match fstatat(Some(pfd), base_c.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(st) if st.st_dev as u64 == t.dev && st.st_ino as u64 == t.ino => {}
        Ok(_) => {
            return DeleteResult::fail(
                p,
                "il percorso e' cambiato durante la cancellazione".into(),
                "internal",
            )
        }
        Err(Errno::ENOENT) => {
            return DeleteResult::fail(p, DeleteError::Gone.to_string(), DeleteError::Gone.code())
        }
        Err(e) => return DeleteResult::fail(p, errno_msg(e), "internal"),
    }
    let mut errs = Vec::new();
    if t.is_dir {
        remove_entry(pfd, base_c, pp, None, 0, &mut errs);
    } else if let Err(e) = unlinkat(Some(pfd), base_c.as_c_str(), UnlinkatFlags::NoRemoveDir) {
        return if e == Errno::ENOENT {
            DeleteResult::fail(p, DeleteError::Gone.to_string(), DeleteError::Gone.code())
        } else {
            DeleteResult::fail(p, errno_msg(e), "internal")
        };
    }
    let exists = fstatat(Some(pfd), base_c.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW).is_ok();
    let idx_err = index.and_then(|i| if exists { i.partial(p) } else { i.remove(p) }.err());
    if exists {
        let mut details: Vec<String> = errs.iter().take(20).cloned().collect();
        if let Some(e) = idx_err {
            details.push(format!("indice non aggiornato: {e}"));
        }
        return DeleteResult {
            path: p.into(),
            ok: false,
            error: Some(format!("cancellato solo in parte ({} errori)", errs.len())),
            code: Some("partial"),
            details: Some(details),
        };
    }
    let mut r = DeleteResult {
        path: p.into(),
        ok: true,
        error: None,
        code: None,
        details: None,
    };
    if let Some(e) = idx_err {
        r.error = Some(format!("indice non aggiornato: {e}"));
        r.code = Some("internal");
    }
    r
}

pub fn delete_paths(
    paths: &[String],
    ctx: &DeleteCtx,
    index: Option<&Index>,
) -> (Vec<DeleteResult>, i64) {
    let before = free_bytes(&ctx.root);
    let results = paths.iter().map(|p| delete_one(p, ctx, index)).collect();
    let freed = match (before, free_bytes(&ctx.root)) {
        (Some(b), Some(a)) => a - b,
        _ => 0,
    };
    (results, freed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_refuses_if_target_swapped_after_check() {
        let t = tempfile::TempDir::new().unwrap();
        let d = t.path().join("d");
        fs::create_dir(&d).unwrap();
        let p = d.to_str().unwrap();
        let tgt =
            checked_target(p, Path::new("/home/me"), Path::new("/nr"), Path::new("/nd")).unwrap();
        // Keep the old dir alive so its inode number cannot be reused.
        fs::rename(&d, t.path().join("old")).unwrap();
        fs::create_dir(&d).unwrap();
        fs::write(d.join("new"), b"x").unwrap();
        let r = delete_target(&tgt, None);
        assert!(!r.ok);
        assert_eq!(r.code, Some("internal"));
        assert!(d.join("new").exists());
    }
}
