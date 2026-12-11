//! Cleanup actions run from the Suggestions view (▶).
//!
//! A closed, server-side allowlist keyed by suggestion `key`: each entry is a
//! fixed argv (no shell, nothing from the client) that only clears a
//! regenerable cache. "user" actions run as the real user, "root" actions only
//! when the server itself runs as root, with the executable taken from system
//! directories only.

use crate::env::RealUser;
use serde::Serialize;
use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Output kept from a run (the tail).
pub const OUTPUT_MAX: usize = 64 << 10;
/// Longest a run may take before its process group is killed.
pub const TIMEOUT: Duration = Duration::from_secs(600);
/// The standard system PATH.
pub const SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Where root actions (and `runuser`) are looked up in root mode: never a user-writable dir.
pub const ROOT_DIRS: [&str; 4] = ["/usr/sbin", "/usr/bin", "/sbin", "/bin"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunAs {
    User,
    Root,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub key: String,
    /// Executable names tried in order (e.g. `pip`, then `pip3`).
    pub programs: Vec<String>,
    pub args: Vec<String>,
    pub run_as: RunAs,
}

fn action(key: &str, programs: &[&str], args: &[&str], run_as: RunAs) -> Action {
    Action {
        key: key.into(),
        programs: programs.iter().map(|s| s.to_string()).collect(),
        args: args.iter().map(|s| s.to_string()).collect(),
        run_as,
    }
}

/// The allowlist: only commands that clear regenerable caches.
pub fn allowlist() -> Vec<Action> {
    use RunAs::{Root, User};
    vec![
        action("go_build", &["go"], &["clean", "-cache"], User),
        action("go_mod", &["go"], &["clean", "-modcache"], User),
        action("pip", &["pip", "pip3"], &["cache", "purge"], User),
        action("npm", &["npm"], &["cache", "clean", "--force"], User),
        action("trash", &["gio"], &["trash", "--empty"], User),
        action("apt_archives", &["apt-get"], &["clean"], Root),
        action("journal", &["journalctl"], &["--vacuum-size=100M"], Root),
    ]
}

/// Why an allowlisted action cannot run here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotRunnable {
    NeedsRoot,
    NotInstalled,
}

impl NotRunnable {
    pub fn message(self) -> &'static str {
        match self {
            NotRunnable::NeedsRoot => "richiede root: avvia spacehound con sudo",
            NotRunnable::NotInstalled => "comando non installato",
        }
    }
}

/// A resolved run: absolute argv, full environment and working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
}

/// `{"cmd", "as", "runnable"}` as shown in `/api/suggest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActionInfo {
    pub cmd: String,
    #[serde(rename = "as")]
    pub run_as: RunAs,
    pub runnable: bool,
}

/// The PATH user actions see: the system PATH plus the usual per-user bin dirs.
pub fn user_path(home: &Path) -> String {
    user_path_with(home, true)
}

/// The official Go install location (a system dir, normally root-owned).
pub const GO_DIR: &str = "/usr/local/go/bin";

fn user_path_with(home: &Path, go_dir: bool) -> String {
    let h = home.to_string_lossy();
    let go = if go_dir {
        format!(":{GO_DIR}")
    } else {
        String::new()
    };
    format!("{SYSTEM_PATH}{go}:{h}/go/bin:{h}/.local/bin:{h}/.cargo/bin")
}

/// Root-owned and writable by nobody else (lstat: a symlink does not count).
pub fn root_owned_dir(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0)
}

pub fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn find(dirs: &str, name: &str, is_exec: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    dirs.split(':')
        .filter(|d| d.starts_with('/'))
        .map(|d| Path::new(d).join(name))
        .find(|p| is_exec(p))
}

/// The environment probe used by [`plan`]; injected so tests stay pure.
pub struct Probe<'a> {
    pub euid: u32,
    pub is_exec: &'a dyn Fn(&Path) -> bool,
    /// `/run/user/<uid>/bus` exists.
    pub bus: bool,
    /// The server's own environment.
    pub env: &'a [(OsString, OsString)],
    /// [`GO_DIR`] is root-owned and not writable by others: required to search
    /// it in root mode.
    pub go_dir_safe: bool,
}

