//! `spacehound setup`: the pure parts (config files, server arguments, systemd
//! units, access links) plus the `url` / `version` subcommands.

use spacehound::env::RealUser;
use spacehound::setup::{
    access_urls, exec_path, iface_choices, resolve_root_dir, server_args, system_unit,
    uncertifiable_ips, url_lines, user_unit, uses_tls, Autostart, Expose, InstallConf, Lang, Mode,
    ROOT_BIN,
};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_spacehound");

fn conf(expose: Expose) -> InstallConf {
    InstallConf {
        mode: Mode::User,
        root_dir: PathBuf::from("/"),
        expose,
        port: 8765,
        autostart: Autostart::Service,
        rescan_hours: 0,
        file_manager: None,
    }
}

fn tester() -> RealUser {
    RealUser {
        name: "tester".into(),
        uid: 1000,
        gid: 1000,
        home: PathBuf::from("/home/tester"),
    }
}

#[test]
fn conf_defaults() {
    assert_eq!(InstallConf::default(), conf(Expose::Local));
}

#[test]
fn conf_roundtrip() {
    let td = tempfile::tempdir().unwrap();
    let p = td.path().join("cfg/install.conf");
    let c = InstallConf {
        mode: Mode::Root,
        root_dir: PathBuf::from("/home/kali/My Dir/it's $HOME \"q\"\\x\nnl"),
        expose: Expose::Iface("eth1".into()),
        port: 8798,
        autostart: Autostart::Manual,
        rescan_hours: 24,
        file_manager: Some("nautilus --new-window".into()),
    };
    c.save(&p).unwrap();
    assert_eq!(InstallConf::load(&p).unwrap(), c);

    let c2 = InstallConf {
        expose: Expose::All,
        file_manager: None,
        ..c
    };
    c2.save(&p).unwrap();
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(text.contains("\nEXPOSE=all\n"), "{text}");
    assert!(text.contains("\nFILE_MANAGER=''\n"), "{text}");
    assert_eq!(InstallConf::load(&p).unwrap(), c2);
}

#[test]
fn import_diskwatch_conf() {
    let td = tempfile::tempdir().unwrap();
    let p = td.path().join("install.conf");
    std::fs::write(
        &p,
        "# generato da diskwatch-setup.sh 2026-01-01 10:00:00\n\
         MODE=root\n\
         ROOTDIR=/home/kali/My\\ Dir\n\
         EXPOSE=iface\n\
         IFACE=eth1\n\
         PORT=8765\n\
         AUTOSTART=manual\n\
         RESCAN=6\n",
    )
    .unwrap();
    let c = InstallConf::import_diskwatch(&p).unwrap();
    assert_eq!(
        c,
        InstallConf {
            mode: Mode::Root,
            root_dir: PathBuf::from("/home/kali/My Dir"),
            expose: Expose::Iface("eth1".into()),
            port: 8765,
            autostart: Autostart::Manual,
            rescan_hours: 6,
            file_manager: None,
        }
    );
}

#[test]
fn import_diskwatch_ansi_c_quoting() {
    let td = tempfile::tempdir().unwrap();
    let p = td.path().join("install.conf");
    std::fs::write(
        &p,
        "ROOTDIR=$'/srv/a\\nb'\\ \\'c\\'\nEXPOSE=local\nIFACE=\n",
    )
    .unwrap();
    let c = InstallConf::import_diskwatch(&p).unwrap();
    assert_eq!(c.root_dir, PathBuf::from("/srv/a\nb 'c'"));
    assert_eq!(c.expose, Expose::Local);
}

#[test]
fn load_rejects_bad_port() {
    let td = tempfile::tempdir().unwrap();
    let p = td.path().join("install.conf");
    std::fs::write(&p, "PORT=http\n").unwrap();
    assert!(InstallConf::load(&p).is_err());
}

