use rusqlite::{Connection, OptionalExtension};
use spacehound::env::Paths;
use spacehound::index::{open_existing, NotReady};
use spacehound::scan::Scanner;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

/// a/big.bin (1 MiB), a/sub/x.TXT (10 B), b/hl1 + a/hl2 (hardlinks, 64 KiB),
/// link -> a, bad\xff.log
fn tree() -> TempDir {
    let t = TempDir::new().unwrap();
    let r = t.path();
    fs::create_dir_all(r.join("a/sub")).unwrap();
    fs::create_dir(r.join("b")).unwrap();
    fs::write(r.join("a/big.bin"), vec![7u8; 1 << 20]).unwrap();
    fs::write(r.join("a/sub/x.TXT"), b"0123456789").unwrap();
    fs::write(r.join("b/hl1"), vec![1u8; 64 << 10]).unwrap();
    fs::hard_link(r.join("b/hl1"), r.join("a/hl2")).unwrap();
    std::os::unix::fs::symlink("a", r.join("link")).unwrap();
    fs::write(r.join(OsStr::from_bytes(b"bad\xff.log")), b"log").unwrap();
    t
}

fn paths_in(dir: &Path) -> Paths {
    Paths {
        data_dir: dir.to_path_buf(),
        db: dir.join("index.db"),
        db_tmp: dir.join("index.db.new"),
        token: dir.join("token"),
        log: dir.join("server.log"),
        owner: None,
    }
}

fn scanner(root: &Path, data: &Path) -> Arc<Scanner> {
    Scanner::new(root.to_path_buf(), paths_in(data))
}

/// Scan `root` into a fresh data dir; returns (data dir guard, connection to index.db).
fn scan(root: &Path) -> (TempDir, Connection) {
    let data = TempDir::new().unwrap();
    scanner(root, data.path()).scan_blocking().unwrap();
    let c = Connection::open(data.path().join("index.db")).unwrap();
    (data, c)
}

fn root_str(t: &TempDir) -> String {
    t.path().to_str().unwrap().to_string()
}

