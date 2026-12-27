//! The bodies that cross the tunnel. Every struct refuses unknown fields, so a
//! field one side does not know is an error, never silently dropped.

use std::collections::{BTreeMap, BTreeSet};

use archaic_deploy_core::{
    ApplyStep, ContainerId, Deployment, DeploymentName, GpuInfo, ManagedContainer, PlanItem, Status,
};
use serde::{Deserialize, Serialize};

use crate::Fingerprint;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hardware {
    pub gpus: Vec<GpuInfo>,
    pub cpu_cores: u32,
    pub ram_total_mib: u64,
    pub ram_free_mib: u64,
    pub disks: Vec<DiskFree>,
}

/// Free space on the disk that holds a mount root.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskFree {
    pub root: String,
    pub free_mib: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Heartbeat {
    pub seq: u64,
    /// Unix seconds.
    pub at: u64,
    pub hardware: Hardware,
    pub containers: Vec<ManagedContainer>,
    pub statuses: Vec<Status>,
    /// The plan id of the desired state the node holds.
    pub desired_plan: Option<String>,
    pub key_age_days: u32,
    /// Old containers that end their last calls: a new one of the same deployment has the calls already. They go by themselves, so a
    /// plan leaves them out. Sent only to a control that says its version: an older one refuses a field it does not know.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub draining: Vec<Draining>,
    /// How the node's own updates stand. Sent only to a control that asked for it (`UPDATES_HEADER`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<UpdateReport>,
}

/// The header with which the control says that it reads `Heartbeat::update`.
pub const UPDATES_HEADER: &str = "archaic-deploy-updates";
/// The header of a node's `/node/v1/events` answer that says what it is in an update: `standby` (a new node that proves itself
/// beside the old one) or `charge` (the new node that took over from it).
pub const SUCCESSOR_HEADER: &str = "archaic-deploy-successor";
/// The proof the new node of an update brings: what the old node made for this one handover. The control hands it back with the
/// handover, and only the old node can say whether it is the right one.
pub const TOKEN_HEADER: &str = "archaic-deploy-successor-token";
/// What the standby successor says it was made from, for the control to compare with what the old node reported (`UpdateNow`):
/// the image as it was asked for, and the id of the attempt. A standby that does not match is given no call.
pub const IMAGE_HEADER: &str = "archaic-deploy-successor-image";
pub const ATTEMPT_HEADER: &str = "archaic-deploy-successor-attempt";
/// The id of the new node's container, as Docker has it.
pub const CONTAINER_HEADER: &str = "archaic-deploy-successor-container";

/// What the old node reports of the attempt's token instead of the token: the new node's token is hashed the same way and compared.
pub fn token_hash(token: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `POST /node/v1/abort`: the new node is sent away.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AbortRequest {
    pub why: String,
}

/// `POST /node/v1/handover`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoverRequest {
    pub token: String,
}

