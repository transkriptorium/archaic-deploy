//! What this machine and its containers use, read in the background: whoever asks gets the last reading at once.
//! The agent, the node and a program that only wants to know its own machine share it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use archaic_deploy_core::{
    CardFigures, ContainerFigures, ContainerReading, DiskFigures, Figures, HostError,
    ReadContainers,
};
use sysinfo::System;

use crate::nvml::{CardReading, Nvml, ReadCards};

const MIB: u64 = 1024 * 1024;
const EVERY: Duration = Duration::from_secs(10);
/// The longest the containers may take to be read.
const CONTAINERS_WAIT: Duration = Duration::from_secs(8);
/// In a container, where the machine's own `/etc/os-release` may be mounted (read-only).
const HOST_OS_RELEASE: &str = "/host/os-release";

/// What two readings are compared by.
#[derive(Default)]
struct Last {
    sys: Option<System>,
    /// By container, its processor time and the machine's.
    cpu: HashMap<String, (u64, u64)>,
}

pub struct Sampler {
    roots: Vec<PathBuf>,
    cards: Option<Arc<dyn ReadCards>>,
    containers: Option<Arc<dyn ReadContainers>>,
    last: Arc<Mutex<Last>>,
    latest: Mutex<Option<Figures>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For each root, the disk with the longest matching mount point; a root under no known mount is left out.
pub fn disks(roots: &[PathBuf]) -> Vec<DiskFigures> {
    let Ok(disks) = sysinfo::Disks::new_with_refreshed_list() else {
        return vec![];
    };
    let of = |root: &PathBuf| {
        let real = root.canonicalize().unwrap_or_else(|_| root.clone());
        let disk = disks
            .iter()
            .filter(|d| real.starts_with(d.mount_point()))
            .max_by_key(|d| d.mount_point().components().count())?;
        Some(DiskFigures {
            root: root.display().to_string(),
            total_mib: disk.total_space() / MIB,
            free_mib: disk.available_space() / MIB,
        })
    };
    roots.iter().filter_map(of).collect()
}

/// `PRETTY_NAME` of an os-release file.
fn pretty_name(text: &str) -> Option<String> {
    let line = text.lines().find_map(|l| l.strip_prefix("PRETTY_NAME="))?;
    let name = line.trim().trim_matches(['"', '\'']);
    (!name.is_empty()).then(|| name.to_owned())
}

/// The machine's system. A container's own file names the image it is built from, so there only a mounted one counts.
fn os() -> Option<String> {
    let inside = ["/.dockerenv", "/run/.containerenv"];
    let own = (!inside.iter().any(|p| Path::new(p).exists())).then_some("/etc/os-release");
    let mut files = std::iter::once(HOST_OS_RELEASE).chain(own);
    files.find_map(|f| pretty_name(&std::fs::read_to_string(f).ok()?))
}

/// Whether the machine has an NVIDIA card, driver or not; `None` when the devices can't be listed.
fn has_nvidia() -> Option<bool> {
    let mut devices = std::fs::read_dir("/sys/bus/pci/devices").ok()?.flatten();
    Some(devices.any(|d| {
        let is = |file: &str, start: &str| {
            std::fs::read_to_string(d.path().join(file)).is_ok_and(|v| v.starts_with(start))
        };
        is("vendor", "0x10de") && is("class", "0x03")
    }))
}

/// Of the machine's processor time since the last reading, the container's part. `None` without one, or after a restart.
fn cpu_percent(then: Option<&(u64, u64)>, now: (u64, u64)) -> Option<f32> {
    let (own, all) = then?;
    let own = now.0.checked_sub(*own)?;
    let all = now.1.checked_sub(*all).filter(|a| *a > 0)?;
    Some((own as f64 / all as f64 * 100.0).min(100.0) as f32)
}

/// What the processes of a container hold of all cards. `None` as soon as one part is not known.
fn card_mib(held: Option<&[(u32, Option<u64>)]>, pids: Option<&[u32]>) -> Option<u64> {
    let (held, pids) = (held?, pids?);
    // a driver that can't tell the processes apart numbers them 0
    if held.iter().any(|(pid, _)| *pid == 0) {
        return None;
    }
    held.iter()
        .filter(|(pid, _)| pids.contains(pid))
        .map(|(_, mib)| *mib)
        .sum()
}

/// The machine's own part; blocks for a moment.
fn machine(last: &mut Last, roots: &[PathBuf]) -> Figures {
    if last.sys.is_none() {
        // use is a difference between two looks: the first one is made here
        last.sys = System::new().ok();
        if let Some(s) = &mut last.sys {
            s.refresh_cpu_usage();
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        }
    }
    let known = |mib: u64| (mib > 0).then_some(mib);
    let mut f = Figures {
        at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        os: os(),
        kernel: System::kernel_version().ok(),
        uptime_secs: System::uptime().ok(),
        disks: disks(roots),
        ..Default::default()
    };
    if let Some(s) = &mut last.sys {
        s.refresh_cpu_usage();
        s.refresh_memory();
        let cpus = s.cpus();
        f.cpu_cores = known(cpus.len() as u64).map(|n| n as u32);
        f.cpu_percent = f.cpu_cores.map(|_| s.global_cpu_usage());
        let model = cpus.first().map(|c| c.brand().trim().to_owned());
        f.cpu_model = model.filter(|m| !m.is_empty());
        f.ram_total_mib = known(s.total_memory() / MIB);
        // none free is possible, but not of a memory that can't be read
        f.ram_free_mib = f.ram_total_mib.map(|_| s.available_memory() / MIB);
    }
    f
}

impl Sampler {
    /// `roots`: the folders whose disks it tells.
    pub fn new(roots: Vec<PathBuf>) -> Self {
        let nvml = Nvml::new().ok();
        Self {
            roots,
            cards: nvml.map(|n| Arc::new(n) as _),
            containers: None,
            last: Default::default(),
            latest: Default::default(),
        }
    }

