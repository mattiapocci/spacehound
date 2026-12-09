//! File downloads: raw bytes (`h_raw`) and a zip streamed without temp files (`h_zip`).

use super::api::{lexists, py_basename, qget};
use super::{blocking, parse_qs, ApiError, AppState};
use crate::util::{clean_name, content_disposition, ext_of, is_normalized_abs};
use axum::body::Body;
use axum::extract::RawQuery;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::StreamExt;
use std::fs::{File, Metadata};
use std::io::{self, BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::io::{ReaderStream, SyncIoBridge};
use zip::write::{SimpleFileOptions, StreamWriter};
use zip::{CompressionMethod, DateTime, ZipWriter};

/// Extensions already compressed: stored as-is (copied from Python `STORE_EXT`).
const STORE_EXT: &[&str] = &[
    "zip", "gz", "tgz", "xz", "txz", "bz2", "7z", "rar", "zst", "lz4", "br", "iso", "img", "jpg",
    "jpeg", "png", "gif", "webp", "mp4", "mkv", "avi", "mov", "webm", "mp3", "ogg", "flac", "m4a",
    "deb", "rpm", "apk", "ipa", "jar", "war", "whl", "pdf", "docx", "xlsx", "pptx", "odt", "vmdk",
    "qcow2", "vdi", "vhdx", "ova", "snap", "woff2", "pack",
];

const ERRORS_ENTRY: &str = "_spacehound_errors.txt";
/// Chunk size for the zip body stream and file reads.
const CHUNK: usize = 64 << 10;
/// Python's `h_raw` copies 1 MiB at a time.
const RAW_CHUNK: usize = 1 << 20;
/// Python's `StreamOut` flushes every 1 MiB.
const ZIP_BUF: usize = 1 << 20;
/// `zipfile` switches to zip64 when `file_size * 1.05 > ZIP64_LIMIT`.
const ZIP64_LIMIT: u64 = (1 << 31) - 1;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/dl/raw", get(raw))
        .route("/dl/zip", get(zip))
}

/// Only absolute, lexically normalized paths (the same literal rule as
/// delete): keeps `.`/`..` out of archive entry names and file names.
fn checked_path(q: Option<String>) -> Result<String, ApiError> {
    let q = parse_qs(q.as_deref());
    let p = qget(&q, "path", "");
    if !is_normalized_abs(p) {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "invalid_path",
            "percorso non valido",
        ));
    }
    Ok(p.to_string())
}

fn not_a_file() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_a_file", "non e' un file")
}

/// Open `p` (following symlinks) only if it is a regular file, checked on the
/// opened handle. `O_NONBLOCK` keeps a FIFO swapped in after the check from
/// blocking the open.
fn open_regular(p: &str) -> Result<(File, Metadata), ApiError> {
    if !std::fs::metadata(p).is_ok_and(|m| m.is_file()) {
        return Err(not_a_file());
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(p)
        .map_err(|e| ApiError::internal(format!("{p}: {e}")))?;
    let m = f
        .metadata()
        .map_err(|e| ApiError::internal(format!("{p}: {e}")))?;
    if !m.is_file() {
        return Err(not_a_file());
    }
    Ok((f, m))
}

async fn raw(RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    let p = checked_path(q)?;
    let name = py_basename(&p).to_string();
    let (f, m) = blocking(move || open_regular(&p)).await?;
    let body = Body::from_stream(ReaderStream::with_capacity(
        tokio::fs::File::from_std(f),
        RAW_CHUNK,
    ));
    let headers = [
        (CONTENT_TYPE, "application/octet-stream".to_string()),
        (CONTENT_LENGTH, m.len().to_string()),
        (CONTENT_DISPOSITION, content_disposition(&name)),
    ];
    Ok((headers, body).into_response())
}

async fn zip(RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    let p = checked_path(q)?;
    let check = p.clone();
    if !blocking(move || Ok(lexists(&check))).await? {
        return Err(ApiError::not_found("non esiste"));
    }
    let name = match py_basename(&p) {
        "" => "root".to_string(),
        n => n.to_string(),
    };
    let (rd, wr) = tokio::io::duplex(CHUNK);
    let bridge = SyncIoBridge::new(wr);
    let arc_name = name.clone();
    let (fail_tx, fail_rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        // A client that went away needs nothing more; any other failure must
        // reach the client as a broken response, not a clean end.
        if let Err(Aborted::Failed(e)) = write_zip(Path::new(&p), &arc_name, bridge) {
            let _ = fail_tx.send(e);
        }
    });
    let headers = [
        (CONTENT_TYPE, "application/zip".to_string()),
        (
            CONTENT_DISPOSITION,
            content_disposition(&format!("{name}.zip")),
        ),
    ];
    Ok((headers, zip_body(rd, fail_rx)).into_response())
}

