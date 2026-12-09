use spacehound::env::Paths;
use spacehound::index::{Index, SearchQuery};
use spacehound::scan::Scanner;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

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

/// a/big.bin (1 MiB), a/sub/x.TXT, a/sub/y.log, b/small.txt, b/50%_off, c/empty.
fn tree() -> TempDir {
    let t = TempDir::new().unwrap();
    let r = t.path();
    fs::create_dir_all(r.join("a/sub")).unwrap();
    fs::create_dir(r.join("b")).unwrap();
    fs::create_dir(r.join("a0")).unwrap();
    fs::write(r.join("a0/keep.dat"), b"k").unwrap();
    fs::write(r.join("a/big.bin"), vec![7u8; 1 << 20]).unwrap();
    fs::write(r.join("a/sub/x.TXT"), b"0123456789").unwrap();
    fs::write(r.join("a/sub/y.log"), b"log").unwrap();
    fs::write(r.join("b/small.txt"), b"hello").unwrap();
    fs::write(r.join("b/50%_off"), b"x").unwrap();
    t
}

fn setup() -> (TempDir, TempDir, Index, String) {
    let t = tree();
    let data = TempDir::new().unwrap();
    let p = paths_in(data.path());
    Scanner::new(t.path().to_path_buf(), p.clone())
        .scan_blocking()
        .unwrap();
    let idx = Index::open(&p).unwrap();
    let root = t.path().to_str().unwrap().to_string();
    (t, data, idx, root)
}

fn sq(q: &str) -> SearchQuery {
    SearchQuery {
        q: q.into(),
        kind: "all".into(),
        min: 0,
        under: None,
        sort: "name".into(),
        limit: 500,
    }
}

fn names(v: &[spacehound::index::Entry]) -> Vec<String> {
    v.iter().map(|e| e.name.clone()).collect()
}

#[test]
fn open_missing_is_not_ready() {
    let d = TempDir::new().unwrap();
    assert!(Index::open(&paths_in(d.path())).is_err());
}

#[test]
fn dir_children_sorted_by_size_then_name() {
    let (_t, _d, idx, root) = setup();
    let l = idx.dir(&root, 1000, &root).unwrap().unwrap();
    assert_eq!(names(&l.children), ["a", "b", "a0"]);
    let sub = idx
        .dir(&format!("{root}/a/sub"), 1000, &root)
        .unwrap()
        .unwrap();
    // equal sizes (one block each): ordered by name
    assert_eq!(names(&sub.children), ["x.TXT", "y.log"]);
    let a = idx.dir(&format!("{root}/a"), 1000, &root).unwrap().unwrap();
    assert_eq!(names(&a.children), ["big.bin", "sub"]);
    assert_eq!(l.entry.path, root);
}

#[test]
fn dir_not_a_dir_or_missing_is_none() {
    let (_t, _d, idx, root) = setup();
    assert!(idx
        .dir(&format!("{root}/a/big.bin"), 10, &root)
        .unwrap()
        .is_none());
    assert!(idx
        .dir(&format!("{root}/nope"), 10, &root)
        .unwrap()
        .is_none());
}

#[test]
fn dir_crumbs_stop_at_root() {
    let (_t, _d, idx, root) = setup();
    let l = idx
        .dir(&format!("{root}/a/sub"), 1000, &root)
        .unwrap()
        .unwrap();
    let paths: Vec<_> = l.crumbs.iter().map(|c| c.path.clone()).collect();
    assert_eq!(
        paths,
        [root.clone(), format!("{root}/a"), format!("{root}/a/sub")]
    );
    assert_eq!(l.crumbs[2].name, "sub");
    assert_eq!(l.crumbs[0].name, root.rsplit('/').next().unwrap());
}

#[test]
fn dir_more_counts_hidden() {
    let (_t, _d, idx, root) = setup();
    let l = idx.dir(&format!("{root}/a"), 1, &root).unwrap().unwrap();
    assert_eq!(l.children.len(), 1);
    assert_eq!(l.more.count, 1);
    assert_eq!(
        l.more.size,
        l.entry.size - l.children[0].size - dir_own(&idx, &root)
    );
}

