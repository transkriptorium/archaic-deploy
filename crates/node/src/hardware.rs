//! Facts about this machine: GPUs, CPU, RAM and the free space of the disk
//! under each mount root. No labels: those live in the control's config.

use std::path::PathBuf;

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

/// For each root, the free space of the disk with the longest matching mount
/// point; a root under no known mount is left out.
pub fn hardware(roots: &[PathBuf], gpus: &[GpuInfo]) -> Hardware {
    // A platform sysinfo cannot read reports zero and no disks, not a failure.
    let mut sys = sysinfo::System::new().ok();
    if let Some(s) = sys.as_mut() {
        s.refresh_memory();
    }
    let disks = sysinfo::Disks::new_with_refreshed_list().ok();
    let disks = roots
        .iter()
        .filter_map(|root| {
            let real = root.canonicalize().unwrap_or_else(|_| root.clone());
            let disk = disks
                .as_ref()?
                .iter()
                .filter(|d| real.starts_with(d.mount_point()))
                .max_by_key(|d| d.mount_point().components().count())?;
            Some(DiskFree {
                root: root.display().to_string(),
                free_mib: disk.available_space() / MIB,
            })
        })
        .collect();
    Hardware {
        gpus: gpus.to_vec(),
        cpu_cores: std::thread::available_parallelism().map_or(1, |n| n.get() as u32),
        ram_total_mib: sys.as_ref().map_or(0, |s| s.total_memory()) / MIB,
        ram_free_mib: sys.as_ref().map_or(0, |s| s.available_memory()) / MIB,
        disks,
    }
}
