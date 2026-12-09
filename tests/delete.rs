use spacehound::delete::{check_deletable, delete_paths, DeleteCtx, DeleteError};
use spacehound::env::Paths;
use spacehound::index::Index;
use spacehound::scan::Scanner;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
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

fn ctx(root: &Path, data: &Path) -> DeleteCtx {
    DeleteCtx {
        home: PathBuf::from("/home/me"),
        root: root.to_path_buf(),
        data_dir: data.to_path_buf(),
    }
}

fn indexed(t: &TempDir) -> (TempDir, Paths, Index) {
    let data = TempDir::new().unwrap();
    let p = paths_in(data.path());
    Scanner::new(t.path().to_path_buf(), p.clone())
        .scan_blocking()
        .unwrap();
    let idx = Index::open(&p).unwrap();
    (data, p, idx)
}

fn s(p: &Path) -> String {
    p.to_str().unwrap().to_string()
}

#[test]
fn check_deletable_table() {
    let home = Path::new("/home/me");
    let root = Path::new("/srv/data");
    let data = Path::new("/var/cache/me/spacehound");
    let chk = |p: &str| check_deletable(p, home, root, data);
    for p in [
        "/",
        "/usr",
        "/etc",
        "/var/lib/dpkg",
        "/home/me",
        "/home/other",
        "/srv/data",
    ] {
        assert_eq!(chk(p), Err(DeleteError::Protected), "{p}");
    }
    for p in [
        "relative",
        "/tmp/x/../y",
        "/tmp/x/",
        "/tmp/./x",
        "//tmp/x",
        "",
    ] {
        assert_eq!(chk(p), Err(DeleteError::Invalid), "{p}");
    }
    assert_eq!(chk("/var/cache/me"), Err(DeleteError::ContainsIndex));
    assert_eq!(
        chk("/var/cache/me/spacehound"),
        Err(DeleteError::ContainsIndex)
    );
    assert_eq!(chk("/nonexistent-spacehound-xyz"), Err(DeleteError::Gone));
    assert_eq!(DeleteError::Gone.code(), "gone");
    assert_eq!(
        DeleteError::Protected.to_string(),
        "percorso protetto (di sistema / home)"
    );
}

#[test]
fn delete_symlink_to_dir_removes_link_only() {
    let t = TempDir::new().unwrap();
    let target = t.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("f"), b"x").unwrap();
    let link = t.path().join("link");
    symlink(&target, &link).unwrap();
    let (res, _) = delete_paths(&[s(&link)], &ctx(t.path(), Path::new("/nodata")), None);
    assert!(res[0].ok, "{:?}", res[0]);
    assert!(fs::symlink_metadata(&link).is_err());
    assert!(target.join("f").exists());
}

#[test]
fn delete_updates_index() {
    let t = TempDir::new().unwrap();
    fs::create_dir_all(t.path().join("a/sub")).unwrap();
    fs::write(t.path().join("a/sub/f"), vec![1u8; 100_000]).unwrap();
    fs::write(t.path().join("keep"), b"k").unwrap();
    let (data, _p, idx) = indexed(&t);
    let a = s(&t.path().join("a"));
    assert!(idx.lookup(&a).unwrap().is_some());
    let (res, _freed) = delete_paths(
        std::slice::from_ref(&a),
        &ctx(t.path(), data.path()),
        Some(&idx),
    );
    assert!(res[0].ok);
    assert!(!t.path().join("a").exists());
    assert!(idx.lookup(&a).unwrap().is_none());
    assert!(idx.lookup(&format!("{a}/sub/f")).unwrap().is_none());
    assert!(idx.lookup(&s(&t.path().join("keep"))).unwrap().is_some());
}

#[test]
fn delete_partial_reports_details() {
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let t = TempDir::new().unwrap();
    let d = t.path().join("d");
    fs::create_dir_all(d.join("locked")).unwrap();
    fs::write(d.join("locked/f"), b"x").unwrap();
    fs::write(d.join("free"), b"y").unwrap();
    fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o555)).unwrap();
    let (data, _p, idx) = indexed(&t);
    let (res, _) = delete_paths(&[s(&d)], &ctx(t.path(), data.path()), Some(&idx));
    fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    let r = &res[0];
    assert!(!r.ok);
    assert_eq!(r.code, Some("partial"));
    assert_eq!(
        r.error.as_deref(),
        Some("cancellato solo in parte (3 errori)")
    );
    assert_eq!(r.details.as_ref().unwrap().len(), 3);
    assert!(!d.join("free").exists());
    assert!(d.join("locked/f").exists());
    assert!(idx.lookup(&s(&d)).unwrap().is_some());
}

