use spacehound::env::{load_or_create_token, paths, real_user};
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

// SPACEHOUND_DATA_DIR is process-global: serialize the tests that set it.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn setup() -> (
    tempfile::TempDir,
    spacehound::env::Paths,
    spacehound::env::RealUser,
) {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path().join("data");
    std::env::set_var("SPACEHOUND_DATA_DIR", &dir);
    let u = real_user();
    let p = paths(&u);
    (td, p, u)
}

#[test]
fn token_created_0600_and_24_chars() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_td, p, _u) = setup();
    assert!(p.db.ends_with("data/index.db"));
    assert!(p.db_tmp.ends_with("data/index.db.new"));
    assert!(p.log.ends_with("data/server.log"));
    let t = load_or_create_token(&p, false).unwrap();
    assert_eq!(t.len(), 24);
    assert!(t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    let mode = std::fs::metadata(&p.token).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn token_is_reused() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_td, p, _u) = setup();
    let a = load_or_create_token(&p, false).unwrap();
    let b = load_or_create_token(&p, false).unwrap();
    assert_eq!(a, b);
}

#[test]
fn token_regenerate_changes() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_td, p, _u) = setup();
    let a = load_or_create_token(&p, false).unwrap();
    let b = load_or_create_token(&p, true).unwrap();
    assert_ne!(a, b);
    let mode = std::fs::metadata(&p.token).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(std::fs::read_to_string(&p.token).unwrap().trim(), b);
}

#[test]
fn token_regenerate_tightens_mode() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_td, p, _u) = setup();
    std::fs::create_dir_all(&p.data_dir).unwrap();
    std::fs::write(&p.token, "old").unwrap();
    std::fs::set_permissions(&p.token, std::fs::Permissions::from_mode(0o644)).unwrap();
    load_or_create_token(&p, true).unwrap();
    let mode = std::fs::metadata(&p.token).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn token_symlink_not_followed() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (td, p, _u) = setup();
    std::fs::create_dir_all(&p.data_dir).unwrap();
    let target = td.path().join("target");
    std::fs::write(&target, "untouched").unwrap();
    std::os::unix::fs::symlink(&target, &p.token).unwrap();
    assert!(load_or_create_token(&p, true).is_err());
    assert!(load_or_create_token(&p, false).is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
}

fn me() -> spacehound::env::FsOwner {
    spacehound::env::FsOwner {
        uid: nix::unistd::getuid().as_raw(),
        gid: nix::unistd::getgid().as_raw(),
    }
}

/// Paths as the root-mode server sees them (owner set), with the current user
/// standing in for the real user: the fs-id switch to oneself is allowed unprivileged.
fn owned_paths(dir: &std::path::Path) -> spacehound::env::Paths {
    spacehound::env::Paths {
        data_dir: dir.to_path_buf(),
        db: dir.join("index.db"),
        db_tmp: dir.join("index.db.new"),
        token: dir.join("token"),
        log: dir.join("server.log"),
        owner: Some(me()),
    }
}

#[test]
fn root_mode_refuses_symlinked_data_dir() {
    let td = tempfile::tempdir().unwrap();
    let real = td.path().join("elsewhere");
    std::fs::create_dir(&real).unwrap();
    let link = td.path().join("data");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let p = owned_paths(&link);
    let e = load_or_create_token(&p, false).unwrap_err();
    assert!(e.to_string().contains("symlink"), "{e}");
    assert!(!real.join("token").exists());
    assert!(spacehound::env::prepare_data_dir(&p).is_err());
}

#[test]
fn root_mode_creates_data_dir_and_token() {
    let td = tempfile::tempdir().unwrap();
    let p = owned_paths(&td.path().join("a/data"));
    let t = load_or_create_token(&p, false).unwrap();
    assert_eq!(t.len(), 24);
    assert!(p.data_dir.is_dir());
}

#[test]
fn data_dir_check_owner_and_type() {
    use spacehound::env::{check_data_dir, FsOwner};
    let td = tempfile::tempdir().unwrap();
    let m = std::fs::symlink_metadata(td.path()).unwrap();
    assert!(check_data_dir(&m, me()).is_ok());
    let other = FsOwner {
        uid: me().uid + 1,
        gid: me().gid,
    };
    let e = check_data_dir(&m, other).unwrap_err();
    assert!(e.contains("owned by"), "{e}");
    let f = td.path().join("f");
    std::fs::write(&f, "").unwrap();
    let m = std::fs::symlink_metadata(&f).unwrap();
    assert!(check_data_dir(&m, me())
        .unwrap_err()
        .contains("not a directory"));
    std::os::unix::fs::symlink(td.path(), td.path().join("l")).unwrap();
    let m = std::fs::symlink_metadata(td.path().join("l")).unwrap();
    assert!(check_data_dir(&m, me()).unwrap_err().contains("symlink"));
}

#[test]
fn data_owner_only_for_root_acting_for_a_user() {
    use spacehound::env::{data_owner, FsOwner, RealUser};
    let u = |uid| RealUser {
        name: "u".into(),
        uid,
        gid: 100,
        home: "/home/u".into(),
    };
    assert_eq!(
        data_owner(0, &u(1000)),
        Some(FsOwner {
            uid: 1000,
            gid: 100
        })
    );
    assert_eq!(data_owner(0, &u(0)), None);
    assert_eq!(data_owner(1000, &u(1000)), None);
}

#[test]
fn non_root_paths_have_no_owner() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (_td, p, _u) = setup();
    if !nix::unistd::geteuid().is_root() {
        assert!(p.owner.is_none());
    }
}
