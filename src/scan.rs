//! Parallel filesystem scanner that builds the SQLite index (port of `Scanner._scan`).
//!
//! Phases: parallel visit into an in-memory arena, deterministic hardlink
//! attribution, bottom-up aggregation, then a single-transaction write into
//! `index.db.new` followed by an atomic rename over `index.db`.

use crate::env::{prepare_data_dir, Paths};
use crate::index::{create_db, POST_INSERT, SCHEMA};
use crate::util::{clean_name, ext_of};
use anyhow::{bail, Context, Result};
use nix::dir::Dir;
use nix::fcntl::{open, openat, AtFlags, OFlag};
use nix::libc;
use nix::sys::stat::{fstat, fstatat, lstat, FileStat, Mode};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const KIND_FILE: u8 = 0;
const KIND_DIR: u8 = 1;
const KIND_LINK: u8 = 2;
const KIND_OTHER: u8 = 3;
const KIND_MOUNT: u8 = 4;

/// Same keys as the Python `Scanner.status()` JSON.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ScanStatus {
    pub running: bool,
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub errors: u64,
    pub current: String,
    pub elapsed: f64,
    pub error: Option<String>,
}

pub struct Scanner {
    root: PathBuf,
    paths: Paths,
    running: AtomicBool,
    files: AtomicU64,
    dirs: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
    current: Mutex<PathBuf>,
    started: Mutex<Instant>,
    error: Mutex<Option<String>>,
}

impl Scanner {
    pub fn new(root: PathBuf, paths: Paths) -> Arc<Scanner> {
        Arc::new(Scanner {
            root,
            paths,
            running: AtomicBool::new(false),
            files: AtomicU64::new(0),
            dirs: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            current: Mutex::new(PathBuf::new()),
            started: Mutex::new(Instant::now()),
            error: Mutex::new(None),
        })
    }

    /// Start a background scan; false if one is already running.
    pub fn start(self: &Arc<Self>) -> bool {
        if !self.try_begin() {
            return false;
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("scanner".into())
            .spawn(move || {
                // low priority for the scan thread only (rayon workers inherit it);
                // errors ignored
                // SAFETY: plain syscall, no pointers involved.
                unsafe {
                    libc::setpriority(
                        libc::PRIO_PROCESS,
                        nix::unistd::gettid().as_raw() as libc::id_t,
                        10,
                    );
                }
                let _ = me.run_guarded();
            });
        if let Err(e) = spawned {
            *lock(&self.error) = Some(format!("{e}"));
            self.running.store(false, Release);
        }
        true
    }

    /// Run a scan on the calling thread (used by tests).
    pub fn scan_blocking(&self) -> Result<()> {
        if !self.try_begin() {
            bail!("scansione già in corso");
        }
        self.run_guarded()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Acquire)
    }

    pub fn status(&self) -> ScanStatus {
        let elapsed = lock(&self.started).elapsed().as_secs_f64();
        ScanStatus {
            running: self.is_running(),
            files: self.files.load(Relaxed),
            dirs: self.dirs.load(Relaxed),
            bytes: self.bytes.load(Relaxed),
            errors: self.errors.load(Relaxed),
            current: clean_name(lock(&self.current).as_os_str()),
            elapsed: (elapsed * 10.0).round() / 10.0,
            error: lock(&self.error).clone(),
        }
    }

    /// Claim the running flag and reset the counters.
    fn try_begin(&self) -> bool {
        if self
            .running
            .compare_exchange(false, true, Acquire, Relaxed)
            .is_err()
        {
            return false;
        }
        for c in [&self.files, &self.dirs, &self.bytes, &self.errors] {
            c.store(0, Relaxed);
        }
        lock(&self.current).clear();
        *lock(&self.started) = Instant::now();
        *lock(&self.error) = None;
        true
    }