    pub fn with_containers(self, c: Arc<dyn ReadContainers>) -> Self {
        Self {
            containers: Some(c),
            ..self
        }
    }

    /// Other cards than the driver's (tests).
    pub fn with_cards(self, c: Arc<dyn ReadCards>) -> Self {
        Self {
            cards: Some(c),
            ..self
        }
    }

    /// The last reading; `None` before the first.
    pub fn latest(&self) -> Option<Figures> {
        lock(&self.latest).clone()
    }

    /// Reads every 10 s for the life of the process.
    pub async fn run(self: Arc<Self>) {
        loop {
            self.sample().await;
            tokio::time::sleep(EVERY).await;
        }
    }

    pub async fn sample(&self) {
        let (last, roots) = (self.last.clone(), self.roots.clone());
        let own = tokio::task::spawn_blocking(move || machine(&mut lock(&last), &roots)).await;
        let mut f = own.unwrap_or_default();
        let read: Option<Vec<CardReading>> = match self.cards.clone() {
            Some(c) => {
                let read = tokio::task::spawn_blocking(move || c.cards()).await;
                read.ok().and_then(Result::ok)
            }
            // no driver to ask: no card, or one that can't be read
            None => (has_nvidia() == Some(false)).then(Vec::new),
        };
        let held: Option<Vec<_>> = read
            .as_ref()
            .map(|r| r.iter().flat_map(|(_, h)| h.iter().copied()).collect());
        f.cards = read.map(|r| r.into_iter().map(|(c, _)| c).collect::<Vec<CardFigures>>());
        if let Some(c) = &self.containers {
            let pids = held.as_ref().is_some_and(|h| !h.is_empty());
            let late = |_| Err(HostError::Unreachable("no answer in time".into()));
            let read = tokio::time::timeout(CONTAINERS_WAIT, c.readings(pids)).await;
            let read = read.unwrap_or_else(late).ok();
            f.containers = read.map(|r| self.containers(r, held.as_deref()));
        }
        *lock(&self.latest) = Some(f);
    }

    fn containers(
        &self,
        read: Vec<ContainerReading>,
        held: Option<&[(u32, Option<u64>)]>,
    ) -> Vec<ContainerFigures> {
        let mut last = lock(&self.last);
        let then = std::mem::take(&mut last.cpu);
        let mut all: Vec<_> = read
            .into_iter()
            .map(|r| {
                let mut f = r.figures;
                if let Some(now) = r.cpu {
                    f.cpu_percent = cpu_percent(then.get(&r.id), now);
                    last.cpu.insert(r.id, now);
                }
                f.card_mib = match held {
                    // nothing on any card, and there is nothing to match
                    Some([]) => Some(0),
                    _ => card_mib(held, r.pids.as_deref()),
                };
                f
            })
            .collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processor_use_is_the_part_of_the_machine_since_the_last_reading() {
        for (then, now, want) in [
            (Some((100, 1_000)), (150, 1_200), Some(25.0)),
            (None, (150, 1_200), None),
            // it was started anew, or nothing passed
            (Some((100, 1_000)), (10, 1_200), None),
            (Some((100, 1_000)), (100, 1_000), None),
        ] {
            assert_eq!(cpu_percent(then.as_ref(), now), want, "{then:?} {now:?}");
        }
    }

    #[test]
    fn card_memory_is_known_whole_or_not_at_all() {
        let held = [(7, Some(100)), (8, Some(20)), (9, Some(3))];
        let all = Some(&held[..]);
        for (held, pids, want) in [
            (all, Some(&[7, 9, 50][..]), Some(103)),
            (all, Some(&[50][..]), Some(0)),
            (all, None, None),
            (None, Some(&[7][..]), None),
            (Some(&[(7, None)][..]), Some(&[7][..]), None),
            (Some(&[(0, Some(5))][..]), Some(&[7][..]), None),
        ] {
            assert_eq!(card_mib(held, pids), want, "{held:?} {pids:?}");
        }
    }

    #[test]
    fn the_system_is_named_by_its_pretty_name() {
        let f = "NAME=\"X\"\nPRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\nID=debian\n";
        assert_eq!(
            pretty_name(f).as_deref(),
            Some("Debian GNU/Linux 13 (trixie)")
        );
        assert_eq!(pretty_name("PRETTY_NAME=\"\"\n"), None);
    }
}