/// The pipe's bytes, then an error item if the writer reported a failure, so
/// hyper aborts the response instead of ending it cleanly. The pipe hits EOF
/// when the writer drops its end, and the failure is sent (or the sender
/// dropped) right after, so awaiting it at EOF cannot miss it.
fn zip_body(
    rd: tokio::io::DuplexStream,
    failed: tokio::sync::oneshot::Receiver<io::Error>,
) -> Body {
    let tail =
        futures_util::stream::once(failed).filter_map(|r| std::future::ready(r.ok().map(Err)));
    Body::from_stream(ReaderStream::with_capacity(rd, CHUNK).chain(tail))
}

/// Passes writes through until the first failure (the client is gone); after
/// that it discards everything, so dropping the `ZipWriter` (which finalizes
/// the archive) stays quiet.
struct Sink<W> {
    inner: W,
    broken: Arc<AtomicBool>,
}

impl<W: Write> Sink<W> {
    fn check<T>(&self, r: io::Result<T>) -> io::Result<T> {
        if r.is_err() {
            self.broken.store(true, Ordering::Relaxed);
        }
        r
    }
}

impl<W: Write> Write for Sink<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.broken.load(Ordering::Relaxed) {
            return Ok(buf.len());
        }
        let r = self.inner.write(buf);
        self.check(r)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.broken.load(Ordering::Relaxed) {
            return Ok(());
        }
        let r = self.inner.flush();
        self.check(r)
    }
}

type Zw<W> = ZipWriter<StreamWriter<Sink<BufWriter<W>>>>;

/// Fatal: stop writing the archive.
enum Aborted {
    /// The client went away.
    Gone,
    /// The zip writer failed for another reason (it is unusable now).
    Failed(io::Error),
}

