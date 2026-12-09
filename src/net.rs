//! Network interfaces (port of `iface_ip`).

use anyhow::{bail, Result};
use nix::ifaddrs::getifaddrs;
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_secs(2);

/// Every (interface, IPv4 address) pair, in kernel order.
pub fn list_ifaces() -> Vec<(String, Ipv4Addr)> {
    let Ok(addrs) = getifaddrs() else {
        return vec![];
    };
    addrs
        .filter_map(|ifa| {
            let ip = ifa.address?.as_sockaddr_in()?.ip();
            Some((ifa.interface_name, ip))
        })
        .collect()
}

/// Every interface entry with its IPv4/IPv6 address, in kernel order; entries
/// without one (e.g. the link-level entry every interface has) give `None`,
/// so each interface appears at least once.
pub fn list_addrs() -> Vec<(String, Option<IpAddr>)> {
    let Ok(addrs) = getifaddrs() else {
        return vec![];
    };
    addrs
        .map(|ifa| {
            let ip = ifa.address.as_ref().and_then(|a| {
                a.as_sockaddr_in()
                    .map(|v4| IpAddr::V4(v4.ip()))
                    .or_else(|| a.as_sockaddr_in6().map(|v6| IpAddr::V6(v6.ip())))
            });
            (ifa.interface_name, ip)
        })
        .collect()
}

/// The first IPv4 address of `name`.
pub fn iface_ipv4(name: &str) -> Option<Ipv4Addr> {
    list_ifaces()
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, ip)| ip)
}

/// Wait up to `timeout` for `name` to get an IPv4 address (boot / DHCP), checking every 2 s.
pub fn wait_iface_ipv4(name: &str, timeout: Duration) -> Result<Ipv4Addr> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(ip) = iface_ipv4(name) {
            return Ok(ip);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("interface {name}: no IPv4 address");
        }
        std::thread::sleep(left.min(POLL));
    }
}

/// Tunnel / VPN interfaces: never expose on them without an explicit warning.
pub fn is_vpn_iface(name: &str) -> bool {
    ["tun", "tap", "wg", "ppp", "vpn"]
        .iter()
        .any(|p| name.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_addrs_has_loopback() {
        let a = list_addrs();
        assert!(a.iter().any(|(n, _)| n == "lo"));
        assert!(a
            .iter()
            .any(|(_, ip)| *ip == Some(IpAddr::V4(Ipv4Addr::LOCALHOST))));
    }
}
