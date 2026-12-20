//! Fleet identity and pairing: what a node and the control trust each other by.

pub mod accept;
pub mod bundle;
pub mod identity;
pub mod pin;
pub mod tunnel;
pub mod wire;

pub use accept::{AcceptError, Accepted, HANDSHAKE_TIMEOUT, PAIR_PATH, PairingConn, accept};
pub use bundle::{Bundle, BundleError, PAIRING_TTL_SECS, Secret};
pub use identity::{Fingerprint, Identity, IdentityError};
pub use pin::{
    ALPN_NODE, ALPN_PAIR, Pins, client_config, pairing_server_config, peer_fingerprint,
    pinned_server_config,
};
pub use tunnel::{
    CONNECT_PATH, Limits, NodeConn, Served, TunnelError, UPGRADE, accept_upgraded, dial,
    serve_node, sse_events,
};