/// Seconds since the epoch to a zip timestamp in local time, like `time.localtime`.
fn zip_time(secs: i64) -> DateTime {
    let t: nix::libc::time_t = secs;
    // SAFETY: `tm` is plain data and `localtime_r` only writes into it.
    let tm = unsafe {
        let mut tm: nix::libc::tm = std::mem::zeroed();
        if nix::libc::localtime_r(&t, &mut tm).is_null() {
            return DateTime::default();
        }
        tm
    };
    // Outside 1980..=2107 zip cannot store the date: clamp instead of failing.
    let year = (tm.tm_year + 1900).clamp(1980, 2107) as u16;
    DateTime::from_date_and_time(
        year,
        (tm.tm_mon + 1) as u8,
        tm.tm_mday as u8,
        tm.tm_hour as u8,
        tm.tm_min as u8,
        tm.tm_sec.min(59) as u8,
    )
    .unwrap_or_default()
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn is_stored(fp: &Path) -> bool {
    ext_of(&clean_name(fp.as_os_str())).is_some_and(|e| STORE_EXT.contains(&e.as_str()))
}

struct ZipJob<W: Write> {
    zw: Zw<W>,
    broken: Arc<AtomicBool>,
    errs: Vec<String>,
}

impl<W: Write> ZipJob<W> {
    fn note(&mut self, fp: &Path, msg: impl std::fmt::Display) {
        self.errs
            .push(format!("{}: {msg}", clean_name(fp.as_os_str())));
    }

    /// A zip error caused by the output is fatal; anything else is noted.
    fn fail(&mut self, fp: &Path, e: impl std::fmt::Display) -> Result<(), Aborted> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(Aborted::Gone);
        }
        self.note(fp, e);
        Ok(())
    }

    /// Classify an error that leaves the zip writer unusable.
    fn abort(&self, e: impl Into<io::Error>) -> Aborted {
        if self.broken.load(Ordering::Relaxed) {
            Aborted::Gone
        } else {
            Aborted::Failed(e.into())
        }
    }

    /// Defence in depth: entry names must stay inside the extraction dir.
    fn arc_ok(&mut self, fp: &Path, arc: &str) -> bool {
        let ok = safe_arc(arc);
        if !ok {
            self.note(fp, "nome della voce non valido, saltato");
        }
        ok
    }

    /// A `name/` entry. `ZipWriter::add_directory` in stream mode sets the
    /// data-descriptor flag without writing the descriptor (Info-ZIP rejects
    /// the archive), so this goes through `start_file`, which writes it.
    /// Readers treat the trailing slash as the directory marker.
    fn add_dir_entry(&mut self, name: &str, mode: u32) -> zip::result::ZipResult<()> {
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .unix_permissions(mode);
        self.zw.start_file(format!("{name}/"), opts)
    }

    /// Python `add()`: `fp` must be a regular file on the opened handle.
    fn add_file(&mut self, fp: &Path, arc: &str, follow: bool) -> Result<(), Aborted> {
        if !self.arc_ok(fp, arc) {
            return Ok(());
        }
        let flags = nix::libc::O_NONBLOCK | if follow { 0 } else { nix::libc::O_NOFOLLOW };
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(fp);
        let mut f = match opened {
            Ok(f) => f,
            Err(e) => return self.fail(fp, e),
        };
        let m = match f.metadata() {
            Ok(m) => m,
            Err(e) => return self.fail(fp, e),
        };
        if follow && m.is_dir() {
            // `zipfile.write` on a symlink to a directory stores a directory entry.
            return match self.add_dir_entry(arc, m.mode() & 0o7777) {
                Ok(()) => Ok(()),
                Err(e) => self.fail(fp, e),
            };
        }
        if !m.is_file() {
            self.note(fp, "file speciale saltato");
            return Ok(());
        }
        let method = if is_stored(fp) {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        let level = (method == CompressionMethod::Deflated).then_some(1);
        let opts = SimpleFileOptions::default()
            .compression_method(method)
            .compression_level(level)
            .last_modified_time(zip_time(m.mtime()))
            .unix_permissions(m.mode())
            .large_file(m.len().saturating_mul(105) / 100 > ZIP64_LIMIT);
        if let Err(e) = self.zw.start_file(arc, opts) {
            return self.fail(fp, e);
        }
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = match f.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                // The entry keeps what was read so far; the archive stays valid.
                Err(e) => return self.fail(fp, e),
            };
            // A failed write leaves the zip writer unusable: stop either way.
            self.zw.write_all(&buf[..n]).map_err(|e| self.abort(e))?;
        }
    }

    /// `os.walk(p)` (top-down, symlinks not followed) plus Python's per-file checks.
    fn walk(&mut self, top: &Path, top_rel: &str) -> Result<(), Aborted> {
        let mut stack: Vec<(PathBuf, String)> = vec![(top.to_path_buf(), top_rel.to_string())];
        while let Some((dir, rel)) = stack.pop() {
            let entries =
                match std::fs::read_dir(&dir).and_then(|rd| rd.collect::<io::Result<Vec<_>>>()) {
                    Ok(v) => v,
                    Err(e) => {
                        self.note(&dir, e);
                        continue;
                    }
                };
            let mut names: Vec<_> = entries
                .into_iter()
                .map(|d| (d.file_name(), d.file_type().ok()))
                .collect();
            names.sort_by(|a, b| a.0.cmp(&b.0));
            if names.is_empty() {
                if self.arc_ok(&dir, &rel) {
                    if let Err(e) = self.add_dir_entry(&rel, 0o755) {
                        self.fail(&dir, e)?;
                    }
                }
                continue;
            }
            let mut subdirs = Vec::new();
            for (name, ft) in names {
                let fp = dir.join(&name);
                let arc = format!("{rel}/{}", clean_name(&name));
                match ft {
                    Some(t) if t.is_dir() => subdirs.push((fp, arc)),
                    Some(t) if t.is_symlink() => {
                        let target = std::fs::read_link(&fp)
                            .map_or_else(|e| e.to_string(), |t| clean_name(t.as_os_str()));
                        self.note(&fp, format!("symlink saltato -> {target}"));
                    }
                    Some(t) if t.is_file() => self.add_file(&fp, &arc, false)?,
                    _ => self.note(&fp, "file speciale saltato"),
                }
            }
            stack.extend(subdirs.into_iter().rev());
        }
        Ok(())
    }

    fn write_errors(&mut self) -> Result<(), Aborted> {
        if self.errs.is_empty() {
            return Ok(());
        }
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(1))
            .last_modified_time(zip_time(now_secs()));
        self.zw
            .start_file(ERRORS_ENTRY, opts)
            .map_err(|e| self.abort(e))?;
        let text = self.errs.join("\n");
        self.zw
            .write_all(text.as_bytes())
            .map_err(|e| self.abort(e))
    }

    fn finish(self) -> Result<(), Aborted> {
        let broken = self.broken;
        let classify = |e: io::Error| {
            if broken.load(Ordering::Relaxed) {
                Aborted::Gone
            } else {
                Aborted::Failed(e)
            }
        };
        let mut out = self
            .zw
            .finish()
            .map_err(|e| classify(e.into()))?
            .into_inner();
        out.flush().map_err(classify)?;
        if broken.load(Ordering::Relaxed) {
            return Err(Aborted::Gone);
        }
        Ok(())
    }
}

