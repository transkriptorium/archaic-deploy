//! Fleet identity and pairing: what a node and the control trust each other by.

pub mod bundle;
pub mod identity;

pub use bundle::{Bundle, BundleError, PAIRING_TTL_SECS, Secret};
pub use identity::{Fingerprint, Identity, IdentityError};
