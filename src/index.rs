//! SQLite index: schema and connection helpers (port of `SCHEMA`, `db()`, `NotReady`).

use crate::env::{FsGuard, FsOwner, Paths};
use crate::util::parse_size;
use rusqlite::config::DbConfig;
use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, OpenFlags, OptionalExtension, Row};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt;
use std::mem::ManuallyDrop;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

/// Same tables and columns as the Python original.
/// kind: 0 file, 1 dir, 2 symlink, 3 other (fifo/socket/dev),
/// 4 mountpoint of another filesystem (not scanned).
/// size = space really used on disk (st_blocks*512), asize = apparent size (st_size).
pub const SCHEMA: &str = "
CREATE TABLE entries(
  id INTEGER PRIMARY KEY, parent INTEGER, name TEXT, kind INTEGER,
  size INTEGER, asize INTEGER, mtime INTEGER, nfiles INTEGER, err INTEGER,
  path TEXT, ext TEXT);
CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT);
";

/// Indexes and the per-extension summary, created after all rows are inserted.
pub const POST_INSERT: &str = "
CREATE INDEX ix_parent ON entries(parent, size);
CREATE INDEX ix_path ON entries(path) WHERE path IS NOT NULL;
CREATE INDEX ix_fsize ON entries(size) WHERE kind=0;
CREATE TABLE extstats AS
  SELECT ext, COUNT(*) AS n, SUM(size) AS size FROM entries WHERE kind=0 GROUP BY ext;
";

/// The index does not exist yet (first scan still running).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotReady;

impl fmt::Display for NotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("indice non ancora pronto: attendi la fine della prima scansione")
    }
}

impl std::error::Error for NotReady {}

/// Open an existing index for reading and updating (in root mode: under the
/// owner's identity, see `Index`). Never creates the file:
/// a missing (or unopenable) index is `NotReady`. 30 s busy timeout as in Python.
pub fn open_existing(path: &Path) -> Result<Connection, NotReady> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let c = Connection::open_with_flags(path, flags).map_err(|_| NotReady)?;
    c.busy_timeout(Duration::from_secs(30))
        .map_err(|_| NotReady)?;
    // The file may come from a user-controlled directory: treat its schema as untrusted.
    c.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .map_err(|_| NotReady)?;
    c.execute_batch("PRAGMA trusted_schema=OFF")
        .map_err(|_| NotReady)?;
    Ok(c)
}

/// Create (or open) a database file for writing; only the scanner uses it, on `index.db.new`.
pub fn create_db(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open(path)
}

const COLS: &str =
    "e.id, e.parent, e.name, e.kind, e.size, e.asize, e.mtime, e.nfiles, e.err, e.path, p.path AS ppath";
const MAX_LIMIT: u32 = 5000;

/// One index row, shaped like Python `row_out`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    pub name: String,
    pub kind: u8,
    pub size: i64,
    pub asize: i64,
    pub mtime: i64,
    pub nfiles: i64,
    pub err: i64,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Crumb {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct More {
    pub count: i64,
    pub size: i64,
}

/// Same shape as the `/api/dir` JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirListing {
    pub entry: Entry,
    pub children: Vec<Entry>,
    pub crumbs: Vec<Crumb>,
    pub more: More,
}

/// Same shape as the `/api/ext` items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtStat {
    pub ext: Option<String>,
    pub n: i64,
    pub size: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    pub q: String,
    /// "all" | "file" | "dir"
    pub kind: String,
    pub min: u64,
    pub under: Option<String>,
    /// "size" | "mtime" | "name" (anything else sorts by size)
    pub sort: String,
    pub limit: u32,
}

/// Query layer over `index.db`.
///
/// In root mode (`Paths::owner`) the file lives in a user-controlled directory:
/// every SQLite call (open, queries, journal creation / hot-journal rollback,
/// close) runs with the user's filesystem identity, via `fs()` at the top of
/// each method. Nested guards are fine.
pub struct Index {
    conn: ManuallyDrop<Connection>,
    owner: Option<FsOwner>,
}

