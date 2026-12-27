//! The node daemon: pairs with a control, dials out, heartbeats, reports hardware.

#[cfg(test)]
mod a_slow_disk;
pub mod apply;
pub mod charge;
mod drain;
pub mod hardware;
pub mod owned;
pub mod pair;
pub mod policy;
pub mod routes;
pub mod run;
pub mod standby;
pub mod state;
mod svc;
pub mod update;

// the helpers of the tests name this crate from outside
#[cfg(test)]
extern crate self as archaic_deploy_node;

pub use apply::{DESIRED_FILE, Desired, Kept, Node, Refusal};
pub use charge::Charge;
pub use hardware::{OptionalGpus, hardware};
pub use owned::{owned_containers, stop_owned};
pub use pair::pair;
pub use policy::PolicyHost;
pub use run::{End, MAX_KEY_AGE_DAYS, RunCfg, rotate, run, run_to_end};
pub use state::{ControlPin, NodeState, read_pin, read_registry_auth};
pub use update::{UpdateCfg, Updater};

/// The exit code of `run` after the control unpaired the node. A systemd unit sets
/// `RestartPreventExitStatus=3` (with `Restart=on-failure`), so it does not restart.
pub const EXIT_UNPAIRED: i32 = 3;

/// The node's own bridge network: services join it, and cannot reach each other.
pub const NETWORK: &str = "archaic-deploy-node";

/// Forgets the control: with `stop`, first stops this fleet's containers (and
/// only those); then deletes the pin, keys, certificates and desired set.
pub async fn unpair(
    dir: &std::path::Path,
    stop: Option<&dyn archaic_deploy_core::ContainerRuntime>,
) -> Result<(), String> {
    if let Some(host) = stop {
        let state = NodeState::load(dir)?;
        stop_owned(host, &state.control.fleet)
            .await
            .map_err(|e| e.to_string())?;
    }
    for f in [
        "control.json",
        "node.key",
        "node.crt",
        "next.key",
        "next.crt",
        DESIRED_FILE,
        crate::drain::FILE,
        crate::update::RECORD,
    ] {
        match std::fs::remove_file(dir.join(f)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{f}: {e}")),
            _ => {}
        }
    }
    Ok(())
}
