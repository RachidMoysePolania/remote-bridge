//! Finds a Remote Bridge server and opens a verified QUIC connection to it.
//!
//! Shared by the desktop client and the mobile apps. A server is identified by its TLS
//! fingerprint, not by its address, so the same server can be followed from a LAN address to an
//! overlay network (Tailscale) address and back. This crate knows nothing about how overlay peers
//! are listed: the caller passes a [`PeerLister`].

mod address;
mod discovery;
mod pins;
mod route;
mod tls;

pub use address::{is_overlay_ip, AddressError, Host, ServerAddress, DEFAULT_QUIC_PORT};
pub use discovery::{probe, Found};
pub use pins::{normalize_fingerprint, PinStore};
pub use route::{
    plan, DialError, DialEvent, DialRequest, Dialed, Dialer, PeerLister, Step, Target, Trust, Via,
};
pub use tls::{build_client_config, Expectation, PinChange, TlsReport};
