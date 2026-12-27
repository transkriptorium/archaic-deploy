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
/// The key a rotation moves to, beside `node.*` until the control accepted it.
pub const NEXT_STEM: &str = "next";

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
        Self::load_with(dir, true)
    }

    /// As `load`; without `repair` it writes nothing, and a folder that needs repair is an error. For a node that is not in charge.
    pub fn load_with(dir: &Path, repair: bool) -> Result<NodeState, String> {
        let control = read_pin(dir)?;
        let me = match Identity::load(dir, KEY_STEM) {
            Ok(me) => me,
            // A crash inside the promotion's two renames: `node.key` already is
            // the next key and `node.crt` is not yet. Finish it.
            Err(e) => match Identity::load(dir, NEXT_STEM) {
                Ok(next) if repair && same_file(dir, "node.key", "next.key") => {
                    next.save(dir, KEY_STEM).map_err(|e| e.to_string())?;
                    next
                }
                _ => return Err(e.to_string()),
            },
        };
        // A crash after the promotion, before the next key's files were removed.
        if repair
            && Identity::load(dir, NEXT_STEM).is_ok_and(|n| n.fingerprint() == me.fingerprint())
        {
            remove_next(dir)?;
        }
        Ok(NodeState {
            dir: dir.into(),
            me,
            control,
        })
    }
}

/// `control.json`, which only a pairing and a control rotation write.
pub fn read_pin(dir: &Path) -> Result<ControlPin, String> {
    let pin = dir.join(PIN_FILE);
    let text = std::fs::read_to_string(&pin).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            "not paired: run archaic-deploy-node pair <bundle>".to_string()
        }
        _ => format!("{}: {e}", pin.display()),
    })?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", pin.display()))
}

fn same_file(dir: &Path, a: &str, b: &str) -> bool {
    matches!((std::fs::read(dir.join(a)), std::fs::read(dir.join(b))), (Ok(x), Ok(y)) if x == y)
}

/// Deletes `next.key` and `next.crt`, the key first.
pub(crate) fn remove_next(dir: &Path) -> Result<(), String> {
    for f in ["next.key", "next.crt"] {
        match std::fs::remove_file(dir.join(f)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{f}: {e}")),
            _ => {}
        }
    }
    Ok(())
}

/// Writes `control.json` through a 0600 temp file, so it is never half written.
pub fn save_pin(dir: &Path, pin: &ControlPin) -> Result<(), String> {
    write_private(
        dir,
        PIN_FILE,
        &serde_json::to_vec_pretty(pin).expect("pin serialises"),
    )
}

/// `write_private` for a node at work, on a thread of its own. A disk can stand still for many seconds, and on a thread of the runtime
/// that would hold up more than its own task: the one that serves the tunnel can wait in the same thread's queue.
pub(crate) async fn write_apart(dir: &Path, name: &'static str, bytes: Vec<u8>) -> bool {
    let dir = dir.to_owned();
    let write = tokio::task::spawn_blocking(move || write_private(&dir, name, &bytes));
    match write.await.unwrap_or_else(|e| Err(format!("{name}: {e}"))) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("{e}");
            false
        }
    }
}

/// Writes `dir/name` through a 0600 temp file and a rename, so it is never half written.
pub fn write_private(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    #[cfg(test)]
    crate::a_slow_disk::stand_still();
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
