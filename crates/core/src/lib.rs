//! Shared types for archaic-deploy: the deployment model and `deployments.yaml`.

pub mod apply;
pub mod catalogue;
pub mod config;
pub mod derive;
pub mod figures;
pub mod fit;
pub mod fleet;
pub mod host;
pub mod live;
pub mod manager;
pub mod need;
pub mod place;
pub mod plan;
pub mod ready;
pub mod spec;
pub mod state;
pub mod types;

pub use apply::*;
pub use catalogue::*;
pub use config::*;
pub use derive::*;
pub use figures::*;
pub use fit::*;
pub use fleet::*;
pub use host::*;
pub use live::*;
pub use manager::*;
pub use need::*;
pub use place::*;
pub use plan::*;
pub use ready::*;
pub use spec::*;
pub use state::*;
pub use types::*;
