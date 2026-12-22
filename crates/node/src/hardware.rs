//! Facts about this machine: GPUs, CPU, RAM and the free space of the disk
//! under each mount root. No labels: those live in the control's config.

use std::path::PathBuf;

use archaic_deploy_agent::figures::disks;
use archaic_deploy_core::{GpuInfo, GpuSource, HostError};
use archaic_deploy_fleet::wire::{DiskFree, Hardware};
use async_trait::async_trait;

const MIB: u64 = 1024 * 1024;

/// A GPU source that may not exist: a host without the NVIDIA driver library
/// has no cards, which is a fact, not an error.
pub struct OptionalGpus<G>(pub Option<G>);

#[async_trait]
impl<G: GpuSource> GpuSource for OptionalGpus<G> {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        match &self.0 {
            Some(g) => g.gpus().await,
            None => Ok(vec![]),
        }
    }
}

/// The heartbeat's facts. RAM that can't be read is 0 here: the field has no other way to say so, and a control that
/// shows it to people asks for the figures instead.
pub fn hardware(roots: &[PathBuf], gpus: &[GpuInfo]) -> Hardware {
    let mut sys = sysinfo::System::new().ok();
    if let Some(s) = sys.as_mut() {
        s.refresh_memory();
    }
    let disks = disks(roots).into_iter().map(|d| DiskFree {
        root: d.root,
        free_mib: d.free_mib,
    });
    Hardware {
        gpus: gpus.to_vec(),
        cpu_cores: std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
        ram_total_mib: sys.as_ref().map_or(0, |s| s.total_memory()) / MIB,
        ram_free_mib: sys.as_ref().map_or(0, |s| s.available_memory()) / MIB,
        disks: disks.collect(),
    }
}
