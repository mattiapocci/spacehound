//! Built-in HTTPS: a self-signed certificate kept in the data directory and a
//! TLS listener for `axum::serve`.
//!
//! Browsers only expose some APIs (the "save as" file picker used by
//! "zip to…") in a secure context: plain HTTP on a LAN address is not one.

use crate::env::{prepare_data_dir, Paths};
use anyhow::{Context, Result};
use nix::fcntl::OFlag;
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

pub const CERT_FILE: &str = "tls-cert.pem";
pub const KEY_FILE: &str = "tls-key.pem";
/// Validity of a generated certificate (self-signed, pinned by the user).
const VALID_DAYS: i64 = 20 * 365;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// `--tls`: `auto` is HTTPS unless every listen address is loopback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TlsMode {
    Auto,
    On,
    Off,
}

impl TlsMode {
    pub fn enabled(self, bound: &[IpAddr]) -> bool {
        match self {
            TlsMode::On => true,
            TlsMode::Off => false,
            TlsMode::Auto => bound.iter().any(|ip| !ip.is_loopback()),
        }
    }
}

/// Names the certificate must cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sans {
    pub ips: Vec<IpAddr>,
    pub dns: Vec<String>,
}

fn valid_dns(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
}

/// SANs for the bound addresses: each bound IP (an unspecified address
/// stands for every address in `machine_ips`), 127.0.0.1, `localhost` and
/// the hostname.
pub fn sans_for(bound: &[IpAddr], machine_ips: &[IpAddr], hostname: Option<&str>) -> Sans {
    let mut ips: Vec<IpAddr> = Vec::new();
    let mut add = |ip: IpAddr| {
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    };
    for ip in bound {
        if ip.is_unspecified() {
            machine_ips.iter().copied().for_each(&mut add);
        } else {
            add(*ip);
        }
    }
    add(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let mut dns = vec!["localhost".to_string()];
    if let Some(h) = hostname.map(str::to_ascii_lowercase) {
        if valid_dns(&h) && !dns.contains(&h) {
            dns.push(h);
        }
    }
    Sans { ips, dns }
}

/// A new self-signed certificate (PEM) and its private key (PEM).
pub fn generate(sans: &Sans) -> Result<(String, String)> {
    use rcgen::{
        CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair,
        KeyUsagePurpose, SanType, SerialNumber,
    };
    let mut p = CertificateParams::new(sans.dns.clone())?;
    p.subject_alt_names
        .extend(sans.ips.iter().map(|ip| SanType::IpAddress(*ip)));
    let mut dn = DistinguishedName::new();
    let host = sans.dns.get(1).map_or("localhost", String::as_str);
    dn.push(DnType::CommonName, format!("spacehound ({host})"));
    dn.push(DnType::OrganizationName, "spacehound self-signed");
    p.distinguished_name = dn;
    let now = time::OffsetDateTime::now_utc();
    p.not_before = now - time::Duration::days(1);
    p.not_after = now + time::Duration::days(VALID_DAYS);
    // A fresh serial each time: Firefox rejects two certificates with the same issuer and serial.
    let mut serial = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut serial);
    serial[0] &= 0x7f;
    p.serial_number = Some(SerialNumber::from_slice(&serial));
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = KeyPair::generate()?;
    let cert = p.self_signed(&key)?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// True when the certificate is valid for every name in `sans`.
pub fn covers(cert_der: &[u8], sans: &Sans) -> bool {
    let der = CertificateDer::from(cert_der);
    let Ok(ee) = webpki::EndEntityCert::try_from(&der) else {
        return false;
    };
    let ips_ok = sans.ips.iter().all(|ip| {
        ee.verify_is_valid_for_subject_name(&ServerName::from(*ip))
            .is_ok()
    });
    let dns_ok = sans.dns.iter().all(|d| {
        ServerName::try_from(d.as_str())
            .is_ok_and(|n| ee.verify_is_valid_for_subject_name(&n).is_ok())
    });
    ips_ok && dns_ok
}

/// SHA-256 of the DER certificate, as `AB:CD:...`.
pub fn fingerprint(cert_der: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, cert_der)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The first certificate of a PEM text, as DER.
pub fn pem_to_der(pem: &[u8]) -> Option<Vec<u8>> {
    CertificateDer::pem_slice_iter(pem)
        .next()?
        .ok()
        .map(|c| c.as_ref().to_vec())
}

/// The certificate in use.
#[derive(Clone)]
pub struct Loaded {
    pub cert_pem: String,
    pub cert_der: Vec<u8>,
    pub config: Arc<ServerConfig>,
}

impl Loaded {
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.cert_der)
    }
}

pub fn server_config(cert_pem: &str, key_pem: &str) -> Result<Arc<ServerConfig>> {
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(cert_pem.as_bytes()).collect::<Result<_, _>>()?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())?;
    // ring, not aws-lc-rs (cmake/clang, harder musl cross builds); rustls 0.23.48
    // deprecates it only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut c = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(c))
}

