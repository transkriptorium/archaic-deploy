//! Shared types for archaic-deploy: the deployment model and `deployments.yaml`.

pub mod catalogue;
pub mod config;
pub mod fit;
pub mod host;
pub mod manager;
pub mod need;
pub mod ready;
pub mod spec;
pub mod state;
pub mod types;

pub use catalogue::*;
pub use config::*;
pub use fit::*;
pub use host::*;
pub use manager::*;
pub use need::*;
pub use ready::*;
pub use spec::*;
pub use state::*;
pub use types::*;