    /// Run the scan, record any error (or panic) in `error`, always clear `running`.
    /// A failed scan leaves no partial `index.db.new` behind.
    fn run_guarded(&self) -> Result<()> {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.scan()))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("panic durante la scansione")));
        if let Err(e) = &r {
            self.remove_tmp();
            *lock(&self.error) = Some(format!("{e:#}"));
        }
        self.running.store(false, Release);
        r
    }

    fn set_current(&self, s: &str) {
        *lock(&self.current) = PathBuf::from(s);
    }

    /// `index.db.new` and its rollback journal (the only side file: journal_mode=OFF).
    fn tmp_files(&self) -> [PathBuf; 2] {
        let tmp = &self.paths.db_tmp;
        let mut journal = tmp.clone().into_os_string();
        journal.push("-journal");
        [tmp.clone(), PathBuf::from(journal)]
    }

    /// Best effort: drop what a failed scan left (errors ignored).
    fn remove_tmp(&self) {
        let _fs = self.paths.as_owner();
        for p in self.tmp_files() {
            let _ = std::fs::remove_file(p);
        }
    }

    /// In root mode the database is created, written and renamed with the
    /// user's filesystem identity (`as_owner`); the walk itself runs as root,
    /// outside those scopes (its threads must not inherit the user's ids).
    fn scan(&self) -> Result<()> {
        let tmp = &self.paths.db_tmp;
        let mut con = {
            prepare_data_dir(&self.paths)
                .with_context(|| format!("creazione di {}", self.paths.data_dir.display()))?;
            let _fs = self.paths.as_owner();
            for p in self.tmp_files() {
                match std::fs::remove_file(&p) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(e).with_context(|| format!("rimozione di {}", p.display()))
                    }
                    _ => {}
                }
            }
            let con = create_db(tmp)?;
            con.execute_batch("PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;")?;
            con.execute_batch(SCHEMA)?;
            con
        };

        let rst =
            lstat(self.root.as_path()).with_context(|| format!("lstat {}", self.root.display()))?;
        let t0 = Instant::now();

        let mut nodes = self.walk(&rst)?;
        resolve_hardlinks(&mut nodes);
        aggregate(&mut nodes);

        let _fs = self.paths.as_owner();
        let tx = con.transaction()?;
        write_entries(&tx, &nodes, &clean_name(self.root.as_os_str()))?;
        self.set_current("(creazione indici...)");
        tx.execute_batch(POST_INSERT)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let meta = [
            ("root", clean_name(self.root.as_os_str())),
            ("scanned_at", now.to_string()),
            ("duration", format!("{:.1}", t0.elapsed().as_secs_f64())),
            ("files", self.files.load(Relaxed).to_string()),
            ("dirs", self.dirs.load(Relaxed).to_string()),
            ("errors", self.errors.load(Relaxed).to_string()),
            (
                "as_root",
                u8::from(nix::unistd::geteuid().is_root()).to_string(),
            ),
        ];
        {
            let mut ins = tx.prepare("INSERT INTO meta VALUES (?1, ?2)")?;
            for (k, v) in &meta {
                ins.execute((k, v))?;
            }
        }
        tx.commit()?;
        con.close().map_err(|(_, e)| e)?;
        std::fs::rename(tmp, &self.paths.db)
            .with_context(|| format!("rename {} -> {}", tmp.display(), self.paths.db.display()))?;
        self.set_current("");
        Ok(())
    }

    /// Parallel visit: one rayon task per directory. Returns the arena (root at index 0,
    /// every child after its parent).
    fn walk(&self, rst: &FileStat) -> Result<Vec<Node>> {
        let mut root = Node::from_stat(0, "", None, rst);
        root.kind = KIND_DIR;
        let w = Walk {
            sc: self,
            dev: to_u64(rst.st_dev),
            nodes: Mutex::new(vec![root]),
            seen: Mutex::new(HashSet::new()),
            fatal: Mutex::new(None),
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .thread_name(|i| format!("scan-{i}"))
            // same size as the global pool (capped at startup by main)
            .num_threads(rayon::current_num_threads())
            .build()?;
        let task = Task {
            node: 0,
            parent_fd: None,
            name: CString::default(),
            path: self.root.clone(),
        };
        pool.scope(|s| visit(s, &w, task));
        if let Some(e) = lock(&w.fatal).take() {
            bail!(e);
        }
        Ok(w.nodes.into_inner().unwrap_or_else(|e| e.into_inner()))
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Lossless widening of platform-dependent libc stat fields.
fn to_u64<T: Into<u64>>(v: T) -> u64 {
    v.into()
}

fn to_i64<T: Into<i64>>(v: T) -> i64 {
    v.into()
}

struct Node {
    parent: u32,
    /// Cleaned (lossy) name.
    name: Box<str>,
    /// Original bytes, only when the name is not valid UTF-8.
    raw: Option<Box<[u8]>>,
    kind: u8,
    /// st_blocks*512; after `aggregate`, the subtree total for directories.
    blk: u64,
    /// st_size; after `aggregate`, the subtree total for directories.
    asize: u64,
    mtime: i64,
    dev: u64,
    ino: u64,
    nlink: u64,
    nfiles: u64,
    /// Errors met listing this directory; after `aggregate`, the subtree total.
    err: u64,
}

impl Node {
    fn from_stat(parent: u32, name: &str, raw: Option<Box<[u8]>>, st: &FileStat) -> Node {
        // Python's int(st_mtime) truncates toward zero
        let mut mtime = to_i64(st.st_mtime);
        if mtime < 0 && st.st_mtime_nsec > 0 {
            mtime += 1;
        }
        Node {
            parent,
            name: name.into(),
            raw,
            kind: KIND_FILE,
            blk: st.st_blocks as u64 * 512,
            asize: st.st_size as u64,
            mtime,
            dev: to_u64(st.st_dev),
            ino: to_u64(st.st_ino),
            nlink: to_u64(st.st_nlink),
            nfiles: 0,
            err: 0,
        }
    }

    fn raw_name(&self) -> &[u8] {
        self.raw.as_deref().unwrap_or(self.name.as_bytes())
    }
}

struct Walk<'a> {
    sc: &'a Scanner,
    dev: u64,
    nodes: Mutex<Vec<Node>>,
    seen: Mutex<HashSet<(u64, u64)>>,
    /// Unrecoverable condition met by a task; the scan fails after the visit.
    fatal: Mutex<Option<String>>,
}

impl Walk<'_> {
    fn error(&self) {
        self.sc.errors.fetch_add(1, Relaxed);
    }
}