pub fn cert_path(p: &Paths) -> PathBuf {
    p.data_dir.join(CERT_FILE)
}

fn read_nofollow(path: &Path) -> io::Result<String> {
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(path)?;
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok(s)
}

fn write_nofollow(path: &Path, data: &str, mode: u32) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(path)?;
    f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    f.write_all(data.as_bytes())
}

/// The certificate in the data directory if it is usable and covers `sans`,
/// else a new one (key 0600, cert 0644). In root mode every file operation
/// runs with the user's filesystem identity, like the token. Returns
/// whether a new certificate was made.
pub fn load_or_create(p: &Paths, sans: &Sans) -> Result<(Loaded, bool)> {
    prepare_data_dir(p).with_context(|| p.data_dir.display().to_string())?;
    let _fs = p.as_owner();
    let (cp, kp) = (p.data_dir.join(CERT_FILE), p.data_dir.join(KEY_FILE));
    if let (Ok(c), Ok(k)) = (read_nofollow(&cp), read_nofollow(&kp)) {
        if let (Some(der), Ok(config)) = (pem_to_der(c.as_bytes()), server_config(&c, &k)) {
            if covers(&der, sans) {
                let l = Loaded {
                    cert_pem: c,
                    cert_der: der,
                    config,
                };
                return Ok((l, false));
            }
        }
    }
    let (c, k) = generate(sans)?;
    write_nofollow(&kp, &k, 0o600).with_context(|| kp.display().to_string())?;
    write_nofollow(&cp, &c, 0o644).with_context(|| cp.display().to_string())?;
    let der = pem_to_der(c.as_bytes()).context("generated certificate")?;
    let config = server_config(&c, &k)?;
    Ok((
        Loaded {
            cert_pem: c,
            cert_der: der,
            config,
        },
        true,
    ))
}

/// Fingerprint of the certificate stored in a data directory, if any.
pub fn stored_fingerprint(data_dir: &Path) -> Option<String> {
    let pem = std::fs::read(data_dir.join(CERT_FILE)).ok()?;
    pem_to_der(&pem).map(|d| fingerprint(&d))
}

/// A TLS listener for `axum::serve`: handshakes run in their own tasks so a
/// slow client never blocks the others. A plain-HTTP request gets a redirect
/// to the same path over https on this listener's address.
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local: SocketAddr,
}

impl TlsListener {
    pub fn new(tcp: TcpListener, config: Arc<ServerConfig>) -> io::Result<Self> {
        let local = tcp.local_addr()?;
        let (tx, rx) = mpsc::channel(64);
        let acceptor = TlsAcceptor::from(config);
        tokio::spawn(async move {
            loop {
                let (sock, addr) = tokio::select! {
                    r = tcp.accept() => match r {
                        Ok(x) => x,
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                    },
                    () = tx.closed() => return,
                };
                let (acceptor, tx) = (acceptor.clone(), tx.clone());
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                        let mut first = [0u8; 1];
                        match sock.peek(&mut first).await {
                            Ok(1) if first[0] == 0x16 => {}
                            Ok(1) => return redirect_plain(sock).await,
                            _ => return,
                        }
                        if let Ok(s) = acceptor.accept(sock).await {
                            let _ = tx.send((s, addr)).await;
                        }
                    })
                    .await;
                });
            }
        });
        Ok(TlsListener { rx, local })
    }
}

/// `Location` for a plain-HTTP request head received on `local`.
pub fn https_location(head: &str, local: SocketAddr) -> Option<String> {
    let target = head.lines().next()?.split(' ').nth(1)?;
    if !target.starts_with('/') || target.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let host = match local.ip() {
        IpAddr::V6(v6) => format!("[{v6}]"),
        IpAddr::V4(v4) => v4.to_string(),
    };
    Some(format!("https://{host}:{}{target}", local.port()))
}