/// The dir's own blocks are part of its size but not of its children's sum.
fn dir_own(idx: &Index, root: &str) -> i64 {
    let a = idx.dir(&format!("{root}/a"), 1000, root).unwrap().unwrap();
    a.entry.size - a.children.iter().map(|c| c.size).sum::<i64>()
}

#[test]
fn search_multiple_words_and() {
    let (_t, _d, idx, _r) = setup();
    assert_eq!(names(&idx.search(&sq("sm  txt")).unwrap()), ["small.txt"]);
    assert_eq!(
        names(&idx.search(&sq("txt")).unwrap()),
        ["small.txt", "x.TXT"]
    );
}

#[test]
fn search_ext_filter() {
    let (_t, _d, idx, _r) = setup();
    assert_eq!(
        names(&idx.search(&sq("ext:.txt,LOG")).unwrap()),
        ["small.txt", "x.TXT", "y.log"]
    );
}

#[test]
fn search_size_filters() {
    let (_t, _d, idx, _r) = setup();
    let r = idx.search(&sq(">500K")).unwrap();
    assert!(names(&r).contains(&"big.bin".to_string()));
    assert!(r.iter().all(|e| e.size > 500 << 10));
    let f = SearchQuery {
        kind: "file".into(),
        ..sq(">500K")
    };
    assert_eq!(names(&idx.search(&f).unwrap()), ["big.bin"]);
    // invalid size term is skipped; remaining terms still apply
    assert_eq!(names(&idx.search(&sq(">zzz big")).unwrap()), ["big.bin"]);
    let m = SearchQuery {
        min: 500 << 10,
        kind: "file".into(),
        ..sq("")
    };
    assert_eq!(names(&idx.search(&m).unwrap()), ["big.bin"]);
}

#[test]
fn search_path_term() {
    let (_t, _d, idx, _r) = setup();
    assert_eq!(
        names(&idx.search(&sq("a/sub")).unwrap()),
        ["sub", "x.TXT", "y.log"]
    );
    assert_eq!(names(&idx.search(&sq("a/sub x.txt")).unwrap()), ["x.TXT"]);
}

#[test]
fn search_escapes_like_wildcards() {
    let (_t, _d, idx, _r) = setup();
    assert_eq!(names(&idx.search(&sq("%")).unwrap()), ["50%_off"]);
    assert_eq!(names(&idx.search(&sq("_")).unwrap()), ["50%_off"]);
}

#[test]
fn search_empty_query_is_empty() {
    let (_t, _d, idx, _r) = setup();
    assert!(idx.search(&sq("")).unwrap().is_empty());
}

#[test]
fn search_under_limits_scope() {
    let (_t, _d, idx, root) = setup();
    let q = SearchQuery {
        under: Some(format!("{root}/a")),
        kind: "file".into(),
        ..sq("")
    };
    assert_eq!(
        names(&idx.search(&q).unwrap()),
        ["big.bin", "x.TXT", "y.log"]
    );
    let q = SearchQuery {
        under: Some(format!("{root}/b")),
        kind: "file".into(),
        ..sq("")
    };
    assert_eq!(names(&idx.search(&q).unwrap()), ["50%_off", "small.txt"]);
    // Python parity: a trailing slash misses direct children (p.path has none) but keeps subdirs
    let q = SearchQuery {
        under: Some(format!("{root}/a/")),
        kind: "file".into(),
        ..sq("")
    };
    assert_eq!(names(&idx.search(&q).unwrap()), ["x.TXT", "y.log"]);
    let q = SearchQuery {
        limit: 1,
        under: Some(format!("{root}/a")),
        sort: "size".into(),
        ..sq("txt")
    };
    assert_eq!(names(&idx.search(&q).unwrap()), ["x.TXT"]);
}

#[test]
fn top_global_and_under() {
    let (_t, _d, idx, root) = setup();
    let g = idx.top(None, 300).unwrap();
    assert_eq!(g[0].name, "big.bin");
    assert!(g.iter().all(|e| e.kind == 0));
    assert_eq!(g.len(), 6);
    assert_eq!(idx.top(None, 2).unwrap().len(), 2);
    let u = idx.top(Some(&format!("{root}/b")), 300).unwrap();
    assert_eq!(names(&u).len(), 2);
    assert!(u.iter().all(|e| e.path.starts_with(&format!("{root}/b/"))));
    let slash = idx.top(Some(&format!("{root}/b/")), 300).unwrap();
    assert!(slash.is_empty());
    let slash = idx.top(Some(&format!("{root}/a/")), 300).unwrap();
    assert_eq!(names(&slash), ["x.TXT", "y.log"]);
    let all = idx.top(Some("/"), 300).unwrap();
    assert_eq!(all.len(), 6);
}

