use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use uuid::Uuid;

pub const RELAY_UPGRADE_PROTOCOL: &str = "remote-bridge-v1";
pub const FRAME_DATA: u8 = 0x01;
pub const FRAME_PING: u8 = 0x02;
pub const FRAME_PONG: u8 = 0x03;
pub const MAX_RELAY_DATAGRAM: usize = 65_535;

/// Convierte un ID de slot (1..=16_777_215) en una SocketAddr virtual única 10.200.x.y:p
/// para que Quinn distinga múltiples clientes remotos multiplexados sobre el mismo Relay.
pub fn slot_to_virtual_addr(slot: u32) -> SocketAddr {
    let s = slot.max(1);
    let b2 = ((s >> 8) & 0xFF) as u8;
    let b3 = (s & 0xFF) as u8;
    let port = 10000u16.wrapping_add(((s >> 16) & 0xFFFF) as u16);
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, b2, b3)), port)
}

pub fn virtual_addr_to_slot(addr: SocketAddr) -> Option<u32> {
    let IpAddr::V4(ip) = addr.ip() else {
        return None;
    };
    let octets = ip.octets();
    if octets[0] != 10 || octets[1] != 200 {
        return None;
    }
    let hi = addr.port().wrapping_sub(10000) as u32;
    let slot = (hi << 16) | ((octets[2] as u32) << 8) | (octets[3] as u32);
    if slot == 0 {
        None
    } else {
        Some(slot)
    }
}

pub fn generate_tunnel_slug() -> String {
    const ADJECTIVES: &[&str] = &[
        "amber", "azure", "brisk", "calm", "cedar", "coral", "crisp", "ember",
        "frost", "gleam", "ivory", "jade", "lunar", "maple", "misty", "noble",
        "olive", "pearl", "polar", "rapid", "royal", "sage", "solar", "swift",
        "terra", "tidal", "urban", "velvet", "vivid", "wild", "zenith", "cobalt",
    ];
    const NOUNS: &[&str] = &[
        "atlas", "bridge", "canyon", "comet", "crest", "delta", "eagle", "falcon",
        "fjord", "glacier", "harbor", "horizon", "island", "lagoon", "meadow", "nebula",
        "orbit", "osprey", "peak", "phoenix", "pioneer", "pulse", "quartz", "raven",
        "ridge", "river", "signal", "spark", "summit", "timber", "vector", "voyager",
    ];
    let bytes = *Uuid::new_v4().as_bytes();
    let adj = ADJECTIVES[(bytes[0] as usize) % ADJECTIVES.len()];
    let noun = NOUNS[(bytes[1] as usize) % NOUNS.len()];
    let num = u16::from_be_bytes([bytes[2], bytes[3]]) % 9000 + 1000;
    format!("{}-{}-{}", adj, noun, num)
}

