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
