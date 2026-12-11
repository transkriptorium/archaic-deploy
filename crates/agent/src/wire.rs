//! Request and response bodies of the agent's HTTP API.

use archaic_deploy_core::{ContainerId, ContainerState};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
    #[serde(default)]
    pub code: ErrorCode,
}

/// What kind of refusal this is, so clients do not match on message text.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NotFound,
    Policy,
    #[default]
    Other,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StartResponse {
    pub id: ContainerId,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StateResponse {
    pub state: ContainerState,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LogsResponse {
    pub lines: Vec<String>,
}
