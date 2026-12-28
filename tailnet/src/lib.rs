//! Reads the state of the Tailscale app installed on this machine.
//!
//! This is the only crate that knows Tailscale exists. Everything it returns is a hint about where
//! to look: a tailnet peer still has to prove its TLS fingerprint and check the pairing token.

mod cli;
mod interface;
mod status;

pub use status::{parse_status, Snapshot, Status};

use std::{
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    sync::mpsc,
    thread,
};

/// Runs the Tailscale CLI, so call it from a blocking context.
pub fn snapshot() -> Snapshot {
    let binaries = cli::installed();
    if binaries.is_empty() {
        return Snapshot::without_cli(interface::tailscale_ipv4());
    }
    first_running(binaries, |binary| {
        cli::status_json(binary).and_then(|raw| parse_status(&raw))
    })
    .unwrap_or_else(|| match interface::tailscale_ipv4() {
        Some(ip) => Snapshot::without_cli(Some(ip)),
        None => Snapshot {
            status: Status::Off,
            peers: Vec::new(),
        },
    })
}

/// Asks every installed CLI at once. A Mac can have the app and Homebrew's Tailscale together, and
/// the CLI of the one that is not running hangs until its timeout. If none is running, the first one
/// installed that answered describes the state.
fn first_running(
    binaries: Vec<PathBuf>,
    query: impl Fn(&PathBuf) -> Option<Snapshot> + Clone + Send + 'static,
) -> Option<Snapshot> {
    let (tx, rx) = mpsc::channel();
    for (order, binary) in binaries.into_iter().enumerate() {
        let (tx, query) = (tx.clone(), query.clone());
        thread::spawn(move || {
            let _ = tx.send((order, query(&binary)));
        });
    }
    drop(tx);
    let mut answers = Vec::new();
    for (order, snapshot) in rx {
        match snapshot {
            Some(found) if matches!(found.status, Status::Running { .. }) => return Some(found),
            Some(found) => answers.push((order, found)),
            None => {}
        }
    }
    answers
        .into_iter()
        .min_by_key(|(order, _)| *order)
        .map(|(_, found)| found)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_hanging_cli_does_not_hide_the_one_that_is_running() {
        let started = Instant::now();
        let found = first_running(vec!["app".into(), "homebrew".into()], |binary| {
            if binary.ends_with("app") {
                thread::sleep(Duration::from_secs(2));
                return None;
            }
            Some(Snapshot::without_cli(Some(Ipv4Addr::new(100, 64, 0, 2))))
        });
        assert!(matches!(found.unwrap().status, Status::Running { .. }));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn without_a_running_one_the_first_installed_describes_the_state() {
        let found = first_running(vec!["app".into(), "homebrew".into()], |binary| {
            let app = binary.ends_with("app");
            if app {
                thread::sleep(Duration::from_millis(100));
            }
            Some(Snapshot {
                status: if app { Status::NeedsLogin } else { Status::Off },
                peers: Vec::new(),
            })
        });
        assert_eq!(found.unwrap().status, Status::NeedsLogin);
    }
}
