//! JSON API handlers (port of the `h_*` functions) and the HTML page.

use super::{blocking, json, parse_qs, ApiError, AppState};
use crate::cleanup::{execute, is_executable, live_probe, ActionInfo};
use crate::delete::{delete_paths, DeleteCtx};
use crate::index::{Index, SearchQuery};
use crate::scan::ScanStatus;
use crate::suggest::suggestions;
use crate::util::parse_size;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Serialize;
use serde_json::{json as json_value, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

type St = State<Arc<AppState>>;
type ApiResult = Result<Response, ApiError>;

const INDEX_HTML: &str = include_str!("../../assets/index.html");
const MAX_LIMIT: u32 = 5000;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(index))
        .route("/api/status", get(status))
        .route("/spacehound.crt", get(certificate))
        .route("/api/scan", post(scan))
        .route("/api/dir", get(dir))
        .route("/api/search", get(search))
        .route("/api/top", get(top))
        .route("/api/ext", get(ext))
        .route("/api/suggest", get(suggest))
        .route("/api/suggest/run", post(suggest_run))
        .route("/api/delete", post(delete))
        .route("/api/open", post(open))
}

fn ok<T: Serialize>(body: &T) -> ApiResult {
    Ok(json(StatusCode::OK, body))
}

/// `qget`: first non-blank value, else the default.
pub(super) fn qget<'a>(q: &'a HashMap<String, String>, k: &str, d: &'a str) -> &'a str {
    q.get(k).map_or(d, String::as_str)
}

/// Python `int(s)` (base 10), saturating instead of growing without bound.
fn py_int(s: &str) -> Result<i64, ApiError> {
    let bad = || ApiError::internal(format!("invalid literal for int() with base 10: '{s}'"));
    let t = s.trim();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let b = digits.as_bytes();
    let well_formed = !b.is_empty()
        && b[0].is_ascii_digit()
        && b[b.len() - 1].is_ascii_digit()
        && b.iter().all(|c| c.is_ascii_digit() || *c == b'_')
        && !digits.contains("__");
    if !well_formed {
        return Err(bad());
    }
    let mut n: i64 = 0;
    for c in b.iter().filter(|c| c.is_ascii_digit()) {
        n = n.saturating_mul(10).saturating_add(i64::from(c - b'0'));
    }
    Ok(if neg { -n } else { n })
}

/// `min(int(limit), 5000)`. A negative SQLite LIMIT means "no limit": capped at 5000.
fn limit(q: &HashMap<String, String>, default: &str) -> Result<u32, ApiError> {
    let n = py_int(qget(q, "limit", default))?;
    Ok(if n < 0 {
        MAX_LIMIT
    } else {
        n.min(i64::from(MAX_LIMIT)) as u32
    })
}

