use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use spacehound::cleanup::Cleanup;
use spacehound::env::{load_or_create_token, paths, real_user, Paths};
use spacehound::opener::Opener;
use spacehound::scan::Scanner;
use spacehound::server::{router, AppState};
use spacehound::tls::{self, TlsMode};
use spacehound::util::{abspath, clean_name};
use spacehound::{index, net, setup};
use std::collections::HashSet;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

/// Find what's eating your disk.
#[derive(Parser)]
#[command(version, about, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    #[command(flatten)]
    serve: ServeArgs,
}

#[derive(Subcommand)]
enum Cmd {
    /// Interactive install / configuration menu (service, exposure, token, uninstall)
    Setup,
    /// Print the access link(s) of the installed configuration
    Url,
    /// Print the version
    Version,
}

/// Flags of the web server (the default action).
#[derive(Args)]
struct ServeArgs {
    /// Folder to index (same filesystem only)
    #[arg(long, default_value = "/")]
    root: PathBuf,
    /// Listen address
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    /// Listen on every IPv4 address of this interface (e.g. eth1), resolved at startup
    #[arg(long)]
    iface: Option<String>,
    #[arg(long, default_value_t = 8765)]
    port: u16,
    /// Periodic rescan every HOURS hours (0 = never)
    #[arg(long, value_name = "HOURS", default_value_t = 0.0)]
    rescan_every: f64,
    /// Rescan at startup even if an index exists
    #[arg(long)]
    rescan: bool,
    /// Regenerate the access token
    #[arg(long)]
    new_token: bool,
    /// File manager command used to open folders (default: thunar, else xdg-open)
    #[arg(long, value_name = "CMD")]
    file_manager: Option<String>,
    /// HTTPS (certificate from a local spacehound CA): auto = on unless listening on loopback only
    #[arg(long, value_enum, default_value = "auto")]
    tls: TlsMode,
}