#[test]
fn load_rejects_bad_rescan_and_port_zero() {
    let td = tempfile::tempdir().unwrap();
    let p = td.path().join("install.conf");
    for bad in ["RESCAN=5\n", "RESCAN=12\n", "PORT=0\n"] {
        std::fs::write(&p, bad).unwrap();
        assert!(InstallConf::load(&p).is_err(), "{bad}");
    }
    for good in ["RESCAN=0\n", "RESCAN=6\n", "RESCAN=24\n", "PORT=1\n"] {
        std::fs::write(&p, good).unwrap();
        assert!(InstallConf::load(&p).is_ok(), "{good}");
    }
}

#[test]
fn environment_lines_keep_dollar_literal() {
    let mut user = tester();
    user.home = PathBuf::from("/home/a$b%c");
    let s = system_unit(&conf(Expose::Local), Path::new(ROOT_BIN), &user);
    let env = "\nEnvironment=\"SPACEHOUND_DATA_DIR=/home/a$b%%c/.cache/spacehound\"\n";
    assert!(s.contains(env), "{s}");
}

#[test]
fn server_args_iface() {
    let c = InstallConf {
        rescan_hours: 6,
        ..conf(Expose::Iface("eth1".into()))
    };
    assert_eq!(
        server_args(&c),
        [
            "--root",
            "/",
            "--port",
            "8765",
            "--iface",
            "eth1",
            "--rescan-every",
            "6"
        ]
    );
}

#[test]
fn server_args_local_all_and_file_manager() {
    assert_eq!(
        server_args(&conf(Expose::Local)),
        ["--root", "/", "--port", "8765", "--host", "127.0.0.1"]
    );
    let c = InstallConf {
        file_manager: Some("nemo".into()),
        ..conf(Expose::All)
    };
    assert_eq!(
        server_args(&c),
        [
            "--root",
            "/",
            "--port",
            "8765",
            "--host",
            "0.0.0.0",
            "--file-manager",
            "nemo"
        ]
    );
}

#[test]
fn exec_path_user_is_current_exe() {
    let exe = Path::new("/home/tester/.cargo/bin/spacehound");
    assert_eq!(exec_path(Mode::User, exe), exe);
}

#[test]
fn exec_path_root_copies_from_cargo_bin() {
    let exe = Path::new("/home/tester/.cargo/bin/spacehound");
    assert_eq!(exec_path(Mode::Root, exe), Path::new(ROOT_BIN));
    assert_eq!(ROOT_BIN, "/usr/local/lib/spacehound/spacehound");
    // a user-owned binary is never trusted, wherever it is
    let td = tempfile::tempdir().unwrap();
    let mine = td.path().join("spacehound");
    std::fs::write(&mine, "").unwrap();
    assert_eq!(exec_path(Mode::Root, &mine), Path::new(ROOT_BIN));
}

#[test]
fn exec_path_root_uses_usr_bin() {
    // any root-owned, non-writable binary in /usr/bin stands in for a distro package
    use std::os::unix::fs::MetadataExt;
    let exe = Path::new("/usr/bin/env");
    let usable = std::fs::symlink_metadata(exe)
        .is_ok_and(|m| m.file_type().is_file() && m.uid() == 0 && m.mode() & 0o022 == 0);
    if !usable {
        eprintln!("skipped: /usr/bin/env is not a root-owned, non-writable regular file");
        return;
    }
    assert_eq!(exec_path(Mode::Root, exe), exe);
}

#[test]
fn system_unit_never_points_to_home() {
    let c = InstallConf {
        mode: Mode::Root,
        ..conf(Expose::Local)
    };
    let exe = exec_path(Mode::Root, Path::new("/home/tester/.cargo/bin/spacehound"));
    let u = system_unit(&c, &exe, &tester());
    let exec = u.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
    assert_eq!(
        exec,
        "ExecStart=/usr/local/lib/spacehound/spacehound --root / --port 8765 --host 127.0.0.1"
    );
    for l in u.lines().filter(|l| l.contains("/home/tester")) {
        assert_eq!(
            l,
            "Environment=SPACEHOUND_DATA_DIR=/home/tester/.cache/spacehound"
        );
    }
    assert!(u.contains("\nUser=root\n"));
    assert!(u.contains("\nEnvironment=SUDO_USER=tester\n"));
    assert!(u.contains("\nRestart=on-failure\n"));
    assert!(u.contains("\nWantedBy=multi-user.target\n"));
}