/// POST body: empty means `{}`; anything but a JSON object is an error.
fn body_object(b: &Bytes) -> Result<Map<String, Value>, ApiError> {
    if b.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice(b).map_err(|e| ApiError::internal(e.to_string()))? {
        Value::Object(m) => Ok(m),
        _ => Err(ApiError::internal(
            "il corpo della richiesta deve essere un oggetto JSON",
        )),
    }
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `os.path.basename`.
pub(super) fn py_basename(p: &str) -> &str {
    &p[p.rfind('/').map_or(0, |i| i + 1)..]
}

pub(super) fn lexists(p: &str) -> bool {
    !p.is_empty() && std::fs::symlink_metadata(p).is_ok()
}

async fn index() -> Response {
    ([(CONTENT_TYPE, "text/html; charset=utf-8")], INDEX_HTML).into_response()
}

#[derive(Serialize)]
struct Disk {
    total: u64,
    used: u64,
    free: u64,
}

#[derive(Serialize)]
struct Status {
    disk: Disk,
    scan: ScanStatus,
    meta: BTreeMap<String, String>,
    root: String,
    is_root: bool,
    user: String,
    home: String,
}

/// `shutil.disk_usage`.
fn disk_usage(root: &std::path::Path) -> Result<Disk, ApiError> {
    let s = nix::sys::statvfs::statvfs(root)
        .map_err(|e| ApiError::internal(format!("{}: {e}", root.display())))?;
    let fr = s.fragment_size() as u64;
    let blocks = s.blocks() as u64;
    Ok(Disk {
        total: blocks.saturating_mul(fr),
        used: blocks
            .saturating_sub(s.blocks_free() as u64)
            .saturating_mul(fr),
        free: (s.blocks_available() as u64).saturating_mul(fr),
    })
}

async fn status(State(st): St) -> ApiResult {
    blocking(move || {
        let disk = disk_usage(&st.root)?;
        let meta = if st.paths.db.exists() {
            Index::open(&st.paths)
                .ok()
                .and_then(|ix| ix.meta().ok())
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        ok(&Status {
            disk,
            scan: st.scanner.status(),
            meta,
            root: st.root.to_string_lossy().into_owned(),
            is_root: nix::unistd::geteuid().is_root(),
            user: st.user.name.clone(),
            home: st.user.home.to_string_lossy().into_owned(),
        })
    })
    .await
}

/// The local CA certificate (PEM), to import it as trusted on another machine.
/// Its key is never served.
async fn certificate(State(st): St) -> ApiResult {
    let pem = st
        .tls_cert
        .clone()
        .ok_or_else(|| ApiError::not_found("HTTPS non attivo"))?;
    Ok((
        [
            (CONTENT_TYPE, "application/x-x509-ca-cert"),
            (
                CONTENT_DISPOSITION,
                "attachment; filename=\"spacehound.crt\"",
            ),
        ],
        pem,
    )
        .into_response())
}

async fn scan(State(st): St) -> ApiResult {
    ok(&json_value!({ "started": st.scanner.start() }))
}

async fn dir(State(st): St, RawQuery(raw): RawQuery) -> ApiResult {
    let q = parse_qs(raw.as_deref());
    let root = st.root.to_string_lossy().into_owned();
    let path = qget(&q, "path", &root).to_string();
    let lim = limit(&q, "1000")?;
    blocking(move || {
        let ix = Index::open(&st.paths)?;
        match ix.dir(&path, lim, &root)? {
            Some(listing) => ok(&listing),
            None => Err(ApiError::not_found(format!(
                "cartella non nell'indice: {path}"
            ))),
        }
    })
    .await
}

async fn search(State(st): St, RawQuery(raw): RawQuery) -> ApiResult {
    let t0 = Instant::now();
    let q = parse_qs(raw.as_deref());
    let text = qget(&q, "q", "").to_string();
    let kind = qget(&q, "kind", "all").to_string();
    let min_s = qget(&q, "min", "");
    let min = parse_size(min_s)
        .ok_or_else(|| ApiError::internal(format!("dimensione non valida: '{min_s}'")))?;
    let under = q.get("under").cloned();
    // No conditions at all: answered before touching the index, like Python.
    if text.split_whitespace().next().is_none()
        && kind != "file"
        && kind != "dir"
        && min == 0
        && under.as_deref().is_none_or(|u| u == "/")
    {
        return ok(&json_value!({"results": [], "ms": 0}));
    }
    let sq = SearchQuery {
        q: text,
        kind,
        min,
        under,
        sort: qget(&q, "sort", "").to_string(),
        limit: limit(&q, "500")?,
    };
    blocking(move || {
        let results = Index::open(&st.paths)?.search(&sq)?;
        ok(&json_value!({"results": results, "ms": t0.elapsed().as_millis() as u64}))
    })
    .await
}

async fn top(State(st): St, RawQuery(raw): RawQuery) -> ApiResult {
    let q = parse_qs(raw.as_deref());
    let lim = limit(&q, "300")?;
    let under = q.get("under").cloned();
    blocking(move || {
        let results = Index::open(&st.paths)?.top(under.as_deref(), lim)?;
        ok(&json_value!({ "results": results }))
    })
    .await
}

async fn ext(State(st): St) -> ApiResult {
    blocking(move || {
        let results = Index::open(&st.paths)?.ext_stats()?;
        ok(&json_value!({ "results": results }))
    })
    .await
}

#[derive(Serialize)]
struct SuggestItem {
    path: String,
    label: &'static str,
    hint: &'static str,
    size: Option<i64>,
    nfiles: Option<i64>,
    err: i64,
    kind: u8,
    name: String,
    key: &'static str,
    action: Option<ActionInfo>,
}

async fn suggest(State(st): St) -> ApiResult {
    blocking(move || {
        let ix = Index::open(&st.paths)?;
        let env: Vec<_> = std::env::vars_os().collect();
        let probe = live_probe(&st.user, &env, &is_executable);
        let mut out = Vec::new();
        for s in suggestions(&st.user.home) {
            let path = s.path.to_string_lossy().into_owned();
            if !lexists(&path) {
                continue;
            }
            let e = ix.lookup(&path)?.map(|r| r.2);
            out.push(SuggestItem {
                name: py_basename(&path).to_string(),
                label: s.label_it,
                hint: s.hint_it,
                size: e.as_ref().map(|e| e.size),
                nfiles: e.as_ref().map(|e| e.nfiles),
                err: e.as_ref().map_or(0, |e| e.err),
                kind: e.as_ref().map_or(1, |e| e.kind),
                key: s.key,
                action: st.cleanup.get(s.key).map(|a| a.info(&st.user, &probe)),
                path,
            });
        }
        out.sort_by_key(|x| std::cmp::Reverse(x.size.unwrap_or(0)));
        ok(&json_value!({ "results": out }))
    })
    .await
}

/// Free bytes of the filesystem holding `p` (its nearest existing ancestor).
fn free_bytes(p: &Path) -> Option<u64> {
    let dir = p.ancestors().find(|a| a.exists())?;
    let s = nix::sys::statvfs::statvfs(dir).ok()?;
    Some((s.blocks_available() as u64).saturating_mul(s.fragment_size() as u64))
}

/// Run the allowlisted cleanup command of a suggestion (`{"key": ...}`).
async fn suggest_run(State(st): St, body: Bytes) -> ApiResult {
    let b = body_object(&body)?;
    let key = b.get("key").and_then(Value::as_str).unwrap_or("");
    let action = st
        .cleanup
        .get(key)
        .ok_or_else(|| ApiError::not_found("nessuna azione per questo suggerimento"))?
        .clone();
    let env: Vec<_> = std::env::vars_os().collect();
    let (plan, _) = action
        .plan(&st.user, &live_probe(&st.user, &env, &is_executable))
        .map_err(|e| ApiError::not_found(e.message()))?;
    let busy = st.cleanup.try_begin().ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "not_ready",
            "un'altra azione di pulizia è in corso",
        )
    })?;
    let path = suggestions(&st.user.home)
        .into_iter()
        .find(|s| s.key == key)
        .map_or_else(|| st.user.home.clone(), |s| s.path);
    let timeout = st.cleanup.timeout;
    let running = Arc::clone(&st.cleanup.running);
    blocking(move || {
        let _busy = busy;
        let before = free_bytes(&path);
        let r = execute(&plan, timeout, &running).map_err(|e| ApiError::internal(e.to_string()))?;
        let freed = match (before, free_bytes(&path)) {
            (Some(b), Some(a)) => a.saturating_sub(b),
            _ => 0,
        };
        ok(&json_value!({
            "ok": r.exit == Some(0),
            "exit": r.exit,
            "output": r.output,
            "freed": freed,
            "timed_out": r.timed_out,
        }))
    })
    .await
}