fn set(env: &mut Vec<(OsString, OsString)>, k: &str, v: impl Into<OsString>) {
    env.retain(|(ek, _)| ek != k);
    env.push((k.into(), v.into()));
}

fn kept(base: &[(OsString, OsString)], keys: &[&str]) -> Vec<(OsString, OsString)> {
    base.iter()
        .filter(|(k, _)| keys.iter().any(|w| k == w))
        .cloned()
        .collect()
}

impl Action {
    /// The command line shown to the user (first program name).
    pub fn display(&self, program: &str) -> String {
        std::iter::once(program)
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Resolve the executable, identity, environment and cwd.
    pub fn plan(&self, user: &RealUser, p: &Probe) -> Result<(Plan, String), NotRunnable> {
        let root = p.euid == 0;
        let (dirs, cwd) = match self.run_as {
            RunAs::Root if !root => return Err(NotRunnable::NeedsRoot),
            RunAs::Root => (ROOT_DIRS.join(":"), PathBuf::from("/")),
            RunAs::User => (
                user_path_with(&user.home, !root || p.go_dir_safe),
                user.home.clone(),
            ),
        };
        let (name, exe) = self
            .programs
            .iter()
            .find_map(|n| find(&dirs, n, p.is_exec).map(|e| (n.clone(), e)))
            .ok_or(NotRunnable::NotInstalled)?;
        let mut argv: Vec<OsString> = vec![exe.into_os_string()];
        argv.extend(self.args.iter().map(OsString::from));
        let locale = ["LANG", "LC_ALL", "LC_MESSAGES"];
        let env = match self.run_as {
            RunAs::Root => {
                let mut e = kept(p.env, &locale);
                set(&mut e, "PATH", ROOT_DIRS.join(":"));
                set(&mut e, "HOME", "/root");
                set(&mut e, "USER", "root");
                set(&mut e, "LOGNAME", "root");
                e
            }
            RunAs::User => {
                let wrap = root && user.uid != 0;
                let mut e = if wrap {
                    // root's own environment never reaches the user's process
                    kept(p.env, &locale)
                } else {
                    p.env.to_vec()
                };
                set(&mut e, "HOME", user.home.clone().into_os_string());
                set(&mut e, "USER", user.name.clone());
                set(&mut e, "LOGNAME", user.name.clone());
                set(&mut e, "PATH", dirs.clone());
                let run = format!("/run/user/{}", user.uid);
                if wrap || !e.iter().any(|(k, _)| k == "XDG_RUNTIME_DIR") {
                    set(&mut e, "XDG_RUNTIME_DIR", run.clone());
                }
                if p.bus && (wrap || !e.iter().any(|(k, _)| k == "DBUS_SESSION_BUS_ADDRESS")) {
                    set(
                        &mut e,
                        "DBUS_SESSION_BUS_ADDRESS",
                        format!("unix:path={run}/bus"),
                    );
                }
                if wrap {
                    let ru = find(&ROOT_DIRS.join(":"), "runuser", p.is_exec)
                        .ok_or(NotRunnable::NotInstalled)?;
                    let mut w: Vec<OsString> = vec![
                        ru.into_os_string(),
                        "-u".into(),
                        user.name.clone().into(),
                        "--".into(),
                    ];
                    w.append(&mut argv);
                    argv = w;
                }
                e
            }
        };
        Ok((Plan { argv, env, cwd }, self.display(&name)))
    }

    /// `/api/suggest` description of this action on this machine.
    pub fn info(&self, user: &RealUser, p: &Probe) -> ActionInfo {
        match self.plan(user, p) {
            Ok((_, cmd)) => ActionInfo {
                cmd,
                run_as: self.run_as,
                runnable: true,
            },
            Err(_) => ActionInfo {
                cmd: self.display(&self.programs[0]),
                run_as: self.run_as,
                runnable: false,
            },
        }
    }
}

/// Outcome of [`execute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    pub exit: Option<i32>,
    pub output: String,
    pub timed_out: bool,
}

