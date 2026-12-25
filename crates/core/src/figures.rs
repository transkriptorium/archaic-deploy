//! What a machine and its containers use, for people to look at: nothing is decided from it. What can't be read is
//! `None`, never 0. Unlike the bodies of the tunnel these take fields they don't know, so either side may be newer.

use std::net::IpAddr;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::HostError;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Figures {
    /// Unix seconds of the reading.
    pub at: u64,
    /// Name and version, as in `Debian GNU/Linux 13 (trixie)`.
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub uptime_secs: Option<u64>,
    pub cpu_model: Option<String>,
    pub cpu_cores: Option<u32>,
    /// Of all the cores together, 0 to 100.
    pub cpu_percent: Option<f32>,
    pub ram_total_mib: Option<u64>,
    pub ram_free_mib: Option<u64>,
    pub disks: Vec<DiskFigures>,
    /// Empty: the machine has no card. `None`: it can't be told, or the driver doesn't answer.
    pub cards: Option<Vec<CardFigures>>,
    /// `None` where nothing reads containers.
    pub containers: Option<Vec<ContainerFigures>>,
}

/// The disk that holds `root`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskFigures {
    pub root: String,
    /// Both `None` when the folder is not there.
    pub total_mib: Option<u64>,
    pub free_mib: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CardFigures {
    pub index: u32,
    pub name: Option<String>,
    pub total_mib: Option<u64>,
    pub free_mib: Option<u64>,
    pub use_percent: Option<u32>,
    pub celsius: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContainerFigures {
    pub name: String,
    /// The deployment its label names.
    pub deployment: Option<String>,
    /// The machine's ports that lead to it. None of a container on the machine's own network: it publishes none.
    pub ports: Vec<PublishedPort>,
    pub started_at: Option<u64>,
    pub ram_mib: Option<u64>,
    /// Of all the machine's cores together, 0 to 100.
    pub cpu_percent: Option<f32>,
    /// For whoever adds up over a longer time than between two readings, and may miss some of them.
    pub cpu_total: Option<CpuTotal>,
    /// The cards' memory its processes hold. `None` too when there is no card, or when one part can't be told.
    pub card_mib: Option<u64>,
}

/// Running totals of processor time, in nanoseconds of one core. Between two of them, what `own` grew divided by what `machine` grew is the part of the whole
/// machine that the container used. Both begin anew: `own` with the container, `machine` with the machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CpuTotal {
    pub own: u64,
    pub machine: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(default)]
pub struct PublishedPort {
    /// The machine's address; `0.0.0.0` or `::` for all of them.
    pub ip: Option<IpAddr>,
    pub port: u16,
    /// `tcp`, `udp` or `sctp`.
    pub protocol: String,
}

/// A running container as its runtime reads it; `cpu` needs two readings to say anything.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContainerReading {
    pub id: String,
    pub figures: ContainerFigures,
    /// Nanoseconds of processor time: its own, and the whole machine's.
    pub cpu: Option<(u64, u64)>,
    /// Its processes as the machine numbers them; `None` when not asked or not known.
    pub pids: Option<Vec<u32>>,
}

/// Reads running containers; never changes one.
#[async_trait]
pub trait ReadContainers: Send + Sync {
    /// Of `fleet` only, or all of the machine. `pids`: also their processes. One that does not answer in time has its name
    /// and no figures.
    async fn readings(
        &self,
        fleet: Option<&str>,
        pids: bool,
    ) -> Result<Vec<ContainerReading>, HostError>;
}