#[test]
fn ext_stats_and_meta() {
    let (_t, _d, idx, _r) = setup();
    let e = idx.ext_stats().unwrap();
    assert_eq!(e[0].ext.as_deref(), Some("bin"));
    assert!(e
        .iter()
        .any(|x| x.ext.as_deref() == Some("txt") && x.n == 2));
    assert!(
        e.iter().any(|x| x.ext.as_deref() == Some("") && x.n == 1),
        "{e:?}"
    );
    assert!(!idx.meta().unwrap().is_empty());
}

#[test]
fn remove_dir_updates_ancestors() {
    let (_t, _d, idx, root) = setup();
    let before = idx.lookup(&root).unwrap().unwrap().2;
    let a = idx.lookup(&format!("{root}/a")).unwrap().unwrap().2;
    idx.remove(&format!("{root}/a")).unwrap();
    let after = idx.lookup(&root).unwrap().unwrap().2;
    assert_eq!(after.size, before.size - a.size);
    assert_eq!(after.asize, before.asize - a.asize);
    assert_eq!(after.nfiles, before.nfiles - a.nfiles);
    assert!(idx.lookup(&format!("{root}/a")).unwrap().is_none());
    assert!(idx.search(&sq("a/")).unwrap().is_empty());
    assert!(idx.search(&sq("big")).unwrap().is_empty());
    assert!(idx.search(&sq("x.txt")).unwrap().is_empty());
    // sibling "a0" must not be touched by the range trick
    assert!(idx.lookup(&format!("{root}/a0")).unwrap().is_some());
    assert!(idx
        .lookup(&format!("{root}/a0/keep.dat"))
        .unwrap()
        .is_some());
}

#[test]
fn remove_file_updates_ancestors() {
    let (_t, _d, idx, root) = setup();
    let before = idx.lookup(&root).unwrap().unwrap().2;
    let f = idx.lookup(&format!("{root}/a/big.bin")).unwrap().unwrap().2;
    idx.remove(&format!("{root}/a/big.bin")).unwrap();
    let after = idx.lookup(&root).unwrap().unwrap().2;
    assert_eq!(after.size, before.size - f.size);
    assert_eq!(after.nfiles, before.nfiles - 1);
}

#[test]
fn partial_recomputes() {
    let (t, _d, idx, root) = setup();
    let before_root = idx.lookup(&root).unwrap().unwrap().2;
    let a = idx.lookup(&format!("{root}/a")).unwrap().unwrap().2;
    // delete from disk only, then recompute: Python `measure` counts the remaining
    // entries below a (not a's own blocks), so a drops by (a.size - measured).
    fs::remove_file(t.path().join("a/big.bin")).unwrap();
    idx.partial(&format!("{root}/a")).unwrap();
    let a2 = idx.lookup(&format!("{root}/a")).unwrap().unwrap().2;
    let root2 = idx.lookup(&root).unwrap().unwrap().2;
    assert!(a2.size < a.size - (1 << 20) + 1);
    assert_eq!(a2.nfiles, 2);
    assert_eq!(before_root.size - root2.size, a.size - a2.size);
    // measure() excludes `a` itself, so its own st_size is dropped too
    let own = fs::symlink_metadata(t.path().join("a")).unwrap().len() as i64;
    assert_eq!(a.asize - a2.asize, (1 << 20) + own);
}

#[test]
fn broken_index_is_an_error_not_empty() {
    let (_t, d, idx, _r) = setup();
    let c = rusqlite::Connection::open(d.path().join("index.db")).unwrap();
    c.execute_batch("DROP TABLE entries").unwrap();
    assert!(idx.search(&sq("big")).is_err());
    assert!(idx.lookup("/x").is_err());
    assert!(idx.top(None, 10).is_err());
    assert!(idx.remove("/x").is_err());
}
