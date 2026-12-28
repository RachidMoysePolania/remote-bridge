use protocol::{LanDiscoveryReply, DISCOVERY_MAGIC};
use std::{
    io::ErrorKind,
    net::{SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

const RESEND_EVERY: Duration = Duration::from_millis(400);
/// How long to keep listening after the first reply, so a known server can win over a faster one.
const SETTLE: Duration = Duration::from_millis(400);

/// A discovery reply. It is plain UDP: `reply.cert_fingerprint` is a claim until TLS proves it.
#[derive(Debug, Clone)]
pub struct Found {
    pub addr: SocketAddr,
    pub reply: LanDiscoveryReply,
}

/// Sends the discovery probe to `targets` and collects replies until `timeout`.
///
/// `wanted` ends the search at once when it returns true. With `settle`, the search also ends
/// shortly after the first reply. With `only_targets`, replies from other sources are ignored.
pub fn probe(
    targets: &[SocketAddr],
    timeout: Duration,
    settle: bool,
    only_targets: bool,
    wanted: impl Fn(&Found) -> bool,
) -> Vec<Found> {
    let mut found: Vec<Found> = Vec::new();
    if targets.is_empty() {
        return found;
    }
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return found;
    };
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));

    let mut deadline = Instant::now() + timeout;
    let mut next_send = Instant::now();
    let mut buf = [0u8; 2048];

    while Instant::now() < deadline {
        if Instant::now() >= next_send {
            for target in targets {
                let _ = sock.send_to(DISCOVERY_MAGIC, target);
            }
            next_send = Instant::now() + RESEND_EVERY;
        }
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(received) => received,
            Err(e) => {
                // Other errors do not wait for the read timeout. For example, Windows reports a peer's
                // ICMP "port unreachable" here.
                if !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                continue;
            }
        };
        if only_targets && !targets.contains(&src) {
            continue;
        }
        let Ok(reply) = bincode::deserialize::<LanDiscoveryReply>(&buf[..n]) else {
            continue;
        };
        let hit = Found {
            addr: SocketAddr::new(src.ip(), reply.quic_port),
            reply,
        };
        if found.iter().any(|f| f.addr == hit.addr) {
            continue;
        }
        let done = wanted(&hit);
        found.push(hit);
        if done {
            break;
        }
        if settle && found.len() == 1 {
            deadline = deadline.min(Instant::now() + SETTLE);
        }
    }
    found
}
