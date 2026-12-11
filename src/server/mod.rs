//! HTTP server: shared state, authentication and routing (port of `Handler`).

mod api;
mod download;

use crate::cleanup::Cleanup;
use crate::env::{Paths, RealUser};
use crate::index::NotReady;
use crate::opener::Opener;
use crate::scan::Scanner;
use axum::extract::{Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HOST};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use subtle::ConstantTimeEq;

pub struct AppState {
    pub token: String,
    pub root: PathBuf,
    pub user: RealUser,
    pub paths: Paths,
    pub scanner: Arc<Scanner>,
    pub opener: Opener,
    pub cleanup: Cleanup,
    /// PEM of the HTTPS certificate, served at `/spacehound.crt` (None without TLS).
    pub tls_cert: Option<Vec<u8>>,
    pub check_host: bool,
    pub allowed_hosts: HashSet<String>,
}

/// An error response: `{"error": msg, "code": code}`.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub msg: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, msg: impl Into<String>) -> Self {
        ApiError {
            status,
            code,
            msg: msg.into(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", msg)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct Body<'a> {
            error: &'a str,
            code: &'a str,
        }
        json(
            self.status,
            &Body {
                error: &self.msg,
                code: self.code,
            },
        )
    }
}

impl From<NotReady> for ApiError {
    fn from(e: NotReady) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "not_ready", e.to_string())
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        Self::internal(e.to_string())
    }
}

/// JSON body with the same content type as the Python server.
pub fn json<T: Serialize>(status: StatusCode, body: &T) -> Response {
    match serde_json::to_vec(body) {
        Ok(b) => (
            status,
            [(CONTENT_TYPE, "application/json; charset=utf-8")],
            b,
        )
            .into_response(),
        Err(e) => ApiError::internal(e.to_string()).into_response(),
    }
}

/// Query string parsed like Python `parse_qs`: blank values are dropped and
/// the first value of a key wins.
pub fn parse_qs(query: Option<&str>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (k, v) in form_urlencoded::parse(query.unwrap_or("").as_bytes()) {
        if !v.is_empty() {
            out.entry(k.into_owned()).or_insert_with(|| v.into_owned());
        }
    }
    out
}

const TOKEN_MSG: &str = "Token mancante o errato: apri il link stampato nel terminale.";

/// `Handler._auth`: Host allow-list, then the token (header, or `?t=` on GET only).
async fn auth(State(st): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if st.check_host {
        let host = req
            .headers()
            .get(HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if !st.allowed_hosts.contains(host) {
            return ApiError::new(StatusCode::FORBIDDEN, "host_denied", "host non ammesso")
                .into_response();
        }
    }
    let mut tok: Vec<u8> = req
        .headers()
        .get("x-token")
        .map(|v| v.as_bytes().to_vec())
        .unwrap_or_default();
    // POST (delete/open) wants the header: no CSRF from a plain form.
    if tok.is_empty() && req.method() == Method::GET {
        tok = parse_qs(req.uri().query())
            .remove("t")
            .unwrap_or_default()
            .into_bytes();
    }
    if !bool::from(tok.as_slice().ct_eq(st.token.as_bytes())) {
        return (
            StatusCode::FORBIDDEN,
            [(CONTENT_TYPE, "text/plain; charset=utf-8")],
            TOKEN_MSG,
        )
            .into_response();
    }
    next.run(req).await
}

async fn no_store(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn not_found() -> ApiError {
    ApiError::not_found("not found")
}

/// Python reads the whole request body (`Content-Length`); allow large path lists.
const BODY_LIMIT: usize = 64 << 20;

pub fn router(state: Arc<AppState>) -> Router {
    // Every sub-router merged here sits behind the same auth layer.
    let routes: Router<Arc<AppState>> =
        Router::new().merge(api::routes()).merge(download::routes());
    routes
        .fallback(not_found)
        .method_not_allowed_fallback(not_found)
        .layer(middleware::from_fn_with_state(Arc::clone(&state), auth))
        .layer(middleware::from_fn(no_store))
        .layer(axum::extract::DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state)
}

/// Run blocking work (SQLite, filesystem) off the async runtime.
pub async fn blocking<T, F>(f: F) -> Result<T, ApiError>
where
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
}