/// Port of `h_zip`'s body: `arc` names are relative to the parent of `p`.
fn write_zip<W: Write>(p: &Path, name: &str, out: W) -> Result<(), Aborted> {
    let broken = Arc::new(AtomicBool::new(false));
    let sink = Sink {
        inner: BufWriter::with_capacity(ZIP_BUF, out),
        broken: Arc::clone(&broken),
    };
    let mut job = ZipJob {
        zw: ZipWriter::new_stream(sink),
        broken: Arc::clone(&broken),
        errs: Vec::new(),
    };
    let is_real_dir = std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let special = std::fs::metadata(p).is_ok_and(|m| !m.is_file() && !m.is_dir());
    let body = if is_real_dir {
        job.walk(p, name)
    } else if special {
        // Never open devices or FIFOs (the opened handle is re-checked anyway).
        job.note(p, "file speciale saltato");
        Ok(())
    } else {
        job.add_file(p, name, true)
    };
    match body.and_then(|()| job.write_errors()) {
        Ok(()) => job.finish(),
        Err(e) => {
            // Nothing more reaches the client, not even the central directory
            // the writer's Drop would emit: the response must look broken.
            broken.store(true, Ordering::Relaxed);
            Err(e)
        }
    }
}

/// A relative entry name with no empty, `.` or `..` component.
fn safe_arc(arc: &str) -> bool {
    !arc.is_empty()
        && arc
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn safe_arc_cases() {
        for ok in ["a", "a/b.txt", "root", "a/.hidden", "a/..x"] {
            assert!(safe_arc(ok), "{ok}");
        }
        for bad in [
            "", "/a", "a/", "..", "../a", "a/../b", ".", "./a", "a//b", "a/.",
        ] {
            assert!(!safe_arc(bad), "{bad}");
        }
    }

    async fn collect(fail: Option<io::Error>) -> Result<Vec<u8>, String> {
        let (rd, mut wr) = tokio::io::duplex(64);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let body = zip_body(rd, rx);
        let writer = tokio::spawn(async move {
            wr.write_all(b"PK partial").await.unwrap();
            drop(wr);
            if let Some(e) = fail {
                let _ = tx.send(e);
            }
        });
        let out = body
            .collect()
            .await
            .map(|c| c.to_bytes().to_vec())
            .map_err(|e| e.to_string());
        writer.await.unwrap();
        out
    }

    #[tokio::test]
    async fn zip_body_ends_cleanly_without_failure() {
        assert_eq!(collect(None).await.unwrap(), b"PK partial");
    }

    #[tokio::test]
    async fn zip_body_errors_after_writer_failure() {
        let err = collect(Some(io::Error::other("Large file option has not been set")))
            .await
            .unwrap_err();
        assert!(err.contains("Large file option"), "{err}");
    }
}
