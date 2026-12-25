//! What this machine and its containers use, read in the background: whoever asks gets the last reading at once. The node
//! and the control share it. A part that hangs (a driver, a dead network disk) is not asked again while it does, is not
//! known meanwhile, and holds up no other.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use archaic_deploy_core::{
    ContainerFigures, ContainerReading, CpuTotal, DiskFigures, Figures, HostError, ReadContainers,
};
use sysinfo::System;
use tokio::task::JoinHandle;

use crate::nvml::{CardReading, Nvml, ReadCards};

const MIB: u64 = 1024 * 1024;
const EVERY: Duration = Duration::from_secs(10);
/// The longest a part of the machine may take to be read.
const PART_WAIT: Duration = Duration::from_secs(3);
/// The longest the containers may take together.
const CONTAINERS_WAIT: Duration = Duration::from_secs(20);
/// A reading older than this is none.
const STALE: Duration = Duration::from_secs(60);
/// How long a driver that could not be loaded is left alone.
const DRIVER_AGAIN: Duration = Duration::from_secs(60);
/// In a container, where the machine's own `/etc/os-release` may be mounted (read-only).
const HOST_OS_RELEASE: &str = "/host/os-release";
/// The machine's own process numbers: the first namespace of every Linux has this number.
const HOST_PIDS: &str = "pid:[4026531836]";

/// Something that is read on a thread of its own, once at a time.
struct Part<T>(tokio::sync::Mutex<Option<JoinHandle<T>>>);

impl<T> Default for Part<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<T: Send + 'static> Part<T> {
    /// `None` when it takes too long or died, and as long as an earlier reading still hangs.
    async fn read(&self, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let mut running = self.0.lock().await;
        // what a late one brings is old
        if running.as_ref().is_some_and(|h| !h.is_finished()) {
            return None;
        }
        let mut now = tokio::task::spawn_blocking(f);
        match tokio::time::timeout(PART_WAIT, &mut now).await {
            Ok(done) => {
                *running = None;
                done.ok()
            }
            Err(_) => {
                *running = Some(now);
                None
            }
        }
    }
}

/// The driver, loaded when it can be.
#[derive(Default)]
struct Driver {
    cards: Option<Arc<dyn ReadCards>>,
    tried: Option<Instant>,
}

