//! Shared fixture: an `AppState` over a scanned temporary tree.
#![allow(dead_code)]

use axum::body::Body;
use axum::http::Request;
use axum::Router;
use spacehound::cleanup::Cleanup;
use spacehound::env::{real_user, Paths, RealUser};
use spacehound::scan::Scanner;
use spacehound::server::{router, AppState};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

pub const TOKEN: &str = "test-token-0123456789abc";

pub fn paths_in(dir: &Path) -> Paths {
    Paths {
        data_dir: dir.to_path_buf(),
        db: dir.join("index.db"),
        db_tmp: dir.join("index.db.new"),
        token: dir.join("token"),
        log: dir.join("server.log"),
        owner: None,
    }
}

pub struct Env {
    pub root: TempDir,
    pub _data: TempDir,
    pub state: Arc<AppState>,
    pub app: Router,
}

impl Env {
    pub fn root_str(&self) -> String {
        self.root.path().to_str().unwrap().to_string()
    }
}

/// root/a/big.bin (1 MiB), root/a/sub/x.txt, root/.cache/c.bin, root/Downloads/d.iso;
/// the user's home is the root itself.
pub fn small_tree(r: &Path) {
    fs::create_dir_all(r.join("a/sub")).unwrap();
    fs::create_dir_all(r.join(".cache")).unwrap();
    fs::create_dir_all(r.join("Downloads")).unwrap();
    fs::write(r.join("a/big.bin"), vec![7u8; 1 << 20]).unwrap();
    fs::write(r.join("a/sub/x.txt"), b"0123456789").unwrap();
    fs::write(r.join(".cache/c.bin"), vec![1u8; 64 << 10]).unwrap();
    fs::write(r.join("Downloads/d.iso"), vec![2u8; 8 << 10]).unwrap();
}

pub fn env_with(fill: fn(&Path), scan: bool, check_host: bool) -> Env {
    env_full(fill, scan, check_host, Cleanup::default())
}

/// Like `env_with`, with a custom cleanup-action table.
pub fn env_full(fill: fn(&Path), scan: bool, check_host: bool, cleanup: Cleanup) -> Env {
    let root = TempDir::new().unwrap();
    let data = TempDir::new().unwrap();
    fill(root.path());
    let user = RealUser {
        home: root.path().to_path_buf(),
        ..real_user()
    };
    let paths = paths_in(data.path());
    let scanner = Scanner::new(root.path().to_path_buf(), paths.clone());
    if scan {
        scanner.scan_blocking().unwrap();
    }
    let state = Arc::new(AppState {
        token: TOKEN.to_string(),
        root: root.path().to_path_buf(),
        user,
        paths,
        scanner,
        opener: spacehound::opener::Opener::with_program(vec!["true".into()]),
        cleanup,
        tls_cert: None,
        check_host,
        allowed_hosts: HashSet::from(["127.0.0.1:8765".to_string(), "localhost:8765".to_string()]),
    });
    let app = router(Arc::clone(&state));
    Env {
        root,
        _data: data,
        state,
        app,
    }
}

pub fn env() -> Env {
    env_with(small_tree, true, false)
}

pub fn enc(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn get(uri: &str) -> Request<Body> {
    Request::get(uri)
        .header("Host", "127.0.0.1:8765")
        .header("X-Token", TOKEN)
        .body(Body::empty())
        .unwrap()
}
