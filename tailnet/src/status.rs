use crate::is_shared_range;
use serde::Deserialize;
use std::{collections::HashMap, net::IpAddr, net::Ipv4Addr};

/// Probing sends one small packet per peer; this bounds it on very large tailnets.
const MAX_PEERS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    NotInstalled,
    /// Installed, but turned off, still starting, or its service is not running.
    Off,
    /// Signed out, or waiting for an administrator to approve this machine.
    NeedsLogin,
    Running {
        ipv4: Ipv4Addr,
        /// The MagicDNS name, when the tailnet has MagicDNS on.
        dns_name: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub status: Status,
    /// Online computers of the same Tailscale user.
    pub peers: Vec<Ipv4Addr>,
}

impl Snapshot {
    pub(crate) fn without_cli(interface_ip: Option<Ipv4Addr>) -> Self {
        Self {
            status: interface_ip.map_or(Status::NotInstalled, |ipv4| Status::Running {
                ipv4,
                dns_name: None,
            }),
            peers: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawStatus {
    backend_state: String,
    #[serde(rename = "Self")]
    this: Option<RawNode>,
    peer: Option<HashMap<String, RawNode>>,
    current_tailnet: Option<RawTailnet>,
}

#[derive(Deserialize)]
struct RawNode {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
    #[serde(rename = "TailscaleIPs", default)]
    ips: Option<Vec<IpAddr>>,
    #[serde(rename = "OS", default)]
    os: String,
    #[serde(rename = "Online", default)]
    online: bool,
    #[serde(rename = "UserID", default)]
    user_id: i64,
    #[serde(rename = "ShareeNode", default)]
    sharee: bool,
}

#[derive(Deserialize)]
struct RawTailnet {
    #[serde(rename = "MagicDNSEnabled", default)]
    magic_dns: bool,
}

impl RawNode {
    fn ipv4(&self) -> Option<Ipv4Addr> {
        self.ips.iter().flatten().find_map(|ip| match ip {
            IpAddr::V4(ip) if is_shared_range(*ip) => Some(*ip),
            _ => None,
        })
    }

    fn runs_desktop_os(&self) -> bool {
        !["android", "ios", "tvos"].contains(&self.os.to_ascii_lowercase().as_str())
    }
}

/// Parses `tailscale status --json`. Returns `None` for anything else, such as the plain text the
/// macOS app prints when it is not started as a CLI.
pub fn parse_status(raw: &str) -> Option<Snapshot> {
    let raw: RawStatus = serde_json::from_str(raw).ok()?;
    let not_running = |status| {
        Some(Snapshot {
            status,
            peers: Vec::new(),
        })
    };
    match raw.backend_state.as_str() {
        "Running" => {}
        "NeedsLogin" | "NeedsMachineAuth" => return not_running(Status::NeedsLogin),
        _ => return not_running(Status::Off),
    }
    let this = raw.this?;
    let Some(ipv4) = this.ipv4() else {
        return not_running(Status::Off);
    };

    let magic_dns = raw.current_tailnet.is_some_and(|t| t.magic_dns);
    let dns_name = Some(this.dns_name.trim_end_matches('.').to_string())
        .filter(|name| magic_dns && !name.is_empty());

    let mut peers: Vec<Ipv4Addr> = raw
        .peer
        .unwrap_or_default()
        .values()
        .filter(|p| p.online && !p.sharee && p.user_id == this.user_id && p.runs_desktop_os())
        .filter_map(RawNode::ipv4)
        .collect();
    peers.sort();
    peers.truncate(MAX_PEERS);

    Some(Snapshot {
        status: Status::Running { ipv4, dns_name },
        peers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: &str = include_str!("../tests/fixtures/running.json");

    #[test]
    fn running_reports_address_name_and_own_online_computers() {
        let snapshot = parse_status(RUNNING).unwrap();
        assert_eq!(
            snapshot.status,
            Status::Running {
                ipv4: "100.101.102.103".parse().unwrap(),
                dns_name: Some("macbook.tail1234.ts.net".to_string()),
            }
        );
        // Left out: a phone, an offline PC, another user's PC and a node shared into the tailnet.
        assert_eq!(
            snapshot.peers,
            ["100.64.0.7", "100.90.1.2"].map(|s| s.parse::<Ipv4Addr>().unwrap())
        );
    }

    #[test]
    fn magicdns_name_is_hidden_when_the_tailnet_does_not_resolve_it() {
        let raw = RUNNING.replace("\"MagicDNSEnabled\": true", "\"MagicDNSEnabled\": false");
        assert!(matches!(
            parse_status(&raw).unwrap().status,
            Status::Running { dns_name: None, .. }
        ));
    }

    #[test]
    fn other_states_are_not_running_and_list_no_peers() {
        for (state, expected) in [
            ("Stopped", Status::Off),
            ("Starting", Status::Off),
            ("NoState", Status::Off),
            ("NeedsLogin", Status::NeedsLogin),
            ("NeedsMachineAuth", Status::NeedsLogin),
        ] {
            let raw = RUNNING.replace("\"Running\"", &format!("\"{state}\""));
            let snapshot = parse_status(&raw).unwrap();
            assert_eq!(
                (snapshot.status, snapshot.peers),
                (expected, vec![]),
                "{state}"
            );
        }
    }

    #[test]
    fn null_fields_and_text_output_do_not_break_parsing() {
        let signed_out = r#"{"BackendState":"NeedsLogin","TailscaleIPs":null,"Self":{"TailscaleIPs":null},"Peer":null,"CurrentTailnet":null}"#;
        assert_eq!(parse_status(signed_out).unwrap().status, Status::NeedsLogin);
        assert_eq!(parse_status("The Tailscale GUI failed to start"), None);
        assert_eq!(parse_status(""), None);
    }
}