#[test]
fn user_unit_snapshot() {
    let c = InstallConf {
        rescan_hours: 24,
        ..conf(Expose::Iface("eth1".into()))
    };
    let u = user_unit(&c, Path::new("/home/tester/.cargo/bin/spacehound"));
    assert_eq!(
        u,
        "[Unit]\n\
         Description=spacehound - disk space analyzer (web UI)\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart=/home/tester/.cargo/bin/spacehound --root / --port 8765 --iface eth1 --rescan-every 24\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         Nice=10\n\
         IOSchedulingClass=idle\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    );
}

#[test]
fn exec_start_is_quoted() {
    let c = InstallConf {
        root_dir: PathBuf::from("/data/My Dir/100%\"$x\\"),
        file_manager: Some("nemo --tab".into()),
        ..conf(Expose::Local)
    };
    let u = user_unit(&c, Path::new("/opt/my apps/spacehound"));
    let exec = u.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
    assert_eq!(
        exec,
        r#"ExecStart="/opt/my apps/spacehound" --root "/data/My Dir/100%%\"$$x\\" --port 8765 --host 127.0.0.1 --file-manager "nemo --tab""#
    );
    let mut user = tester();
    user.home = PathBuf::from("/home/a b");
    let s = system_unit(&c, Path::new(ROOT_BIN), &user);
    let env = "\nEnvironment=\"SPACEHOUND_DATA_DIR=/home/a b/.cache/spacehound\"\n";
    assert!(s.contains(env), "{s}");
}

#[test]
fn access_urls_per_exposure() {
    let ifs = vec![
        ("lo".to_string(), Ipv4Addr::LOCALHOST),
        ("eth1".to_string(), Ipv4Addr::new(192, 168, 1, 5)),
        ("docker0".to_string(), Ipv4Addr::new(172, 17, 0, 1)),
    ];
    let c = InstallConf {
        port: 8798,
        ..conf(Expose::Local)
    };
    assert_eq!(
        access_urls(&c, "TOK", &ifs),
        ["http://127.0.0.1:8798/?t=TOK"]
    );
    let c = InstallConf {
        port: 8798,
        ..conf(Expose::Iface("eth1".into()))
    };
    assert_eq!(
        access_urls(&c, "TOK", &ifs),
        ["https://192.168.1.5:8798/?t=TOK"]
    );
    let c = InstallConf {
        port: 8798,
        ..conf(Expose::Iface("eth9".into()))
    };
    assert_eq!(access_urls(&c, "TOK", &ifs), ["https://?:8798/?t=TOK"]);
    // every IPv4 of the interface
    let mut two = ifs.clone();
    two.push(("eth1".to_string(), Ipv4Addr::new(192, 168, 1, 6)));
    let c = InstallConf {
        port: 8798,
        ..conf(Expose::Iface("eth1".into()))
    };
    assert_eq!(
        access_urls(&c, "TOK", &two),
        [
            "https://192.168.1.5:8798/?t=TOK",
            "https://192.168.1.6:8798/?t=TOK"
        ]
    );
    let c = InstallConf {
        port: 8798,
        ..conf(Expose::All)
    };
    assert_eq!(
        access_urls(&c, "TOK", &ifs),
        [
            "https://192.168.1.5:8798/?t=TOK",
            "https://172.17.0.1:8798/?t=TOK"
        ]
    );
    assert_eq!(
        access_urls(&c, "TOK", &ifs[..1]),
        // 0.0.0.0 is not loopback: the server still serves HTTPS
        ["https://127.0.0.1:8798/?t=TOK"]
    );
}

#[test]
fn url_lines_add_the_fingerprint_with_https() {
    let ifs = vec![
        ("lo".to_string(), Ipv4Addr::LOCALHOST),
        ("eth1".to_string(), Ipv4Addr::new(192, 168, 1, 5)),
    ];
    let c = InstallConf {
        port: 8798,
        ..conf(Expose::Iface("eth1".into()))
    };
    assert!(uses_tls(&c, &ifs));
    assert_eq!(
        url_lines(&c, "TOK", &ifs, Some("AA:BB")),
        [
            "https://192.168.1.5:8798/?t=TOK",
            "CA certificate SHA-256: AA:BB"
        ]
    );
    assert_eq!(
        url_lines(&c, "TOK", &ifs, None),
        ["https://192.168.1.5:8798/?t=TOK"]
    );
    // loopback only: plain HTTP, no certificate
    let lo = InstallConf {
        port: 8798,
        ..conf(Expose::Iface("lo".into()))
    };
    assert!(!uses_tls(&lo, &ifs));
    assert_eq!(
        url_lines(&lo, "TOK", &ifs, Some("AA:BB")),
        ["http://127.0.0.1:8798/?t=TOK"]
    );
    let local = conf(Expose::Local);
    assert!(!uses_tls(&local, &ifs));
    assert!(uses_tls(&conf(Expose::All), &ifs));
}

#[test]
fn lang_from_lang_var() {
    assert_eq!(Lang::from_lang(Some("it_IT.UTF-8")), Lang::It);
    assert_eq!(Lang::from_lang(Some("it")), Lang::It);
    assert_eq!(Lang::from_lang(Some("en_US.UTF-8")), Lang::En);
    assert_eq!(Lang::from_lang(Some("C")), Lang::En);
    assert_eq!(Lang::from_lang(None), Lang::En);
}

fn run_bin(args: &[&str], home: &Path) -> std::process::Output {
    Command::new(BIN)
        .args(args)
        .env("SPACEHOUND_TEST_HOME", home)
        .env_remove("SPACEHOUND_DATA_DIR")
        .output()
        .unwrap()
}

#[test]
fn url_subcommand_prints_link() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join(".cache/spacehound");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("token"), "tok-0123456789abcdefghij\n").unwrap();

    // no install.conf: defaults
    let out = run_bin(&["url"], home.path());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "http://127.0.0.1:8765/?t=tok-0123456789abcdefghij\n"
    );

    let c = InstallConf {
        port: 8798,
        ..conf(Expose::Local)
    };
    c.save(&home.path().join(".config/spacehound/install.conf"))
        .unwrap();
    let out = run_bin(&["url"], home.path());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "http://127.0.0.1:8798/?t=tok-0123456789abcdefghij\n"
    );
}