async fn redirect_plain(mut sock: TcpStream) {
    let Ok(local) = sock.local_addr() else { return };
    let mut buf = vec![0u8; 8192];
    let mut n = 0;
    while n < buf.len() {
        match sock.read(&mut buf[n..]).await {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..n]);
    let resp = match https_location(&head, local) {
        Some(loc) => format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
        None => "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
    };
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(x) => x,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn mode_auto_is_https_off_loopback() {
        assert!(!TlsMode::Auto.enabled(&[ip("127.0.0.1")]));
        assert!(!TlsMode::Auto.enabled(&[ip("::1")]));
        assert!(TlsMode::Auto.enabled(&[ip("192.168.1.5")]));
        assert!(TlsMode::Auto.enabled(&[ip("127.0.0.1"), ip("10.0.0.1")]));
        assert!(TlsMode::Auto.enabled(&[ip("0.0.0.0")]));
        assert!(TlsMode::On.enabled(&[ip("127.0.0.1")]));
        assert!(!TlsMode::Off.enabled(&[ip("192.168.1.5")]));
    }

    #[test]
    fn sans_cover_bound_and_local_names() {
        let s = sans_for(&[ip("192.168.1.5"), ip("192.168.1.6")], &[], Some("Kali"));
        assert_eq!(
            s.ips,
            [ip("192.168.1.5"), ip("192.168.1.6"), ip("127.0.0.1")]
        );
        assert_eq!(s.dns, ["localhost", "kali"]);
        let s = sans_for(
            &[ip("0.0.0.0")],
            &[ip("127.0.0.1"), ip("10.0.0.2")],
            Some("bad_name"),
        );
        assert_eq!(s.ips, [ip("127.0.0.1"), ip("10.0.0.2")]);
        assert_eq!(s.dns, ["localhost"]);
    }

    #[test]
    fn generated_cert_covers_its_sans_only() {
        let s = sans_for(&[ip("192.168.1.5")], &[], Some("kali"));
        let (c, k) = generate(&s).unwrap();
        assert!(c.starts_with("-----BEGIN CERTIFICATE-----"));
        server_config(&c, &k).unwrap();
        let der = pem_to_der(c.as_bytes()).unwrap();
        assert!(covers(&der, &s));
        let more = sans_for(&[ip("192.168.1.5"), ip("192.168.1.9")], &[], Some("kali"));
        assert!(!covers(&der, &more));
        let renamed = sans_for(&[ip("192.168.1.5")], &[], Some("other"));
        assert!(!covers(&der, &renamed));
        assert!(!covers(b"junk", &s));
        let fp = fingerprint(&der);
        assert_eq!(fp.len(), 32 * 3 - 1);
        assert!(fp.bytes().all(|b| b == b':' || b.is_ascii_hexdigit()));
        // a new one each time (fresh key and serial)
        let (c2, _) = generate(&s).unwrap();
        assert_ne!(fingerprint(&pem_to_der(c2.as_bytes()).unwrap()), fp);
    }

    #[test]
    fn location_for_plain_requests() {
        let l: SocketAddr = "192.168.1.5:8765".parse().unwrap();
        assert_eq!(
            https_location("GET /?t=abc HTTP/1.1\r\nHost: evil\r\n\r\n", l).as_deref(),
            Some("https://192.168.1.5:8765/?t=abc")
        );
        assert_eq!(https_location("GET http://evil/ HTTP/1.1\r\n", l), None);
        assert_eq!(https_location("", l), None);
        let l6: SocketAddr = "[fd00::1]:9".parse().unwrap();
        assert_eq!(
            https_location("GET / HTTP/1.1", l6).as_deref(),
            Some("https://[fd00::1]:9/")
        );
    }

    fn paths(dir: &Path) -> Paths {
        Paths {
            data_dir: dir.join("data"),
            db: dir.join("data/index.db"),
            db_tmp: dir.join("data/index.db.new"),
            token: dir.join("data/token"),
            log: dir.join("data/server.log"),
            owner: None,
        }
    }

    #[test]
    fn files_reused_regenerated_and_private() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        let s = sans_for(&[ip("127.0.0.1")], &[], None);
        let (a, new) = load_or_create(&p, &s).unwrap();
        assert!(new);
        let mode = |f: &str| {
            std::fs::metadata(p.data_dir.join(f))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(KEY_FILE), 0o600);
        assert_eq!(mode(CERT_FILE), 0o644);
        assert_eq!(stored_fingerprint(&p.data_dir), Some(a.fingerprint()));
        let (b, new) = load_or_create(&p, &s).unwrap();
        assert!(!new);
        assert_eq!(a.cert_der, b.cert_der);
        // a new address is not covered: regenerate
        let s2 = sans_for(&[ip("127.0.0.1"), ip("127.0.0.2")], &[], None);
        let (c, new) = load_or_create(&p, &s2).unwrap();
        assert!(new);
        assert_ne!(c.cert_der, a.cert_der);
        // unreadable / broken files: regenerate
        std::fs::write(p.data_dir.join(KEY_FILE), "junk").unwrap();
        assert!(load_or_create(&p, &s2).unwrap().1);
        // a loose key file is tightened
        std::fs::set_permissions(
            p.data_dir.join(KEY_FILE),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        std::fs::write(p.data_dir.join(CERT_FILE), "junk").unwrap();
        load_or_create(&p, &s2).unwrap();
        assert_eq!(mode(KEY_FILE), 0o600);
        // never follows a symlink
        std::fs::remove_file(p.data_dir.join(KEY_FILE)).unwrap();
        let target = d.path().join("elsewhere");
        std::os::unix::fs::symlink(&target, p.data_dir.join(KEY_FILE)).unwrap();
        assert!(load_or_create(&p, &s2).is_err());
        assert!(!target.exists());
    }
}