/// Where a node stands in an update of itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateReport {
    /// Why this node does not update itself, when it does not.
    pub off: Option<String>,
    /// The update that goes on now.
    pub now: Option<UpdateNow>,
    /// The last one that ended.
    pub last: Option<UpdateDone>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStep {
    /// The new image is being pulled; nothing is held up by it.
    Pulling,
    /// The image is here and the node waits for the control to hold new work back (`POST /node/v1/go`): the pause begins.
    Pausing,
    /// The pause is on: the new node is made and has to be accepted.
    Starting,
    /// The old node gave up its charge; the new one takes it.
    HandingOver,
    /// The new one is in charge and has to stay up for some minutes.
    Proving,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateNow {
    pub image: String,
    pub step: UpdateStep,
    /// The attempt's id, which the new node reads from the state folder and brings back as `ATTEMPT_HEADER`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub attempt: String,
    /// The new node's container, once it is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// The hash of the token that opens the handover, until it is used: the control checks the standby's token against it without
    /// using it up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateDone {
    pub image: String,
    pub ok: bool,
    /// What went wrong, or `None`.
    pub reason: Option<String>,
    /// It failed before the new container was made (the registry did not answer, the pull broke off, no room): that is no fault of
    /// the image, and the control may ask again by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transient: bool,
    /// Unix seconds.
    pub at: u64,
}

/// `POST /node/v1/update`: switch this node to `image`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateCommand {
    /// `registry/repository@sha256:...`: only by digest.
    pub image: String,
    /// The version the control believes it is; the new node checks its own.
    pub version: Option<String>,
    /// An older version than the running one is wanted, said by an admin by name.
    #[serde(default)]
    pub allow_older: bool,
    /// Try an image again that failed before.
    #[serde(default)]
    pub retry: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Draining {
    pub deployment: DeploymentName,
    pub container: ContainerId,
    /// The calls that it still has.
    pub calls: u32,
    /// Unix seconds: then it is stopped, with calls or without.
    pub until: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Start,
    Stop,
}

/// One phase of a plan for one node. No fleet, live or foreign set: the node
/// takes those from its own state, never from the wire.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeApply {
    pub plan_id: String,
    pub plan_hash: String,
    pub actor: String,
    pub phase: Phase,
    pub items: Vec<PlanItem>,
    /// This node's whole desired set once the plan is done, in both phases.
    /// Until a phase stops something, the node keeps supervising it; an item
    /// the phase left alone (skipped) keeps its old declaration.
    pub deployments: Vec<Deployment>,
    pub allow_moves: bool,
    pub force_leases: bool,
    /// Services that stay and need not be ready before something is stopped. Left out when empty: a node of before
    /// refuses a field it does not know.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub proceed_without: BTreeSet<DeploymentName>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyEvent {
    pub plan_id: String,
    pub phase: Phase,
    pub step: ApplyStep,
    /// Unix seconds.
    pub at: u64,
}

/// Control-held lease counts per deployment, for `PUT /node/v1/leases`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Leases(pub BTreeMap<DeploymentName, u32>);

/// `POST /node/v1/rotate`, any combination of:
/// - `rotate_node`: make a new node key now and announce it (`rotate` event);
/// - `control_next_fp`: pin the control's next key beside the current one
///   until the node meets it in a handshake, then drop the old one;
/// - `node_next_fp`: the control stored this announced key as the node's next;
///   the node reconnects on it (409 when it is not the key the node announced).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotateRequest {
    #[serde(default)]
    pub rotate_node: bool,
    #[serde(default)]
    pub control_next_fp: Option<Fingerprint>,
    #[serde(default)]
    pub node_next_fp: Option<Fingerprint>,
}

/// One SSE event on `GET /node/v1/events`: the SSE name is `event`, the JSON
/// in `data` is the payload.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "event",
    content = "data",
    rename_all = "lowercase",
    deny_unknown_fields
)]
pub enum NodeEvent {
    Heartbeat(Heartbeat),
    Apply(ApplyEvent),
    Rotate { node_next_fp: Fingerprint },
}

impl NodeEvent {
    pub fn name(&self) -> &'static str {
        match self {
            NodeEvent::Heartbeat(_) => "heartbeat",
            NodeEvent::Apply(_) => "apply",
            NodeEvent::Rotate { .. } => "rotate",
        }
    }

    /// The node's side: this event as SSE.
    pub fn sse(&self) -> axum::response::sse::Event {
        let mut v = serde_json::to_value(self).expect("wire bodies serialise");
        axum::response::sse::Event::default()
            .event(self.name())
            .data(v["data"].take().to_string())
    }

    /// The control's side: an SSE `event` name and its `data`.
    pub fn parse(name: &str, data: &str) -> Result<NodeEvent, serde_json::Error> {
        let data: serde_json::Value = serde_json::from_str(data)?;
        serde_json::from_value(serde_json::json!({ "event": name, "data": data }))
    }
}
