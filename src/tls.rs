//! Built-in HTTPS: a local CA and a server certificate signed by it, kept in
//! the data directory, and a TLS listener for `axum::serve`.
//!
//! The CA is made once and stays the same (the user imports it as trusted and
//! checks its fingerprint); the server certificate is re-issued silently
//! whenever it does not cover the listen addresses or nears its expiry.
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

/// The local CA (served at `/spacehound.crt`) and its key (never served).
pub const CA_FILE: &str = "tls-ca.pem";
pub const CA_KEY_FILE: &str = "tls-ca-key.pem";
/// The server certificate (signed by the CA) and its key.
pub const CERT_FILE: &str = "tls-cert.pem";
pub const KEY_FILE: &str = "tls-key.pem";
const CA_VALID_DAYS: i64 = 20 * 365;
/// Server certificates: within the 825 days some platforms accept, re-issued
/// when fewer than `RENEW_DAYS` are left.
const LEAF_VALID_DAYS: i64 = 800;
const RENEW_DAYS: u64 = 30;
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
/// stands for every non-loopback IPv4 in `machine_ips`: no IPv6 temporary
/// addresses), 127.0.0.1, `localhost` and the hostname (see [`host_names`]).
pub fn sans_for(bound: &[IpAddr], machine_ips: &[IpAddr], hostname: Option<&str>) -> Sans {
    let mut ips: Vec<IpAddr> = Vec::new();
    let mut add = |ip: IpAddr| {
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    };
    for ip in bound {
        if ip.is_unspecified() {
            machine_ips
                .iter()
                .filter(|m| m.is_ipv4() && !m.is_loopback())
                .copied()
                .for_each(&mut add);
        } else {
            add(*ip);
        }
    }
    add(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let dns = permitted_dns(hostname);
    Sans { ips, dns }
}

fn random_serial() -> rcgen::SerialNumber {
    // A fresh serial each time: Firefox rejects two certificates with the same issuer and serial.
    let mut serial = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut serial);
    serial[0] &= 0x7f;
    rcgen::SerialNumber::from_slice(&serial)
}

fn validity(p: &mut rcgen::CertificateParams, days: i64) {
    let now = time::OffsetDateTime::now_utc();
    p.not_before = now - time::Duration::days(1);
    p.not_after = now + time::Duration::days(days);
}

/// Address ranges the local CA may certify (its critical nameConstraints):
/// private, loopback, link-local and CGNAT. The CA is imported as a trusted
/// root and its key is a user-owned file: if it leaked, it could not be used
/// to impersonate public websites.
pub const PERMITTED_NETS: [(&str, u8); 9] = [
    ("10.0.0.0", 8),
    ("172.16.0.0", 12),
    ("192.168.0.0", 16),
    ("127.0.0.0", 8),
    ("169.254.0.0", 16),
    ("100.64.0.0", 10),
    ("::1", 128),
    ("fc00::", 7),
    ("fe80::", 10),
];

fn in_net(ip: IpAddr, net: IpAddr, bits: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let m = u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0);
            u32::from(a) & m == u32::from(n) & m
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let m = u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0);
            u128::from(a) & m == u128::from(n) & m
        }
        _ => false,
    }
}

/// True when the local CA may certify `ip` (see [`PERMITTED_NETS`]).
pub fn permitted_ip(ip: IpAddr) -> bool {
    PERMITTED_NETS
        .iter()
        .any(|(n, b)| n.parse::<IpAddr>().is_ok_and(|net| in_net(ip, net, *b)))
}

/// The CA's permitted DNS names: `localhost`, the hostname and `<hostname>.local`.
/// The hostname as DNS names: itself only when it is a dotted name (a dNSName
/// constraint covers every subdomain, and a single label such as `dev` or
/// `app` can be a public TLD), and `<first label>.local`.
fn host_names(hostname: Option<&str>) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    if let Some(h) = hostname
        .map(str::to_ascii_lowercase)
        .filter(|h| valid_dns(h) && h != "localhost")
    {
        let short = h.split('.').next().unwrap_or(&h).to_string();
        if h.contains('.') {
            v.push(h.clone());
        }
        let local = format!("{short}.local");
        if !v.contains(&local) {
            v.push(local);
        }
    }
    v
}

