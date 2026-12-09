//! Open a folder in the desktop file manager (port of `launch_thunar`).

use crate::env::RealUser;
use crate::util::is_normalized_abs;
use nix::unistd::geteuid;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub type Env = HashMap<OsString, OsString>;

#[derive(Debug, Clone)]
pub struct Opener {
    program: Vec<String>,
}

/// The folder to show for `p`: itself if it is a real directory (not a
/// symlink), otherwise its parent.
pub fn target_for(p: &Path) -> PathBuf {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => p.to_path_buf(),
        _ => p
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf),
    }
}

fn in_path(name: &str, path: &str) -> bool {
    std::env::split_paths(path).any(|d| {
        std::fs::metadata(d.join(name))
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

impl Opener {
    /// `override_` (split on whitespace) wins; else `thunar` if it is in
    /// PATH; else `xdg-open`.
    pub fn detect(override_: Option<String>) -> Opener {
        let from_override: Vec<String> = override_
            .iter()
            .flat_map(|s| s.split_whitespace().map(String::from))
            .collect();
        if !from_override.is_empty() {
            return Opener {
                program: from_override,
            };
        }
        let path = std::env::var("PATH").unwrap_or_default();
        let prog = if in_path("thunar", &path) {
            "thunar"
        } else {
            "xdg-open"
        };
        Opener {
            program: vec![prog.to_string()],
        }
    }

    pub fn with_program(program: Vec<String>) -> Opener {
        Opener { program }
    }

    /// Pure: argv and the full environment to run with. Existence checks
    /// go through `command_with`, so tests do not touch the real filesystem.
    pub fn command(
        &self,
        target: &Path,
        user: &RealUser,
        euid: u32,
        env: &Env,
    ) -> (Vec<String>, Env) {
        self.command_with(target, user, euid, env, &|p| p.exists())
    }

    pub fn command_with(
        &self,
        target: &Path,
        user: &RealUser,
        euid: u32,
        env: &Env,
        exists: &dyn Fn(&Path) -> bool,
    ) -> (Vec<String>, Env) {
        let mut env = env.clone();
        env.entry("DISPLAY".into()).or_insert_with(|| ":0".into());
        let xa = user.home.join(".Xauthority");
        if !env.contains_key(OsStr::new("XAUTHORITY")) && exists(&xa) {
            env.insert("XAUTHORITY".into(), xa.into_os_string());
        }
        let bus = format!("/run/user/{}/bus", user.uid);
        let mut argv = self.program.clone();
        argv.push(target.to_string_lossy().into_owned());
        if euid == 0 && user.uid != 0 {
            env.insert("HOME".into(), user.home.clone().into_os_string());
            env.insert("USER".into(), user.name.clone().into());
            env.insert("LOGNAME".into(), user.name.clone().into());
            env.insert(
                "XDG_RUNTIME_DIR".into(),
                format!("/run/user/{}", user.uid).into(),
            );
            if exists(Path::new(&bus)) {
                env.insert(
                    "DBUS_SESSION_BUS_ADDRESS".into(),
                    format!("unix:path={bus}").into(),
                );
            }
            let mut wrapped: Vec<String> = ["runuser", "-u", user.name.as_str(), "--"]
                .map(String::from)
                .into();
            wrapped.append(&mut argv);
            argv = wrapped;
        } else if !env.contains_key(OsStr::new("DBUS_SESSION_BUS_ADDRESS"))
            && exists(Path::new(&bus))
        {
            env.insert(
                "DBUS_SESSION_BUS_ADDRESS".into(),
                format!("unix:path={bus}").into(),
            );
        }
        (argv, env)
    }

    /// Open the folder for `p` (see `target_for`) detached in a new session
    /// and return it.
    pub fn open(&self, p: &Path, user: &RealUser) -> io::Result<PathBuf> {
        if !p.to_str().is_some_and(is_normalized_abs) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must be absolute and normalized",
            ));
        }
        let target = target_for(p);
        let env: Env = std::env::vars_os().collect();
        let (argv, env) = self.command(&target, user, geteuid().as_raw(), &env);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(&env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: the closure only calls setsid(2), which is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| nix::unistd::setsid().map(drop).map_err(io::Error::from));
        }
        let mut child = cmd.spawn()?;
        // Reap it so the long-lived server leaves no zombie.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g<'a>(e: &'a Env, k: &str) -> &'a OsStr {
        e[OsStr::new(k)].as_os_str()
    }

    fn user(uid: u32) -> RealUser {
        RealUser {
            name: "bob".into(),
            uid,
            gid: uid,
            home: PathBuf::from("/home/bob"),
        }
    }

    fn thunar() -> Opener {
        Opener::with_program(vec!["thunar".into()])
    }

    fn all_exist(_: &Path) -> bool {
        true
    }

    #[test]
    fn root_wraps_runuser() {
        let (argv, env) =
            thunar().command_with(Path::new("/x"), &user(1000), 0, &Env::new(), &all_exist);
        assert_eq!(argv, ["runuser", "-u", "bob", "--", "thunar", "/x"]);
        assert_eq!(g(&env, "HOME"), OsStr::new("/home/bob"));
        assert_eq!(g(&env, "USER"), OsStr::new("bob"));
        assert_eq!(g(&env, "LOGNAME"), OsStr::new("bob"));
        assert_eq!(g(&env, "XDG_RUNTIME_DIR"), OsStr::new("/run/user/1000"));
        assert_eq!(
            g(&env, "DBUS_SESSION_BUS_ADDRESS"),
            OsStr::new("unix:path=/run/user/1000/bus")
        );
        assert_eq!(g(&env, "XAUTHORITY"), OsStr::new("/home/bob/.Xauthority"));
    }

    #[test]
    fn user_no_runuser() {
        let (argv, env) =
            thunar().command_with(Path::new("/x"), &user(1000), 1000, &Env::new(), &all_exist);
        assert_eq!(argv, ["thunar", "/x"]);
        assert!(!env.contains_key(OsStr::new("HOME")));
        assert_eq!(
            g(&env, "DBUS_SESSION_BUS_ADDRESS"),
            OsStr::new("unix:path=/run/user/1000/bus")
        );
        // an existing bus address is kept
        let given = Env::from([("DBUS_SESSION_BUS_ADDRESS".into(), "mine".into())]);
        let (_, env) =
            thunar().command_with(Path::new("/x"), &user(1000), 1000, &given, &all_exist);
        assert_eq!(g(&env, "DBUS_SESSION_BUS_ADDRESS"), OsStr::new("mine"));
    }

    #[test]
    fn display_defaulted() {
        let none = |_: &Path| false;
        let (_, env) =
            thunar().command_with(Path::new("/x"), &user(1000), 1000, &Env::new(), &none);
        assert_eq!(g(&env, "DISPLAY"), OsStr::new(":0"));
        assert!(!env.contains_key(OsStr::new("XAUTHORITY")));
        assert!(!env.contains_key(OsStr::new("DBUS_SESSION_BUS_ADDRESS")));
        let given = Env::from([
            ("DISPLAY".into(), ":1".into()),
            ("XAUTHORITY".into(), "/tmp/xa".into()),
        ]);
        let (_, env) =
            thunar().command_with(Path::new("/x"), &user(1000), 1000, &given, &all_exist);
        assert_eq!(g(&env, "DISPLAY"), OsStr::new(":1"));
        assert_eq!(g(&env, "XAUTHORITY"), OsStr::new("/tmp/xa"));
    }

    #[test]
    fn file_opens_parent() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f.txt");
        std::fs::write(&f, b"x").unwrap();
        std::os::unix::fs::symlink(d.path(), d.path().join("l")).unwrap();
        assert_eq!(target_for(&f), d.path());
        assert_eq!(target_for(d.path()), d.path());
        assert_eq!(target_for(&d.path().join("l")), d.path());
        assert_eq!(target_for(Path::new("/")), Path::new("/"));
    }

    #[test]
    fn override_wins() {
        let o = Opener::detect(Some("my-fm  --flag".into()));
        assert_eq!(o.program, ["my-fm", "--flag"]);
        let (argv, _) = o.command_with(Path::new("/x"), &user(1), 1, &Env::new(), &all_exist);
        assert_eq!(argv, ["my-fm", "--flag", "/x"]);
        let d = Opener::detect(None);
        assert!(d.program == ["thunar"] || d.program == ["xdg-open"]);
    }

    #[test]
    fn open_spawns_and_returns_target() {
        let d = tempfile::tempdir().unwrap();
        let o = Opener::with_program(vec!["true".into()]);
        assert_eq!(
            o.open(&d.path().join("nofile"), &user(1000)).unwrap(),
            d.path()
        );
        let bad = Opener::with_program(vec!["/nonexistent/fm".into()]);
        assert!(bad.open(d.path(), &user(1000)).is_err());
        for p in ["-foo", "", "rel/x", "/a/../b", "/a//b"] {
            let e = o.open(Path::new(p), &user(1000)).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{p}");
        }
    }
}