#[test]
fn url_subcommand_ignores_data_dir_env() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join(".cache/spacehound");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("token"), "home-token-0123456789abc").unwrap();
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("token"), "other-token-0123456789ab").unwrap();
    let out = Command::new(BIN)
        .arg("url")
        .env("SPACEHOUND_TEST_HOME", home.path())
        .env("SPACEHOUND_DATA_DIR", other.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "http://127.0.0.1:8765/?t=home-token-0123456789abc\n"
    );
}

#[test]
fn server_flags_conflict_with_subcommands() {
    let home = tempfile::tempdir().unwrap();
    for args in [
        &["--port", "9", "url"][..],
        &["--rescan", "version"],
        &["--root", "/", "setup"],
    ] {
        let out = run_bin(args, home.path());
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
    }
}

#[test]
fn url_subcommand_without_token_fails() {
    let home = tempfile::tempdir().unwrap();
    let out = run_bin(&["url"], home.path());
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("token"),
        "{out:?}"
    );
}

#[test]
fn version_subcommand() {
    let home = tempfile::tempdir().unwrap();
    let out = run_bin(&["version"], home.path());
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("spacehound {}\n", env!("CARGO_PKG_VERSION"))
    );
}

/// Migration from DiskWatch (dry run): DiskWatch is stopped before the new
/// binary is installed, but removed only after the copy and the config save.
#[test]
fn diskwatch_migration_removes_only_after_success() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let dw = home.path().join(".config/diskwatch");
    std::fs::create_dir_all(&dw).unwrap();
    std::fs::write(
        dw.join("install.conf"),
        "MODE=root\nPORT=8799\nEXPOSE=local\nAUTOSTART=manual\n",
    )
    .unwrap();
    // a token already there: the final address step does not wait for one
    let data = home.path().join(".cache/spacehound");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("token"), "tok-0123456789abcdefghij").unwrap();
    let mut child = Command::new(BIN)
        .arg("setup")
        .env("SPACEHOUND_TEST_HOME", home.path())
        .env("LANG", "C")
        .env_remove("SPACEHOUND_DATA_DIR")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all("\n".repeat(40).as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    let at = |s: &str| {
        text.find(s)
            .unwrap_or_else(|| panic!("{s:?} not in output:\n{text}"))
    };
    let stop = at("systemctl --user stop diskwatch.service");
    let kill = at("pkill -u");
    let copy = at("install -D -m 755");
    let saved = at("configuration saved to");
    let removed = at("DiskWatch stopped and removed");
    let disable = at("systemctl --user disable diskwatch.service");
    assert!(stop < copy && kill < copy, "{text}");
    assert!(saved < removed && saved < disable, "{text}");
    assert!(!dw.exists());
    assert!(home.path().join(".config/spacehound/install.conf").exists());
}