/// A directory to visit. Every directory but the root is opened with
/// `openat(parent_fd, name)`, so depth is not bounded by PATH_MAX and no path
/// component can be swapped for a symlink between lstat and open.
struct Task {
    node: u32,
    /// None only for the root, opened by `path`.
    parent_fd: Option<Arc<OwnedFd>>,
    name: CString,
    /// Full path, for `current` only.
    path: PathBuf,
}

fn visit<'s>(s: &rayon::Scope<'s>, w: &'s Walk<'s>, t: Task) {
    if let Ok(mut cur) = w.sc.current.try_lock() {
        cur.clone_from(&t.path);
    }
    let mut flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    if t.node != 0 {
        flags |= OFlag::O_NOFOLLOW;
    }
    let opened = match &t.parent_fd {
        None => open(t.path.as_path(), flags, Mode::empty()),
        Some(pfd) => openat(
            Some(pfd.as_raw_fd()),
            t.name.as_c_str(),
            flags,
            Mode::empty(),
        ),
    };
    drop(t.parent_fd); // release the parent's descriptor as early as possible
    let fd = match opened {
        // SAFETY: freshly opened descriptor owned by nobody else.
        Ok(fd) => Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }),
        Err(_) => {
            w.error();
            lock(&w.nodes)[t.node as usize].err += 1;
            return;
        }
    };
    // Re-check what was actually opened: a directory swapped for a mountpoint
    // after the parent's fstatat is recorded as kind 4 and not entered.
    match fstat(fd.as_raw_fd()) {
        Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => {
            if t.node != 0 && to_u64(st.st_dev) != w.dev {
                w.sc.dirs.fetch_sub(1, Relaxed);
                let mut nodes = lock(&w.nodes);
                let n = &mut nodes[t.node as usize];
                n.kind = KIND_MOUNT;
                n.blk = 0;
                n.asize = 0;
                return;
            }
        }
        _ => {
            w.error();
            lock(&w.nodes)[t.node as usize].err += 1;
            return;
        }
    }
    let mut children: Vec<Node> = Vec::new();
    let mut subdirs: Vec<(usize, CString)> = Vec::new();
    let mut err = 0u64;
    match Dir::openat(Some(fd.as_raw_fd()), ".", flags, Mode::empty()) {
        Err(_) => {
            err += 1;
            w.error();
        }
        Ok(mut dir) => {
            for ent in dir.iter() {
                let ent = match ent {
                    Ok(e) => e,
                    Err(_) => {
                        err += 1;
                        w.error();
                        break;
                    }
                };
                let cname = ent.file_name();
                let b = cname.to_bytes();
                if b == b"." || b == b".." {
                    continue;
                }
                let st = match fstatat(Some(fd.as_raw_fd()), cname, AtFlags::AT_SYMLINK_NOFOLLOW) {
                    Ok(st) => st,
                    Err(_) => {
                        err += 1;
                        w.error();
                        continue;
                    }
                };
                let name = clean_name(OsStr::from_bytes(b));
                let raw = (name.as_bytes() != b).then(|| b.into());
                let mut node = Node::from_stat(t.node, &name, raw, &st);
                match st.st_mode & libc::S_IFMT {
                    libc::S_IFDIR => {
                        if node.dev != w.dev {
                            // another filesystem (proc, tmpfs, snap loop, ...):
                            // recorded, not entered
                            node.kind = KIND_MOUNT;
                            node.blk = 0;
                            node.asize = 0;
                        } else {
                            node.kind = KIND_DIR;
                            w.sc.dirs.fetch_add(1, Relaxed);
                            subdirs.push((children.len(), cname.to_owned()));
                        }
                    }
                    fmt => {
                        node.kind = match fmt {
                            libc::S_IFREG => KIND_FILE,
                            libc::S_IFLNK => KIND_LINK,
                            _ => KIND_OTHER,
                        };
                        node.nfiles = 1;
                        w.sc.files.fetch_add(1, Relaxed);
                        // progress only; the final attribution is done by resolve_hardlinks
                        if node.nlink <= 1 || lock(&w.seen).insert((node.dev, node.ino)) {
                            w.sc.bytes.fetch_add(node.blk, Relaxed);
                        }
                    }
                }
                children.push(node);
            }
        }
    }
    let base = {
        let mut nodes = lock(&w.nodes);
        nodes[t.node as usize].err += err;
        let base = nodes.len();
        nodes.extend(children);
        base
    };
    // fd bound: each pending child task pins its parent's descriptor, so open fds
    // are about (directories with unvisited subdirs) — depth x workers in practice.
    for (local, cname) in subdirs {
        let Ok(node) = u32::try_from(base + local) else {
            let msg = "troppe voci per l'indice".to_string();
            lock(&w.fatal).get_or_insert(msg);
            return;
        };
        let mut path = t.path.clone();
        path.push(OsStr::from_bytes(cname.to_bytes()));
        let task = Task {
            node,
            parent_fd: Some(Arc::clone(&fd)),
            name: cname,
            path,
        };
        s.spawn(move |s| visit(s, w, task));
    }
}

