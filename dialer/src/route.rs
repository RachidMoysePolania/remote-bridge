use crate::{
    address::ServerAddress,
    discovery::{probe, Found},
    pins::{normalize_fingerprint, PinStore},
    tls::{build_client_config, Expectation, PinChange, TlsReport},
};
use protocol::DISCOVERY_PORT;
use quinn::{Connection, Endpoint};
use std::{
    collections::HashSet,
    fmt,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

/// Lists overlay addresses worth probing. May block. Discovery stays confined to these.
pub type PeerLister = Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Search for a server. `last_known` is tried when the search finds nothing.
    Auto {
        last_known: Option<ServerAddress>,
    },
    Address(ServerAddress),
}

/// What the user explicitly allowed for this connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Trust {
    #[default]
    KnownOnly,
    /// `auto` may pair with a server that was never seen, even if others are already known.
    NewServer,
    /// Also accept a different certificate at an address that is already pinned.
    ChangedCertificate,
}

#[derive(Debug, Clone)]
pub struct DialRequest {
    pub target: Target,
    pub fingerprint: Option<String>,
    pub trust: Trust,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Overlay,
    Address(ServerAddress),
    Lan,
}

/// The order in which routes are tried.
///
/// A given address is only ever swapped for another one when the server's identity is known, so
/// that the other address can be required to present the same certificate.
pub fn plan(target: &Target, identity_known: bool, overlay_available: bool) -> Vec<Step> {
    let steps = match target {
        Target::Auto { last_known } => {
            let mut steps = vec![Step::Overlay, Step::Lan];
            steps.extend(last_known.clone().map(Step::Address));
            steps
        }
        Target::Address(addr) if !identity_known => vec![Step::Address(addr.clone())],
        Target::Address(addr) if addr.is_plain_ip() => {
            vec![Step::Overlay, Step::Address(addr.clone()), Step::Lan]
        }
        Target::Address(addr) => vec![Step::Address(addr.clone()), Step::Overlay, Step::Lan],
    };
    steps
        .into_iter()
        .filter(|s| overlay_available || *s != Step::Overlay)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Overlay,
    Lan,
    Address,
}

#[derive(Debug, Clone)]
pub enum DialEvent {
    SearchingOverlay,
    SearchingLan,
    Found {
        via: Via,
        hostname: String,
        addr: SocketAddr,
        fingerprint: String,
    },
    Connecting {
        address: String,
    },
    Failed {
        address: String,
        error: DialError,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialError {
    NotFound,
    /// Only servers that were never paired answered an automatic search.
    UnknownServer {
        addr: SocketAddr,
        fingerprint: String,
    },
    FingerprintMismatch {
        address: String,
        expected: String,
        presented: String,
    },
    Resolve {
        address: String,
        reason: String,
    },
    Connect {
        address: String,
        reason: String,
    },
}

impl DialError {
    /// Which failure the user most needs to see when every route failed.
    fn severity(&self) -> u8 {
        match self {
            Self::NotFound => 0,
            Self::Resolve { .. } | Self::Connect { .. } => 1,
            Self::UnknownServer { .. } => 2,
            Self::FingerprintMismatch { .. } => 3,
        }
    }
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "No Remote Bridge server found"),
            Self::UnknownServer { addr, fingerprint } => write!(
                f,
                "A server that is not paired with this device answered at {addr} (TLS {})",
                protocol::short_fingerprint(fingerprint)
            ),
            Self::FingerprintMismatch {
                address,
                expected,
                presented,
            } => write!(
                f,
                "TLS certificate of {address} does not match (expected {expected}, got {presented})"
            ),
            Self::Resolve { address, reason } => write!(f, "Could not resolve {address}: {reason}"),
            Self::Connect { address, reason } => write!(f, "Could not reach {address}: {reason}"),
        }
    }
}

impl std::error::Error for DialError {}

#[derive(Debug)]
pub struct Dialed {
    pub conn: Connection,
    /// Address the verified server answered at, in `known_servers.txt` form.
    pub address: String,
    pub via: Via,
    pub fingerprint: String,
    pub pin: PinChange,
}

struct Candidate {
    addr: SocketAddr,
    key: String,
    via: Via,
    expectation: Expectation,
}

#[derive(Clone)]
pub struct Dialer {
    pub pins: PinStore,
    pub overlay_peers: Option<PeerLister>,
    pub discovery_port: u16,
    pub lan_targets: Vec<IpAddr>,
    pub overlay_timeout: Duration,
    pub lan_timeout: Duration,
    pub attempt_timeout: Duration,
}

impl Dialer {
    pub fn new(pins: PinStore, overlay_peers: Option<PeerLister>) -> Self {
        Self {
            pins,
            overlay_peers,
            discovery_port: DISCOVERY_PORT,
            lan_targets: vec![[255, 255, 255, 255].into(), [127, 0, 0, 1].into()],
            overlay_timeout: Duration::from_millis(2500),
            lan_timeout: Duration::from_secs(3),
            attempt_timeout: Duration::from_secs(10),
        }
    }

