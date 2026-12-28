//! The phone library now uses noq. A v0.4.6 server still uses quinn, so the existing
//! mobile session has to complete against that older QUIC stack, fingerprint included.

use mobile_core::engine::MobileBridgeEngine;
use protocol::{ControlMessage, PROTOCOL_VERSION};
use quinn::{Endpoint, ServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::sync::Arc;
use uuid::Uuid;

fn quinn_server() -> (Endpoint, std::net::SocketAddr, String) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
    let fp = protocol::cert_fingerprint_sha256(cert_der.as_ref());
    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let ep = Endpoint::server(
        ServerConfig::with_crypto(Arc::new(crypto)),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let addr = ep.local_addr().unwrap();
    (ep, addr, fp)
}

#[test]
fn mobile_core_registers_with_a_quinn_server_and_keeps_the_pin() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (ep, addr, fp) = rt.block_on(async { quinn_server() });
    let token = "secret-mobile-token".to_string();
    let seen = token.clone();
    rt.spawn(async move {
        while let Some(incoming) = ep.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let conn = incoming.await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let raw = recv.read_to_end(4096).await.unwrap();
                let msg: ControlMessage = bincode::deserialize(&raw).unwrap();
                match msg {
                    ControlMessage::RegisterController {
                        protocol_version,
                        token,
                        ..
                    } => {
                        assert_eq!(protocol_version, PROTOCOL_VERSION);
                        assert_eq!(token, seen);
                    }
                    other => panic!("unexpected {other:?}"),
                }
                let ok = bincode::serialize(&ControlMessage::Registered {
                    assigned_session: 1,
                })
                .unwrap();
                send.write_all(&ok).await.unwrap();
                send.finish().unwrap();
                conn.closed().await;
            });
        }
    });

    let tmp = std::env::temp_dir().join(format!("rb_mobile_quinn_{}", Uuid::new_v4()));
    let engine = MobileBridgeEngine::new(
        tmp.join("data"),
        tmp.join("shared"),
        "Pixel".into(),
        "android".into(),
    )
    .unwrap();
    engine
        .connect(
            &addr.to_string(),
            Some(&token),
            Some(&fp),
            false,
            false,
            true,
        )
        .unwrap();
    assert!(engine.status().controller_connected);

    // The pin written on the first visit has to satisfy the next connection.
    engine.disconnect();
    engine
        .connect(&addr.to_string(), Some(&token), None, false, false, true)
        .unwrap();
    assert!(engine.status().controller_connected);
    engine.disconnect();

    let pins = std::fs::read_to_string(tmp.join("data").join("known_servers.txt")).unwrap();
    assert!(pins.contains(&fp), "{pins}");
    let _ = std::fs::remove_dir_all(&tmp);
}
