//! GPU fit check: compares a request with the free memory NVML reports and names the holders.
//! It never stops or evicts anything.

use std::fmt;

use crate::types::{Deployment, Settings};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GpuHolder {
    pub pid: Option<u32>,
    pub name: String,
    pub used_mib: u64,
    /// The container it runs in, empty when in none; `None`: not known, as from an agent of before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GpuInfo {
    pub index: u32,
    pub total_mib: u64,
    pub free_mib: u64,
    pub holders: Vec<GpuHolder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FitError {
    NoSuchGpu(u32),
    Refused {
        gpu: u32,
        requested_mib: u64,
        free_mib: u64,
        holders: Vec<GpuHolder>,
    },
}

impl fmt::Display for FitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FitError::NoSuchGpu(i) => write!(f, "GPU {i} does not exist on this host"),
            FitError::Refused {
                gpu,
                requested_mib,
                free_mib,
                holders,
            } => {
                write!(
                    f,
                    "GPU {gpu}: {requested_mib} MiB requested, {free_mib} MiB free"
                )?;
                for (i, h) in holders.iter().enumerate() {
                    f.write_str(if i == 0 { "; held by " } else { ", " })?;
                    match h.pid {
                        Some(p) => write!(f, "{} (pid {p}, {} MiB)", h.name, h.used_mib)?,
                        None => write!(f, "{} ({} MiB)", h.name, h.used_mib)?,
                    }
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for FitError {}

/// vLLM asks for a fraction of the card, every other kind for a fixed amount.
pub fn requested_mib(d: &Deployment, gpu: &GpuInfo) -> u64 {
    match &d.settings {
        Settings::Vllm(v) => {
            (f64::from(v.gpu_memory_utilization.into_inner()) * gpu.total_mib as f64).ceil() as u64
        }
        Settings::Service(s) => u64::from(s.gpu_memory_mib),
    }
}

/// Returns the MiB requested. Reads only the free figure; the holders are for the message.
pub fn check_fit(d: &Deployment, gpus: &[GpuInfo]) -> Result<u64, FitError> {
    // A CPU-only placement of a service that asks for no card memory fits a host with none.
    // vLLM, or a service asking for MiB, needs its card even when marked cpu_only.
    if d.placement.cpu_only && matches!(&d.settings, Settings::Service(s) if s.gpu_memory_mib == 0)
    {
        return Ok(0);
    }
    let idx = d.placement.gpu;
    let gpu = gpus
        .iter()
        .find(|g| g.index == idx)
        .ok_or(FitError::NoSuchGpu(idx))?;
    let requested_mib = requested_mib(d, gpu);
    if requested_mib <= gpu.free_mib {
        Ok(requested_mib)
    } else {
        Err(FitError::Refused {
            gpu: idx,
            requested_mib,
            free_mib: gpu.free_mib,
            holders: gpu.holders.clone(),
        })
    }
}