/// The CA's permitted DNS names: `localhost` and [`host_names`].
fn permitted_dns(hostname: Option<&str>) -> Vec<String> {
    let mut v = vec!["localhost".to_string()];
    v.extend(host_names(hostname));
    v
}

fn name_constraints(hostname: Option<&str>) -> rcgen::NameConstraints {
    use rcgen::{CidrSubnet, GeneralSubtree};
    let mut permitted: Vec<GeneralSubtree> = PERMITTED_NETS
        .iter()
        .filter_map(|(n, b)| n.parse::<IpAddr>().ok().map(|ip| (ip, *b)))
        .map(|(ip, b)| GeneralSubtree::IpAddress(CidrSubnet::from_addr_prefix(ip, b)))
        .collect();
    permitted.extend(
        permitted_dns(hostname)
            .into_iter()
            .map(GeneralSubtree::DnsName),
    );
    rcgen::NameConstraints {
        permitted_subtrees: permitted,
        excluded_subtrees: vec![],
    }
}

/// True when the CA certificate carries nameConstraints with permitted subtrees.
pub fn ca_is_constrained(ca_pem: &str) -> bool {
    rcgen::CertificateParams::from_ca_cert_pem(ca_pem).is_ok_and(|p| {
        p.name_constraints
            .is_some_and(|n| !n.permitted_subtrees.is_empty())
    })
}