#[test]
fn delete_rejected_paths_report_code() {
    let t = TempDir::new().unwrap();
    let (res, _) = delete_paths(
        &["/usr".into(), "rel".into(), s(&t.path().join("nope"))],
        &ctx(t.path(), Path::new("/nodata")),
        None,
    );
    let codes: Vec<_> = res.iter().map(|r| r.code).collect();
    assert_eq!(
        codes,
        [Some("protected"), Some("invalid_path"), Some("gone")]
    );
}

#[test]
fn delete_reports_index_error_but_ok() {
    let t = TempDir::new().unwrap();
    fs::write(t.path().join("f"), b"x").unwrap();
    let (data, p, idx) = indexed(&t);
    rusqlite::Connection::open(&p.db)
        .unwrap()
        .execute_batch("DROP TABLE entries")
        .unwrap();
    let f = s(&t.path().join("f"));
    let (res, _) = delete_paths(
        std::slice::from_ref(&f),
        &ctx(t.path(), data.path()),
        Some(&idx),
    );
    assert!(res[0].ok);
    assert!(!Path::new(&f).exists());
    assert_eq!(res[0].code, Some("internal"));
    assert!(res[0]
        .error
        .as_deref()
        .unwrap()
        .starts_with("indice non aggiornato: "));
}

#[test]
fn delete_does_not_follow_inner_symlink() {
    let t = TempDir::new().unwrap();
    let outside = t.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("precious"), b"x").unwrap();
    let d = t.path().join("d");
    fs::create_dir_all(d.join("in")).unwrap();
    symlink(&outside, d.join("in/link")).unwrap();
    symlink(&outside, d.join("toplink")).unwrap();
    let (res, _) = delete_paths(&[s(&d)], &ctx(t.path(), Path::new("/nodata")), None);
    assert!(res[0].ok, "{:?}", res[0]);
    assert!(!d.exists());
    assert!(outside.join("precious").exists());
}

#[test]
fn delete_partial_appends_index_error() {
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let t = TempDir::new().unwrap();
    let d = t.path().join("d");
    fs::create_dir_all(d.join("locked")).unwrap();
    fs::write(d.join("locked/f"), b"x").unwrap();
    fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o555)).unwrap();
    let (data, p, idx) = indexed(&t);
    rusqlite::Connection::open(&p.db)
        .unwrap()
        .execute_batch("DROP TABLE entries")
        .unwrap();
    let (res, _) = delete_paths(&[s(&d)], &ctx(t.path(), data.path()), Some(&idx));
    fs::set_permissions(d.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(res[0].code, Some("partial"));
    let det = res[0].details.as_ref().unwrap();
    assert!(det.last().unwrap().starts_with("indice non aggiornato: "));
}

#[test]
fn check_deletable_resolves_symlinked_parent() {
    let t = TempDir::new().unwrap();
    let real = fs::canonicalize(t.path()).unwrap();
    fs::create_dir(real.join("r")).unwrap();
    fs::create_dir(real.join("h")).unwrap();
    symlink(&real, real.join("lnk")).unwrap();
    let (root, home) = (real.join("r"), real.join("h"));
    let data = Path::new("/nodata");
    assert_eq!(
        check_deletable(&s(&real.join("lnk/r")), &home, &root, data),
        Err(DeleteError::Protected)
    );
    assert_eq!(
        check_deletable(&s(&real.join("lnk/h")), &home, &root, data),
        Err(DeleteError::Protected)
    );
    let dd = real.join("r/idx");
    assert_eq!(
        check_deletable(&s(&real.join("lnk/r")), &home, Path::new("/x"), &dd),
        Err(DeleteError::ContainsIndex)
    );
}

#[test]
fn delete_vanished_file_is_gone_and_statvfs_failure_frees_zero() {
    let t = TempDir::new().unwrap();
    let c = DeleteCtx {
        home: "/home/me".into(),
        root: "/nonexistent-root-xyz".into(),
        data_dir: "/nodata".into(),
    };
    let f = t.path().join("f");
    fs::write(&f, vec![0u8; 8192]).unwrap();
    let (res, freed) = delete_paths(&[s(&f)], &c, None);
    assert!(res[0].ok);
    assert_eq!(freed, 0);
    let (res, _) = delete_paths(&[s(&f)], &c, None);
    assert_eq!(res[0].code, Some("gone"));
}
