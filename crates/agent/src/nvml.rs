//! GPU memory and holders from NVML, loaded at runtime so the agent builds and runs without it.

use archaic_deploy_core::{GpuHolder, GpuInfo, GpuSource, HostError};
use async_trait::async_trait;
use nvml_wrapper::enums::device::UsedGpuMemory;

const MIB: u64 = 1024 * 1024;

pub trait NvmlApi: Send + Sync {
    fn devices(&self) -> Result<Vec<GpuInfo>, HostError>;
}

pub struct Nvml(nvml_wrapper::Nvml);

fn nvml_err(what: &str, e: impl std::fmt::Display) -> HostError {
    HostError::Other(format!("NVML {what}: {e}"))
}

impl Nvml {
    /// Fails with `HostError::Other` when the NVIDIA driver library cannot be loaded.
    pub fn new() -> Result<Self, HostError> {
        nvml_wrapper::Nvml::init().map(Self).map_err(|e| {
            nvml_err(
                "cannot load (is the NVIDIA driver library libnvidia-ml installed?)",
                e,
            )
        })
    }
}

impl NvmlApi for Nvml {
    fn devices(&self) -> Result<Vec<GpuInfo>, HostError> {
        let count = self
            .0
            .device_count()
            .map_err(|e| nvml_err("device count", e))?;
        (0..count)
            .map(|index| {
                let dev = self
                    .0
                    .device_by_index(index)
                    .map_err(|e| nvml_err("device", e))?;
                let mem = dev.memory_info().map_err(|e| nvml_err("memory info", e))?;
                let holders = dev
                    .running_compute_processes()
                    .map_err(|e| nvml_err("compute processes", e))?
                    .into_iter()
                    .map(|p| GpuHolder {
                        pid: Some(p.pid),
                        name: std::fs::read_to_string(format!("/proc/{}/comm", p.pid))
                            .map_or_else(|_| format!("pid {}", p.pid), |s| s.trim().to_string()),
                        used_mib: match p.used_gpu_memory {
                            UsedGpuMemory::Used(b) => b / MIB,
                            UsedGpuMemory::Unavailable => 0,
                        },
                    })
                    .collect();
                Ok(GpuInfo {
                    index,
                    total_mib: mem.total / MIB,
                    free_mib: mem.free / MIB,
                    holders,
                })
            })
            .collect()
    }
}

pub struct NvmlGpus<N: NvmlApi>(pub N);

#[async_trait]
impl<N: NvmlApi> GpuSource for NvmlGpus<N> {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        self.0.devices()
    }
}