/// (kind, size, err) of the entry `name` whose parent dir has path `parent`.
fn child(c: &Connection, parent: &str, name: &str) -> Option<(i64, i64, i64)> {
    c.query_row(
        "SELECT e.kind, e.size, e.err FROM entries e JOIN entries p ON p.id=e.parent \
         WHERE p.path=?1 AND e.name=?2",
        (parent, name),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
    .unwrap()
}

fn meta(c: &Connection, k: &str) -> String {
    c.query_row("SELECT v FROM meta WHERE k=?1", [k], |r| r.get(0))
        .unwrap()
}

/// Sum of st_size over `p` and everything below it (lstat, dirs included).
fn apparent(p: &Path) -> u64 {
    let m = fs::symlink_metadata(p).unwrap();
    let mut tot = m.size();
    if m.is_dir() {
        for e in fs::read_dir(p).unwrap() {
            tot += apparent(&e.unwrap().path());
        }
    }
    tot
}

fn du(p: &Path, seen: &mut HashSet<(u64, u64)>) -> u64 {
    let m = fs::symlink_metadata(p).unwrap();
    let mut tot = 0;
    if m.nlink() > 1 && !m.is_dir() {
        if seen.insert((m.dev(), m.ino())) {
            tot += m.blocks() * 512;
        }
    } else {
        tot += m.blocks() * 512;
    }
    if m.is_dir() {
        for e in fs::read_dir(p).unwrap() {
            tot += du(&e.unwrap().path(), seen);
        }
    }
    tot
}

#[test]
fn scan_totals_match_du() {
    let t = tree();
    let (_d, c) = scan(t.path());
    let size: i64 = c
        .query_row(
            "SELECT size FROM entries WHERE id=1 AND parent=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let path: String = c
        .query_row("SELECT path FROM entries WHERE id=1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(path, root_str(&t));
    assert_eq!(size as u64, du(t.path(), &mut HashSet::new()));
}

#[test]
fn scan_aggregates_nfiles_and_asize() {
    let t = tree();
    let (_d, c) = scan(t.path());
    let (nfiles, asize): (i64, i64) = c
        .query_row("SELECT nfiles, asize FROM entries WHERE id=1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(nfiles, 6);
    assert_eq!(asize as u64, apparent(t.path()));
    let a = format!("{}/a", root_str(&t));
    let na: i64 = c
        .query_row("SELECT nfiles FROM entries WHERE path=?1", [a], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(na, 3, "big.bin, sub/x.TXT, hl2");
}

#[test]
fn open_existing_never_creates() {
    let d = TempDir::new().unwrap();
    let p = d.path().join("index.db");
    assert_eq!(open_existing(&p).err(), Some(NotReady));
    assert!(!p.exists());
    let t = tree();
    scanner(t.path(), d.path()).scan_blocking().unwrap();
    let c = open_existing(&p).unwrap();
    assert_eq!(meta(&c, "files"), "6");
}

#[test]
fn scan_hardlink_attributed_to_smallest_path() {
    let t = tree();
    let (_d, c) = scan(t.path());
    let r = root_str(&t);
    let (k2, s2, _) = child(&c, &format!("{r}/a"), "hl2").unwrap();
    let (k1, s1, _) = child(&c, &format!("{r}/b"), "hl1").unwrap();
    assert_eq!((k1, k2), (0, 0));
    assert!(s2 > 0, "a/hl2 must carry the blocks");
    assert_eq!(s1, 0, "b/hl1 must be zero");
}

#[test]
fn scan_symlink_not_followed() {
    let t = tree();
    let (_d, c) = scan(t.path());
    let r = root_str(&t);
    let (kind, _, _) = child(&c, &r, "link").unwrap();
    assert_eq!(kind, 2);
    let id: i64 = c
        .query_row("SELECT id FROM entries WHERE name='link'", [], |r| r.get(0))
        .unwrap();
    let n: i64 = c
        .query_row("SELECT COUNT(*) FROM entries WHERE parent=?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 0);
    let path: Option<String> = c
        .query_row("SELECT path FROM entries WHERE id=?1", [id], |r| r.get(0))
        .unwrap();
    assert_eq!(path, None);
}

#[test]
fn scan_non_utf8_name() {
    let t = tree();
    let (_d, c) = scan(t.path());
    let ext: String = c
        .query_row(
            "SELECT ext FROM entries WHERE name=?1",
            ["bad\\xff.log"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ext, "log");
}

#[test]
fn scan_ext_lowercased() {
    let t = tree();
    let (_d, c) = scan(t.path());
    let n: i64 = c
        .query_row("SELECT n FROM extstats WHERE ext='txt'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
    // files without an extension get "" like Python's ext_of, dirs get NULL
    let e: String = c
        .query_row("SELECT ext FROM entries WHERE name='hl1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(e, "");
    let d: Option<String> = c
        .query_row("SELECT ext FROM entries WHERE name='sub'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(d, None);
}

#[test]
fn scan_meta_written() {
    let t = tree();
    let (_d, c) = scan(t.path());
    assert_eq!(meta(&c, "root"), root_str(&t));
    assert_eq!(meta(&c, "files"), "6");
    assert_eq!(meta(&c, "dirs"), "3");
    assert_eq!(meta(&c, "errors"), "0");
    assert_eq!(
        meta(&c, "as_root"),
        if nix::unistd::geteuid().is_root() {
            "1"
        } else {
            "0"
        }
    );
    assert!(meta(&c, "scanned_at").parse::<i64>().unwrap() > 0);
    assert!(meta(&c, "duration").parse::<f64>().unwrap() >= 0.0);
    let ix: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' \
             AND name IN ('ix_parent','ix_path','ix_fsize')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ix, 3);
}

/// Deep chain `d/d/d/...` built and removed with short-path renames only
/// (full paths exceed PATH_MAX). Removal happens on drop.
struct DeepTree(TempDir);

impl DeepTree {
    fn new(levels: usize) -> Self {
        let t = TempDir::new().unwrap();
        let r = t.path();
        fs::create_dir(r.join("d")).unwrap();
        for _ in 1..levels {
            fs::create_dir(r.join("x")).unwrap();
            fs::rename(r.join("d"), r.join("x/d")).unwrap();
            fs::rename(r.join("x"), r.join("d")).unwrap();
        }
        DeepTree(t)
    }
}

impl Drop for DeepTree {
    fn drop(&mut self) {
        let r = self.0.path();
        while r.join("d/d").exists() {
            let _ = fs::rename(r.join("d/d"), r.join("x"));
            let _ = fs::remove_dir(r.join("d"));
            let _ = fs::rename(r.join("x"), r.join("d"));
        }
        let _ = fs::remove_dir(r.join("d"));
    }
}

#[test]
fn scan_deep_tree() {
    let deep = DeepTree::new(12_000);
    let data = TempDir::new().unwrap();
    let s = scanner(deep.0.path(), data.path());
    s.scan_blocking().unwrap();
    assert!(s.status().dirs >= 12_000);
    assert_eq!(s.status().errors, 0);
    let c = Connection::open(data.path().join("index.db")).unwrap();
    let dirs: u64 = meta(&c, "dirs").parse().unwrap();
    assert!(dirs >= 12_000);
    let deepest: i64 = c
        .query_row("SELECT MAX(length(path)) FROM entries", [], |r| r.get(0))
        .unwrap();
    assert_eq!(deepest as usize, root_str(&deep.0).len() + 2 * 12_000);
}

#[test]
fn scan_unreadable_dir_counts_error() {
    if nix::unistd::geteuid().is_root() {
        eprintln!("skipped: running as root");
        return;
    }
    let t = tree();
    let locked = t.path().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::write(locked.join("f"), b"x").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let (_d, c) = scan(t.path());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    let r = root_str(&t);
    let (kind, _, err) = child(&c, &r, "locked").unwrap();
    assert_eq!((kind, err), (1, 1));
    let root_err: i64 = c
        .query_row("SELECT err FROM entries WHERE id=1", [], |r| r.get(0))
        .unwrap();
    assert!(root_err >= 1);
    assert_eq!(meta(&c, "errors"), "1");
}

#[test]
fn scan_atomic_replace() {
    let t = tree();
    let data = TempDir::new().unwrap();
    let s = scanner(t.path(), data.path());
    s.scan_blocking().unwrap();
    let db: PathBuf = data.path().join("index.db");

    // make the second scan noticeably longer and different
    let many = t.path().join("many");
    fs::create_dir(&many).unwrap();
    for i in 0..5000 {
        fs::write(many.join(format!("f{i}")), b"").unwrap();
    }
    assert!(s.start());
    assert!(!s.start(), "a second start while running must be refused");
    let (mut saw_old, mut reads) = (false, 0);
    while s.is_running() {
        let c =
            Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let files = meta(&c, "files");
        assert!(files == "6" || files == "5006", "unexpected files={files}");
        saw_old |= files == "6";
        reads += 1;
    }
    assert!(
        reads > 0 && saw_old,
        "no read observed the old index during the scan"
    );
    let st = s.status();
    assert_eq!(st.error, None);
    assert!(!st.running);
    let c = Connection::open(&db).unwrap();
    assert_eq!(meta(&c, "files"), "5006");
    assert!(!data.path().join("index.db.new").exists());
}

#[test]
fn failed_scan_leaves_no_partial_index() {
    let data = TempDir::new().unwrap();
    let missing = data.path().join("no-such-root");
    let s = scanner(&missing, data.path());
    assert!(s.scan_blocking().is_err());
    assert!(!data.path().join("index.db.new").exists());
    assert!(!data.path().join("index.db.new-journal").exists());
    assert!(!data.path().join("index.db").exists());
}

/// Root-mode code path (`owner` set), with the current user as the owner: the
/// fs-id switch to oneself is allowed without privileges.
fn owned(dir: &Path) -> Paths {
    Paths {
        owner: Some(spacehound::env::FsOwner {
            uid: nix::unistd::getuid().as_raw(),
            gid: nix::unistd::getgid().as_raw(),
        }),
        ..paths_in(dir)
    }
}

#[test]
fn owner_mode_scan_and_query() {
    let t = tree();
    let data = TempDir::new().unwrap();
    let p = owned(data.path());
    Scanner::new(t.path().to_path_buf(), p.clone())
        .scan_blocking()
        .unwrap();
    let ix = spacehound::index::Index::open(&p).unwrap();
    assert!(ix.lookup(&root_str(&t)).unwrap().is_some());
    ix.remove(&format!("{}/a", root_str(&t))).unwrap();
}

#[test]
fn owner_mode_scan_refuses_symlinked_data_dir() {
    let t = tree();
    let data = TempDir::new().unwrap();
    let target = data.path().join("target");
    fs::create_dir(&target).unwrap();
    let link = data.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let s = Scanner::new(t.path().to_path_buf(), owned(&link));
    let e = s.scan_blocking().unwrap_err();
    assert!(format!("{e:#}").contains("symlink"), "{e:#}");
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}