/// The DNS names a stored CA permits.
fn ca_dns_names(ca_pem: &str) -> Vec<String> {
    rcgen::CertificateParams::from_ca_cert_pem(ca_pem)
        .ok()
        .and_then(|p| p.name_constraints)
        .map(|n| {
            n.permitted_subtrees
                .into_iter()
                .filter_map(|t| match t {
                    rcgen::GeneralSubtree::DnsName(d) => Some(d),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `sans` without what the CA may not certify (every name in a certificate
/// must satisfy the CA's constraints, or the whole certificate is rejected),
/// and the left-out addresses.
pub fn constrained_sans(sans: &Sans, ca_dns: &[String]) -> (Sans, Vec<IpAddr>) {
    let (ips, outside): (Vec<IpAddr>, Vec<IpAddr>) =
        sans.ips.iter().partition(|ip| permitted_ip(**ip));
    let dns = sans
        .dns
        .iter()
        .filter(|d| {
            ca_dns
                .iter()
                .any(|c| *d == c || d.ends_with(&format!(".{c}")))
        })
        .cloned()
        .collect();
    (Sans { ips, dns }, outside)
}

/// A new local CA: certificate (PEM) and private key (PEM).
pub fn generate_ca(hostname: Option<&str>) -> Result<(String, String)> {
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair,
        KeyUsagePurpose,
    };
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    let host = hostname.filter(|h| valid_dns(h)).unwrap_or("localhost");
    dn.push(DnType::CommonName, format!("spacehound local CA ({host})"));
    dn.push(DnType::OrganizationName, "spacehound");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.name_constraints = Some(name_constraints(hostname));
    p.serial_number = Some(random_serial());
    validity(&mut p, CA_VALID_DAYS);
    let key = KeyPair::generate()?;
    let cert = p.self_signed(&key)?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// A new server certificate for `sans` signed by the CA: (cert PEM, key PEM).
pub fn issue_leaf(sans: &Sans, ca_pem: &str, ca_key_pem: &str) -> Result<(String, String)> {
    use rcgen::{
        CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair,
        KeyUsagePurpose, SanType,
    };
    let ca_key = KeyPair::from_pem(ca_key_pem)?;
    // Only the CA's name, key identifier and usages are taken from this re-made
    // copy: what the signature and the chain need.
    let ca = CertificateParams::from_ca_cert_pem(ca_pem)?.self_signed(&ca_key)?;
    let mut p = CertificateParams::new(sans.dns.clone())?;
    p.subject_alt_names
        .extend(sans.ips.iter().map(|ip| SanType::IpAddress(*ip)));
    let mut dn = DistinguishedName::new();
    let host = sans.dns.get(1).map_or("localhost", String::as_str);
    dn.push(DnType::CommonName, format!("spacehound ({host})"));
    p.distinguished_name = dn;
    p.serial_number = Some(random_serial());
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.use_authority_key_identifier_extension = true;
    validity(&mut p, LEAF_VALID_DAYS);
    let key = KeyPair::generate()?;
    let cert = p.signed_by(&key, &ca, &ca_key)?;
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

/// True when `leaf_der` chains to `ca_der` as a server certificate, now and
/// `RENEW_DAYS` from now.
pub fn signed_by_ca(leaf_der: &[u8], ca_der: &[u8]) -> bool {
    let ca = CertificateDer::from(ca_der);
    let Ok(anchor) = webpki::anchor_from_trusted_cert(&ca) else {
        return false;
    };
    let leaf = CertificateDer::from(leaf_der);
    let Ok(ee) = webpki::EndEntityCert::try_from(&leaf) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let later = now + Duration::from_secs(RENEW_DAYS * 86400);
    [now, later].iter().all(|t| {
        ee.verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            std::slice::from_ref(&anchor),
            &[],
            rustls_pki_types::UnixTime::since_unix_epoch(*t),
            webpki::KeyUsage::server_auth(),
            None,
            None,
        )
        .is_ok()
    })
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

/// The certificates in use.
#[derive(Clone)]
pub struct Loaded {
    /// The local CA: what the user imports, and whose fingerprint is shown.
    pub ca_pem: String,
    pub ca_der: Vec<u8>,
    pub leaf_der: Vec<u8>,
    pub config: Arc<ServerConfig>,
    /// Listen addresses outside the CA's name constraints (public IPs): left
    /// out of the server certificate, so browsers reject HTTPS on them.
    pub outside: Vec<IpAddr>,
}

impl Loaded {
    /// Fingerprint of the CA (stable across server certificate re-issues).
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.ca_der)
    }
}

/// Server config presenting `leaf_pem` and the CA (the chain).
pub fn server_config(leaf_pem: &str, key_pem: &str, ca_pem: &str) -> Result<Arc<ServerConfig>> {
    let mut certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(leaf_pem.as_bytes()).collect::<Result<_, _>>()?;
    certs.extend(CertificateDer::pem_slice_iter(ca_pem.as_bytes()).collect::<Result<Vec<_>, _>>()?);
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

pub fn ca_path(p: &Paths) -> PathBuf {
    p.data_dir.join(CA_FILE)
}

fn open_nofollow(path: &Path) -> io::Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(path)
}

fn read_nofollow(path: &Path) -> io::Result<String> {
    let mut s = String::new();
    open_nofollow(path)?.read_to_string(&mut s)?;
    Ok(s)
}

/// A private key file: read it and make sure it is 0600 (fchmod on the open
/// handle, never through the path).
fn read_key(path: &Path) -> io::Result<String> {
    let mut f = open_nofollow(path)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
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

/// Certificate first, then key: a crash in between leaves a pair whose key
/// does not match, which the next start detects and replaces.
fn write_pair(dir: &Path, cert: (&str, &str), key: (&str, &str)) -> Result<()> {
    let (kp, cp) = (dir.join(key.0), dir.join(cert.0));
    write_nofollow(&cp, cert.1, 0o644).with_context(|| cp.display().to_string())?;
    write_nofollow(&kp, key.1, 0o600).with_context(|| kp.display().to_string())?;
    Ok(())
}

/// Contents of a DER SEQUENCE (without its tag and length).
fn der_contents(der: &[u8]) -> Option<&[u8]> {
    let (&tag, rest) = der.split_first()?;
    let (&len0, rest) = rest.split_first()?;
    if tag != 0x30 {
        return None;
    }
    let (len, rest) = if len0 < 0x80 {
        (usize::from(len0), rest)
    } else {
        let n = usize::from(len0 & 0x7f);
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        let len = rest[..n]
            .iter()
            .fold(0usize, |a, b| (a << 8) | usize::from(*b));
        (len, &rest[n..])
    };
    (rest.len() == len).then_some(rest)
}

/// True when `key` is the private key of the certificate `cert_der` (same SPKI).
fn key_matches(cert_der: &[u8], key: &rcgen::KeyPair) -> bool {
    let cert = CertificateDer::from(cert_der);
    let Ok(anchor) = webpki::anchor_from_trusted_cert(&cert) else {
        return false;
    };
    let spki = key.public_key_der();
    der_contents(&spki).is_some_and(|c| c == anchor.subject_public_key_info.as_ref())
}

/// A usable CA pair: the certificate parses as a CA and the key loads.
fn usable_ca(ca: &str, key: &str) -> Option<Vec<u8>> {
    let params = rcgen::CertificateParams::from_ca_cert_pem(ca).ok()?;
    if !matches!(params.is_ca, rcgen::IsCa::Ca(_)) {
        return None;
    }
    // a 1.1-dev CA without nameConstraints, or one permitting a bare
    // single-label name, is replaced (once)
    if !ca_is_constrained(ca)
        || ca_dns_names(ca)
            .iter()
            .any(|d| d != "localhost" && !d.contains('.'))
    {
        return None;
    }
    let key = rcgen::KeyPair::from_pem(key).ok()?;
    let der = pem_to_der(ca.as_bytes())?;
    key_matches(&der, &key).then_some(der)
}

/// The CA and server certificate in the data directory, made or re-issued as
/// needed: the CA when missing or unusable (a 1.1-dev directory has none),
/// the server certificate when it does not chain to the CA, does not cover
/// `sans`, or expires within `RENEW_DAYS`. Keys are 0600, certificates 0644;
/// in root mode every file operation runs with the user's filesystem
/// identity, like the token, and no file is followed through a symlink.
/// Returns whether the server certificate was (re-)issued.
pub fn load_or_create(p: &Paths, sans: &Sans, hostname: Option<&str>) -> Result<(Loaded, bool)> {
    prepare_data_dir(p).with_context(|| p.data_dir.display().to_string())?;
    let _fs = p.as_owner();
    let d = &p.data_dir;
    let ca_pair = match (
        read_nofollow(&d.join(CA_FILE)),
        read_key(&d.join(CA_KEY_FILE)),
    ) {
        (Ok(c), Ok(k)) => usable_ca(&c, &k).map(|der| (c, k, der)),
        _ => None,
    };
    let (ca, ca_key, ca_der) = match ca_pair {
        Some(x) => x,
        None => {
            let (c, k) = generate_ca(hostname)?;
            write_pair(d, (CA_FILE, &c), (CA_KEY_FILE, &k))?;
            let der = pem_to_der(c.as_bytes()).context("generated CA")?;
            (c, k, der)
        }
    };
    let (sans, outside) = constrained_sans(sans, &ca_dns_names(&ca));
    let sans = &sans;
    if let (Ok(c), Ok(k)) = (
        read_nofollow(&d.join(CERT_FILE)),
        read_key(&d.join(KEY_FILE)),
    ) {
        if let (Some(der), Ok(config)) = (pem_to_der(c.as_bytes()), server_config(&c, &k, &ca)) {
            if signed_by_ca(&der, &ca_der) && covers(&der, sans) {
                let l = Loaded {
                    ca_pem: ca,
                    ca_der,
                    leaf_der: der,
                    config,
                    outside,
                };
                return Ok((l, false));
            }
        }
    }
    let (c, k) = issue_leaf(sans, &ca, &ca_key)?;
    write_pair(d, (CERT_FILE, &c), (KEY_FILE, &k))?;
    let der = pem_to_der(c.as_bytes()).context("issued certificate")?;
    let config = server_config(&c, &k, &ca)?;
    Ok((
        Loaded {
            ca_pem: ca,
            ca_der,
            leaf_der: der,
            config,
            outside,
        },
        true,
    ))
}

/// Fingerprint of the local CA stored in a data directory, if any.
pub fn stored_fingerprint(data_dir: &Path) -> Option<String> {
    let mut pem = Vec::new();
    open_nofollow(&data_dir.join(CA_FILE))
        .ok()?
        .read_to_end(&mut pem)
        .ok()?;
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
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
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
        // a single-label hostname is only used as <name>.local
        assert_eq!(s.dns, ["localhost", "kali.local"]);
        let s = sans_for(&[ip("192.168.1.5")], &[], Some("Kali.LAN"));
        assert_eq!(s.dns, ["localhost", "kali.lan", "kali.local"]);
        // wildcard: non-loopback IPv4 only (no IPv6, no temporary addresses)
        let machine = [
            ip("127.0.0.1"),
            ip("10.0.0.2"),
            ip("::1"),
            ip("2001:db8::1234"),
            ip("fe80::1"),
            ip("172.17.0.1"),
        ];
        for any in ["0.0.0.0", "::"] {
            let s = sans_for(&[ip(any)], &machine, Some("bad_name"));
            assert_eq!(s.ips, [ip("10.0.0.2"), ip("172.17.0.1"), ip("127.0.0.1")]);
            assert_eq!(s.dns, ["localhost"]);
        }
    }

    #[test]
    fn ca_is_a_ca_and_leaf_verifies_against_it() {
        let (ca, ca_key) = generate_ca(Some("kali")).unwrap();
        let params = rcgen::CertificateParams::from_ca_cert_pem(&ca).unwrap();
        assert!(matches!(params.is_ca, rcgen::IsCa::Ca(_)));
        assert!(params
            .key_usages
            .contains(&rcgen::KeyUsagePurpose::KeyCertSign));
        assert!(params.key_usages.contains(&rcgen::KeyUsagePurpose::CrlSign));
        let s = sans_for(&[ip("192.168.1.5")], &[], Some("kali"));
        let (leaf, key) = issue_leaf(&s, &ca, &ca_key).unwrap();
        server_config(&leaf, &key, &ca).unwrap();
        let ca_der = pem_to_der(ca.as_bytes()).unwrap();
        let der = pem_to_der(leaf.as_bytes()).unwrap();
        assert!(signed_by_ca(&der, &ca_der));
        // rustls' own verifier, with the CA as the only root and the bound IP as name
        verify_with_rustls(&der, &ca_der, "192.168.1.5").unwrap();
        assert!(verify_with_rustls(&der, &ca_der, "192.168.1.9").is_err());
        // another CA does not do
        let (other, _) = generate_ca(None).unwrap();
        let other_der = pem_to_der(other.as_bytes()).unwrap();
        assert!(!signed_by_ca(&der, &other_der));
        assert!(verify_with_rustls(&der, &other_der, "192.168.1.5").is_err());
        // coverage
        assert!(covers(&der, &s));
        let more = sans_for(&[ip("192.168.1.5"), ip("192.168.1.9")], &[], Some("kali"));
        assert!(!covers(&der, &more));
        let renamed = sans_for(&[ip("192.168.1.5")], &[], Some("other"));
        assert!(!covers(&der, &renamed));
        assert!(!covers(b"junk", &s));
        let fp = fingerprint(&ca_der);
        assert_eq!(fp.len(), 32 * 3 - 1);
        assert!(fp.bytes().all(|b| b == b':' || b.is_ascii_hexdigit()));
    }

    fn verify_with_rustls(leaf: &[u8], ca: &[u8], name: &str) -> Result<(), rustls::Error> {
        use rustls::client::danger::ServerCertVerifier;
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(ca.to_vec())).unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let v =
            rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .unwrap();
        v.verify_server_cert(
            &CertificateDer::from(leaf.to_vec()),
            &[],
            &ServerName::try_from(name.to_string()).unwrap(),
            &[],
            rustls_pki_types::UnixTime::now(),
        )
        .map(drop)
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

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn ca_stable_leaf_reissued_files_private() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        let dir = p.data_dir.clone();
        let s = sans_for(&[ip("127.0.0.1")], &[], None);
        let (a, new) = load_or_create(&p, &s, Some("kali")).unwrap();
        assert!(new);
        assert_eq!(mode(&dir.join(KEY_FILE)), 0o600);
        assert_eq!(mode(&dir.join(CA_KEY_FILE)), 0o600);
        assert_eq!(mode(&dir.join(CERT_FILE)), 0o644);
        assert_eq!(mode(&dir.join(CA_FILE)), 0o644);
        assert_eq!(stored_fingerprint(&dir), Some(a.fingerprint()));
        assert_eq!(a.fingerprint(), fingerprint(&a.ca_der));
        // reused as is
        let (b, new) = load_or_create(&p, &s, Some("kali")).unwrap();
        assert!(!new);
        assert_eq!((&a.ca_der, &a.leaf_der), (&b.ca_der, &b.leaf_der));
        // a new address: only the server certificate is re-issued
        let s2 = sans_for(&[ip("127.0.0.1"), ip("127.0.0.2")], &[], None);
        let (c, new) = load_or_create(&p, &s2, Some("kali")).unwrap();
        assert!(new);
        assert_ne!(c.leaf_der, a.leaf_der);
        assert_eq!(c.ca_der, a.ca_der);
        assert_eq!(c.fingerprint(), a.fingerprint());
        assert!(signed_by_ca(&c.leaf_der, &c.ca_der));
        // broken server key: re-issued, CA kept
        std::fs::write(dir.join(KEY_FILE), "junk").unwrap();
        let (e, new) = load_or_create(&p, &s2, None).unwrap();
        assert!(new);
        assert_eq!(e.ca_der, a.ca_der);
        // loose keys are tightened on reuse
        for f in [KEY_FILE, CA_KEY_FILE] {
            std::fs::set_permissions(dir.join(f), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert!(!load_or_create(&p, &s2, None).unwrap().1);
        assert_eq!(mode(&dir.join(KEY_FILE)), 0o600);
        assert_eq!(mode(&dir.join(CA_KEY_FILE)), 0o600);
    }

    #[test]
    fn leaf_only_dir_migrates_to_a_ca() {
        // a 1.1-dev data directory: a self-signed leaf, no CA
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        std::fs::create_dir_all(&p.data_dir).unwrap();
        let s = sans_for(&[ip("127.0.0.1")], &[], None);
        let key = rcgen::KeyPair::generate().unwrap();
        let mut old = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        old.subject_alt_names
            .push(rcgen::SanType::IpAddress(ip("127.0.0.1")));
        let leaf = old.self_signed(&key).unwrap().pem();
        std::fs::write(p.data_dir.join(CERT_FILE), &leaf).unwrap();
        std::fs::write(p.data_dir.join(KEY_FILE), key.serialize_pem()).unwrap();
        let (l, new) = load_or_create(&p, &s, None).unwrap();
        assert!(new);
        assert!(p.data_dir.join(CA_FILE).exists());
        assert_ne!(l.leaf_der, pem_to_der(leaf.as_bytes()).unwrap());
        assert!(signed_by_ca(&l.leaf_der, &l.ca_der));
    }

    #[test]
    fn symlinked_keys_are_refused() {
        for f in [CA_KEY_FILE, KEY_FILE] {
            let d = tempfile::tempdir().unwrap();
            let p = paths(d.path());
            let s = sans_for(&[ip("127.0.0.1")], &[], None);
            load_or_create(&p, &s, None).unwrap();
            std::fs::remove_file(p.data_dir.join(f)).unwrap();
            let target = d.path().join("elsewhere");
            std::os::unix::fs::symlink(&target, p.data_dir.join(f)).unwrap();
            assert!(load_or_create(&p, &s, None).is_err(), "{f}");
            assert!(!target.exists(), "{f}");
        }
        // the fingerprint is not read through a symlink either
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("real.pem"), generate_ca(None).unwrap().0).unwrap();
        std::os::unix::fs::symlink(d.path().join("real.pem"), d.path().join(CA_FILE)).unwrap();
        assert_eq!(stored_fingerprint(d.path()), None);
    }

    fn v4(a: [u8; 4], m: u8) -> rcgen::GeneralSubtree {
        rcgen::GeneralSubtree::IpAddress(rcgen::CidrSubnet::from_addr_prefix(IpAddr::from(a), m))
    }

    fn v6(a: &str, m: u8) -> rcgen::GeneralSubtree {
        rcgen::GeneralSubtree::IpAddress(rcgen::CidrSubnet::from_addr_prefix(ip(a), m))
    }

    #[test]
    fn ca_is_name_constrained_critically() {
        let (ca, _) = generate_ca(Some("kali")).unwrap();
        let params = rcgen::CertificateParams::from_ca_cert_pem(&ca).unwrap();
        let nc = params.name_constraints.expect("nameConstraints");
        use rcgen::GeneralSubtree::DnsName;
        assert_eq!(
            nc.permitted_subtrees,
            [
                v4([10, 0, 0, 0], 8),
                v4([172, 16, 0, 0], 12),
                v4([192, 168, 0, 0], 16),
                v4([127, 0, 0, 0], 8),
                v4([169, 254, 0, 0], 16),
                v4([100, 64, 0, 0], 10),
                v6("::1", 128),
                v6("fc00::", 7),
                v6("fe80::", 10),
                DnsName("localhost".into()),
                DnsName("kali.local".into()),
            ]
        );
        // an FQDN hostname is permitted as such; a bare single label never is
        // (it could be a public TLD: "dev" would cover every *.dev site)
        let (fq, _) = generate_ca(Some("kali.lan")).unwrap();
        let nc = rcgen::CertificateParams::from_ca_cert_pem(&fq)
            .unwrap()
            .name_constraints
            .unwrap();
        let dns: Vec<_> = nc.permitted_subtrees[9..].to_vec();
        assert_eq!(
            dns,
            [
                DnsName("localhost".into()),
                DnsName("kali.lan".into()),
                DnsName("kali.local".into()),
            ]
        );
        for h in ["dev", "app"] {
            let (c, _) = generate_ca(Some(h)).unwrap();
            let nc = rcgen::CertificateParams::from_ca_cert_pem(&c)
                .unwrap()
                .name_constraints
                .unwrap();
            assert!(!nc.permitted_subtrees.contains(&DnsName(h.into())), "{h}");
        }
        assert!(nc.excluded_subtrees.is_empty());
        // id-ce-nameConstraints (2.5.29.30) followed by critical = TRUE
        let der = pem_to_der(ca.as_bytes()).unwrap();
        let ext = [0x06, 0x03, 0x55, 0x1d, 0x1e, 0x01, 0x01, 0xff];
        assert!(der.windows(ext.len()).any(|w| w == ext), "not critical");
        assert!(ca_is_constrained(&ca));
    }

    #[test]
    fn constrained_ca_rejects_public_names() {
        let (ca, ca_key) = generate_ca(Some("kali")).unwrap();
        let ca_der = pem_to_der(ca.as_bytes()).unwrap();
        let ok = sans_for(&[ip("192.168.1.5")], &[], Some("kali"));
        let der = pem_to_der(issue_leaf(&ok, &ca, &ca_key).unwrap().0.as_bytes()).unwrap();
        for name in ["192.168.1.5", "127.0.0.1", "localhost", "kali.local"] {
            verify_with_rustls(&der, &ca_der, name).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert!(signed_by_ca(&der, &ca_der));
        // a server certificate naming a public address does not verify
        let public = Sans {
            ips: vec![ip("8.8.8.8")],
            dns: vec!["localhost".into()],
        };
        let bad = pem_to_der(issue_leaf(&public, &ca, &ca_key).unwrap().0.as_bytes()).unwrap();
        assert!(verify_with_rustls(&bad, &ca_der, "8.8.8.8").is_err());
        assert!(!signed_by_ca(&bad, &ca_der));
        assert!(permitted_ip(ip("100.64.1.1")) && permitted_ip(ip("fd00::1")));
        assert!(!permitted_ip(ip("8.8.8.8")) && !permitted_ip(ip("2001:db8::1")));
    }

    #[test]
    fn public_bound_address_is_left_out_and_reported() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        let s = sans_for(&[ip("192.168.1.5"), ip("8.8.8.8")], &[], Some("kali"));
        let (l, _) = load_or_create(&p, &s, Some("kali")).unwrap();
        assert_eq!(l.outside, [ip("8.8.8.8")]);
        assert!(signed_by_ca(&l.leaf_der, &l.ca_der));
        verify_with_rustls(&l.leaf_der, &l.ca_der, "192.168.1.5").unwrap();
        // stable: not re-issued on every start
        assert!(!load_or_create(&p, &s, Some("kali")).unwrap().1);
        // a hostname the CA does not cover (renamed machine) is left out too
        let (l2, _) = load_or_create(&p, &s, Some("renamed")).unwrap();
        assert_eq!(l2.ca_der, l.ca_der);
        verify_with_rustls(&l2.leaf_der, &l2.ca_der, "192.168.1.5").unwrap();
    }

    #[test]
    fn unconstrained_ca_is_regenerated() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        std::fs::create_dir_all(&p.data_dir).unwrap();
        // a 1.1-dev CA: no nameConstraints
        let key = rcgen::KeyPair::generate().unwrap();
        let mut old = rcgen::CertificateParams::default();
        old.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        old.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
        let old_pem = old.self_signed(&key).unwrap().pem();
        assert!(!ca_is_constrained(&old_pem));
        std::fs::write(p.data_dir.join(CA_FILE), &old_pem).unwrap();
        std::fs::write(p.data_dir.join(CA_KEY_FILE), key.serialize_pem()).unwrap();
        let s = sans_for(&[ip("127.0.0.1")], &[], None);
        let (l, _) = load_or_create(&p, &s, None).unwrap();
        assert_ne!(l.ca_pem, old_pem);
        assert!(ca_is_constrained(&l.ca_pem));
        // once: the new CA is kept
        let (l2, _) = load_or_create(&p, &s, None).unwrap();
        assert_eq!(l2.ca_der, l.ca_der);
    }

    #[test]
    fn mismatched_ca_pair_is_regenerated() {
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        std::fs::create_dir_all(&p.data_dir).unwrap();
        let (ca1, _) = generate_ca(None).unwrap();
        let (ca2, key2) = generate_ca(None).unwrap();
        assert!(usable_ca(&ca2, &key2).is_some());
        assert!(usable_ca(&ca1, &key2).is_none());
        std::fs::write(p.data_dir.join(CA_FILE), &ca1).unwrap();
        std::fs::write(p.data_dir.join(CA_KEY_FILE), &key2).unwrap();
        let s = sans_for(&[ip("127.0.0.1")], &[], None);
        let (l, _) = load_or_create(&p, &s, None).unwrap();
        assert!(l.ca_pem != ca1 && l.ca_pem != ca2);
        assert!(signed_by_ca(&l.leaf_der, &l.ca_der));
        verify_with_rustls(&l.leaf_der, &l.ca_der, "127.0.0.1").unwrap();
        // once
        let (l2, new) = load_or_create(&p, &s, None).unwrap();
        assert!(!new);
        assert_eq!(l2.ca_der, l.ca_der);
    }

    #[test]
    fn single_label_hostname_ca_is_replaced() {
        // a round-2 CA permitting a bare single-label name
        let d = tempfile::tempdir().unwrap();
        let p = paths(d.path());
        std::fs::create_dir_all(&p.data_dir).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut old = rcgen::CertificateParams::default();
        old.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        old.name_constraints = Some(rcgen::NameConstraints {
            permitted_subtrees: vec![rcgen::GeneralSubtree::DnsName("dev".into())],
            excluded_subtrees: vec![],
        });
        let old_pem = old.self_signed(&key).unwrap().pem();
        std::fs::write(p.data_dir.join(CA_FILE), &old_pem).unwrap();
        std::fs::write(p.data_dir.join(CA_KEY_FILE), key.serialize_pem()).unwrap();
        assert!(usable_ca(&old_pem, &key.serialize_pem()).is_none());
        let s = sans_for(&[ip("127.0.0.1")], &[], Some("dev"));
        let (l, _) = load_or_create(&p, &s, Some("dev")).unwrap();
        assert_ne!(l.ca_pem, old_pem);
        assert!(!ca_dns_names(&l.ca_pem).contains(&"dev".to_string()));
    }
}
