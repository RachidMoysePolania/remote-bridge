use anyhow::Result;
use protocol::{cert_fingerprint_sha256, LanDiscoveryReply, DISCOVERY_MAGIC, DISCOVERY_PORT};
use quinn::ClientConfig;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, Error as RustlsError, SignatureScheme,
};
use std::{
    collections::BTreeMap,
    fs,
    net::{SocketAddr, UdpSocket},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Debug)]
struct TofuCertVerifier {
    server_key: String,
    expected_fingerprint: Option<String>,
    trust_new_cert: bool,
    known_servers_path: Option<PathBuf>,
    supported_algs: WebPkiSupportedAlgorithms,
    lock: Mutex<()>,
}

impl TofuCertVerifier {
    fn normalize_fp(raw: &str) -> String {
        raw.trim()
            .to_uppercase()
            .replace(['-', ' '], ":")
    }

    fn load_known_map(path: &PathBuf) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        if let Ok(content) = fs::read_to_string(path) {
            for line in content.lines() {
                let trimmed = line.trim();
                if let Some((k, v)) = trimmed.split_once('=') {
                    let k = k.trim();
                    let v = Self::normalize_fp(v);
                    if !k.is_empty() && !v.is_empty() {
                        map.insert(k.to_string(), v);
                    }
                }
            }
        }
        map
    }

    fn save_known_map(path: &PathBuf, map: &BTreeMap<String, String>) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = map
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("\n");
        let _ = fs::write(path, body + "\n");
    }
}

impl ServerCertVerifier for TofuCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let presented_fp = cert_fingerprint_sha256(end_entity.as_ref());

        // 1. Explicit --fingerprint pinning always takes precedence
        if let Some(ref expected) = self.expected_fingerprint {
            let expected_norm = Self::normalize_fp(expected);
            if presented_fp == expected_norm {
                return Ok(ServerCertVerified::assertion());
            }
            return Err(RustlsError::General(format!(
                "TLS fingerprint mismatch: expected {}, got {}",
                expected_norm, presented_fp
            )));
        }

        // 2. Legacy embedded certificate compatibility
        if end_entity.as_ref() == protocol::SERVER_CERT_DER {
            return Ok(ServerCertVerified::assertion());
        }

        // 3. Trust-On-First-Use (TOFU) pinned per server address in known_servers.txt
        let _guard = self.lock.lock().ok();
        if let Some(ref path) = self.known_servers_path {
            let mut map = Self::load_known_map(path);
            if let Some(pinned) = map.get(&self.server_key) {
                if pinned == &presented_fp {
                    return Ok(ServerCertVerified::assertion());
                }
                if self.trust_new_cert {
                    println!(
                        "🔐 Actualizando huella TLS fijada para {}: {}",
                        self.server_key, presented_fp
                    );
                    map.insert(self.server_key.clone(), presented_fp);
                    Self::save_known_map(path, &map);
                    return Ok(ServerCertVerified::assertion());
                }
                return Err(RustlsError::General(format!(
                    "El certificado TLS de {} cambió (esperado: {}, recibido: {}). Verifica el servidor o usa --trust-new-cert / --fingerprint.",
                    self.server_key, pinned, presented_fp
                )));
            } else {
                println!(
                    "🔐 Certificado TLS de {} fijado (TOFU): {}",
                    self.server_key, presented_fp
                );
                map.insert(self.server_key.clone(), presented_fp);
                Self::save_known_map(path, &map);
                return Ok(ServerCertVerified::assertion());
            }
        }

        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

pub fn build_client_config(
    server_key: String,
    expected_fingerprint: Option<String>,
    trust_new_cert: bool,
    known_servers_path: Option<PathBuf>,
) -> Result<ClientConfig> {
    let provider = rustls::crypto::ring::default_provider();
    let verifier = Arc::new(TofuCertVerifier {
        server_key,
        expected_fingerprint,
        trust_new_cert,
        known_servers_path,
        supported_algs: provider.signature_verification_algorithms,
        lock: Mutex::new(()),
    });

    let tls_cfg = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_cfg)?;
    let mut client_config = ClientConfig::new(Arc::new(quic_crypto));

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_concurrent_bidi_streams(512u32.into());
    client_config.transport_config(Arc::new(transport));

    Ok(client_config)
}

/// Descubre automáticamente un servidor Remote Bridge en la red LAN vía broadcast UDP (:4434)
pub fn discover_lan_server(timeout: Duration) -> Option<(SocketAddr, LanDiscoveryReply)> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));

    let targets: [SocketAddr; 2] = [
        ([255, 255, 255, 255], DISCOVERY_PORT).into(),
        ([127, 0, 0, 1], DISCOVERY_PORT).into(),
    ];

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 2048];

    while Instant::now() < deadline {
        for target in &targets {
            let _ = sock.send_to(DISCOVERY_MAGIC, target);
        }

        if let Ok((n, src)) = sock.recv_from(&mut buf) {
            if let Ok(reply) = bincode::deserialize::<LanDiscoveryReply>(&buf[..n]) {
                let server_addr = SocketAddr::new(src.ip(), reply.quic_port);
                return Some((server_addr, reply));
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_fingerprint_format() {
        assert_eq!(
            TofuCertVerifier::normalize_fp("aa-bb cc"),
            "AA:BB:CC"
        );
    }
}
