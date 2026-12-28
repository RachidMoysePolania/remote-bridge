use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

pub const DEFAULT_QUIC_PORT: u16 = 4433;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Host {
    Ip(IpAddr),
    Name(String),
}

/// Where to reach a server: `IP`, `IP:PORT`, `name`, `name:PORT` or `[IPv6]:PORT`.
///
/// The display form is also the key in `known_servers.txt`, so for numeric addresses it must stay
/// identical to `SocketAddr`'s.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServerAddress {
    pub host: Host,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressError(pub String);

impl fmt::Display for AddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid server address: {}", self.0)
    }
}

impl std::error::Error for AddressError {}

impl ServerAddress {
    /// True for a numeric address outside the overlay range, i.e. one that Tailscale can replace.
    pub fn is_plain_ip(&self) -> bool {
        matches!(self.host, Host::Ip(ip) if !ip.is_loopback() && !is_overlay_ip(ip))
    }

    pub fn is_loopback(&self) -> bool {
        matches!(self.host, Host::Ip(ip) if ip.is_loopback())
    }

    /// Names resolve to IPv4 only, because the server listens on `0.0.0.0`.
    pub async fn resolve(&self) -> std::io::Result<Vec<SocketAddr>> {
        match &self.host {
            Host::Ip(ip) => Ok(vec![SocketAddr::new(*ip, self.port)]),
            Host::Name(name) => {
                let mut addrs: Vec<SocketAddr> =
                    tokio::net::lookup_host((name.as_str(), self.port))
                        .await?
                        .filter(SocketAddr::is_ipv4)
                        .collect();
                addrs.dedup();
                Ok(addrs)
            }
        }
    }
}

impl From<SocketAddr> for ServerAddress {
    fn from(addr: SocketAddr) -> Self {
        Self {
            host: Host::Ip(addr.ip()),
            port: addr.port(),
        }
    }
}

impl fmt::Display for ServerAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            Host::Ip(ip) => SocketAddr::new(*ip, self.port).fmt(f),
            Host::Name(name) => write!(f, "{}:{}", name, self.port),
        }
    }
}

impl FromStr for ServerAddress {
    type Err = AddressError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let s = raw.trim();
        let err = || AddressError(raw.to_string());

        if let Ok(addr) = s.parse::<SocketAddr>() {
            return if addr.port() == 0 {
                Err(err())
            } else {
                Ok(addr.into())
            };
        }
        let bare = s
            .strip_prefix('[')
            .and_then(|r| r.strip_suffix(']'))
            .unwrap_or(s);
        if let Ok(ip) = bare.parse::<IpAddr>() {
            return Ok(Self {
                host: Host::Ip(ip),
                port: DEFAULT_QUIC_PORT,
            });
        }

        let (name, port) = match s.split_once(':') {
            Some((name, port)) => (
                name,
                port.parse::<u16>()
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(err)?,
            ),
            None => (s, DEFAULT_QUIC_PORT),
        };
        let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
        if !is_valid_hostname(&name) {
            return Err(err());
        }
        Ok(Self {
            host: Host::Name(name),
            port,
        })
    }
}

fn is_valid_hostname(name: &str) -> bool {
    let labels_ok = !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
    // A mistyped IPv4 such as `192.168.1` must be an error, not a DNS lookup.
    let last_is_numeric = name
        .rsplit('.')
        .next()
        .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()));
    labels_ok && !last_is_numeric
}

/// Address ranges Tailscale assigns from. Carriers also use 100.64.0.0/10 for CGNAT, so a match
/// means "could be Tailscale" and never proves it.
pub fn is_overlay_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.octets()[0] == 100 && (v4.octets()[1] & 0xC0) == 64,
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> ServerAddress {
        s.parse().unwrap()
    }

    #[test]
    fn numeric_addresses_keep_their_known_servers_key() {
        for raw in ["192.168.1.50:4433", "100.101.102.103:5000", "[::1]:4433"] {
            assert_eq!(parse(raw).to_string(), raw);
            assert_eq!(
                parse(raw).to_string(),
                raw.parse::<SocketAddr>().unwrap().to_string()
            );
        }
    }

    #[test]
    fn port_defaults_to_4433() {
        assert_eq!(parse("100.101.102.103").to_string(), "100.101.102.103:4433");
        assert_eq!(parse("::1").to_string(), "[::1]:4433");
        assert_eq!(parse("[::1]").to_string(), "[::1]:4433");
        assert_eq!(parse("cachyos").to_string(), "cachyos:4433");
    }

    #[test]
    fn magicdns_names_are_normalized() {
        let expected = "cachyos.tail1234.ts.net:4433";
        assert_eq!(parse("cachyos.tail1234.ts.net").to_string(), expected);
        assert_eq!(
            parse(" CachyOS.Tail1234.ts.net.:4433 ").to_string(),
            expected
        );
        assert_eq!(parse("my-pc:5000").port, 5000);
    }

    #[test]
    fn malformed_addresses_are_rejected() {
        for raw in [
            "",
            "   ",
            ":4433",
            "192.168.1",
            "192.168.1:4433",
            "1.2.3.4.5",
            "999.1.1.1:4433",
            "host:0",
            "1.2.3.4:0",
            "host:70000",
            "host:abc",
            "-host",
            "ho st",
            "a..b",
            "host/path",
            "user@host",
            "a:b:c",
        ] {
            assert!(raw.parse::<ServerAddress>().is_err(), "accepted {raw:?}");
        }
    }

    #[test]
    fn overlay_range_boundaries() {
        for (ip, expected) in [
            ("100.63.255.255", false),
            ("100.64.0.0", true),
            ("100.127.255.255", true),
            ("100.128.0.0", false),
            ("192.168.1.1", false),
            ("fd7a:115c:a1e0::1", true),
            ("fd7a:115c:a1e1::1", false),
        ] {
            assert_eq!(is_overlay_ip(ip.parse().unwrap()), expected, "{ip}");
        }
    }
}
