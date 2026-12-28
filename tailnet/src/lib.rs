//! Reads the state of the Tailscale app installed on this machine.
//!
//! This is the only crate that knows Tailscale exists. Everything it returns is a hint about where
//! to look: a tailnet peer still has to prove its TLS fingerprint and check the pairing token.

mod cli;
mod interface;
mod status;

pub use status::{parse_status, Snapshot, Status};

use std::net::{IpAddr, Ipv4Addr};

/// Runs the Tailscale CLI, so call it from a blocking context.
pub fn snapshot() -> Snapshot {
    let Some(binary) = cli::find() else {
        return Snapshot::without_cli(interface::tailscale_ipv4());
    };
    cli::status_json(&binary)
        .and_then(|raw| parse_status(&raw))
        .unwrap_or_else(|| match interface::tailscale_ipv4() {
            Some(ip) => Snapshot::without_cli(Some(ip)),
            None => Snapshot {
                status: Status::Off,
                peers: Vec::new(),
            },
        })
}

/// Online computers signed in with this machine's own Tailscale account.
pub fn own_desktop_peers() -> Vec<IpAddr> {
    let peers = snapshot().peers;
    peers.into_iter().map(IpAddr::V4).collect()
}

/// Whether this device has a live Tailscale interface. Needs no CLI, so it also works on phones.
pub fn interface_active() -> bool {
    interface::is_active()
}

/// `100.64.0.0/10`. Carriers use the same range, so membership alone does not prove Tailscale.
pub(crate) fn is_shared_range(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}
