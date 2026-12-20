//! What a paired node keeps in its state directory: its own key and
//! certificate (`node.key`, `node.crt`) and `control.json`, the control it
//! trusts. The pin is written only by a successful pairing.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use archaic_deploy_core::types::HostName;
use archaic_deploy_fleet::{Fingerprint, Identity};
use serde::{Deserialize, Serialize};

pub const PIN_FILE: &str = "control.json";
pub const KEY_STEM: &str = "node";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlPin {
    /// `host:port` of the control's fleet listener.
    pub control: String,
    pub control_fp: Fingerprint,
    /// The control's next key, pinned beside the current one during rotation.
    pub control_next_fp: Option<Fingerprint>,
    pub node: HostName,
    pub fleet: String,
}

#[derive(Debug)]
pub struct NodeState {
    pub dir: PathBuf,
    pub me: Identity,
    pub control: ControlPin,
}

impl NodeState {
    pub fn load(dir: &Path) -> Result<NodeState, String> {
        let pin = dir.join(PIN_FILE);
        let text = std::fs::read_to_string(&pin).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                "not paired: run archaic-deploy-node pair <bundle>".to_string()
            }
            _ => format!("{}: {e}", pin.display()),
        })?;
        let control = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", pin.display()))?;
        let me = Identity::load(dir, KEY_STEM).map_err(|e| e.to_string())?;
        Ok(NodeState {
            dir: dir.into(),
            me,
            control,
        })
    }
}

/// Writes `control.json` through a 0600 temp file, so it is never half written.
pub fn save_pin(dir: &Path, pin: &ControlPin) -> Result<(), String> {
    write_private(
        dir,
        PIN_FILE,
        &serde_json::to_vec_pretty(pin).expect("pin serialises"),
    )
}

/// Writes `dir/name` through a 0600 temp file and a rename, so it is never half written.
pub fn write_private(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    let (tmp, dest) = (dir.join(format!("{name}.tmp")), dir.join(name));
    let err = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| err(&tmp, e))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| err(&tmp, e))?;
    std::fs::rename(&tmp, &dest).map_err(|e| err(&dest, e))
}

/// The registry credentials file, with the same 0600 rule as the agent's key.
pub fn read_registry_auth(path: &Path) -> Result<String, String> {
    archaic_deploy_agent::read_key_file(path)
}

pub(crate) fn private_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)))
        .map_err(|e| format!("{}: {e}", dir.display()))
}
