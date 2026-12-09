//! End-to-end tests of the server CLI: they spawn the built binary.

use serde_json::Value;
use spacehound::net::{iface_ipv4, is_vpn_iface, list_ifaces, wait_iface_ipv4};
use spacehound::util::abspath;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_spacehound");
const WAIT: Duration = Duration::from_secs(30);

/// A running server; killed on drop so no process leaks even if a test panics.
struct Server {
    child: Child,
    lines: Receiver<String>,
    url: String,
    host: String,
    port: u16,
    token: String,
    banner: Vec<String>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn spawn(data: &Path, args: &[&str]) -> Server {
        Self::spawn_in(data, args, None)
    }

    fn spawn_in(data: &Path, args: &[&str], cwd: Option<&Path>) -> Server {
        Self::try_spawn_in(data, args, cwd).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Start the server and wait for its `Open:` line; on failure the error
    /// carries what the child wrote to stderr.
    fn try_spawn_in(data: &Path, args: &[&str], cwd: Option<&Path>) -> Result<Server, String> {
        let mut cmd = Command::new(BIN);
        cmd.args(args)
            .env("SPACEHOUND_DATA_DIR", data)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        let mut child = cmd.spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let mut err_pipe = child.stderr.take().unwrap();
        let stderr = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&stderr);
        let err_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err_pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        let mut s = Server {
            child,
            lines,
            url: String::new(),
            host: String::new(),
            port: 0,
            token: String::new(),
            banner: vec![],
        };
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let l = match s.lines.recv_timeout(left) {
                Ok(l) => l,
                Err(e) => {
                    if e == RecvTimeoutError::Disconnected {
                        // stdout closed: the child is exiting, let stderr drain
                        let _ = s.child.wait();
                        let _ = err_thread.join();
                    }
                    let err = stderr.lock().unwrap().clone();
                    let banner = &s.banner;
                    return Err(format!(
                        "no Open: line ({e}); banner {banner:?}; stderr:\n{err}"
                    ));
                }
            };
            s.banner.push(l.clone());
            if let Some(u) = l.strip_prefix("Open:  ") {
                s.url = u.to_string();
                break;
            }
        }
        let rest = s.url.strip_prefix("http://").unwrap();
        let (hostport, q) = rest.split_once("/?t=").unwrap();
        let (h, p) = hostport.rsplit_once(':').unwrap();
        s.host = h.to_string();
        s.port = p.parse().unwrap();
        s.token = q.to_string();
        Ok(s)
    }

    /// Lines printed after the `Open:` line, collected for a short while.
    fn more_lines(&self) -> Vec<String> {
        let mut v = vec![];
        while let Ok(l) = self.lines.recv_timeout(Duration::from_millis(500)) {
            v.push(l);
        }
        v
    }

    fn get(&self, path: &str) -> (u16, String) {
        http_get(&self.host, self.port, path)
    }

    fn status(&self) -> Value {
        let (code, body) = self.get(&format!("/api/status?t={}", self.token));
        assert_eq!(code, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    /// Poll `/api/status` until `f` holds.
    fn wait_status(&self, f: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let s = self.status();
            if f(&s) {
                return s;
            }
            assert!(Instant::now() < deadline, "timed out; last status {s}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_scanned(&self, root: &str) -> Value {
        self.wait_status(|s| s["meta"]["root"] == root && s["scan"]["running"] == false)
    }
}

/// Plain HTTP/1.1 GET to `host:port` (the name is resolved, and sent as `Host`).
fn http_get(host: &str, port: u16, path: &str) -> (u16, String) {
    let mut c = TcpStream::connect((host, port)).unwrap();
    c.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        c,
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = Vec::new();
    c.read_to_end(&mut raw).unwrap();
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let code = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw
        .split_once("\r\n\r\n")
        .map(|x| x.1.to_string())
        .unwrap_or_default();
    (code, body)
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// `spacehound --root <root> --port 0 <extra...>`
fn start(data: &TempDir, root: &TempDir, extra: &[&str]) -> Server {
    let mut args = vec!["--root", s(root.path()), "--port", "0"];
    args.extend_from_slice(extra);
    Server::spawn(data.path(), &args)
}

#[test]
fn help_lists_flags() {
    let out = Command::new(BIN).arg("--help").output().unwrap();
    assert!(out.status.success());
    let h = String::from_utf8(out.stdout).unwrap();
    for f in [
        "--root",
        "--host",
        "--iface",
        "--port",
        "--rescan-every <HOURS>",
        "--rescan",
        "--new-token",
        "--file-manager <CMD>",
        "--version",
    ] {
        assert!(h.contains(f), "missing {f} in:\n{h}");
    }
}

#[test]
fn starts_and_prints_url() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let srv = start(&data, &root, &[]);
    let user = spacehound::env::real_user().name;
    assert_eq!(
        srv.banner[0],
        format!("spacehound  root={}  user={user}", s(root.path()))
    );
    assert!(srv.url.starts_with("http://127.0.0.1:"), "{}", srv.url);
    assert_ne!(srv.port, 0);
    assert_eq!(srv.token.len(), 24);
    assert_eq!(
        std::fs::read_to_string(data.path().join("token")).unwrap(),
        srv.token
    );
    let st = srv.wait_scanned(s(root.path()));
    assert_eq!(st["root"], s(root.path()));
    assert_eq!(srv.get("/api/status").0, 403);
    assert!(!srv.more_lines().iter().any(|l| l.starts_with("WARNING")));
}

#[test]
fn localhost_host_is_allowed() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let srv = start(&data, &root, &["--host", "localhost"]);
    assert!(srv.url.starts_with("http://localhost:"), "{}", srv.url);
    // allowed_hosts uses the bound port, not the requested 0
    srv.status();
}

const WARN_ANY: &str =
    "WARNING: listening on 0.0.0.0 (plain HTTP). Anyone with the token can delete files.";

#[test]
fn non_local_host_warns() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let srv = start(&data, &root, &["--host", "0.0.0.0"]);
    assert!(srv.url.starts_with("http://127.0.0.1:"), "{}", srv.url);
    let more = srv.more_lines();
    assert!(more.iter().any(|l| l == WARN_ANY), "{more:?}");
    // host check is off: any Host header is fine
    srv.status();
}