impl Drop for Index {
    fn drop(&mut self) {
        let _fs = self.fs();
        // SAFETY: dropped exactly once, here, and never used afterwards.
        unsafe { ManuallyDrop::drop(&mut self.conn) };
    }
}

fn py_join(base: &str, name: &str) -> String {
    if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

/// Python `os.path.split`.
fn py_split(p: &str) -> (String, String) {
    let i = p.rfind('/').map_or(0, |i| i + 1);
    let (head, tail) = p.split_at(i);
    let trimmed = head.trim_end_matches('/');
    let head = if trimmed.is_empty() { head } else { trimmed };
    (head.to_string(), tail.to_string())
}

fn like(s: &str) -> String {
    format!(
        "%{}%",
        s.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

/// (id, parent, entry) from a `COLS` row.
fn read_row(r: &Row<'_>) -> rusqlite::Result<(i64, i64, Entry)> {
    let name: String = r.get(2)?;
    let path: Option<String> = r.get(9)?;
    let ppath: Option<String> = r.get(10)?;
    let path = path.unwrap_or_else(|| py_join(ppath.as_deref().unwrap_or("/"), &name));
    let parent: Option<i64> = r.get(1)?;
    Ok((
        r.get(0)?,
        parent.unwrap_or(0),
        Entry {
            name,
            kind: r.get::<_, i64>(3)? as u8,
            size: r.get(4)?,
            asize: r.get(5)?,
            mtime: r.get(6)?,
            nfiles: r.get(7)?,
            err: r.get(8)?,
            path,
        },
    ))
}

fn prefix_range(under: &str) -> (String, String) {
    let t = under.trim_end_matches('/');
    (format!("{t}/"), format!("{t}0"))
}

impl Index {
    pub fn open(paths: &Paths) -> Result<Index, NotReady> {
        let _fs = paths.as_owner();
        Ok(Index {
            conn: ManuallyDrop::new(open_existing(&paths.db)?),
            owner: paths.owner,
        })
    }

    fn fs(&self) -> Option<FsGuard> {
        self.owner.map(FsOwner::enter)
    }

    fn select(&self, sql: &str, args: Vec<Value>) -> rusqlite::Result<Vec<Entry>> {
        let mut st = self.conn.prepare(sql)?;
        let rows = st.query_map(params_from_iter(args), |r| read_row(r).map(|x| x.2))?;
        rows.collect()
    }

    /// Entry by exact path, else by parent path + name.
    pub fn lookup(&self, p: &str) -> rusqlite::Result<Option<(i64, i64, Entry)>> {
        let _fs = self.fs();
        let sql = format!(
            "SELECT {COLS} FROM entries e LEFT JOIN entries p ON p.id=e.parent WHERE e.path=?1"
        );
        if let Some(r) = self.conn.query_row(&sql, [p], read_row).optional()? {
            return Ok(Some(r));
        }
        let (dir, base) = py_split(p);
        let sql = format!(
            "SELECT {COLS} FROM entries e JOIN entries p ON p.id=e.parent WHERE p.path=?1 AND e.name=?2"
        );
        self.conn.query_row(&sql, [dir, base], read_row).optional()
    }

    pub fn dir(&self, path: &str, limit: u32, root: &str) -> rusqlite::Result<Option<DirListing>> {
        let _fs = self.fs();
        let Some((id, _, entry)) = self.lookup(path)? else {
            return Ok(None);
        };
        if entry.kind != 1 && entry.kind != 4 {
            return Ok(None);
        }
        let lim = limit.min(MAX_LIMIT);
        let children = self.select(
            &format!(
                "SELECT {COLS} FROM entries e LEFT JOIN entries p ON p.id=e.parent \
                 WHERE e.parent=?1 ORDER BY e.size DESC, e.name LIMIT ?2"
            ),
            vec![Value::Integer(id), Value::Integer(lim as i64)],
        )?;
        let (cnt, tot): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size),0) FROM entries WHERE parent=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let shown: i64 = children.iter().map(|k| k.size).sum();
        let mut crumbs = Vec::new();
        let mut cur = path.to_string();
        loop {
            let (_, base) = py_split(&cur);
            let name = if base.is_empty() { cur.clone() } else { base };
            crumbs.push(Crumb {
                name,
                path: cur.clone(),
            });
            if cur == root || cur == "/" || !cur.starts_with(root) {
                break;
            }
            cur = py_split(&cur).0;
        }
        crumbs.reverse();
        let more = More {
            count: cnt - children.len() as i64,
            size: tot - shown,
        };
        Ok(Some(DirListing {
            entry,
            children,
            crumbs,
            more,
        }))
    }

    pub fn search(&self, q: &SearchQuery) -> rusqlite::Result<Vec<Entry>> {
        let _fs = self.fs();
        let mut conds: Vec<String> = Vec::new();
        let mut args: Vec<Value> = Vec::new();
        for term in q.q.split_whitespace() {
            if let Some(list) = term.strip_prefix("ext:") {
                let exts: Vec<String> = list
                    .split(',')
                    .filter(|x| !x.is_empty())
                    .map(|x| x.trim_start_matches('.').to_lowercase())
                    .collect();
                conds.push(format!("e.ext IN ({})", vec!["?"; exts.len()].join(",")));
                args.extend(exts.into_iter().map(Value::Text));
            } else if (term.starts_with('<') || term.starts_with('>')) && term.len() > 1 {
                // Python raises on an invalid size (HTTP 500); here the term is skipped.
                let Some(n) = parse_size(&term[1..]) else {
                    continue;
                };
                conds.push(format!("e.size {} ?", &term[..1]));
                args.push(Value::Integer(n.min(i64::MAX as u64) as i64));
            } else if term.contains('/') {
                conds.push("(COALESCE(e.path, p.path || '/' || e.name)) LIKE ? ESCAPE '\\'".into());
                args.push(Value::Text(like(term)));
            } else {
                conds.push("e.name LIKE ? ESCAPE '\\'".into());
                args.push(Value::Text(like(term)));
            }
        }
        match q.kind.as_str() {
            "file" => conds.push("e.kind=0".into()),
            "dir" => conds.push("e.kind=1".into()),
            _ => {}
        }
        if q.min > 0 {
            conds.push("e.size >= ?".into());
            args.push(Value::Integer(q.min.min(i64::MAX as u64) as i64));
        }
        if let Some(u) = q.under.as_deref().filter(|u| !u.is_empty() && *u != "/") {
            let (lo, hi) = prefix_range(u);
            conds.push("(p.path=? OR (p.path>=? AND p.path<?))".into());
            args.extend([Value::Text(u.into()), Value::Text(lo), Value::Text(hi)]);
        }
        if conds.is_empty() {
            return Ok(Vec::new());
        }
        let order = match q.sort.as_str() {
            "mtime" => "e.mtime DESC",
            "name" => "e.name",
            _ => "e.size DESC",
        };
        args.push(Value::Integer(q.limit.min(MAX_LIMIT) as i64));
        self.select(
            &format!(
                "SELECT {COLS} FROM entries e LEFT JOIN entries p ON p.id=e.parent \
                 WHERE {} ORDER BY {order} LIMIT ?",
                conds.join(" AND ")
            ),
            args,
        )
    }

    pub fn top(&self, under: Option<&str>, limit: u32) -> rusqlite::Result<Vec<Entry>> {
        let _fs = self.fs();
        let lim = Value::Integer(limit.min(MAX_LIMIT) as i64);
        match under.filter(|u| !u.is_empty() && *u != "/") {
            Some(u) => {
                let (lo, hi) = prefix_range(u);
                self.select(
                    &format!(
                        "SELECT {COLS} FROM entries e JOIN entries p ON p.id=e.parent WHERE e.kind=0 \
                         AND (p.path=? OR (p.path>=? AND p.path<?)) ORDER BY e.size DESC LIMIT ?"
                    ),
                    vec![Value::Text(u.into()), Value::Text(lo), Value::Text(hi), lim],
                )
            }
            None => self.select(
                &format!(
                    "SELECT {COLS} FROM entries e LEFT JOIN entries p ON p.id=e.parent \
                     WHERE e.kind=0 ORDER BY e.size DESC LIMIT ?"
                ),
                vec![lim],
            ),
        }
    }

    pub fn ext_stats(&self) -> rusqlite::Result<Vec<ExtStat>> {
        let _fs = self.fs();
        let mut st = self
            .conn
            .prepare("SELECT ext, n, size FROM extstats ORDER BY size DESC LIMIT 200")?;
        let rows = st.query_map([], |r| {
            Ok(ExtStat {
                ext: r.get(0)?,
                n: r.get(1)?,
                size: r.get(2)?,
            })
        })?;
        rows.collect()
    }

    pub fn meta(&self) -> rusqlite::Result<BTreeMap<String, String>> {
        let _fs = self.fs();
        let mut st = self.conn.prepare("SELECT k, v FROM meta")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    fn adjust_ancestors(
        &self,
        mut pid: i64,
        dsize: i64,
        dasize: i64,
        dn: i64,
    ) -> rusqlite::Result<()> {
        while pid != 0 {
            self.conn.execute(
                "UPDATE entries SET size=size-?1, asize=asize-?2, nfiles=nfiles-?3 WHERE id=?4",
                (dsize, dasize, dn, pid),
            )?;
            let par: Option<Option<i64>> = self
                .conn
                .query_row("SELECT parent FROM entries WHERE id=?1", [pid], |r| {
                    r.get(0)
                })
                .optional()?;
            pid = par.flatten().unwrap_or(0);
        }
        Ok(())
    }

    /// Drop `p` (and everything below it) from the index and fix the ancestors' totals.
    pub fn remove(&self, p: &str) -> rusqlite::Result<()> {
        let _fs = self.fs();
        let Some((id, parent, e)) = self.lookup(p)? else {
            return Ok(());
        };
        {
            let tx = self.conn.unchecked_transaction()?;
            if e.kind == 1 || e.kind == 4 {
                // '0' = '/'+1: a range on the prefix, so the path index is used.
                let (lo, hi) = prefix_range(p);
                let cond = "(path=?1 OR (path>=?2 AND path<?3))";
                self.conn.execute(
                    &format!(
                        "DELETE FROM entries WHERE parent IN (SELECT id FROM entries WHERE {cond})"
                    ),
                    (p, &lo, &hi),
                )?;
                self.conn
                    .execute(&format!("DELETE FROM entries WHERE {cond}"), (p, &lo, &hi))?;
            } else {
                self.conn.execute("DELETE FROM entries WHERE id=?1", [id])?;
            }
            self.adjust_ancestors(parent, e.size, e.asize, e.nfiles)?;
            tx.commit()
        }
    }

    /// After a partial delete: recompute what is left of `p` on disk and fix it and its ancestors.
    pub fn partial(&self, p: &str) -> rusqlite::Result<()> {
        let Some((id, _, e)) = self.lookup(p)? else {
            return Ok(());
        };
        // measured as root (outside the owner's identity), like the delete itself
        let (s, a, n) = measure(Path::new(p));
        let _fs = self.fs();
        let tx = self.conn.unchecked_transaction()?;
        self.adjust_ancestors(id, e.size - s, e.asize - a, e.nfiles - n)?;
        tx.commit()
    }
}

/// (disk blocks, apparent size, non-dir count) below `p`, lstat only (symlinks not followed).
fn measure(p: &Path) -> (i64, i64, i64) {
    let (mut tot, mut atot, mut n) = (0i64, 0i64, 0i64);
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for ent in rd.flatten() {
            let path = ent.path();
            let Ok(m) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            tot += m.blocks() as i64 * 512;
            atot += m.size() as i64;
            if m.is_dir() {
                stack.push(path);
            } else {
                n += 1;
            }
        }
    }
    (tot, atot, n)
}
