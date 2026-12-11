//! Request and response bodies of the agent's HTTP API.

use archaic_deploy_core::{ContainerId, ContainerState};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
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
