//! The node daemon: pairs with a control, dials out, heartbeats, reports hardware.

pub mod hardware;
pub mod pair;
pub mod run;
pub mod state;

pub use hardware::{OptionalGpus, hardware};
pub use pair::pair;
pub use run::{RunCfg, run};
pub use state::{ControlPin, NodeState, read_registry_auth};