async fn delete(State(st): St, body: Bytes) -> ApiResult {
    let b = body_object(&body)?;
    let paths: Vec<String> = match b.get("paths") {
        Some(v) if !truthy(v) => Vec::new(),
        None => Vec::new(),
        // Non-string items keep their place and fail validation as invalid paths.
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
            .collect(),
        Some(_) => return Err(ApiError::internal("paths deve essere una lista")),
    };
    blocking(move || {
        let index = if st.paths.db.exists() {
            Index::open(&st.paths).ok()
        } else {
            None
        };
        let ctx = DeleteCtx {
            home: st.user.home.clone(),
            root: st.root.clone(),
            data_dir: st.paths.data_dir.clone(),
        };
        let (results, freed) = delete_paths(&paths, &ctx, index.as_ref());
        ok(&json_value!({"results": results, "freed": freed, "scanning": st.scanner.is_running()}))
    })
    .await
}

/// Opens the folder for the path in the file manager.
async fn open(State(st): St, body: Bytes) -> ApiResult {
    let b = body_object(&body)?;
    let p = b
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    blocking(move || {
        if !crate::util::is_normalized_abs(&p) || std::fs::symlink_metadata(&p).is_err() {
            return Err(ApiError::not_found("non esiste"));
        }
        let target = st
            .opener
            .open(Path::new(&p), &st.user)
            .map_err(|e| ApiError::internal(e.to_string()))?;
        ok(&json_value!({"ok": true, "opened": target}))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_int_like_python() {
        assert_eq!(py_int(" 12 ").unwrap(), 12);
        assert_eq!(py_int("+7").unwrap(), 7);
        assert_eq!(py_int("-1").unwrap(), -1);
        assert_eq!(py_int("1_000").unwrap(), 1000);
        assert_eq!(py_int("99999999999999999999999").unwrap(), i64::MAX);
        for bad in ["", "abc", "1.5", "_1", "1_", "1__0", "-", "0x10"] {
            assert!(py_int(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn basename_like_python() {
        assert_eq!(py_basename("/a/b"), "b");
        assert_eq!(py_basename("/a/"), "");
    }

    #[test]
    fn parse_qs_first_nonblank_wins() {
        let q = parse_qs(Some("a=&a=1&a=2&b=x+y%2F&c"));
        assert_eq!(q.get("a").map(String::as_str), Some("1"));
        assert_eq!(q.get("b").map(String::as_str), Some("x y/"));
        assert!(!q.contains_key("c"));
    }
}