const IFACE_WAIT: Duration = Duration::from_secs(120);
/// How long in-flight requests may run after SIGTERM/SIGINT.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const MAX_SCAN_THREADS: usize = 16;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.cmd {
        None => serve(cli.serve),
        Some(Cmd::Setup) => setup::run_menu(setup::test_home(), setup::Lang::from_env()),
        Some(Cmd::Url) => {
            setup::print_urls(&setup::test_home().unwrap_or_else(|| real_user().home))
        }
        Some(Cmd::Version) => {
            println!("spacehound {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// True when `db` is a readable index of `root`.
fn index_matches(db: &Path, root: &str) -> bool {
    let Ok(c) = index::open_existing(db) else {
        return false;
    };
    let r: Option<String> = c
        .query_row("SELECT v FROM meta WHERE k='root'", [], |r| r.get(0))
        .ok();
    r.as_deref() == Some(root)
}

/// An index of a different root (or an unreadable one) is deleted. True if a scan is needed.
/// In root mode it runs with the user's filesystem identity (the file is theirs).
fn drop_stale_index(p: &Paths, root: &str) -> Result<bool> {
    let _fs = p.as_owner();
    if !p.db.exists() {
        return Ok(true);
    }
    if index_matches(&p.db, root) {
        return Ok(false);
    }
    std::fs::remove_file(&p.db).with_context(|| format!("remove {}", p.db.display()))?;
    Ok(true)
}

/// Root mode: the data files are handled with the user's fsuid/fsgid, and the
/// kernel also grants file access through supplementary groups. Drop root's,
/// so those operations get at most the user's own (primary group) rights.
/// Root itself needs none (capabilities); the file manager is started through
/// `runuser`, which sets the user's groups. glibc applies setgroups to every
/// thread of the process.
fn drop_supplementary_groups() -> Result<()> {
    nix::unistd::setgroups(&[]).context("setgroups")
}

/// Many directories stay open during a scan: lift the soft fd limit to the hard one.
fn raise_nofile_limit() {
    use nix::sys::resource::{getrlimit, setrlimit, Resource};
    if let Ok((_, hard)) = getrlimit(Resource::RLIMIT_NOFILE) {
        let nr_open = std::fs::read_to_string("/proc/sys/fs/nr_open")
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let _ = setrlimit(Resource::RLIMIT_NOFILE, nofile_target(hard, nr_open), hard);
    }
}

const NR_OPEN_FALLBACK: u64 = 1 << 20;

/// Soft limit to ask for: the hard limit, except that "unlimited" is not a
/// valid soft value for open files: clamp it to `fs.nr_open`.
fn nofile_target(hard: u64, nr_open: Option<u64>) -> u64 {
    if hard == nix::sys::resource::RLIM_INFINITY {
        nr_open.unwrap_or(NR_OPEN_FALLBACK)
    } else {
        hard
    }
}

fn init_rayon() {
    let n = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_SCAN_THREADS);
    // already initialized: keep it
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(n)
        .build_global();
}

fn periodic_rescan(scanner: Arc<Scanner>, hours: f64) {
    let Ok(every) = Duration::try_from_secs_f64(hours * 3600.0) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("rescan".into())
        .spawn(move || loop {
            std::thread::sleep(every);
            scanner.start();
        });
}

/// Host to print in the link: wildcard addresses become 127.0.0.1, IPv6 literals get brackets.
fn shown_host(host: &str) -> String {
    match host {
        "0.0.0.0" | "::" => "127.0.0.1".to_string(),
        h if h.parse::<std::net::Ipv6Addr>().is_ok() => format!("[{h}]"),
        h => h.to_string(),
    }
}

/// Like Python's AF_INET server: prefer an IPv4 address (`localhost` ->
/// 127.0.0.1), else the first resolved one.
fn pick_bind_addr(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
}

/// The VPN/tunnel interfaces we are exposed on: `--iface`, every one present
/// when bound to the unspecified address (0.0.0.0 / ::), else those owning the
/// bound address. Each name once, in kernel order.
fn vpn_ifaces(
    iface: Option<&str>,
    bound: IpAddr,
    addrs: &[(String, Option<IpAddr>)],
) -> Vec<String> {
    let cands: Vec<&str> = match iface {
        Some(i) => vec![i],
        None => addrs
            .iter()
            .filter(|(_, a)| bound.is_unspecified() || *a == Some(bound))
            .map(|(n, _)| n.as_str())
            .collect(),
    };
    let mut out: Vec<String> = Vec::new();
    for n in cands {
        if net::is_vpn_iface(n) && !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    }
    out
}

/// SIGTERM / SIGINT, registered now (before the banner announces the server),
/// so a signal sent right after the `Open:` line stops it cleanly.
fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).ok();
    let mut int = signal(SignalKind::interrupt()).ok();
    async move {
        tokio::select! {
            () = recv_or_pending(term.as_mut()) => {}
            () = recv_or_pending(int.as_mut()) => {}
        }
    }
}

async fn recv_or_pending(s: Option<&mut tokio::signal::unix::Signal>) {
    match s {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending().await,
    }
}

/// The `Host` values accepted for a bound address and port (IPv6 in brackets).
fn host_with_port(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
        IpAddr::V4(v4) => format!("{v4}:{port}"),
    }
}

/// Every IPv4 the machine has (for the certificate of a wildcard bind;
/// `tls::sans_for` keeps the non-loopback ones).
fn machine_ips() -> Vec<IpAddr> {
    net::list_ifaces()
        .into_iter()
        .map(|(_, ip)| IpAddr::V4(ip))
        .collect()
}

