use axum::http::StatusCode;
use axum::Router;
use http_body_util::BodyExt;
use serde_json::Value;
use std::fs;
use std::io::{Cursor, Read};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;
use zip::{CompressionMethod, ZipArchive};

mod common;
use common::{enc, env_with, get, small_tree, TOKEN};

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

async fn fetch(app: &Router, uri: &str) -> Resp {
    let resp = app.clone().oneshot(get(uri)).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Resp {
        status,
        headers,
        body,
    }
}

fn hdr<'a>(r: &'a Resp, k: &str) -> &'a str {
    r.headers.get(k).map(|v| v.to_str().unwrap()).unwrap_or("")
}

fn json(r: &Resp) -> Value {
    serde_json::from_slice(&r.body).unwrap()
}

/// small_tree plus an empty dir, a file symlink, a dir symlink, a png and a
/// fifo under `a/`, and `lnk -> a` at the top.
fn zip_tree(r: &Path) {
    small_tree(r);
    fs::create_dir(r.join("a/empty")).unwrap();
    symlink("sub/x.txt", r.join("a/link")).unwrap();
    symlink("sub", r.join("a/sdir")).unwrap();
    symlink("a", r.join("lnk")).unwrap();
    fs::write(r.join("a/pic.png"), vec![9u8; 4096]).unwrap();
    nix::unistd::mkfifo(
        &r.join("a/pipe"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
}

fn unzip(body: Vec<u8>) -> ZipArchive<Cursor<Vec<u8>>> {
    info_zip_test(&body);
    ZipArchive::new(Cursor::new(body)).unwrap()
}

/// Info-ZIP is stricter than `ZipArchive` (e.g. missing data descriptors):
/// when `unzip` is installed the archive must pass `unzip -t`.
fn info_zip_test(body: &[u8]) {
    let dir = tempfile::TempDir::new().unwrap();
    let f = dir.path().join("t.zip");
    fs::write(&f, body).unwrap();
    match std::process::Command::new("unzip")
        .arg("-tq")
        .arg(&f)
        .output()
    {
        Ok(out) => assert!(
            out.status.success(),
            "unzip -t: {}",
            String::from_utf8_lossy(&out.stdout)
        ),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
    }
}

fn entry(z: &mut ZipArchive<Cursor<Vec<u8>>>, name: &str) -> Vec<u8> {
    let mut f = z.by_name(name).unwrap_or_else(|e| panic!("{name}: {e}"));
    let mut out = Vec::new();
    f.read_to_end(&mut out).unwrap();
    out
}

#[tokio::test]
async fn raw_streams_file_with_length() {
    let e = env_with(small_tree, false, false);
    let p = format!("{}/a/big.bin", e.root_str());
    let r = fetch(&e.app, &format!("/dl/raw?path={}", enc(&p))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(hdr(&r, "content-type"), "application/octet-stream");
    assert_eq!(hdr(&r, "content-length"), (1u64 << 20).to_string());
    assert_eq!(
        hdr(&r, "content-disposition"),
        "attachment; filename=\"big.bin\"; filename*=UTF-8''big.bin"
    );
    assert_eq!(r.body, vec![7u8; 1 << 20]);
}

#[tokio::test]
async fn raw_follows_symlink_to_file() {
    let e = env_with(zip_tree, false, false);
    let p = format!("{}/a/link", e.root_str());
    let r = fetch(&e.app, &format!("/dl/raw?path={}", enc(&p))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, b"0123456789");
    assert_eq!(
        hdr(&r, "content-disposition"),
        "attachment; filename=\"link\"; filename*=UTF-8''link"
    );
}

#[tokio::test]
async fn raw_dir_404() {
    let e = env_with(zip_tree, false, false);
    for p in [
        format!("{}/a", e.root_str()),
        format!("{}/a/pipe", e.root_str()),
        format!("{}/nope", e.root_str()),
    ] {
        let r = fetch(&e.app, &format!("/dl/raw?path={}", enc(&p))).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{p}");
        assert_eq!(
            json(&r),
            serde_json::json!({"error": "non e' un file", "code": "not_a_file"})
        );
    }
    let r = fetch(&e.app, "/dl/raw").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(json(&r)["code"], "invalid_path");
}

#[tokio::test]
async fn raw_token_in_query() {
    let e = env_with(small_tree, false, false);
    let p = format!("{}/a/sub/x.txt", e.root_str());
    let req = axum::http::Request::get(format!("/dl/raw?t={TOKEN}&path={}", enc(&p)))
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = e.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn zip_roundtrip() {
    let e = env_with(zip_tree, false, false);
    let p = format!("{}/a", e.root_str());
    let r = fetch(&e.app, &format!("/dl/zip?path={}", enc(&p))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(hdr(&r, "content-type"), "application/zip");
    assert_eq!(
        hdr(&r, "content-disposition"),
        "attachment; filename=\"a.zip\"; filename*=UTF-8''a.zip"
    );
    assert_eq!(hdr(&r, "cache-control"), "no-store");
    let mut z = unzip(r.body);
    let mut names: Vec<String> = z.file_names().map(str::to_string).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "_spacehound_errors.txt",
            "a/big.bin",
            "a/empty/",
            "a/pic.png",
            "a/sub/x.txt"
        ]
        .map(String::from)
    );
    assert_eq!(entry(&mut z, "a/big.bin"), vec![7u8; 1 << 20]);
    assert_eq!(entry(&mut z, "a/sub/x.txt"), b"0123456789");
    assert!(z.by_name("a/empty/").unwrap().is_dir());
    let errs = String::from_utf8(entry(&mut z, "_spacehound_errors.txt")).unwrap();
    let root = e.root_str();
    let mut lines: Vec<&str> = errs.split('\n').collect();
    lines.sort();
    assert_eq!(
        lines,
        [
            format!("{root}/a/link: symlink saltato -> sub/x.txt"),
            format!("{root}/a/pipe: file speciale saltato"),
            format!("{root}/a/sdir: symlink saltato -> sub"),
        ]
    );
}

#[tokio::test]
async fn zip_top_level_dir_symlink_not_followed() {
    let e = env_with(zip_tree, false, false);
    let p = format!("{}/lnk", e.root_str());
    let r = fetch(&e.app, &format!("/dl/zip?path={}", enc(&p))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        hdr(&r, "content-disposition"),
        "attachment; filename=\"lnk.zip\"; filename*=UTF-8''lnk.zip"
    );
    let z = unzip(r.body);
    assert_eq!(z.file_names().collect::<Vec<_>>(), ["lnk/"]);
}

fn invalid_path() -> Value {
    serde_json::json!({"error": "percorso non valido", "code": "invalid_path"})
}

#[tokio::test]
async fn zip_rejects_dotdot_and_dot() {
    let e = env_with(zip_tree, false, false);
    let root = e.root_str();
    for p in [
        format!("{root}/a/.."),
        format!("{root}/a/sub/../.."),
        format!("{root}/a/."),
        format!("{root}/a/"),
        format!("{root}//a"),
        "a".to_string(),
        "..".to_string(),
        String::new(),
    ] {
        let r = fetch(&e.app, &format!("/dl/zip?path={}", enc(&p))).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{p}");
        assert_eq!(json(&r), invalid_path(), "{p}");
    }
}

#[tokio::test]
async fn raw_rejects_unnormalized() {
    let e = env_with(zip_tree, false, false);
    let root = e.root_str();
    for p in [
        format!("{root}/a/sub/../big.bin"),
        format!("{root}/a/./big.bin"),
        format!("{root}/a/big.bin/"),
        format!("{root}//a/big.bin"),
        "a/big.bin".to_string(),
        String::new(),
    ] {
        let r = fetch(&e.app, &format!("/dl/raw?path={}", enc(&p))).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{p}");
        assert_eq!(json(&r), invalid_path(), "{p}");
    }
}

#[tokio::test]
async fn zip_png_is_stored() {
    let e = env_with(zip_tree, false, false);
    let p = format!("{}/a", e.root_str());
    let r = fetch(&e.app, &format!("/dl/zip?path={}", enc(&p))).await;
    let mut z = unzip(r.body);
    assert_eq!(
        z.by_name("a/pic.png").unwrap().compression(),
        CompressionMethod::Stored
    );
    assert_eq!(
        z.by_name("a/big.bin").unwrap().compression(),
        CompressionMethod::Deflated
    );
    assert_eq!(entry(&mut z, "a/pic.png"), vec![9u8; 4096]);
}

#[tokio::test]
async fn zip_single_file_and_missing() {
    let e = env_with(small_tree, false, false);
    let p = format!("{}/a/sub/x.txt", e.root_str());
    let r = fetch(&e.app, &format!("/dl/zip?path={}", enc(&p))).await;
    assert_eq!(
        hdr(&r, "content-disposition"),
        "attachment; filename=\"x.txt.zip\"; filename*=UTF-8''x.txt.zip"
    );
    let mut z = unzip(r.body);
    assert_eq!(z.file_names().collect::<Vec<_>>(), ["x.txt"]);
    assert_eq!(entry(&mut z, "x.txt"), b"0123456789");

    let p = format!("{}/nope", e.root_str());
    let r = fetch(&e.app, &format!("/dl/zip?path={}", enc(&p))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(
        json(&r),
        serde_json::json!({"error": "non esiste", "code": "not_found"})
    );
    let r = fetch(&e.app, "/dl/zip").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(json(&r)["code"], "invalid_path");
}

static PANICKED: AtomicBool = AtomicBool::new(false);

type Hook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// Records panics of server threads (tokio workers / blocking pool) and of
/// the disconnect test itself while alive, then puts the previous hook back.
/// Other tests' assertion panics run on their own named test threads.
struct PanicGuard(Arc<Mutex<Option<Hook>>>);

impl PanicGuard {
    fn install() -> Self {
        let prev: Arc<Mutex<Option<Hook>>> = Arc::new(Mutex::new(Some(std::panic::take_hook())));
        let chained = Arc::clone(&prev);
        std::panic::set_hook(Box::new(move |info| {
            let name = std::thread::current().name().map(str::to_string);
            if matches!(
                name.as_deref(),
                None | Some("tokio-runtime-worker" | "zip_client_disconnect_does_not_panic")
            ) {
                PANICKED.store(true, Ordering::SeqCst);
            }
            if let Some(h) = chained.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                h(info);
            }
        }));
        PanicGuard(prev)
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        let _ = std::panic::take_hook();
        if let Some(h) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            std::panic::set_hook(h);
        }
    }
}

/// 32 MiB of incompressible-looking data, stored (.png): far more than the
/// socket and pipe buffers, so the writer is still busy when the client leaves.
fn huge_tree(r: &Path) {
    fs::create_dir(r.join("h")).unwrap();
    let mut x: u32 = 1;
    let data: Vec<u8> = (0..32 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    fs::write(r.join("h/huge.png"), data).unwrap();
}

fn fds_on(path: &Path) -> usize {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|d| fs::read_link(d.ok()?.path()).ok())
        .filter(|t| t == path)
        .count()
}

async fn request(addr: std::net::SocketAddr, uri: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!("GET {uri} HTTP/1.1\r\nHost: 127.0.0.1:8765\r\nX-Token: {TOKEN}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zip_client_disconnect_does_not_panic() {
    let guard = PanicGuard::install();
    let e = env_with(huge_tree, false, false);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = e.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let huge = e.root.path().join("h/huge.png");
    let uri = format!("/dl/zip?path={}", enc(&format!("{}/h", e.root_str())));
    let mut s = request(addr, &uri).await;
    let mut got = 0;
    let mut buf = vec![0u8; 8192];
    while got < 64 << 10 {
        let n = s.read(&mut buf).await.unwrap();
        assert!(n > 0, "server closed early");
        got += n;
    }
    assert_eq!(
        fds_on(&huge),
        1,
        "the writer should be busy reading the file"
    );
    drop(s);

    // The blocking writer notices the broken pipe and releases the file.
    let t0 = Instant::now();
    while fds_on(&huge) > 0 {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "writer thread still holds the file"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The server still answers.
    let mut s = request(
        addr,
        &format!("/dl/raw?path={}", enc(&huge.to_string_lossy())),
    )
    .await;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).await.unwrap();
    assert!(resp.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(resp.ends_with(&fs::read(&huge).unwrap()[(32 << 20) - 16..]));
    drop(guard);
    assert!(!PANICKED.load(Ordering::SeqCst));
}
