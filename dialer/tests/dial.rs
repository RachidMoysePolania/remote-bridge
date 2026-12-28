//! Drives the dialer against real QUIC servers and discovery responders on loopback addresses.
//! 127.0.1.x plays the LAN and 127.0.2.x plays the overlay network.
#![cfg(any(target_os = "linux", windows))]

use dialer::{DialError, DialRequest, Dialed, Dialer, PinStore, Target, Trust, Via};
use noq::{Endpoint, ServerConfig};
use protocol::{LanDiscoveryReply, DISCOVERY_MAGIC};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use std::{
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicU16, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

static NEXT_PORT: AtomicU16 = AtomicU16::new(24434);

struct Identity {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
    fp: String,
}

fn identity() -> Identity {
    let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert = CertificateDer::from(made.cert.der().to_vec());
    let fp = protocol::cert_fingerprint_sha256(&cert);
    Identity {
        cert,
        key: made.key_pair.serialize_der(),
        fp,
    }
}

/// Counts bytes the client managed to send on a stream, i.e. whether a token could have leaked.
fn serve(id: &Identity, ip: &str) -> (SocketAddr, Arc<AtomicUsize>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cfg = ServerConfig::with_single_cert(
        vec![id.cert.clone()],
        PrivatePkcs8KeyDer::from(id.key.clone()).into(),
    )
    .unwrap();
    let ep = Endpoint::server(cfg, format!("{ip}:0").parse().unwrap()).unwrap();
    let addr = ep.local_addr().unwrap();
    let streams = Arc::new(AtomicUsize::new(0));
    let seen = streams.clone();
    tokio::spawn(async move {
        while let Some(incoming) = ep.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                while conn.accept_bi().await.is_ok() {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    (addr, streams)
}

fn announce(ip: &str, discovery_port: u16, quic_port: u16, fp: &str) {
    let sock = UdpSocket::bind((ip.parse::<IpAddr>().unwrap(), discovery_port)).unwrap();
    let reply = bincode::serialize(&LanDiscoveryReply {
        hostname: ip.to_string(),
        quic_port,
        cert_fingerprint: fp.to_string(),
        protocol_version: protocol::PROTOCOL_VERSION,
    })
    .unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        loop {
            // Windows returns an error for a client that already closed its socket.
            let Ok((n, from)) = sock.recv_from(&mut buf) else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            if &buf[..n] == DISCOVERY_MAGIC {
                let _ = sock.send_to(&reply, from);
            }
        }
    });
}

struct Lab {
    dialer: Dialer,
    endpoint: Endpoint,
    port: u16,
}

impl Lab {
    fn new(overlay: &[&str], lan: &[&str]) -> Self {
        let ips =
            |list: &[&str]| -> Vec<IpAddr> { list.iter().map(|s| s.parse().unwrap()).collect() };
        let peers = ips(overlay);
        let pins = PinStore::new(Some(
            std::env::temp_dir().join(format!("rb-dial-{}", uuid::Uuid::new_v4())),
        ));
        let mut dialer = Dialer::new(pins, Some(Arc::new(move || peers.clone())));
        dialer.discovery_port = NEXT_PORT.fetch_add(1, Ordering::SeqCst);
        dialer.lan_targets = ips(lan);
        dialer.overlay_timeout = Duration::from_millis(600);
        dialer.lan_timeout = Duration::from_millis(600);
        dialer.attempt_timeout = Duration::from_millis(1500);
        let port = dialer.discovery_port;
        let endpoint = Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
        Self {
            dialer,
            endpoint,
            port,
        }
    }

    async fn dial(&self, target: Target, trust: Trust) -> Result<Dialed, DialError> {
        let req = DialRequest {
            target,
            fingerprint: None,
            trust,
        };
        self.dialer.dial(&self.endpoint, &req, &|_| {}).await
    }

    async fn auto(&self) -> Result<Dialed, DialError> {
        self.dial(Target::Auto { last_known: None }, Trust::KnownOnly)
            .await
    }

    async fn address(&self, addr: impl ToString) -> Result<Dialed, DialError> {
        let target = Target::Address(addr.to_string().parse().unwrap());
        self.dial(target, Trust::KnownOnly).await
    }
}

#[tokio::test]
async fn auto_uses_the_overlay_before_the_lan() {
    let lab = Lab::new(&["127.0.2.1"], &["127.0.1.1"]);
    let id = identity();
    let (lan, _) = serve(&id, "127.0.1.1");
    let (overlay, _) = serve(&id, "127.0.2.1");
    announce("127.0.1.1", lab.port, lan.port(), &id.fp);
    announce("127.0.2.1", lab.port, overlay.port(), &id.fp);

    let link = lab.auto().await.unwrap();
    assert_eq!(
        (link.via, link.address),
        (Via::Overlay, overlay.to_string())
    );
}

#[tokio::test]
async fn auto_falls_back_to_the_lan_when_the_overlay_is_silent_or_unreachable() {
    let lab = Lab::new(&["127.0.2.2", "127.0.2.3"], &["127.0.1.2"]);
    let id = identity();
    let (lan, _) = serve(&id, "127.0.1.2");
    announce("127.0.1.2", lab.port, lan.port(), &id.fp);
    // Discovery is open over the overlay but QUIC is not, as with a partial firewall rule.
    announce("127.0.2.3", lab.port, 9, &id.fp);

    let link = lab.auto().await.unwrap();
    assert_eq!((link.via, link.address), (Via::Lan, lan.to_string()));
}

#[tokio::test]
async fn a_saved_overlay_address_falls_back_to_the_same_server_on_the_lan() {
    let lab = Lab::new(&[], &["127.0.1.3", "127.0.1.4"]);
    let id = identity();
    let other = identity();
    let (other_lan, other_streams) = serve(&other, "127.0.1.3");
    let (lan, _) = serve(&id, "127.0.1.4");
    announce("127.0.1.3", lab.port, other_lan.port(), &other.fp);
    announce("127.0.1.4", lab.port, lan.port(), &id.fp);
    lab.dialer.pins.record("127.0.2.4:9", &id.fp);

    let link = lab.address("127.0.2.4:9").await.unwrap();
    assert_eq!(
        (link.via, link.address.clone()),
        (Via::Lan, lan.to_string())
    );
    assert_eq!(lab.dialer.pins.get(&link.address), Some(id.fp));
    assert_eq!(other_streams.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unpaired_address_does_not_wander_to_another_server() {
    let lab = Lab::new(&["127.0.2.5"], &["127.0.1.5"]);
    let id = identity();
    let (lan, _) = serve(&id, "127.0.1.5");
    announce("127.0.1.5", lab.port, lan.port(), &id.fp);
    announce("127.0.2.5", lab.port, lan.port(), &id.fp);

    let err = lab.address("127.0.2.6:9").await.unwrap_err();
    assert!(matches!(err, DialError::Connect { .. }), "{err:?}");
}

#[tokio::test]
async fn an_impostor_claiming_a_known_fingerprint_is_refused_before_any_stream() {
    let lab = Lab::new(&["127.0.2.7"], &["127.0.1.7"]);
    let real = identity();
    let (evil, evil_streams) = serve(&identity(), "127.0.2.7");
    let (lan, _) = serve(&real, "127.0.1.7");
    announce("127.0.2.7", lab.port, evil.port(), &real.fp);
    announce("127.0.1.7", lab.port, lan.port(), &real.fp);
    lab.dialer.pins.record("192.168.1.50:4433", &real.fp);

    let link = lab.auto().await.unwrap();
    assert_eq!(link.address, lan.to_string());
    assert_eq!(evil_streams.load(Ordering::SeqCst), 0);
    assert_eq!(lab.dialer.pins.get(&evil.to_string()), None);
}

#[tokio::test]
async fn auto_pairs_with_a_new_server_only_when_allowed() {
    let lab = Lab::new(&[], &["127.0.1.8"]);
    let id = identity();
    let (lan, streams) = serve(&id, "127.0.1.8");
    announce("127.0.1.8", lab.port, lan.port(), &id.fp);
    lab.dialer.pins.record("192.168.1.50:4433", &identity().fp);

    let err = lab.auto().await.unwrap_err();
    assert!(
        matches!(err, DialError::UnknownServer { addr, .. } if addr == lan),
        "{err:?}"
    );
    assert_eq!(streams.load(Ordering::SeqCst), 0);

    let auto = Target::Auto { last_known: None };
    assert!(lab.dial(auto, Trust::NewServer).await.is_ok());
    assert!(lab.auto().await.is_ok());
}

#[tokio::test]
async fn a_changed_certificate_at_a_saved_address_is_reported() {
    let lab = Lab::new(&[], &[]);
    let (addr, streams) = serve(&identity(), "127.0.1.9");
    let old = identity().fp;
    lab.dialer.pins.record(&addr.to_string(), &old);

    let err = lab.address(addr).await.unwrap_err();
    assert!(
        matches!(&err, DialError::FingerprintMismatch { expected, .. } if *expected == old),
        "{err:?}"
    );
    assert_eq!(streams.load(Ordering::SeqCst), 0);

    let target = Target::Address(addr.to_string().parse().unwrap());
    assert!(lab.dial(target, Trust::ChangedCertificate).await.is_ok());
}

#[tokio::test]
async fn an_explicit_fingerprint_applies_to_automatic_search() {
    let lab = Lab::new(&["127.0.2.10", "127.0.2.11"], &[]);
    let (wrong, right) = (identity(), identity());
    let (a, _) = serve(&wrong, "127.0.2.10");
    let (b, _) = serve(&right, "127.0.2.11");
    announce("127.0.2.10", lab.port, a.port(), &wrong.fp);
    announce("127.0.2.11", lab.port, b.port(), &right.fp);

    let req = DialRequest {
        target: Target::Auto { last_known: None },
        fingerprint: Some(right.fp.to_lowercase()),
        trust: Trust::KnownOnly,
    };
    let link = lab.dialer.dial(&lab.endpoint, &req, &|_| {}).await.unwrap();
    assert_eq!(link.address, b.to_string());
}

/// A v0.4.6 server still speaks quinn. The upgraded dialer has to reach it and keep the pin.
fn serve_quinn(id: &Identity, ip: &str) -> SocketAddr {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cfg = quinn::ServerConfig::with_single_cert(
        vec![id.cert.clone()],
        PrivatePkcs8KeyDer::from(id.key.clone()).into(),
    )
    .unwrap();
    let ep = quinn::Endpoint::server(cfg, format!("{ip}:0").parse().unwrap()).unwrap();
    let addr = ep.local_addr().unwrap();
    tokio::spawn(async move {
        while let Some(incoming) = ep.accept().await {
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                while conn.accept_bi().await.is_ok() {}
            });
        }
    });
    addr
}

#[tokio::test]
async fn a_quinn_server_is_reached_and_its_pin_is_reused() {
    let lab = Lab::new(&[], &[]);
    let id = identity();
    let addr = serve_quinn(&id, "127.0.0.1");
    let key = addr.to_string();

    let first = lab
        .dial(Target::Address(key.parse().unwrap()), Trust::NewServer)
        .await
        .unwrap();
    assert_eq!(first.fingerprint, id.fp);
    assert_eq!(lab.dialer.pins.get(&key), Some(id.fp.clone()));

    let again = lab.address(&key).await.unwrap();
    assert_eq!(again.fingerprint, id.fp);
    assert_eq!(again.pin, dialer::PinChange::Unchanged);
}

#[tokio::test]
async fn a_quinn_client_still_reaches_the_upgraded_server() {
    let id = identity();
    let (addr, _) = serve(&id, "127.0.0.1");

    let mut tls = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAny))
        .with_no_client_auth();
    tls.alpn_protocols = vec![];
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    )));
    let conn = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    send.write_all(b"ping").await.unwrap();
    send.finish().unwrap();
    conn.close(0u32.into(), b"done");
}

#[derive(Debug)]
struct AcceptAny;

impl rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[tokio::test]
async fn names_resolve_and_are_pinned_by_name() {
    let lab = Lab::new(&[], &[]);
    let id = identity();
    let (addr, _) = serve(&id, "127.0.0.1");
    let key = format!("localhost:{}", addr.port());

    let link = lab.address(&key).await.unwrap();
    assert_eq!((link.via, link.address), (Via::Address, key.clone()));
    assert_eq!(lab.dialer.pins.get(&key), Some(id.fp));
}