/// Run `plan` with stdin=/dev/null and stdout+stderr captured (the last
/// [`OUTPUT_MAX`] bytes) in its own process group, killed after `timeout`.
/// While it runs its process group id is kept in `running` (0 otherwise), so
/// [`Cleanup::kill_running`] can stop it.
pub fn execute(plan: &Plan, timeout: Duration, running: &AtomicI32) -> io::Result<RunOutput> {
    let (rd, wr) =
        nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC | nix::fcntl::OFlag::O_NONBLOCK)?;
    // the child's ends must block like ordinary stdout/stderr
    {
        use std::os::fd::AsRawFd;
        nix::fcntl::fcntl(
            wr.as_raw_fd(),
            nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::empty()),
        )?;
    }
    let wr2 = wr.try_clone()?;
    let mut child = {
        let mut cmd = Command::new(&plan.argv[0]);
        cmd.args(&plan.argv[1..])
            .env_clear()
            .envs(plan.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&plan.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::from(wr))
            .stderr(Stdio::from(wr2))
            .process_group(0);
        cmd.spawn()?
        // `cmd` (and with it our copies of the write end) is dropped here
    };
    let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
    let sink = Arc::clone(&tail);
    let (done_tx, done_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_reader = Arc::clone(&stop);
    std::thread::spawn(move || {
        let mut f = std::fs::File::from(rd);
        let mut buf = [0u8; 8192];
        loop {
            let n = match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // a descendant that left the group may keep the pipe open
                    if stop_reader.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            if stop_reader.load(Ordering::Acquire) {
                break;
            }
            let mut t = sink.lock().unwrap_or_else(|e| e.into_inner());
            t.extend_from_slice(&buf[..n]);
            if t.len() > 2 * OUTPUT_MAX {
                let cut = t.len() - OUTPUT_MAX;
                t.drain(..cut);
            }
        }
        let _ = done_tx.send(());
    });
    let pgid = nix::unistd::Pid::from_raw(child.id() as i32);
    running.store(child.id() as i32, Ordering::Release);
    let deadline = Instant::now() + timeout;
    let (status, timed_out) = loop {
        if let Some(st) = child.try_wait()? {
            break (st, false);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL);
            break (child.wait()?, true);
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    };
    running.store(0, Ordering::Release);
    // Whatever is left of the group goes too; something that left the group
    // may still hold the pipe: read for a short grace period, then stop.
    let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL);
    if done_rx.recv_timeout(Duration::from_secs(2)).is_err() {
        stop.store(true, Ordering::Release);
        let _ = done_rx.recv_timeout(Duration::from_secs(1));
    }
    let t = tail.lock().unwrap_or_else(|e| e.into_inner());
    let from = t.len().saturating_sub(OUTPUT_MAX);
    Ok(RunOutput {
        exit: status.code(),
        output: String::from_utf8_lossy(&t[from..]).into_owned(),
        timed_out,
    })
}

/// The action table plus the "one run at a time" lock.
pub struct Cleanup {
    actions: Vec<Action>,
    pub timeout: Duration,
    busy: Arc<AtomicBool>,
    /// Process group of the running command (0: none).
    pub running: Arc<AtomicI32>,
}

/// Held while an action runs; releases the lock on drop.
pub struct Busy(Arc<AtomicBool>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Default for Cleanup {
    fn default() -> Self {
        Self::with(allowlist(), TIMEOUT)
    }
}

impl Cleanup {
    /// A custom table/timeout (tests); the server uses [`Cleanup::default`].
    pub fn with(actions: Vec<Action>, timeout: Duration) -> Self {
        Cleanup {
            actions,
            timeout,
            busy: Arc::new(AtomicBool::new(false)),
            running: Arc::new(AtomicI32::new(0)),
        }
    }

    pub fn get(&self, key: &str) -> Option<&Action> {
        self.actions.iter().find(|a| a.key == key)
    }

    /// Kill the running command's process group, if any (server shutdown).
    pub fn kill_running(&self) {
        let pg = self.running.load(Ordering::Acquire);
        if pg > 0 {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pg),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }

    /// Take the lock, or None when another action is running.
    pub fn try_begin(&self) -> Option<Busy> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then(|| Busy(Arc::clone(&self.busy)))
    }
}