#[test]
fn root_dir_is_stored_canonical() {
    let td = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(td.path()).unwrap();
    let home = base.join("home");
    std::fs::create_dir_all(home.join("Docs/sub")).unwrap();
    std::os::unix::fs::symlink(home.join("Docs"), base.join("link")).unwrap();
    std::fs::write(home.join("file"), "").unwrap();
    let r = |s: &str| resolve_root_dir(s, &home, &base);
    assert_eq!(r("~"), Some(home.clone()));
    assert_eq!(r("~/Docs/"), Some(home.join("Docs")));
    assert_eq!(r("home/Docs/sub/.."), Some(home.join("Docs")));
    assert_eq!(r("link/sub"), Some(home.join("Docs/sub")));
    assert_eq!(r(&format!("{}/./home", base.display())), Some(home.clone()));
    assert_eq!(r("/"), Some(PathBuf::from("/")));
    assert_eq!(r("~/file"), None);
    assert_eq!(r("~/missing"), None);
    assert_eq!(r(""), None);
}

#[test]
fn iface_picker_lists_each_interface_once() {
    let l = vec![
        ("lo".to_string(), Ipv4Addr::LOCALHOST),
        ("eth1".to_string(), Ipv4Addr::new(192, 168, 126, 140)),
        ("eth0".to_string(), Ipv4Addr::new(10, 0, 0, 2)),
        ("eth1".to_string(), Ipv4Addr::new(192, 168, 126, 139)),
    ];
    assert_eq!(
        iface_choices(&l),
        [
            (
                "eth1".to_string(),
                "eth1  192.168.126.140, 192.168.126.139".to_string()
            ),
            ("eth0".to_string(), "eth0  10.0.0.2".to_string()),
        ]
    );
}

#[test]
fn public_link_addresses_are_flagged() {
    let ifs = vec![
        ("lo".to_string(), Ipv4Addr::LOCALHOST),
        ("eth0".to_string(), Ipv4Addr::new(8, 8, 8, 8)),
        ("eth1".to_string(), Ipv4Addr::new(192, 168, 1, 5)),
        ("eth1".to_string(), Ipv4Addr::new(203, 0, 113, 7)),
    ];
    let iface = |n: &str| conf(Expose::Iface(n.into()));
    assert_eq!(
        uncertifiable_ips(&iface("eth1"), &ifs),
        [Ipv4Addr::new(203, 0, 113, 7)]
    );
    assert_eq!(
        uncertifiable_ips(&conf(Expose::All), &ifs),
        [Ipv4Addr::new(8, 8, 8, 8), Ipv4Addr::new(203, 0, 113, 7)]
    );
    assert!(uncertifiable_ips(&iface("lo"), &ifs).is_empty());
    assert!(uncertifiable_ips(&conf(Expose::Local), &ifs).is_empty());
}