/// Raw path of `i` relative to the root (components joined by `/`).
fn rel_path(nodes: &[Node], mut i: usize) -> Vec<u8> {
    let mut parts = Vec::new();
    while i != 0 {
        parts.push(nodes[i].raw_name());
        i = nodes[i].parent as usize;
    }
    parts.reverse();
    parts.join(&b'/')
}

/// Blocks of an inode seen several times go only to its byte-wise smallest full path.
/// All paths share the root prefix, so comparing the relative paths is equivalent.
fn resolve_hardlinks(nodes: &mut [Node]) {
    let mut groups: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    for (i, n) in nodes.iter().enumerate().skip(1) {
        if n.nlink > 1 && n.kind != KIND_DIR && n.kind != KIND_MOUNT {
            groups.entry((n.dev, n.ino)).or_default().push(i);
        }
    }
    for ids in groups.values().filter(|ids| ids.len() > 1) {
        let keep = ids
            .iter()
            .copied()
            .min_by_key(|&i| rel_path(nodes, i))
            .unwrap_or(ids[0]);
        for &i in ids {
            if i != keep {
                nodes[i].blk = 0;
            }
        }
    }
}

/// Bottom-up totals: every child sits after its parent in the arena.
fn aggregate(nodes: &mut [Node]) {
    for i in (1..nodes.len()).rev() {
        let (p, blk, asize, nfiles, err) = {
            let n = &nodes[i];
            (n.parent as usize, n.blk, n.asize, n.nfiles, n.err)
        };
        let pn = &mut nodes[p];
        pn.blk += blk;
        pn.asize += asize;
        pn.nfiles += nfiles;
        pn.err += err;
    }
}

