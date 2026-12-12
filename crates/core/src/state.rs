//! Deployment lifecycle: one pure transition function.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Pending,
    Starting,
    Loading,
    Ready,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    ContainerStarted,
    HealthUp,
    HealthDown,
    BecameReady,
    Mismatch(String),
    ContainerGone(String),
    /// Also ends a `Loading` that never became ready.
    StartTimeout,
    FitRefused(String),
    StopRequested,
    Restart,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("cannot apply {event:?} while {from:?}")]
pub struct BadTransition {
    pub from: State,
    pub event: Event,
}

pub fn transition(from: State, ev: &Event) -> Result<State, BadTransition> {
    use Event::*;
    use State::*;
    Ok(match (from, ev) {
        (Pending, ContainerStarted) => Starting,
        (Pending, FitRefused(_)) => Failed,
        (Starting, HealthUp) => Loading,
        (Loading, BecameReady) => Ready,
        (Ready, HealthDown) => Loading,
        (Starting | Loading | Ready, ContainerGone(_) | StartTimeout | Mismatch(_)) => Failed,
        (Pending | Starting | Loading | Ready | Failed, StopRequested) => Stopped,
        (Failed | Stopped, Restart) => Pending,
        _ => {
            return Err(BadTransition {
                from,
                event: ev.clone(),
            });
        }
    })
}
