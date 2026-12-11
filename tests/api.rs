use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::Value;
use spacehound::env::real_user;
use spacehound::server::AppState;
use spacehound::suggest::suggestions;
use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::time::Duration;
use tower::ServiceExt;

mod common;
use common::{enc, env, env_full, env_with, get, small_tree, TOKEN};
use spacehound::cleanup::{allowlist, user_path, Action, Cleanup, RunAs, OUTPUT_MAX};

/// 100 dirs x 100 files: big enough for a scan to take a while.
fn large_tree(r: &Path) {
    for d in 0..100 {
        let dir = r.join(format!("d{d:03}"));
        fs::create_dir(&dir).unwrap();
        for f in 0..100 {
            fs::write(dir.join(format!("f{f:03}.dat")), b"x").unwrap();
        }
    }
}

fn post(uri: &str, body: &str) -> Request<Body> {
    Request::post(uri)
        .header("Host", "127.0.0.1:8765")
        .header("X-Token", TOKEN)
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn call(app: &Router, req: Request<Body>) -> (StatusCode, String, String, Vec<u8>) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let hdr = |k: &str| {
        resp.headers()
            .get(k)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default()
    };
    let ctype = hdr("content-type");
    let cache = hdr("cache-control");
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, ctype, cache, body)
}

async fn call_json(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let (s, ctype, cache, body) = call(app, req).await;
    assert_eq!(ctype, "application/json; charset=utf-8");
    assert_eq!(cache, "no-store");
    (s, serde_json::from_slice(&body).unwrap())
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

fn set(k: &[&str]) -> BTreeSet<String> {
    k.iter().map(|s| s.to_string()).collect()
}

async fn wait_idle(state: &AppState) {
    while state.scanner.is_running() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const TOKEN_MSG: &str = "Token mancante o errato: apri il link stampato nel terminale.";

#[tokio::test]
async fn no_token_403_plaintext() {
    let e = env();
    for uri in ["/", "/api/status", "/nope"] {
        let req = Request::get(uri)
            .header("Host", "127.0.0.1:8765")
            .body(Body::empty())
            .unwrap();
        let (s, ctype, cache, body) = call(&e.app, req).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(ctype, "text/plain; charset=utf-8");
        assert_eq!(cache, "no-store");
        assert_eq!(String::from_utf8(body).unwrap(), TOKEN_MSG);
    }
    let req = Request::get("/api/status")
        .header("X-Token", "wrong")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&e.app, req).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn token_query_ok_for_get() {
    let e = env();
    let req = Request::get(format!("/api/status?t={TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let (s, _) = call_json(&e.app, req).await;
    assert_eq!(s, StatusCode::OK);
    // the first value wins, like parse_qs
    let req = Request::get(format!("/?t={TOKEN}&t=bad"))
        .body(Body::empty())
        .unwrap();
    let (s, ctype, cache, body) = call(&e.app, req).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ctype, "text/html; charset=utf-8");
    assert_eq!(cache, "no-store");
    assert_eq!(body, include_bytes!("../assets/index.html"));
}

#[tokio::test]
async fn token_query_rejected_for_post() {
    let e = env();
    let req = Request::post(format!("/api/scan?t={TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let (s, ctype, _, body) = call(&e.app, req).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(ctype, "text/plain; charset=utf-8");
    assert_eq!(String::from_utf8(body).unwrap(), TOKEN_MSG);
    assert!(!e.state.scanner.is_running());
}

#[tokio::test]
async fn bad_host_403_when_check_host() {
    let e = env_with(small_tree, true, true);
    let req = Request::get("/api/status")
        .header("Host", "evil.example:8765")
        .header("X-Token", TOKEN);
    let (s, v) = call_json(&e.app, req.body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(
        v,
        serde_json::json!({"error": "host non ammesso", "code": "host_denied"})
    );
    // missing Host is denied too
    let req = Request::get("/api/status")
        .header("X-Token", TOKEN)
        .body(Body::empty())
        .unwrap();
    assert_eq!(call_json(&e.app, req).await.0, StatusCode::FORBIDDEN);
    // an allowed host passes
    assert_eq!(
        call_json(&e.app, get("/api/status")).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn status_shape() {
    let e = env();
    let (s, v) = call_json(&e.app, get("/api/status")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        keys(&v),
        set(&["disk", "scan", "meta", "root", "is_root", "user", "home"])
    );
    assert_eq!(keys(&v["disk"]), set(&["total", "used", "free"]));
    assert_eq!(
        keys(&v["scan"]),
        set(&["running", "files", "dirs", "bytes", "errors", "current", "elapsed", "error"])
    );
    assert!(v["disk"]["total"].as_u64().unwrap() >= v["disk"]["free"].as_u64().unwrap());
    assert!(v["disk"]["used"].as_u64().unwrap() > 0);
    assert!(!keys(&v["meta"]).is_empty());
    assert_eq!(v["root"], e.root_str());
    assert_eq!(v["home"], e.root_str());
    assert_eq!(v["user"], real_user().name);
    assert_eq!(v["is_root"], nix::unistd::geteuid().is_root());
}

#[tokio::test]
async fn dir_lists_root_by_default() {
    let e = env();
    let (s, v) = call_json(&e.app, get("/api/dir")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["entry"]["path"], e.root_str());
    assert_eq!(v["children"][0]["name"], "a");
    let (s, v) = call_json(
        &e.app,
        get(&format!("/api/dir?path={}&limit=1", enc(&e.root_str()))),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["children"].as_array().unwrap().len(), 1);
    assert_eq!(v["more"]["count"], 2);
    let (s, v) = call_json(&e.app, get("/api/dir?limit=abc")).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v["code"], "internal");
}

#[tokio::test]
async fn dir_404_code_not_found() {
    let e = env();
    let p = format!("{}/a/big.bin", e.root_str());
    for path in ["/no/such/dir".to_string(), p] {
        let (s, v) = call_json(&e.app, get(&format!("/api/dir?path={}", enc(&path)))).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert_eq!(v["code"], "not_found");
        assert_eq!(v["error"], format!("cartella non nell'indice: {path}"));
    }
}

#[tokio::test]
async fn search_returns_ms() {
    let e = env();
    let (s, v) = call_json(&e.app, get("/api/search?q=big&kind=file")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(keys(&v), set(&["results", "ms"]));
    assert!(v["ms"].is_u64());
    let r = v["results"].as_array().unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["path"], format!("{}/a/big.bin", e.root_str()));
    // no conditions: empty, ms 0
    let (s, v) = call_json(&e.app, get("/api/search?q=")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, serde_json::json!({"results": [], "ms": 0}));
}

#[tokio::test]
async fn top_and_ext() {
    let e = env();
    let (s, v) = call_json(&e.app, get("/api/top?limit=2")).await;
    assert_eq!(s, StatusCode::OK);
    let r = v["results"].as_array().unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[0]["name"], "big.bin");
    let (s, v) = call_json(&e.app, get("/api/ext")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        v["results"][0],
        serde_json::json!({"ext": "bin", "n": 2, "size": v["results"][0]["size"]})
    );
}

#[test]
fn suggestions_same_keys_and_order() {
    let s = suggestions(Path::new("/home/u"));
    let k: Vec<&str> = s.iter().map(|x| x.key).collect();
    assert_eq!(
        k,
        [
            "cache",
            "trash",
            "apt_archives",
            "journal",
            "var_log",
            "snaps",
            "docker",
            "podman",
            "postgresql",
            "msf4",
            "wordlists",
            "kernel_modules",
            "tmp",
            "var_tmp",
            "downloads",
            "pip",
            "npm",
            "go_build",
            "go_mod",
            "cargo_registry",
            "rustup",
            "gradle",
            "maven",
            "playwright",
            "vscode",
            "firefox",
            "burp",
            "zap",
            "wine",
            "pipenv",
            "huggingface",
            "crash",
            "apt_lists",
        ]
    );
    assert_eq!(s[0].path, Path::new("/home/u/.cache"));
    assert_eq!(s[1].label_it, "Cestino");
    assert_eq!(
        s[1].hint_it,
        "svuota cestino (cancellare in Thunar NON libera spazio finche' c'e' il cestino)"
    );
    assert_eq!(s[32].path, Path::new("/var/lib/apt/lists"));
}

#[tokio::test]
async fn suggest_has_key_and_only_existing_paths() {
    let e = env();
    let (s, v) = call_json(&e.app, get("/api/suggest")).await;
    assert_eq!(s, StatusCode::OK);
    let r = v["results"].as_array().unwrap();
    let mut seen = HashSet::new();
    let mut prev = i64::MAX;
    for it in r {
        assert_eq!(
            keys(it),
            set(&[
                "path", "label", "hint", "size", "nfiles", "err", "kind", "name", "key", "action"
            ])
        );
        let p = it["path"].as_str().unwrap();
        assert!(fs::symlink_metadata(p).is_ok(), "{p}");
        let size = it["size"].as_i64().unwrap_or(0);
        assert!(size <= prev);
        prev = size;
        seen.insert(it["key"].as_str().unwrap().to_string());
    }
    assert!(seen.contains("cache") && seen.contains("downloads"));
    assert!(!seen.contains("trash"));
    let cache = r.iter().find(|x| x["key"] == "cache").unwrap();
    assert_eq!(cache["name"], ".cache");
    assert_eq!(cache["label"], "Cache applicazioni utente");
    assert!(cache["size"].as_i64().unwrap() >= 64 << 10);
    assert_eq!(cache["nfiles"], 1);
    // outside the scanned root: present on disk but not indexed
    if let Some(tmp) = r.iter().find(|x| x["key"] == "tmp") {
        assert!(tmp["size"].is_null() && tmp["nfiles"].is_null());
        assert_eq!(tmp["kind"], 1);
        assert_eq!(tmp["err"], 0);
    }
}

#[tokio::test]
async fn delete_protected_returns_code() {
    let e = env();
    let (s, v) = call_json(&e.app, post("/api/delete", r#"{"paths":["/etc"]}"#)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(keys(&v), set(&["results", "freed", "scanning"]));
    assert_eq!(v["scanning"], false);
    let r = &v["results"][0];
    assert_eq!(r["ok"], false);
    assert_eq!(r["code"], "protected");
    assert_eq!(r["path"], "/etc");
}

#[tokio::test]
async fn delete_removes_file_and_updates_index() {
    let e = env();
    let p = format!("{}/a/big.bin", e.root_str());
    let (s, v) = call_json(
        &e.app,
        post("/api/delete", &format!(r#"{{"paths":["{p}"]}}"#)),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["results"][0], serde_json::json!({"path": p, "ok": true}));
    assert!(!Path::new(&p).exists());
    let (_, v) = call_json(&e.app, get("/api/search?q=big")).await;
    assert!(v["results"].as_array().unwrap().is_empty());
    // empty body behaves like {}
    let (s, v) = call_json(&e.app, post("/api/delete", "")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["results"], serde_json::json!([]));
}

#[tokio::test]
async fn open_returns_target() {
    let e = env();
    let r = e.root_str();
    let (s, v) = call_json(
        &e.app,
        post("/api/open", &format!(r#"{{"path":"{r}/a/big.bin"}}"#)),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        v,
        serde_json::json!({"ok": true, "opened": format!("{r}/a")})
    );
    let (_, v) = call_json(&e.app, post("/api/open", &format!(r#"{{"path":"{r}/a"}}"#))).await;
    assert_eq!(v["opened"], format!("{r}/a"));
    let (s, v) = call_json(
        &e.app,
        post("/api/open", &format!(r#"{{"path":"{r}/missing"}}"#)),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        v,
        serde_json::json!({"error": "non esiste", "code": "not_found"})
    );
    for bad in ["-foo", "", "a/b", "/a/../a", "/a//b"] {
        let (s, v) = call_json(&e.app, post("/api/open", &format!(r#"{{"path":"{bad}"}}"#))).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{bad}");
        assert_eq!(
            v,
            serde_json::json!({"error": "non esiste", "code": "not_found"})
        );
    }
}

#[tokio::test]
async fn not_ready_503() {
    let e = env_with(small_tree, false, false);
    for uri in [
        "/api/dir",
        "/api/search?q=x",
        "/api/top",
        "/api/ext",
        "/api/suggest",
    ] {
        let (s, v) = call_json(&e.app, get(uri)).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
        assert_eq!(v["code"], "not_ready");
        assert_eq!(
            v["error"],
            "indice non ancora pronto: attendi la fine della prima scansione"
        );
    }
    let (s, v) = call_json(&e.app, get("/api/status")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["meta"], serde_json::json!({}));
}

#[tokio::test]
async fn scan_twice_second_returns_false() {
    let e = env_with(large_tree, false, false);
    let (s, v) = call_json(&e.app, post("/api/scan", "")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, serde_json::json!({"started": true}));
    let (_, v) = call_json(&e.app, post("/api/scan", "")).await;
    assert_eq!(v, serde_json::json!({"started": false}));
    wait_idle(&e.state).await;
    let (s, v) = call_json(&e.app, get("/api/dir")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["children"].as_array().unwrap().len(), 100);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reads_during_scan_use_old_index() {
    let e = env_with(large_tree, true, false);
    let (_, first) = call_json(&e.app, get("/api/dir")).await;
    let expect_n = first["entry"]["nfiles"].clone();
    assert_eq!(expect_n, 10000);
    let (_, v) = call_json(&e.app, post("/api/scan", "")).await;
    assert_eq!(v["started"], true);
    let mut during = 0;
    while e.state.scanner.is_running() {
        let (s, v) = call_json(&e.app, get("/api/dir")).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["entry"]["nfiles"], expect_n);
        assert_eq!(v["children"].as_array().unwrap().len(), 100);
        assert_eq!(v["entry"]["size"], first["entry"]["size"]);
        during += 1;
    }
    assert!(during > 0);
    let (s, v) = call_json(&e.app, get("/api/dir")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["entry"]["nfiles"], expect_n);
}

#[tokio::test]
async fn unknown_route_404() {
    let e = env();
    for req in [
        get("/api/nope"),
        get("/api/delete"),
        post("/api/status", ""),
        post("/", ""),
    ] {
        let (s, v) = call_json(&e.app, req).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert_eq!(
            v,
            serde_json::json!({"error": "not found", "code": "not_found"})
        );
    }
}

// ---------------------------------------------------------------- cleanup actions

/// small_tree plus the Go build cache and fake commands in `<home>/.local/bin`.
fn action_tree(r: &Path) {
    use std::os::unix::fs::PermissionsExt;
    small_tree(r);
    fs::create_dir_all(r.join(".cache/go-build")).unwrap();
    let bin = r.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    for (name, body) in [
        ("sh-fake-ok", "echo cleaned \"$HOME\" \"$PWD\" \"$1\"; echo warn >&2; rm -f \"$HOME/.cache/c.bin\""),
        ("sh-fake-fail", "echo nope; exit 2"),
        ("sh-fake-slow", "sleep 30"),
        ("sh-fake-loud", "i=0; while [ $i -lt 2000 ]; do echo line-$i-yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy; i=$((i+1)); done"),
    ] {
        let p = bin.join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn fake(key: &str, program: &str, args: &[&str]) -> Action {
    Action {
        key: key.into(),
        programs: vec![program.into()],
        args: args.iter().map(|s| s.to_string()).collect(),
        run_as: RunAs::User,
    }
}

fn fake_env(timeout: Duration) -> common::Env {
    let table = vec![
        fake("cache", "sh-fake-ok", &["arg1"]),
        fake("downloads", "sh-fake-fail", &[]),
        fake("tmp", "sh-fake-slow", &[]),
        fake("var_tmp", "sh-fake-loud", &[]),
        fake("crash", "sh-fake-missing", &[]),
    ];
    env_full(action_tree, true, false, Cleanup::with(table, timeout))
}

fn run(key: &str) -> Request<Body> {
    post("/api/suggest/run", &format!(r#"{{"key":"{key}"}}"#))
}

#[tokio::test]
async fn suggest_items_carry_their_action() {
    let e = env_with(action_tree, true, false);
    let (s, v) = call_json(&e.app, get("/api/suggest")).await;
    assert_eq!(s, StatusCode::OK);
    let r = v["results"].as_array().unwrap();
    let item = |k: &str| r.iter().find(|x| x["key"] == k).cloned();
    assert_eq!(item("cache").unwrap()["action"], Value::Null);
    assert_eq!(item("downloads").unwrap()["action"], Value::Null);
    let go = item("go_build").unwrap()["action"].clone();
    assert_eq!(keys(&go), set(&["cmd", "as", "runnable"]));
    assert_eq!(go["cmd"], "go clean -cache");
    assert_eq!(go["as"], "user");
    let has_go = std::env::split_paths(&user_path(e.root.path()))
        .any(|d| spacehound::cleanup::is_executable(&d.join("go")));
    assert_eq!(go["runnable"], has_go);
    if let Some(apt) = item("apt_archives") {
        assert_eq!(apt["action"]["as"], "root");
        assert_eq!(apt["action"]["cmd"], "apt-get clean");
        assert_eq!(apt["action"]["runnable"], nix::unistd::geteuid().is_root());
    }
    assert_eq!(allowlist().len(), 7);
}

#[tokio::test]
async fn suggest_run_unknown_or_unrunnable_is_404() {
    let e = fake_env(Duration::from_secs(10));
    for body in [
        r#"{"key":"nope"}"#,
        r#"{"key":"docker"}"#,
        "{}",
        r#"{"key":5}"#,
    ] {
        let (s, v) = call_json(&e.app, post("/api/suggest/run", body)).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(v["code"], "not_found");
    }
    let (s, v) = call_json(&e.app, run("crash")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["code"], "not_found");
    assert_eq!(v["error"], "comando non installato");
    // the real allowlist: a root action in user mode
    if !nix::unistd::geteuid().is_root() {
        let e = env_with(action_tree, true, false);
        let (s, v) = call_json(&e.app, run("journal")).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert_eq!(v["error"], "richiede root: avvia spacehound con sudo");
    }
}

#[tokio::test]
async fn suggest_run_runs_the_fixed_argv() {
    let e = fake_env(Duration::from_secs(10));
    let (s, v) = call_json(&e.app, run("cache")).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        keys(&v),
        set(&["ok", "exit", "output", "freed", "timed_out"])
    );
    assert_eq!(v["ok"], true);
    assert_eq!(v["exit"], 0);
    assert_eq!(v["timed_out"], false);
    let r = e.root_str();
    assert_eq!(v["output"], format!("cleaned {r} {r} arg1\nwarn\n"));
    assert!(v["freed"].as_u64().is_some());
    assert!(!e.root.path().join(".cache/c.bin").exists());
    let (s, v) = call_json(&e.app, run("downloads")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (v["ok"].clone(), v["exit"].clone()),
        (Value::Bool(false), 2.into())
    );
    assert_eq!(v["output"], "nope\n");
}

#[tokio::test]
async fn suggest_run_timeout() {
    let e = fake_env(Duration::from_millis(300));
    let t0 = std::time::Instant::now();
    let (s, v) = call_json(&e.app, run("tmp")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["timed_out"], true);
    assert_eq!(v["ok"], false);
    assert_eq!(v["exit"], Value::Null);
    assert!(t0.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn suggest_run_truncates_output() {
    let e = fake_env(Duration::from_secs(30));
    let (_, v) = call_json(&e.app, run("var_tmp")).await;
    let out = v["output"].as_str().unwrap();
    assert_eq!(out.len(), OUTPUT_MAX);
    assert!(out.ends_with("line-1999-yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suggest_run_one_at_a_time() {
    let e = fake_env(Duration::from_secs(3));
    let second = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        call_json(&e.app, run("downloads")).await
    };
    let ((s1, v1), (s, v)) = tokio::join!(call_json(&e.app, run("tmp")), second);
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(v["code"], "not_ready");
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(v1["timed_out"], true);
    // free again
    let (s, _) = call_json(&e.app, run("downloads")).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn suggest_run_needs_token_header() {
    let e = fake_env(Duration::from_secs(10));
    for uri in ["/api/suggest/run", &format!("/api/suggest/run?t={TOKEN}")] {
        let req = Request::post(uri)
            .header("Host", "127.0.0.1:8765")
            .body(Body::from(r#"{"key":"cache"}"#))
            .unwrap();
        let (s, _, _, body) = call(&e.app, req).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert_eq!(body, TOKEN_MSG.as_bytes());
    }
    assert!(e.root.path().join(".cache/c.bin").exists());
}
