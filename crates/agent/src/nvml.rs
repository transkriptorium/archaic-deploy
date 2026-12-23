//! GPU memory and holders from NVML, loaded at runtime so the agent builds and runs without it.

use archaic_deploy_core::{CardFigures, GpuHolder, GpuInfo, GpuSource, HostError};
use async_trait::async_trait;
use nvml_wrapper::enums::device::UsedGpuMemory;
use nvml_wrapper::struct_wrappers::device::ProcessInfo;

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

/// The container that `/proc/<pid>/cgroup` names, empty when the process is in none. `None` when it cannot be told: from inside a
/// container the paths may begin at its own.
fn container_of(cgroup: &str) -> Option<String> {
    let id = |w: &&str| w.len() == 64 && w.bytes().all(|b| b.is_ascii_hexdigit());
    let mut words = cgroup.split(|c: char| !c.is_ascii_alphanumeric());
    if let Some(c) = words.find(id) {
        return Some(c.to_owned());
    }
    let mut paths = cgroup.lines().filter_map(|l| l.splitn(3, ':').nth(2));
    let own = |p: &str| p == "/" || p.starts_with("/..");
    (!cgroup.trim().is_empty() && !paths.any(own)).then(String::new)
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
                        container: std::fs::read_to_string(format!("/proc/{}/cgroup", p.pid))
                            .ok()
                            .and_then(|s| container_of(&s)),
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

/// A card and the memory each process holds of it; `None` where the driver does not say.
pub type CardReading = (CardFigures, Option<Vec<(u32, Option<u64>)>>);

/// Reads the cards for people to look at. One figure the driver refuses leaves the others.
pub trait ReadCards: Send + Sync {
    fn cards(&self) -> Result<Vec<CardReading>, HostError>;
}

impl ReadCards for Nvml {
    fn cards(&self) -> Result<Vec<CardReading>, HostError> {
        let count = self
            .0
            .device_count()
            .map_err(|e| nvml_err("device count", e))?;
        let read = |index| {
            let Ok(dev) = self.0.device_by_index(index) else {
                return (
                    CardFigures {
                        index,
                        ..Default::default()
                    },
                    None,
                );
            };
            let mem = dev.memory_info().ok();
            let card = CardFigures {
                index,
                name: dev.name().ok(),
                total_mib: mem.as_ref().map(|m| m.total / MIB),
                free_mib: mem.as_ref().map(|m| m.free / MIB),
                use_percent: dev.utilization_rates().ok().map(|u| u.gpu),
                celsius: dev
                    .temperature(nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu)
                    .ok(),
            };
            let one = |p: ProcessInfo| match p.used_gpu_memory {
                UsedGpuMemory::Used(b) => (p.pid, Some(b / MIB)),
                UsedGpuMemory::Unavailable => (p.pid, None),
            };
            let held = dev.running_compute_processes().ok();
            (card, held.map(|h| h.into_iter().map(one).collect()))
        };
        Ok((0..count).map(read).collect())
    }
}

pub struct NvmlGpus<N: NvmlApi>(pub N);

#[async_trait]
impl<N: NvmlApi> GpuSource for NvmlGpus<N> {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        self.0.devices()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_container_of_a_process_is_read_from_its_cgroup() {
        let id = "0123456789abcdef".repeat(4);
        for path in [
            format!("0::/system.slice/docker-{id}.scope\n"),
            format!("12:memory:/docker/{id}\n11:cpu:/docker/{id}\n"),
        ] {
            assert_eq!(container_of(&path), Some(id.clone()), "{path}");
        }
        assert_eq!(
            container_of("0::/user.slice/user-1000.slice\n"),
            Some(String::new())
        );
        for unknown in ["", "0::/\n", "0::/../../init.scope\n"] {
            assert_eq!(container_of(unknown), None, "{unknown}");
        }
    }
}