#[test]
fn token_reused_and_new_token_regenerates() {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let t1 = start(&data, &root, &[]).token.clone();
    let t2 = start(&data, &root, &[]).token.clone();
    assert_eq!(t1, t2);
    let t3 = start(&data, &root, &["--new-token"]).token.clone();
    assert_ne!(t1, t3);
}

#[test]
fn root_is_normalized() {
    let root = TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("sub")).unwrap();
    let data = TempDir::new().unwrap();
    let messy = format!("{}//./sub/../", s(root.path()));
    let srv = Server::spawn(data.path(), &["--root", &messy, "--port", "0"]);
    assert_eq!(srv.status()["root"], s(root.path()));
    drop(srv);
    // relative to the working directory
    let args = ["--root", "sub/..", "--port", "0"];
    let srv = Server::spawn_in(data.path(), &args, Some(root.path()));
    assert_eq!(srv.status()["root"], s(root.path()));
}

#[test]
fn abspath_like_python() {
    let cwd = Path::new("/home/u");
    for (inp, want) in [
        ("/", "/"),
        ("//", "/"),
        ("///a//b/", "/a/b"),
        ("/a/./b/../c", "/a/c"),
        ("/..", "/"),
        ("/a/../..", "/"),
        (".", "/home/u"),
        ("x/y/", "/home/u/x/y"),
        ("../../..", "/"),
        ("..", "/home"),
    ] {
        let got = abspath(Path::new(inp), cwd);
        assert_eq!(got, PathBuf::from(want), "{inp}");
        assert!(spacehound::util::is_normalized_abs(s(&got)), "{inp}");
    }
}

#[test]
fn stale_index_rescanned_on_root_change() {
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    std::fs::write(b.path().join("f.bin"), b"x").unwrap();
    let data = TempDir::new().unwrap();
    let srv = start(&data, &a, &[]);
    let first = srv.wait_scanned(s(a.path()));
    drop(srv);

    // same root, no --rescan: the index is kept as is
    let srv = start(&data, &a, &[]);
    let st = srv.status();
    assert_eq!(st["meta"], first["meta"]);
    assert_eq!(st["scan"]["running"], false);
    drop(srv);

    // other root: the old index is dropped and a scan starts
    let srv = start(&data, &b, &[]);
    let st = srv.status();
    assert_ne!(st["meta"]["root"], s(a.path()));
    let st = srv.wait_scanned(s(b.path()));
    assert_eq!(st["meta"]["files"], "1");
}