fn serve(a: ServeArgs) -> Result<()> {
    // --iface: every IPv4 address of the interface, one listener each
    let hosts: Vec<String> = match &a.iface {
        Some(iface) => net::wait_iface_ipv4s(iface, IFACE_WAIT)?
            .iter()
            .map(ToString::to_string)
            .collect(),
        None => vec![a.host.clone()],
    };
    let cwd = std::env::current_dir().context("current directory")?;
    let root = abspath(&a.root, &cwd);
    let root_str = clean_name(root.as_os_str());
    let check_host = hosts
        .iter()
        .all(|h| matches!(h.as_str(), "127.0.0.1" | "localhost" | "::1"));

    let user = real_user();
    let paths = paths(&user);
    if paths.owner.is_some() {
        drop_supplementary_groups()?;
    }
    let token = load_or_create_token(&paths, a.new_token)
        .with_context(|| format!("token {}", paths.token.display()))?;
    let stale = drop_stale_index(&paths, &root_str)?;

    raise_nofile_limit();
    init_rayon();
    let scanner = Scanner::new(root.clone(), paths.clone());
    if stale || a.rescan {
        scanner.start();
    }
    if a.rescan_every > 0.0 {
        periodic_rescan(Arc::clone(&scanner), a.rescan_every);
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let res = rt.block_on(async move {
        let mut ips: Vec<IpAddr> = Vec::new();
        for host in &hosts {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), a.port))
                .await
                .with_context(|| format!("resolve {host}"))?
                .collect();
            let addr =
                pick_bind_addr(&addrs).with_context(|| format!("resolve {host}: no address"))?;
            if !ips.contains(&addr.ip()) {
                ips.push(addr.ip());
            }
        }
        let listeners = net::bind_all(&ips, a.port).await?;
        let port = listeners[0].local_addr()?.port();
        let tls = if a.tls.enabled(&ips) {
            let hostname = nix::unistd::gethostname()
                .ok()
                .and_then(|h| h.into_string().ok());
            let sans = tls::sans_for(&ips, &machine_ips(), hostname.as_deref());
            let (loaded, _) = tls::load_or_create(&paths, &sans, hostname.as_deref())
                .context("TLS certificate")?;
            Some(loaded)
        } else {
            None
        };
        let scheme = if tls.is_some() { "https" } else { "http" };
        let mut allowed_hosts: HashSet<String> = ["127.0.0.1", "localhost", "[::1]"]
            .iter()
            .map(|h| format!("{h}:{port}"))
            .collect();
        allowed_hosts.extend(ips.iter().map(|ip| host_with_port(*ip, port)));
        let stop_signal = shutdown_signal();
        let is_root = nix::unistd::geteuid().is_root();
        say(&format!(
            "spacehound  root={root_str}  user={}{}",
            user.name,
            if is_root { " (root via sudo)" } else { "" }
        ));
        for host in &hosts {
            say(&format!(
                "Open:  {scheme}://{}:{port}/?t={token}",
                shown_host(host)
            ));
        }
        if let Some(t) = &tls {
            say(&format!("CA certificate SHA-256: {}", t.fingerprint()));
        }
        for ip in tls.iter().flat_map(|t| &t.outside) {
            say(&format!(
                "WARNING: {ip} is not a private/local address: the spacehound CA cannot certify it, so browsers will reject HTTPS on {ip}."
            ));
        }
        for host in hosts
            .iter()
            .filter(|h| !matches!(h.as_str(), "127.0.0.1" | "localhost" | "::1"))
        {
            let how = if tls.is_some() {
                "HTTPS, local CA certificate"
            } else {
                "plain HTTP"
            };
            say(&format!(
                "WARNING: listening on {host} ({how}). Anyone with the token can delete files."
            ));
        }
        let addrs = net::list_addrs();
        let mut vpns: Vec<String> = Vec::new();
        for ip in &ips {
            for i in vpn_ifaces(a.iface.as_deref(), *ip, &addrs) {
                if !vpns.contains(&i) {
                    vpns.push(i);
                }
            }
        }
        for iface in vpns {
            say(&format!(
                "WARNING: {iface} looks like a VPN/tunnel interface: spacehound is exposed on it."
            ));
        }
        let config = tls.as_ref().map(|t| Arc::clone(&t.config));
        let state = Arc::new(AppState {
            token,
            root,
            user,
            paths,
            scanner,
            opener: Opener::detect(a.file_manager),
            cleanup: Cleanup::default(),
            tls_cert: tls.map(|t| t.ca_pem.into_bytes()),
            check_host,
            allowed_hosts,
        });
        let app = router(Arc::clone(&state));
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            stop_signal.await;
            let _ = stop_tx.send(true);
        });
        let mut servers = tokio::task::JoinSet::new();
        for l in listeners {
            let (app, mut stop) = (app.clone(), stop_rx.clone());
            let stopped = async move {
                let _ = stop.wait_for(|s| *s).await;
            };
            match &config {
                Some(c) => {
                    let l = tls::TlsListener::new(l, Arc::clone(c))?;
                    servers.spawn(async move {
                        axum::serve(l, app).with_graceful_shutdown(stopped).await
                    });
                }
                None => {
                    servers.spawn(async move {
                        axum::serve(l, app).with_graceful_shutdown(stopped).await
                    });
                }
            }
        }
        let drain = async {
            while let Some(r) = servers.join_next().await {
                r.context("server")?.context("server")?;
            }
            anyhow::Ok(())
        };
        // After a stop signal, in-flight requests (a zip download, a cleanup
        // command) get SHUTDOWN_GRACE; then a running cleanup command is killed.
        let mut stop = stop_rx.clone();
        let deadline = async move {
            let _ = stop.wait_for(|s| *s).await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        };
        let r = tokio::select! {
            r = drain => r,
            () = deadline => Ok(()),
        };
        // whichever way the servers ended, no cleanup command outlives them
        state.cleanup.kill_running();
        r
    });
    // Blocking work still running (a zip being written) must not hold the exit.
    rt.shutdown_timeout(Duration::from_secs(2));
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addrs() -> Vec<(String, Option<IpAddr>)> {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        vec![
            ("lo".into(), ip("127.0.0.1")),
            ("eth0".into(), ip("192.168.1.5")),
            ("tun0".into(), None),
            ("tun0".into(), ip("10.8.0.2")),
            ("wg0".into(), None),
            ("wg0".into(), ip("fd00::2")),
        ]
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn vpn_ifaces_by_flag() {
        assert_eq!(vpn_ifaces(Some("tun0"), ip("10.8.0.2"), &addrs()), ["tun0"]);
        assert_eq!(vpn_ifaces(Some("wg1"), ip("10.9.0.1"), &[]), ["wg1"]);
        assert!(vpn_ifaces(Some("eth0"), ip("192.168.1.5"), &addrs()).is_empty());
    }

    #[test]
    fn vpn_ifaces_by_bound_ip() {
        assert_eq!(vpn_ifaces(None, ip("10.8.0.2"), &addrs()), ["tun0"]);
        assert_eq!(vpn_ifaces(None, ip("fd00::2"), &addrs()), ["wg0"]);
        assert!(vpn_ifaces(None, ip("192.168.1.5"), &addrs()).is_empty());
        assert!(vpn_ifaces(None, ip("127.0.0.1"), &addrs()).is_empty());
    }

    #[test]
    fn vpn_ifaces_wildcard_lists_every_vpn() {
        assert_eq!(vpn_ifaces(None, ip("0.0.0.0"), &addrs()), ["tun0", "wg0"]);
        assert_eq!(vpn_ifaces(None, ip("::"), &addrs()), ["tun0", "wg0"]);
        let plain = &addrs()[..2];
        assert!(vpn_ifaces(None, ip("0.0.0.0"), plain).is_empty());
    }

    #[test]
    fn pick_bind_addr_prefers_ipv4() {
        let v6: SocketAddr = "[::1]:80".parse().unwrap();
        let v4: SocketAddr = "127.0.0.1:80".parse().unwrap();
        assert_eq!(pick_bind_addr(&[v6, v4]), Some(v4));
        assert_eq!(pick_bind_addr(&[v6]), Some(v6));
        assert_eq!(pick_bind_addr(&[]), None);
    }

    #[test]
    fn nofile_target_clamps_infinity() {
        use nix::sys::resource::RLIM_INFINITY;
        assert_eq!(nofile_target(4096, Some(1 << 20)), 4096);
        assert_eq!(nofile_target(RLIM_INFINITY, Some(524288)), 524288);
        assert_eq!(nofile_target(RLIM_INFINITY, None), 1 << 20);
    }

    #[test]
    fn shown_host_cases() {
        assert_eq!(shown_host("0.0.0.0"), "127.0.0.1");
        assert_eq!(shown_host("::"), "127.0.0.1");
        assert_eq!(shown_host("::1"), "[::1]");
        assert_eq!(shown_host("localhost"), "localhost");
        assert_eq!(shown_host("192.168.1.5"), "192.168.1.5");
    }
}