    /// Fingerprint the target has to prove, when there is one.
    fn identity(&self, req: &DialRequest) -> Option<String> {
        if let Some(fp) = &req.fingerprint {
            return Some(normalize_fingerprint(fp));
        }
        match &req.target {
            Target::Address(addr) if req.trust != Trust::ChangedCertificate => {
                self.pins.get(&addr.to_string())
            }
            _ => None,
        }
    }

    fn first_use(req: &DialRequest) -> Expectation {
        Expectation::PinOrFirstUse {
            replace_changed: req.trust == Trust::ChangedCertificate,
        }
    }

    /// Connects to the first route whose server passes the certificate check.
    pub async fn dial(
        &self,
        endpoint: &Endpoint,
        req: &DialRequest,
        on_event: &(dyn Fn(DialEvent) + Send + Sync),
    ) -> Result<Dialed, DialError> {
        let identity = self.identity(req);
        let may_pair_new = req.trust != Trust::KnownOnly || self.pins.is_empty();
        let mut tried = HashSet::new();
        let mut worst = DialError::NotFound;
        let mut note = |e: DialError| {
            if e.severity() >= worst.severity() {
                worst = e;
            }
        };

        for step in plan(
            &req.target,
            identity.is_some(),
            self.overlay_peers.is_some(),
        ) {
            let candidates = match &step {
                Step::Address(addr) => {
                    let key = addr.to_string();
                    let expectation = match &req.fingerprint {
                        Some(fp) => Expectation::Exactly(fp.clone()),
                        None => Self::first_use(req),
                    };
                    let is_guess = matches!(req.target, Target::Auto { .. });
                    if is_guess
                        && req.fingerprint.is_none()
                        && !may_pair_new
                        && self.pins.get(&key).is_none()
                    {
                        continue;
                    }
                    match self.resolve(addr).await {
                        Ok(addrs) => addrs
                            .into_iter()
                            .map(|addr| Candidate {
                                addr,
                                key: key.clone(),
                                via: Via::Address,
                                expectation: expectation.clone(),
                            })
                            .collect(),
                        Err(error) => {
                            on_event(DialEvent::Failed {
                                address: key,
                                error: error.clone(),
                            });
                            note(error);
                            continue;
                        }
                    }
                }
                Step::Overlay | Step::Lan => {
                    let via = if step == Step::Overlay {
                        on_event(DialEvent::SearchingOverlay);
                        Via::Overlay
                    } else {
                        on_event(DialEvent::SearchingLan);
                        Via::Lan
                    };
                    let found = self.search(via, identity.clone(), may_pair_new).await;
                    let (candidates, unknown) =
                        self.choose(via, found, identity.as_deref(), may_pair_new, req, on_event);
                    if let Some(error) = unknown {
                        note(error);
                    }
                    candidates
                }
            };

            for candidate in candidates {
                if !tried.insert(candidate.addr) {
                    continue;
                }
                on_event(DialEvent::Connecting {
                    address: candidate.key.clone(),
                });
                match self.attempt(endpoint, &candidate).await {
                    Ok(dialed) => return Ok(dialed),
                    Err(error) => {
                        on_event(DialEvent::Failed {
                            address: candidate.key,
                            error: error.clone(),
                        });
                        note(error);
                    }
                }
            }
        }
        Err(worst)
    }

    async fn resolve(&self, addr: &ServerAddress) -> Result<Vec<SocketAddr>, DialError> {
        let fail = |reason: String| DialError::Resolve {
            address: addr.to_string(),
            reason,
        };
        match tokio::time::timeout(self.attempt_timeout, addr.resolve()).await {
            Ok(Ok(addrs)) if addrs.is_empty() => Err(fail("no IPv4 address".into())),
            Ok(Ok(addrs)) => Ok(addrs),
            Ok(Err(e)) => Err(fail(e.to_string())),
            Err(_) => Err(fail("timed out".into())),
        }
    }