#[test]
fn rescan_flag_rescans_same_root() {
    let a = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let srv = start(&data, &a, &[]);
    srv.wait_scanned(s(a.path()));
    drop(srv);
    std::fs::write(a.path().join("new.bin"), b"x").unwrap();
    let srv = start(&data, &a, &["--rescan"]);
    srv.wait_status(|s| s["meta"]["files"] == "1" && s["scan"]["running"] == false);
}

#[test]
fn unreadable_index_is_replaced() {
    let a = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    std::fs::write(data.path().join("index.db"), b"not a database").unwrap();
    let srv = start(&data, &a, &[]);
    srv.wait_scanned(s(a.path()));
}

#[test]
fn sigterm_exits_cleanly() {
    let a = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let mut srv = start(&data, &a, &[]);
    srv.wait_scanned(s(a.path()));
    let pid = nix::unistd::Pid::from_raw(srv.child.id() as i32);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM).unwrap();
    let deadline = Instant::now() + WAIT;
    let code = loop {
        if let Some(st) = srv.child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < deadline, "server did not exit on SIGTERM");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(code.code(), Some(0));
}

#[test]
fn iface_lo_binds_loopback() {
    let a = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let srv = start(&data, &a, &["--iface", "lo"]);
    assert!(srv.url.starts_with("http://127.0.0.1:"), "{}", srv.url);
    srv.status();
}

#[test]
fn is_vpn_iface_table() {
    for (name, vpn) in [
        ("tun0", true),
        ("tap1", true),
        ("wg0", true),
        ("ppp0", true),
        ("vpn-office", true),
        ("eth0", false),
        ("wlan0", false),
        ("lo", false),
        ("enp3s0", false),
        ("docker0", false),
    ] {
        assert_eq!(is_vpn_iface(name), vpn, "{name}");
    }
}

#[test]
fn iface_lookup() {
    assert_eq!(iface_ipv4("lo"), Some(Ipv4Addr::LOCALHOST));
    assert!(list_ifaces().contains(&("lo".to_string(), Ipv4Addr::LOCALHOST)));
    assert_eq!(iface_ipv4("nosuchif0"), None);
    assert_eq!(
        wait_iface_ipv4("lo", Duration::ZERO).unwrap(),
        Ipv4Addr::LOCALHOST
    );
    let e = wait_iface_ipv4("nosuchif0", Duration::ZERO).unwrap_err();
    assert_eq!(e.to_string(), "interface nosuchif0: no IPv4 address");
}

#[test]
fn rescan_every_rescans_periodically() {
    let a = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    // 0.0002 h = 0.72 s
    let srv = start(&data, &a, &["--rescan-every", "0.0002"]);
    srv.wait_scanned(s(a.path()));
    std::fs::write(a.path().join("later.bin"), b"x").unwrap();
    srv.wait_status(|s| s["meta"]["files"] == "1" && s["scan"]["running"] == false);
}

#[test]
fn startup_failure_reports_stderr() {
    let a = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let args = ["--root", s(a.path()), "--port", "0", "--host", "256.0.0.1"];
    let Err(e) = Server::try_spawn_in(data.path(), &args, None) else {
        panic!("server started on an invalid host")
    };
    assert!(e.contains("resolve 256.0.0.1"), "{e}");
}

#[test]
fn localhost_binds_ipv4() {
    let a = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    let srv = start(&data, &a, &["--host", "localhost"]);
    // reachable on 127.0.0.1 (Python parity), Host header still `localhost:P`
    let mut c = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    c.set_read_timeout(Some(WAIT)).unwrap();
    let port = srv.port;
    let t = &srv.token;
    let req = format!("GET /api/status?t={t} HTTP/1.1\r\nHost: localhost:{port}\r\n");
    write!(c, "{req}Connection: close\r\n\r\n").unwrap();
    let mut raw = String::new();
    c.read_to_string(&mut raw).unwrap();
    assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
}
