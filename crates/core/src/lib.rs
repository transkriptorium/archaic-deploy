//! Shared types for archaic-deploy: the deployment model and `deployments.yaml`.

pub mod config;
pub mod fit;
pub mod ready;
pub mod state;
pub mod types;

pub use config::*;
pub use fit::*;
pub use ready::*;
pub use state::*;
pub use types::*;
