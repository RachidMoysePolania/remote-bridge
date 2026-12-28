use crate::pins::{normalize_fingerprint, PinStore};
use anyhow::Result;
use protocol::cert_fingerprint_sha256;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, Error as RustlsError, SignatureScheme,
};
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

/// What the presented certificate has to satisfy before anything, the token included, is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expectation {
    /// This exact server, wherever it is reached.
    Exactly(String),
    /// The pin stored for the address, or trust on first use when there is none.
    PinOrFirstUse { replace_changed: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinChange {
    Unchanged,
    FirstUse,
    Replaced,
}

/// Filled in during the handshake, because rustls only lets a verifier return an opaque error.
#[derive(Debug, Clone, Default)]
pub struct TlsReport {
    pub presented: Option<String>,
    pub accepted: Option<PinChange>,
    /// The fingerprint that was required when the certificate was refused.
    pub mismatch_expected: Option<String>,
}

#[derive(Debug)]
struct PinVerifier {
    address: String,
    expectation: Expectation,
    pins: PinStore,
    report: Arc<Mutex<TlsReport>>,
    supported_algs: WebPkiSupportedAlgorithms,
}

fn check_pin(
    address: &str,
    expectation: &Expectation,
    pins: &PinStore,
    cert_der: &[u8],
) -> std::result::Result<PinChange, String> {
    let presented = cert_fingerprint_sha256(cert_der);
    match expectation {
        Expectation::Exactly(expected) => {
            let expected = normalize_fingerprint(expected);
            if presented != expected {
                return Err(expected);
            }
            pins.record(address, &presented);
            Ok(PinChange::Unchanged)
        }
        Expectation::PinOrFirstUse { replace_changed } => match pins.get(address) {
            Some(pinned) if pinned == presented => Ok(PinChange::Unchanged),
            Some(pinned) if !replace_changed => Err(pinned),
            Some(_) => {
                pins.record(address, &presented);
                Ok(PinChange::Replaced)
            }
            // The key of the legacy development certificate is public, so it never earns a pin.
            None if cert_der == protocol::SERVER_CERT_DER => Ok(PinChange::Unchanged),
            None => {
                pins.record(address, &presented);
                Ok(PinChange::FirstUse)
            }
        },
    }
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        let outcome = check_pin(
            &self.address,
            &self.expectation,
            &self.pins,
            end_entity.as_ref(),
        );
        let mut report = self.report.lock().unwrap_or_else(PoisonError::into_inner);
        report.presented = Some(cert_fingerprint_sha256(end_entity.as_ref()));
        match outcome {
            Ok(change) => {
                report.accepted = Some(change);
                Ok(ServerCertVerified::assertion())
            }
            Err(expected) => {
                report.mismatch_expected = Some(expected);
                Err(RustlsError::General("TLS fingerprint mismatch".into()))
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

/// `address` is the `known_servers.txt` key: a server address or a relay URL.
pub fn build_client_config(
    address: &str,
    expectation: Expectation,
    pins: &PinStore,
) -> Result<(quinn::ClientConfig, Arc<Mutex<TlsReport>>)> {
    let report = Arc::new(Mutex::new(TlsReport::default()));
    let provider = rustls::crypto::ring::default_provider();
    let verifier = Arc::new(PinVerifier {
        address: address.to_string(),
        expectation,
        pins: pins.clone(),
        report: report.clone(),
        supported_algs: provider.signature_verification_algorithms,
    });

    let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_cfg)?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_concurrent_bidi_streams(512u32.into());
    client_config.transport_config(Arc::new(transport));
    Ok((client_config, report))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR: &str = "192.168.1.50:4433";
    const FIRST_USE: Expectation = Expectation::PinOrFirstUse {
        replace_changed: false,
    };

    fn temp_pins() -> PinStore {
        PinStore::new(Some(
            std::env::temp_dir().join(format!("rb-tls-pins-{}", uuid::Uuid::new_v4())),
        ))
    }

    #[test]
    fn first_use_pins_and_a_changed_certificate_is_refused() {
        let pins = temp_pins();
        assert_eq!(
            check_pin(ADDR, &FIRST_USE, &pins, b"a"),
            Ok(PinChange::FirstUse)
        );
        assert_eq!(
            check_pin(ADDR, &FIRST_USE, &pins, b"a"),
            Ok(PinChange::Unchanged)
        );
        assert_eq!(
            check_pin(ADDR, &FIRST_USE, &pins, b"b"),
            Err(cert_fingerprint_sha256(b"a"))
        );
        let replace = Expectation::PinOrFirstUse {
            replace_changed: true,
        };
        assert_eq!(
            check_pin(ADDR, &replace, &pins, b"b"),
            Ok(PinChange::Replaced)
        );
        assert_eq!(pins.get(ADDR), Some(cert_fingerprint_sha256(b"b")));
    }

    #[test]
    fn exact_identity_is_recorded_under_the_new_address() {
        let pins = temp_pins();
        let exact = Expectation::Exactly(cert_fingerprint_sha256(b"a").to_lowercase());
        assert!(check_pin("100.64.0.1:4433", &exact, &pins, b"b").is_err());
        assert_eq!(pins.get("100.64.0.1:4433"), None);
        assert!(check_pin("100.64.0.1:4433", &exact, &pins, b"a").is_ok());
        assert!(pins.knows(&cert_fingerprint_sha256(b"a")));
    }

    #[test]
    fn public_legacy_certificate_cannot_bypass_a_pin() {
        let pins = temp_pins();
        let legacy = protocol::SERVER_CERT_DER;
        assert_eq!(
            check_pin(ADDR, &FIRST_USE, &pins, legacy),
            Ok(PinChange::Unchanged)
        );
        assert_eq!(pins.get(ADDR), None);
        pins.record(ADDR, &cert_fingerprint_sha256(b"a"));
        assert!(check_pin(ADDR, &FIRST_USE, &pins, legacy).is_err());
    }
}