/// The probe for this process.
pub fn live_probe<'a>(
    user: &RealUser,
    env: &'a [(OsString, OsString)],
    is_exec: &'a dyn Fn(&Path) -> bool,
) -> Probe<'a> {
    Probe {
        euid: nix::unistd::geteuid().as_raw(),
        is_exec,
        bus: Path::new(&format!("/run/user/{}/bus", user.uid)).exists(),
        env,
        go_dir_safe: root_owned_dir(Path::new(GO_DIR)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(uid: u32) -> RealUser {
        RealUser {
            name: "bob".into(),
            uid,
            gid: uid,
            home: PathBuf::from("/home/bob"),
        }
    }

    fn get<'a>(e: &'a [(OsString, OsString)], k: &str) -> Option<&'a str> {
        e.iter()
            .find(|(ek, _)| ek == k)
            .map(|(_, v)| v.to_str().unwrap())
    }

    fn probe<'a>(
        euid: u32,
        is_exec: &'a dyn Fn(&Path) -> bool,
        env: &'a [(OsString, OsString)],
    ) -> Probe<'a> {
        Probe {
            euid,
            is_exec,
            bus: true,
            env,
            go_dir_safe: false,
        }
    }

    #[test]
    fn allowlist_is_closed_and_fixed() {
        let a = allowlist();
        let got: Vec<(String, String, RunAs)> = a
            .iter()
            .map(|x| (x.key.clone(), x.display(&x.programs[0]), x.run_as))
            .collect();
        let want = [
            ("go_build", "go clean -cache", RunAs::User),
            ("go_mod", "go clean -modcache", RunAs::User),
            ("pip", "pip cache purge", RunAs::User),
            ("npm", "npm cache clean --force", RunAs::User),
            ("trash", "gio trash --empty", RunAs::User),
            ("apt_archives", "apt-get clean", RunAs::Root),
            ("journal", "journalctl --vacuum-size=100M", RunAs::Root),
        ];
        let want: Vec<(String, String, RunAs)> = want
            .iter()
            .map(|(k, c, r)| (k.to_string(), c.to_string(), *r))
            .collect();
        assert_eq!(got, want);
        assert_eq!(a[2].programs, ["pip", "pip3"]);
        for x in &a {
            assert!(x.programs.iter().all(|p| !p.contains('/')));
        }
        // nothing that removes user data
        for k in [
            "docker",
            "podman",
            "snaps",
            "postgresql",
            "msf4",
            "wordlists",
            "downloads",
            "cache",
        ] {
            assert!(Cleanup::default().get(k).is_none(), "{k}");
        }
        // every key is a real suggestion
        let keys: Vec<&str> = crate::suggest::suggestions(Path::new("/h"))
            .iter()
            .map(|s| s.key)
            .collect();
        assert!(a.iter().all(|x| keys.contains(&x.key.as_str())));
    }

    #[test]
    fn user_action_as_user() {
        let go = allowlist()
            .into_iter()
            .find(|a| a.key == "go_build")
            .unwrap();
        let only = |p: &Path| p == Path::new("/home/bob/go/bin/go");
        let base = vec![("FOO".into(), "1".into())];
        let (plan, cmd) = go.plan(&user(1000), &probe(1000, &only, &base)).unwrap();
        assert_eq!(cmd, "go clean -cache");
        assert_eq!(plan.argv, ["/home/bob/go/bin/go", "clean", "-cache"]);
        assert_eq!(plan.cwd, Path::new("/home/bob"));
        assert_eq!(get(&plan.env, "FOO"), Some("1"));
        assert_eq!(get(&plan.env, "HOME"), Some("/home/bob"));
        assert_eq!(get(&plan.env, "USER"), Some("bob"));
        assert_eq!(get(&plan.env, "LOGNAME"), Some("bob"));
        assert_eq!(
            get(&plan.env, "PATH"),
            Some("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/go/bin:/home/bob/go/bin:/home/bob/.local/bin:/home/bob/.cargo/bin")
        );
        // system dirs come first
        let both =
            |p: &Path| p == Path::new("/usr/bin/go") || p == Path::new("/home/bob/go/bin/go");
        let (plan, _) = go.plan(&user(1000), &probe(1000, &both, &base)).unwrap();
        assert_eq!(plan.argv[0], "/usr/bin/go");
    }

    #[test]
    fn user_action_in_root_mode_uses_runuser() {
        let npm = allowlist().into_iter().find(|a| a.key == "npm").unwrap();
        let ex = |p: &Path| {
            p == Path::new("/usr/sbin/runuser") || p == Path::new("/home/bob/.local/bin/npm")
        };
        let base = vec![
            ("SECRET".into(), "root".into()),
            ("LANG".into(), "C.UTF-8".into()),
        ];
        let (plan, _) = npm.plan(&user(1000), &probe(0, &ex, &base)).unwrap();
        assert_eq!(
            plan.argv,
            [
                "/usr/sbin/runuser",
                "-u",
                "bob",
                "--",
                "/home/bob/.local/bin/npm",
                "cache",
                "clean",
                "--force"
            ]
        );
        assert_eq!(get(&plan.env, "SECRET"), None);
        assert_eq!(get(&plan.env, "LANG"), Some("C.UTF-8"));
        assert_eq!(get(&plan.env, "HOME"), Some("/home/bob"));
        assert_eq!(get(&plan.env, "XDG_RUNTIME_DIR"), Some("/run/user/1000"));
        assert_eq!(
            get(&plan.env, "DBUS_SESSION_BUS_ADDRESS"),
            Some("unix:path=/run/user/1000/bus")
        );
        // without runuser it is not runnable
        let no_ru = |p: &Path| p == Path::new("/home/bob/.local/bin/npm");
        assert_eq!(
            npm.plan(&user(1000), &probe(0, &no_ru, &base)).unwrap_err(),
            NotRunnable::NotInstalled
        );
    }

    #[test]
    fn root_actions() {
        let apt = allowlist()
            .into_iter()
            .find(|a| a.key == "apt_archives")
            .unwrap();
        let all = |_: &Path| true;
        assert_eq!(
            apt.plan(&user(1000), &probe(1000, &all, &[])).unwrap_err(),
            NotRunnable::NeedsRoot
        );
        let info = apt.info(&user(1000), &probe(1000, &all, &[]));
        assert_eq!(
            info,
            ActionInfo {
                cmd: "apt-get clean".into(),
                run_as: RunAs::Root,
                runnable: false
            }
        );
        // root: only system dirs, never the user's
        let user_only = |p: &Path| p.starts_with("/home") || p.starts_with("/usr/local");
        assert_eq!(
            apt.plan(&user(1000), &probe(0, &user_only, &[]))
                .unwrap_err(),
            NotRunnable::NotInstalled
        );
        let (plan, _) = apt.plan(&user(1000), &probe(0, &all, &[])).unwrap();
        assert_eq!(plan.argv, ["/usr/sbin/apt-get", "clean"]);
        assert_eq!(plan.cwd, Path::new("/"));
        assert_eq!(
            get(&plan.env, "PATH"),
            Some("/usr/sbin:/usr/bin:/sbin:/bin")
        );
    }

    #[test]
    fn missing_binary_and_pip3_fallback() {
        let pip = allowlist().into_iter().find(|a| a.key == "pip").unwrap();
        let none = |_: &Path| false;
        let i = pip.info(&user(1000), &probe(1000, &none, &[]));
        assert!(!i.runnable);
        assert_eq!(i.cmd, "pip cache purge");
        let pip3 = |p: &Path| p == Path::new("/usr/bin/pip3");
        let i = pip.info(&user(1000), &probe(1000, &pip3, &[]));
        assert!(i.runnable);
        assert_eq!(i.cmd, "pip3 cache purge");
    }

    fn sh(script: &str) -> Plan {
        Plan {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            env: vec![("PATH".into(), SYSTEM_PATH.into())],
            cwd: PathBuf::from("/"),
        }
    }

    #[test]
    fn execute_captures_both_streams_and_exit() {
        let r = execute(
            &sh("echo out; echo err >&2; exit 3"),
            Duration::from_secs(10),
            &AtomicI32::new(0),
        )
        .unwrap();
        assert_eq!(r.exit, Some(3));
        assert!(!r.timed_out);
        assert!(
            r.output.contains("out\n") && r.output.contains("err\n"),
            "{}",
            r.output
        );
        let r = execute(
            &sh("read x; echo got:$x"),
            Duration::from_secs(10),
            &AtomicI32::new(0),
        )
        .unwrap();
        assert_eq!((r.exit, r.output.as_str()), (Some(0), "got:\n"));
    }

    #[test]
    fn execute_keeps_the_tail() {
        let r = execute(
            &sh("i=0; while [ $i -lt 3000 ]; do echo line-$i-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; i=$((i+1)); done"),
            Duration::from_secs(30),
            &AtomicI32::new(0),
        )
        .unwrap();
        assert_eq!(r.output.len(), OUTPUT_MAX);
        assert!(r
            .output
            .ends_with("line-2999-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"));
        assert!(!r.output.contains("line-0-"));
    }

    #[test]
    fn execute_timeout_kills_the_group() {
        let t0 = Instant::now();
        let r = execute(
            &sh("sleep 30 & sleep 30; echo never"),
            Duration::from_millis(300),
            &AtomicI32::new(0),
        )
        .unwrap();
        assert!(r.timed_out);
        assert_eq!(r.exit, None);
        assert!(t0.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn execute_does_not_wait_for_leftovers() {
        // a background child in the group is killed once the command exits;
        // one that left the group (setsid) and keeps the pipe is abandoned
        for (script, max) in [
            ("echo a; sleep 30 & echo b", 1500),
            ("echo a; setsid sleep 8 & echo b", 6000),
        ] {
            let t0 = Instant::now();
            let r = execute(&sh(script), Duration::from_secs(30), &AtomicI32::new(0)).unwrap();
            assert_eq!(r.exit, Some(0), "{script}");
            assert_eq!(r.output, "a\nb\n", "{script}");
            assert!(t0.elapsed() < Duration::from_millis(max), "{script}");
        }
    }

    #[test]
    fn kill_running_stops_the_command() {
        let c = Arc::new(Cleanup::default());
        let c2 = Arc::clone(&c);
        let t0 = Instant::now();
        let h = std::thread::spawn(move || {
            execute(&sh("sleep 30"), Duration::from_secs(60), &c2.running).unwrap()
        });
        while c.running.load(Ordering::Acquire) == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        c.kill_running();
        let r = h.join().unwrap();
        assert_eq!(r.exit, None);
        assert!(!r.timed_out);
        assert!(t0.elapsed() < Duration::from_secs(10));
        assert_eq!(c.running.load(Ordering::Acquire), 0);
        c.kill_running(); // nothing running: no-op
    }

    #[test]
    fn go_dir_only_when_root_owned_in_root_mode() {
        let go = allowlist()
            .into_iter()
            .find(|a| a.key == "go_build")
            .unwrap();
        let ex = |p: &Path| {
            p == Path::new("/usr/local/go/bin/go") || p == Path::new("/usr/sbin/runuser")
        };
        // user mode: always searched
        let (plan, _) = go.plan(&user(1000), &probe(1000, &ex, &[])).unwrap();
        assert_eq!(plan.argv[0], "/usr/local/go/bin/go");
        // root mode: only if root-owned and not writable by others
        assert_eq!(
            go.plan(&user(1000), &probe(0, &ex, &[])).unwrap_err(),
            NotRunnable::NotInstalled
        );
        let mut p = probe(0, &ex, &[]);
        p.go_dir_safe = true;
        let (plan, _) = go.plan(&user(1000), &p).unwrap();
        assert_eq!(plan.argv[4], "/usr/local/go/bin/go");
        assert!(root_owned_dir(Path::new("/usr/bin")));
        let d = tempfile::tempdir().unwrap();
        assert!(!root_owned_dir(d.path()) || nix::unistd::geteuid().is_root());
    }

    #[test]
    fn busy_lock() {
        let c = Cleanup::default();
        let b = c.try_begin().unwrap();
        assert!(c.try_begin().is_none());
        drop(b);
        assert!(c.try_begin().is_some());
    }
}