pub fn is_valid_slug(slug: &str) -> bool {
    let len = slug.len();
    (3..=63).contains(&len)
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !slug.starts_with('-')
        && !slug.ends_with('-')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayEndpointSpec {
    pub use_tls: bool,
    pub host: String,
    pub port: u16,
    pub display_url: String,
}

impl RelayEndpointSpec {
    /// Parsea la URL base del Relay configurada en el Servidor:
    /// ej. "https://bridge.midominio.com", "http://54.12.34.56.nip.io", "http://127.0.0.1:8080"
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return Err("La URL del Relay está vacía".to_string());
        }

        let (use_tls, rest, default_port) = if let Some(r) = trimmed.strip_prefix("https://") {
            (true, r, 443u16)
        } else if let Some(r) = trimmed.strip_prefix("http://") {
            (false, r, 80u16)
        } else if let Some(r) = trimmed.strip_prefix("rb://") {
            (true, r, 443u16)
        } else if let Some(r) = trimmed.strip_prefix("rb+http://") {
            (false, r, 8080u16)
        } else {
            (true, trimmed, 443u16)
        };

        let authority = rest.split('/').next().unwrap_or("").trim();
        if authority.is_empty() {
            return Err(format!("Host de Relay inválido: {}", raw));
        }

        let (host, port) = split_host_port(authority, default_port)?;
        let scheme = if use_tls { "https" } else { "http" };
        let display_url = if (use_tls && port == 443) || (!use_tls && port == 80) {
            format!("{}://{}", scheme, host)
        } else {
            format!("{}://{}:{}", scheme, host, port)
        };

        Ok(Self {
            use_tls,
            host,
            port,
            display_url,
        })
    }

    pub fn connect_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn host_header(&self) -> String {
        if (self.use_tls && self.port == 443) || (!self.use_tls && self.port == 80) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayClientUrl {
    pub use_tls: bool,
    pub host: String,
    pub port: u16,
    pub slug: String,
    pub original_url: String,
}

impl RelayClientUrl {
    /// Parsea URLs públicas de túnel generadas por el servidor/relay:
    /// - Subdominio: "https://calm-river-4821.bridge.midominio.com"
    /// - Subdominio nip.io: "http://calm-river-4821.54.12.34.56.nip.io"
    /// - Esquema rb://: "rb://calm-river-4821.bridge.midominio.com"
    /// - Ruta (sin DNS/subdominio): "http://127.0.0.1:8080/calm-river-4821"
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim().trim_end_matches('/');
        let (use_tls, rest, default_port) = if let Some(r) = trimmed.strip_prefix("https://") {
            (true, r, 443u16)
        } else if let Some(r) = trimmed.strip_prefix("http://") {
            (false, r, 80u16)
        } else if let Some(r) = trimmed.strip_prefix("rb://") {
            (true, r, 443u16)
        } else if let Some(r) = trimmed.strip_prefix("rb+http://") {
            (false, r, 8080u16)
        } else {
            return Err("La URL debe comenzar con https://, http:// o rb://".to_string());
        };

        let (authority, path_part) = match rest.split_once('/') {
            Some((a, p)) => (a.trim(), p.trim_matches('/')),
            None => (rest.trim(), ""),
        };
        if authority.is_empty() {
            return Err(format!("URL de túnel inválida: {}", raw));
        }

        let (host, port) = split_host_port(authority, default_port)?;

        // 1. Si hay un segmento de ruta explícito (ej. http://54.12.34.56:8080/amber-falcon-4821)
        let slug = if !path_part.is_empty() {
            let candidate = path_part
                .strip_prefix("_rb/client/")
                .unwrap_or(path_part)
                .split('/')
                .next()
                .unwrap_or("")
                .to_lowercase();
            if !is_valid_slug(&candidate) {
                return Err(format!("Slug de túnel inválido en ruta: {}", candidate));
            }
            candidate
        } else {
            // 2. Subdominio: primer label de <slug>.<base-domain>
            let first_label = host
                .split('.')
                .next()
                .unwrap_or("")
                .to_lowercase();
            if !host.contains('.') || !is_valid_slug(&first_label) {
                return Err(format!(
                    "No se pudo extraer el identificador de túnel de '{}'",
                    raw
                ));
            }
            first_label
        };

        Ok(Self {
            use_tls,
            host,
            port,
            slug,
            original_url: trimmed.to_string(),
        })
    }

    pub fn connect_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    pub fn host_header(&self) -> String {
        if (self.use_tls && self.port == 443) || (!self.use_tls && self.port == 80) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn split_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((ipv6, after)) = rest.split_once(']') else {
            return Err(format!("Dirección IPv6 inválida: {}", authority));
        };
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| format!("Puerto inválido: {}", p))?
        } else {
            default_port
        };
        return Ok((format!("[{}]", ipv6), port));
    }

    if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            if h.is_empty() || port == 0 {
                return Err(format!("Host o puerto inválido: {}", authority));
            }
            return Ok((h.to_lowercase(), port));
        }
    }

    Ok((authority.to_lowercase(), default_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_slot_roundtrips_cleanly() {
        for slot in [1u32, 2, 255, 256, 65_535, 70_000, 1_000_001] {
            let addr = slot_to_virtual_addr(slot);
            assert_eq!(virtual_addr_to_slot(addr), Some(slot));
        }
    }

    #[test]
    fn generates_valid_slugs() {
        let slug = generate_tunnel_slug();
        assert!(is_valid_slug(&slug));
        assert_eq!(slug.split('-').count(), 3);
    }

    #[test]
    fn parses_subdomain_and_path_relay_urls() {
        let sub = RelayClientUrl::parse("https://amber-falcon-4821.bridge.example.com").unwrap();
        assert!(sub.use_tls);
        assert_eq!(sub.host, "amber-falcon-4821.bridge.example.com");
        assert_eq!(sub.port, 443);
        assert_eq!(sub.slug, "amber-falcon-4821");

        let nip = RelayClientUrl::parse("http://calm-river-1234.54.12.34.56.nip.io").unwrap();
        assert!(!nip.use_tls);
        assert_eq!(nip.port, 80);
        assert_eq!(nip.slug, "calm-river-1234");

        let path = RelayClientUrl::parse("http://127.0.0.1:8080/swift-cedar-9001").unwrap();
        assert!(!path.use_tls);
        assert_eq!(path.host, "127.0.0.1");
        assert_eq!(path.port, 8080);
        assert_eq!(path.slug, "swift-cedar-9001");
    }

    #[test]
    fn parses_relay_server_endpoint_specs() {
        let https = RelayEndpointSpec::parse("https://bridge.example.com/").unwrap();
        assert!(https.use_tls);
        assert_eq!(https.host, "bridge.example.com");
        assert_eq!(https.port, 443);
        assert_eq!(https.display_url, "https://bridge.example.com");

        let custom = RelayEndpointSpec::parse("http://127.0.0.1:8080").unwrap();
        assert!(!custom.use_tls);
        assert_eq!(custom.port, 8080);
    }
}
