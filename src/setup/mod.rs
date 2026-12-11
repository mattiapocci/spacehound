//! `spacehound setup` (port of DiskWatch's installer) and `spacehound url`.

pub mod conf;
pub mod menu;
pub mod unit;

pub use conf::{server_args, Autostart, Expose, InstallConf, Mode};
pub use menu::run_menu;
pub use unit::{exec_path, is_deb_bin, system_unit, user_unit, ROOT_BIN, SYS_UNIT, UNIT};

use anyhow::{bail, Result};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    It,
    En,
}

impl Lang {
    /// Italian when `LANG` starts with `it`, English otherwise.
    pub fn from_lang(lang: Option<&str>) -> Lang {
        match lang {
            Some(l) if l.starts_with("it") => Lang::It,
            _ => Lang::En,
        }
    }

    pub fn from_env() -> Lang {
        Self::from_lang(std::env::var("LANG").ok().as_deref())
    }

    pub fn tr<'a>(self, it: &'a str, en: &'a str) -> &'a str {
        match self {
            Lang::It => it,
            Lang::En => en,
        }
    }
}

/// `$SPACEHOUND_TEST_HOME` (non-empty), the home setup works in instead of the real one.
pub fn test_home() -> Option<PathBuf> {
    std::env::var_os("SPACEHOUND_TEST_HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

pub fn conf_path(home: &Path) -> PathBuf {
    home.join(".config").join("spacehound").join("install.conf")
}

/// `<home>/.cache/spacehound`: the data directory of an installed spacehound.
/// `$SPACEHOUND_DATA_DIR` is deliberately ignored (the units never carry it,
/// and it must not lead a test home outside its sandbox).
pub fn data_dir(home: &Path) -> PathBuf {
    home.join(".cache").join("spacehound")
}

/// The access links for the configured exposure (port of `cur_host` / `show_url`):
/// 127.0.0.1, every IPv4 of the interface (`?` if it has none), or every non-loopback IPv4.
pub fn access_urls(c: &InstallConf, token: &str, ifaces: &[(String, Ipv4Addr)]) -> Vec<String> {
    let scheme = if uses_tls(c, ifaces) { "https" } else { "http" };
    let hosts: Vec<String> = match &c.expose {
        Expose::Local => vec!["127.0.0.1".into()],
        Expose::Iface(name) => {
            let v: Vec<String> = crate::net::ipv4s_of(name, ifaces)
                .iter()
                .map(Ipv4Addr::to_string)
                .collect();
            if v.is_empty() {
                vec!["?".into()]
            } else {
                v
            }
        }
        Expose::All => {
            let v: Vec<String> = ifaces
                .iter()
                .filter(|(_, ip)| !ip.is_loopback())
                .map(|(_, ip)| ip.to_string())
                .collect();
            if v.is_empty() {
                vec!["127.0.0.1".into()]
            } else {
                v
            }
        }
    };
    hosts
        .into_iter()
        .map(|h| format!("{scheme}://{h}:{}/?t={token}", c.port))
        .collect()
}

/// Whether the installed server (always `--tls auto`) serves HTTPS: unless it
/// listens on loopback addresses only.
pub fn uses_tls(c: &InstallConf, ifaces: &[(String, Ipv4Addr)]) -> bool {
    match &c.expose {
        Expose::Local => false,
        Expose::All => true,
        Expose::Iface(name) => {
            let ips = crate::net::ipv4s_of(name, ifaces);
            ips.is_empty() || ips.iter().any(|ip| !ip.is_loopback())
        }
    }
}

/// Link addresses the local CA cannot certify (public IPs): browsers reject
/// HTTPS on them.
pub fn uncertifiable_ips(c: &InstallConf, ifaces: &[(String, Ipv4Addr)]) -> Vec<Ipv4Addr> {
    if !uses_tls(c, ifaces) {
        return vec![];
    }
    let ips: Vec<Ipv4Addr> = match &c.expose {
        Expose::Local => vec![],
        Expose::Iface(name) => crate::net::ipv4s_of(name, ifaces),
        Expose::All => ifaces
            .iter()
            .map(|(_, ip)| *ip)
            .filter(|ip| !ip.is_loopback())
            .collect(),
    };
    let mut out: Vec<Ipv4Addr> = Vec::new();
    for ip in ips {
        if !crate::tls::permitted_ip(std::net::IpAddr::V4(ip)) && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out
}

/// The access links, then the certificate fingerprint when HTTPS is used.
pub fn url_lines(
    c: &InstallConf,
    token: &str,
    ifaces: &[(String, Ipv4Addr)],
    fingerprint: Option<&str>,
) -> Vec<String> {
    let mut v = access_urls(c, token, ifaces);
    if let (true, Some(fp)) = (uses_tls(c, ifaces), fingerprint) {
        v.push(format!("CA certificate SHA-256: {fp}"));
    }
    v
}

/// The setup's interface picker: every interface but `lo` once, as
/// (name, "name  ip1, ip2").
pub fn iface_choices(ifaces: &[(String, Ipv4Addr)]) -> Vec<(String, String)> {
    crate::net::group_ifaces(ifaces)
        .into_iter()
        .filter(|(n, _)| n != "lo")
        .map(|(n, ips)| {
            let ips: Vec<String> = ips.iter().map(Ipv4Addr::to_string).collect();
            let label = format!("{n}  {}", ips.join(", "));
            (n, label)
        })
        .collect()
}

/// install.conf of `home`, or the defaults when there is none.
pub fn load_conf_or_default(home: &Path) -> Result<InstallConf> {
    let p = conf_path(home);
    if p.exists() {
        InstallConf::load(&p)
    } else {
        Ok(InstallConf::default())
    }
}

/// The token in `data`, if the server created it.
pub fn read_token(data: &Path) -> Option<String> {
    let t = std::fs::read_to_string(data.join("token")).ok()?;
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// The root folder typed in the setup, as stored in `install.conf`: `~` and
/// `~/...` expand to `home`, relative paths are taken from `cwd`, and the
/// result is canonical (absolute, no symlinks, `.` or `..`). None unless it is
/// an existing directory.
pub fn resolve_root_dir(input: &str, home: &Path, cwd: &Path) -> Option<PathBuf> {
    if input.is_empty() {
        return None;
    }
    let p = match input.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => cwd.join(input),
    };
    let c = std::fs::canonicalize(p).ok()?;
    c.is_dir().then_some(c)
}

/// `spacehound url`: print the access link(s), one per line, and the
/// certificate fingerprint when HTTPS is used.
pub fn print_urls(home: &Path) -> Result<()> {
    let c = load_conf_or_default(home)?;
    let data = data_dir(home);
    let Some(token) = read_token(&data) else {
        bail!(
            "no access token in {}: start spacehound first (spacehound setup)",
            data.display()
        );
    };
    let fp = crate::tls::stored_fingerprint(&data);
    for l in url_lines(&c, &token, &crate::net::list_ifaces(), fp.as_deref()) {
        println!("{l}");
    }
    Ok(())
}