/// Insert all rows in DFS preorder (root id 1), keeping a single path buffer.
fn write_entries(tx: &rusqlite::Transaction<'_>, nodes: &[Node], root: &str) -> Result<()> {
    let n = nodes.len();
    // children lists in arena order (= readdir order within a directory)
    let mut start = vec![0usize; n + 1];
    for nd in &nodes[1..] {
        start[nd.parent as usize + 1] += 1;
    }
    for i in 0..n {
        start[i + 1] += start[i];
    }
    let mut fill = start.clone();
    let mut kids = vec![0usize; n.saturating_sub(1)];
    for (i, nd) in nodes.iter().enumerate().skip(1) {
        let p = nd.parent as usize;
        kids[fill[p]] = i;
        fill[p] += 1;
    }
    drop(fill);

    let mut ins = tx.prepare("INSERT INTO entries VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)")?;
    let r = &nodes[0];
    ins.execute((
        1i64,
        0i64,
        root,
        i64::from(KIND_DIR),
        r.blk as i64,
        r.asize as i64,
        r.mtime,
        r.nfiles as i64,
        r.err as i64,
        root,
        None::<&str>,
    ))?;

    struct Frame {
        id: i64,
        path_len: usize,
        next: usize,
        end: usize,
    }
    let mut path = root.to_string();
    let mut stack = vec![Frame {
        id: 1,
        path_len: path.len(),
        next: start[0],
        end: start[1],
    }];
    let mut next_id = 2i64;
    while let Some(top) = stack.last_mut() {
        if top.next == top.end {
            stack.pop();
            continue;
        }
        let c = kids[top.next];
        top.next += 1;
        let (pid, plen) = (top.id, top.path_len);
        let id = next_id;
        next_id += 1;
        let nd = &nodes[c];
        let has_path = nd.kind == KIND_DIR || nd.kind == KIND_MOUNT;
        if has_path {
            path.truncate(plen);
            if !path.ends_with('/') {
                path.push('/');
            }
            path.push_str(&nd.name);
        }
        let ext = (nd.kind == KIND_FILE).then(|| ext_of(&nd.name).unwrap_or_default());
        ins.execute((
            id,
            pid,
            &*nd.name,
            i64::from(nd.kind),
            nd.blk as i64,
            nd.asize as i64,
            nd.mtime,
            nd.nfiles as i64,
            nd.err as i64,
            has_path.then_some(path.as_str()),
            ext,
        ))?;
        if nd.kind == KIND_DIR {
            stack.push(Frame {
                id,
                path_len: path.len(),
                next: start[c],
                end: start[c + 1],
            });
        }
    }
    Ok(())
}
