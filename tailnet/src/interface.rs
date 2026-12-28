use crate::is_shared_range;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// Tailscale's own DNS addresses. Only a machine on a tailnet routes them through Tailscale.
const TAILSCALE_V4: &str = "100.100.100.100:53";
const TAILSCALE_V6: &str = "[fd7a:115c:a1e0::53]:53";
/// A documentation address, used to learn the source address of the default route.
const ELSEWHERE: &str = "192.0.2.1:53";

pub fn is_active() -> bool {
    is_tailscale(
        source_for(TAILSCALE_V4),
        source_for(TAILSCALE_V6),
        source_for(ELSEWHERE),
    )
}

/// Never misses a connected Tailscale, but a carrier network can look the same.
pub fn may_be_active() -> bool {
    let shared_v4 = matches!(source_for(TAILSCALE_V4), Some(IpAddr::V4(ip)) if is_shared_range(ip));
    shared_v4 || is_active()
}

pub fn tailscale_ipv4() -> Option<Ipv4Addr> {
    match source_for(TAILSCALE_V4)? {
        IpAddr::V4(ip) if is_shared_range(ip) && is_active() => Some(ip),
        _ => None,
    }
}

/// The local address the OS would use to reach `target`. Connecting a UDP socket sends nothing.
fn source_for(target: &str) -> Option<IpAddr> {
    let target: SocketAddr = target.parse().ok()?;
    let bind = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(target).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Tailscale's IPv6 prefix is unique to it. Without IPv6, an address in the shared range counts
/// only if the default route uses another one; on a carrier network both are the same.
fn is_tailscale(v4: Option<IpAddr>, v6: Option<IpAddr>, elsewhere: Option<IpAddr>) -> bool {
    let unique_prefix =
        matches!(v6, Some(IpAddr::V6(ip)) if ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0]);
    let own_v4 = matches!(v4, Some(IpAddr::V4(ip)) if is_shared_range(ip)) && v4 != elsewhere;
    unique_prefix || own_v4
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn tailscale_interface_is_told_apart_from_carrier_nat() {
        let ula = ip("fd7a:115c:a1e0::1234");
        assert!(is_tailscale(ip("100.101.102.103"), ula, ip("192.168.1.5")));
        assert!(is_tailscale(ip("100.101.102.103"), None, ip("192.168.1.5")));
        // With an exit node, the default route also uses Tailscale.
        assert!(is_tailscale(
            ip("100.101.102.103"),
            ula,
            ip("100.101.102.103")
        ));
        // On Tailscale and a carrier network at once.
        assert!(is_tailscale(ip("100.101.102.103"), None, ip("100.70.0.9")));

        assert!(!is_tailscale(ip("100.70.0.9"), None, ip("100.70.0.9")));
        assert!(!is_tailscale(ip("192.168.1.5"), None, ip("192.168.1.5")));
        assert!(!is_tailscale(
            ip("192.168.1.5"),
            ip("fd00::5"),
            ip("192.168.1.5")
        ));
        assert!(!is_tailscale(ip("100.128.0.1"), None, ip("192.168.1.5")));
        assert!(!is_tailscale(None, None, None));
    }
}