    async fn search(&self, via: Via, identity: Option<String>, may_pair_new: bool) -> Vec<Found> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let (ips, timeout, only_targets) = if via == Via::Overlay {
                let peers = this
                    .overlay_peers
                    .as_ref()
                    .map(|list| list())
                    .unwrap_or_default();
                (peers, this.overlay_timeout, true)
            } else {
                (this.lan_targets.clone(), this.lan_timeout, false)
            };
            let targets: Vec<SocketAddr> = ips
                .into_iter()
                .filter(IpAddr::is_ipv4)
                .map(|ip| SocketAddr::new(ip, this.discovery_port))
                .collect();
            let settle = identity.is_none() && may_pair_new;
            probe(
                &targets,
                timeout,
                settle,
                only_targets,
                |f| match &identity {
                    Some(id) => *id == normalize_fingerprint(&f.reply.cert_fingerprint),
                    None => this.pins.knows(&f.reply.cert_fingerprint),
                },
            )
        })
        .await
        .unwrap_or_default()
    }

    /// Turns discovery replies into candidates. A reply that claims a known fingerprint is held to
    /// it; unknown servers are used only when none of the replies is known and pairing is allowed.
    fn choose(
        &self,
        via: Via,
        found: Vec<Found>,
        identity: Option<&str>,
        may_pair_new: bool,
        req: &DialRequest,
        on_event: &(dyn Fn(DialEvent) + Send + Sync),
    ) -> (Vec<Candidate>, Option<DialError>) {
        let (known, unknown): (Vec<_>, Vec<_>) = found
            .into_iter()
            .map(|f| (normalize_fingerprint(&f.reply.cert_fingerprint), f))
            .partition(|(fp, _)| match identity {
                Some(id) => id == fp,
                None => self.pins.knows(fp),
            });
        let pair_new = known.is_empty() && identity.is_none() && may_pair_new;
        if known.is_empty() && !pair_new {
            let refused = unknown.into_iter().next().filter(|_| identity.is_none());
            return (
                Vec::new(),
                refused.map(|(fingerprint, f)| DialError::UnknownServer {
                    addr: f.addr,
                    fingerprint,
                }),
            );
        }

        let chosen = if pair_new { unknown } else { known };
        let candidates = chosen
            .into_iter()
            .map(|(fingerprint, f)| {
                on_event(DialEvent::Found {
                    via,
                    hostname: f.reply.hostname,
                    addr: f.addr,
                    fingerprint: fingerprint.clone(),
                });
                Candidate {
                    addr: f.addr,
                    key: f.addr.to_string(),
                    via,
                    expectation: if pair_new {
                        Self::first_use(req)
                    } else {
                        Expectation::Exactly(fingerprint)
                    },
                }
            })
            .collect();
        (candidates, None)
    }

    async fn attempt(&self, endpoint: &Endpoint, c: &Candidate) -> Result<Dialed, DialError> {
        let fail = |reason: String| DialError::Connect {
            address: c.key.clone(),
            reason,
        };
        let (config, report) = build_client_config(&c.key, c.expectation.clone(), &self.pins)
            .map_err(|e| fail(e.to_string()))?;
        let connecting = endpoint
            .connect_with(config, c.addr, "localhost")
            .map_err(|e| fail(e.to_string()))?;
        let result = tokio::time::timeout(self.attempt_timeout, connecting).await;
        let report = take(&report);

        match result {
            Ok(Ok(conn)) => Ok(Dialed {
                conn,
                address: c.key.clone(),
                via: c.via,
                fingerprint: report.presented.unwrap_or_default(),
                pin: report.accepted.unwrap_or(PinChange::Unchanged),
            }),
            Ok(Err(e)) => Err(match report.mismatch_expected {
                Some(expected) => DialError::FingerprintMismatch {
                    address: c.key.clone(),
                    expected,
                    presented: report.presented.unwrap_or_default(),
                },
                None => fail(e.to_string()),
            }),
            Err(_) => Err(fail("timed out".into())),
        }
    }
}

fn take(report: &Mutex<TlsReport>) -> TlsReport {
    std::mem::take(&mut *report.lock().unwrap_or_else(PoisonError::into_inner))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> ServerAddress {
        s.parse().unwrap()
    }

    #[test]
    fn auto_prefers_the_overlay_then_lan_then_the_last_address() {
        let saved = addr("192.168.1.50:4433");
        let auto = Target::Auto {
            last_known: Some(saved.clone()),
        };
        assert_eq!(
            plan(&auto, false, true),
            [Step::Overlay, Step::Lan, Step::Address(saved.clone())]
        );
        assert_eq!(plan(&auto, false, false), [Step::Lan, Step::Address(saved)]);
    }

    #[test]
    fn a_paired_lan_address_tries_the_overlay_first() {
        let lan = addr("192.168.1.50:4433");
        assert_eq!(
            plan(&Target::Address(lan.clone()), true, true),
            [Step::Overlay, Step::Address(lan), Step::Lan]
        );
    }

    #[test]
    fn overlay_addresses_names_and_loopback_are_tried_as_given_first() {
        for raw in [
            "100.101.102.103:4433",
            "cachyos.tail1234.ts.net",
            "127.0.0.1:4433",
        ] {
            let a = addr(raw);
            assert_eq!(
                plan(&Target::Address(a.clone()), true, true),
                [Step::Address(a), Step::Overlay, Step::Lan]
            );
        }
    }

    #[test]
    fn an_unpaired_address_is_never_swapped_for_another() {
        for raw in ["192.168.1.50:4433", "100.101.102.103:4433", "cachyos"] {
            let a = addr(raw);
            assert_eq!(
                plan(&Target::Address(a.clone()), false, true),
                [Step::Address(a)]
            );
        }
    }
}