pub struct Sampler {
    roots: Vec<PathBuf>,
    fleet: Option<String>,
    containers: Option<Arc<dyn ReadContainers>>,
    /// Whether processes are numbered here as the driver and Docker number them.
    host_pids: bool,
    driver: Arc<Mutex<Driver>>,
    sys: Arc<Mutex<Option<System>>>,
    /// By container, its processor time and the machine's at the last reading.
    cpu: Mutex<HashMap<String, (u64, u64)>>,
    own: Part<Figures>,
    disks: Part<Vec<DiskFigures>>,
    cards: Part<Option<Vec<CardReading>>>,
    latest: Mutex<Option<(Instant, Figures)>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For each root, the disk with the longest matching mount point. Of one that is not there nothing is known.
fn disks(roots: &[PathBuf]) -> Vec<DiskFigures> {
    let disks = sysinfo::Disks::new_with_refreshed_list().ok();
    let of = |root: &PathBuf| {
        let mut f = DiskFigures {
            root: root.display().to_string(),
            ..Default::default()
        };
        if let (Ok(real), Some(disks)) = (root.canonicalize(), &disks) {
            let holds = disks.iter().filter(|d| real.starts_with(d.mount_point()));
            let disk = holds.max_by_key(|d| d.mount_point().components().count());
            f.total_mib = disk.map(|d| d.total_space() / MIB);
            f.free_mib = disk.map(|d| d.available_space() / MIB);
        }
        f
    };
    roots.iter().map(of).collect()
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
fn machine(sys: &mut Option<System>) -> Figures {
    if sys.is_none() {
        // use is a difference between two looks: the first one is made here
        *sys = System::new().ok();
        if let Some(s) = sys {
            s.refresh_cpu_usage();
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        }
    }
    let known = |mib: u64| (mib > 0).then_some(mib);
    let mut f = Figures {
        os: os(),
        kernel: System::kernel_version().ok(),
        uptime_secs: System::uptime().ok(),
        ..Default::default()
    };
    if let Some(s) = sys {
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

/// The cards, `None` when they can't be told.
fn cards(driver: &Mutex<Driver>) -> Option<Vec<CardReading>> {
    let loaded = {
        let mut d = lock(driver);
        let again = d.tried.is_none_or(|t| t.elapsed() >= DRIVER_AGAIN);
        if d.cards.is_none() && again {
            d.tried = Some(Instant::now());
            d.cards = Nvml::new().ok().map(|n| Arc::new(n) as _);
        }
        d.cards.clone()
    };
    match loaded {
        Some(c) => c.cards().ok(),
        // no driver to ask: no card, or one that can't be read
        None => (has_nvidia() == Some(false)).then(Vec::new),
    }
}

impl Sampler {
    /// `roots`: the folders whose disks it tells.
    pub fn new(roots: Vec<PathBuf>) -> Self {
        let pids = std::fs::read_link("/proc/self/ns/pid");
        Self {
            roots,
            fleet: None,
            containers: None,
            host_pids: pids.is_ok_and(|p| p.as_os_str() == HOST_PIDS),
            driver: Default::default(),
            sys: Default::default(),
            cpu: Default::default(),
            own: Default::default(),
            disks: Default::default(),
            cards: Default::default(),
            latest: Default::default(),
        }
    }

    /// Also tells of the containers of `fleet`, or of all there are.
    pub fn with_containers(self, c: Arc<dyn ReadContainers>, fleet: Option<String>) -> Self {
        Self {
            containers: Some(c),
            fleet,
            ..self
        }
    }

    /// Other cards than the driver's, numbering processes as the containers do or not (tests).
    pub fn with_cards(self, c: Arc<dyn ReadCards>, host_pids: bool) -> Self {
        lock(&self.driver).cards = Some(c);
        Self { host_pids, ..self }
    }

    /// The last reading; `None` before the first, and of one that is over a minute old.
    pub fn latest(&self) -> Option<Figures> {
        let g = lock(&self.latest);
        let (at, f) = g.as_ref()?;
        (at.elapsed() < STALE).then(|| f.clone())
    }

    /// Reads every 10 s for the life of the process.
    pub async fn run(self: Arc<Self>) {
        loop {
            self.sample().await;
            tokio::time::sleep(EVERY).await;
        }
    }

    /// One reading. It ends in time whatever hangs.
    pub async fn sample(&self) {
        let (sys, driver, roots) = (self.sys.clone(), self.driver.clone(), self.roots.clone());
        let (own, disks, read) = tokio::join!(
            self.own.read(move || machine(&mut lock(&sys))),
            self.disks.read(move || disks(&roots)),
            self.cards.read(move || cards(&driver)),
        );
        let mut f = own.unwrap_or_default();
        f.disks = disks.unwrap_or_else(|| {
            let root = |r: &PathBuf| r.display().to_string();
            let unknown = |r| DiskFigures {
                root: root(r),
                ..Default::default()
            };
            self.roots.iter().map(unknown).collect()
        });
        let read = read.flatten();
        // all cards' processes, when every card tells them and their numbers mean something here
        let held: Option<Vec<_>> = read
            .as_ref()
            .filter(|r| self.host_pids && !r.is_empty())
            .and_then(|r| r.iter().map(|(_, h)| h.clone()).collect::<Option<Vec<_>>>())
            .map(|h| h.concat());
        f.cards = read.map(|r| r.into_iter().map(|(c, _)| c).collect());
        if let Some(c) = &self.containers {
            let pids = held.as_ref().is_some_and(|h| !h.is_empty());
            let late = |_| Err(HostError::Unreachable("no answer in time".into()));
            let read = c.readings(self.fleet.as_deref(), pids);
            let read = tokio::time::timeout(CONTAINERS_WAIT, read).await;
            let read = read.unwrap_or_else(late).ok();
            f.containers = read.map(|r| self.told(r, held.as_deref()));
        }
        f.at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        *lock(&self.latest) = Some((Instant::now(), f));
    }

    fn told(
        &self,
        read: Vec<ContainerReading>,
        held: Option<&[(u32, Option<u64>)]>,
    ) -> Vec<ContainerFigures> {
        let mut last = lock(&self.cpu);
        let then = std::mem::take(&mut *last);
        let mut all: Vec<_> = read
            .into_iter()
            .map(|r| {
                let mut f = r.figures;
                if let Some(now) = r.cpu {
                    f.cpu_percent = cpu_percent(then.get(&r.id), now);
                    last.insert(r.id, now);
                    let (own, machine) = now;
                    f.cpu_total = Some(CpuTotal { own, machine });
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
