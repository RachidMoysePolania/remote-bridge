use anyhow::Result;
use quinn::ServerConfig;
use std::{fs, path::Path, sync::Arc, time::Duration};

pub struct ServerTlsIdentity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint: String,
    pub generated_fresh: bool,
}

impl ServerTlsIdentity {
    pub fn load_or_generate(data_dir: Option<&Path>) -> Result<Self> {
        if let Some(dir) = data_dir {
            let _ = fs::create_dir_all(dir);
            let cert_path = dir.join("server_cert.der");
            let key_path = dir.join("server_key.der");
            if let (Ok(cert_der), Ok(key_der)) = (fs::read(&cert_path), fs::read(&key_path)) {
                if !cert_der.is_empty() && !key_der.is_empty() {
                    let fingerprint = protocol::cert_fingerprint_sha256(&cert_der);
                    return Ok(Self {
                        cert_der,
                        key_der,
                        fingerprint,
                        generated_fresh: false,
                    });
                }
            }

            let subject_alt_names = vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "remote-bridge.local".to_string(),
            ];
            let certified = rcgen::generate_simple_self_signed(subject_alt_names)?;
            let cert_der = certified.cert.der().to_vec();
            let key_der = certified.key_pair.serialize_der();
            let _ = fs::write(&cert_path, &cert_der);
            let _ = fs::write(&key_path, &key_der);
            let fingerprint = protocol::cert_fingerprint_sha256(&cert_der);
            return Ok(Self {
                cert_der,
                key_der,
                fingerprint,
                generated_fresh: true,
            });
        }

        let certified =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
        let cert_der = certified.cert.der().to_vec();
        let key_der = certified.key_pair.serialize_der();
        let fingerprint = protocol::cert_fingerprint_sha256(&cert_der);
        Ok(Self {
            cert_der,
            key_der,
            fingerprint,
            generated_fresh: true,
        })
    }

    pub fn build_quinn_config(&self) -> Result<ServerConfig> {
        let priv_key = rustls::pki_types::PrivatePkcs8KeyDer::from(self.key_der.clone());
        let mut server_config = ServerConfig::with_single_cert(
            vec![rustls::pki_types::CertificateDer::from(self.cert_der.clone())],
            priv_key.into(),
        )?;

        let mut transport = quinn::TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_secs(5)));
        transport.max_concurrent_bidi_streams(512u32.into());
        server_config.transport_config(Arc::new(transport));

        Ok(server_config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_and_persists_runtime_tls_identity() {
        let dir = std::env::temp_dir().join(format!("rb-tls-test-{}", uuid::Uuid::new_v4()));
        let first = ServerTlsIdentity::load_or_generate(Some(&dir)).unwrap();
        assert!(first.generated_fresh);
        assert!(first.fingerprint.contains(':'));

        let second = ServerTlsIdentity::load_or_generate(Some(&dir)).unwrap();
        assert!(!second.generated_fresh);
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.cert_der, second.cert_der);

        let _ = fs::remove_dir_all(&dir);
    }
}
