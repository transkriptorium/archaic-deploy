//! Calls change over before a container stops. The node counts the calls that go through it, per container. When a new container of a
//! deployment has taken over, the old one gets no new calls, ends those it has, and is stopped after the last one, or when its time
//! is up.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use archaic_deploy_core::{ContainerId, DeploymentName};
use archaic_deploy_fleet::wire::Draining;
use serde::{Deserialize, Serialize};

use crate::state::write_apart;

/// So that a node that is started again stops what it was about to stop. A file of its own: an older node drops a `desired.json` with
/// a field that it does not know.
pub(crate) const FILE: &str = "draining.json";

/// An old container that ends its last calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Left {
    deployment: DeploymentName,
    container: ContainerId,
    /// The content that it runs.
    hash: Option<String>,
    /// Unix seconds: then it is stopped, with calls or without.
    until: u64,
    /// Stops that Docker refused, and when the next one is tried.
    #[serde(skip)]
    tries: u32,
    #[serde(skip)]
    again: u64,
}

#[derive(Default)]
struct Inner {
    calls: HashMap<ContainerId, u32>,
    /// Being stopped: no call gets in any more. One whose stop fails comes out again, see `runs_on`.
    closed: HashSet<ContainerId>,
    left: Vec<Left>,
}

pub(crate) struct Drain {
    dir: PathBuf,
    secs: u64,
    inner: Mutex<Inner>,
    /// Held by whoever writes the file, so that the last state is the last one written.
    file: tokio::sync::Mutex<()>,
}

/// A call that is going on, until this is dropped.
pub(crate) struct Call {
    of: Arc<Drain>,
    to: ContainerId,
}

impl Drop for Call {
    fn drop(&mut self) {
        let mut g = self.of.lock();
        if let Some(n) = g.calls.get_mut(&self.to) {
            *n -= 1;
            if *n == 0 {
                g.calls.remove(&self.to);
            }
        }
    }
}

impl Drain {
    /// What was written down, without what runs one of `wanted`: the node was started again before the new one had taken over, or it
    /// was put back since.
    pub(crate) fn load(dir: PathBuf, secs: u64, wanted: &BTreeSet<String>) -> Arc<Drain> {
        let mut left: Vec<Left> = match std::fs::read(dir.join(FILE)) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                eprintln!("{FILE}: {e}");
                vec![]
            }),
            Err(_) => vec![],
        };
        left.retain(|l| l.hash.as_ref().is_none_or(|h| !wanted.contains(h)));
        let inner = Mutex::new(Inner {
            left,
            ..Inner::default()
        });
        let file = Default::default();
        Arc::new(Drain {
            dir,
            secs,
            inner,
            file,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes down what is on its way out. The changes below only change it here, as every call takes that lock.
    pub(crate) async fn write(&self) {
        let _one = self.file.lock().await;
        let bytes = serde_json::to_vec_pretty(&self.lock().left).expect("serialises");
        write_apart(&self.dir, FILE, bytes).await;
    }

    /// The calls that go on, to any container.
    pub(crate) fn in_flight(&self) -> u32 {
        self.lock().calls.values().sum()
    }

    /// `None`: that container is being stopped, so look again where calls go now.
    pub(crate) fn enter(self: &Arc<Self>, to: &ContainerId) -> Option<Call> {
        let mut g = self.lock();
        if g.closed.contains(to) {
            return None;
        }
        *g.calls.entry(to.clone()).or_default() += 1;
        Some(Call {
            of: self.clone(),
            to: to.clone(),
        })
    }

    /// The new calls go to the new one already; `old` ends its own, and helps out while the new one can't (`old_of`).
    pub(crate) fn add(
        &self,
        name: &DeploymentName,
        old: &ContainerId,
        hash: Option<String>,
        now: u64,
    ) {
        let mut g = self.lock();
        // another apply gives it no more time
        if g.left.iter().any(|l| l.container == *old) {
            return;
        }
        g.left.push(Left {
            deployment: name.clone(),
            container: old.clone(),
            hash,
            until: now + self.secs,
            tries: 0,
            again: 0,
        });
    }

    /// Its stop failed, so it goes on. It takes calls again when it has to, its content can be wanted again, and its stop is tried
    /// again later: in how many seconds is the answer.
    pub(crate) fn runs_on(
        &self,
        name: &DeploymentName,
        id: &ContainerId,
        hash: Option<String>,
        now: u64,
    ) -> u64 {
        self.add(name, id, hash, now);
        self.not_stopped(id, now)
    }

    /// The same for one that is on the list.
    pub(crate) fn not_stopped(&self, id: &ContainerId, now: u64) -> u64 {
        let mut g = self.lock();
        g.closed.remove(id);
        let mut wait = 0;
        for l in g.left.iter_mut().filter(|l| l.container == *id) {
            wait = (5 << l.tries.min(4)).min(60);
            l.tries += 1;
            l.again = now + wait;
        }
        wait
    }

    /// True when it has no calls, and then it gets none any more. False too when somebody is stopping it already.
    pub(crate) fn close_if_idle(&self, id: &ContainerId) -> bool {
        let mut g = self.lock();
        !g.calls.contains_key(id) && g.closed.insert(id.clone())
    }

    /// It is stopped, or somebody else stops it.
    pub(crate) fn forget(&self, id: &ContainerId) {
        let mut g = self.lock();
        g.left.retain(|l| l.container != *id);
    }

    /// The old ones of `name` that still take calls when the new one can't.
    pub(crate) fn old_of(&self, name: &DeploymentName) -> Vec<ContainerId> {
        let g = self.lock();
        let of = |l: &&Left| l.deployment == *name && !g.closed.contains(&l.container);
        g.left
            .iter()
            .filter(of)
            .map(|l| l.container.clone())
            .collect()
    }

    /// Those that can be stopped now; no call gets in any more. `needed`: the new one of that name can't take calls just now.
    pub(crate) fn due(
        &self,
        now: u64,
        needed: &dyn Fn(&DeploymentName) -> bool,
    ) -> Vec<ContainerId> {
        let mut g = self.lock();
        let Inner {
            calls,
            closed,
            left,
        } = &mut *g;
        let over = |l: &&Left| {
            !closed.contains(&l.container)
                && now >= l.again
                && !needed(&l.deployment)
                && (!calls.contains_key(&l.container) || now >= l.until)
        };
        let ids: Vec<ContainerId> = left
            .iter()
            .filter(over)
            .map(|l| l.container.clone())
            .collect();
        closed.extend(ids.iter().cloned());
        ids
    }

    /// The content of one of them is wanted again: it stays. False while one is being stopped, so that nobody takes over what goes.
    pub(crate) fn keep(&self, wanted: &BTreeSet<String>) -> bool {
        let mut g = self.lock();
        let back = |l: &Left| l.hash.as_ref().is_some_and(|h| wanted.contains(h));
        if g.left
            .iter()
            .any(|l| back(l) && g.closed.contains(&l.container))
        {
            return false;
        }
        g.left.retain(|l| !back(l));
        true
    }

    /// For the heartbeat.
    pub(crate) fn standing(&self) -> Vec<Draining> {
        let g = self.lock();
        let one = |l: &Left| Draining {
            deployment: l.deployment.clone(),
            container: l.container.clone(),
            calls: g.calls.get(&l.container).copied().unwrap_or(0),
            until: l.until,
        };
        g.left.iter().map(one).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The disk stands still while the node writes down what is on its way out. On one thread, which has to serve the calls too: they
    /// come and go all the same.
    #[tokio::test]
    async fn a_disk_that_stands_still_holds_up_no_call() {
        let dir = std::env::temp_dir().join(format!("node-drain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = Drain::load(dir.clone(), 600, &BTreeSet::new());
        let stall = d.file.lock().await;
        let name = DeploymentName::try_new("pero-0").unwrap();
        let old = ContainerId("old".into());
        d.add(&name, &old, None, 1);
        let write = tokio::spawn({
            let d = d.clone();
            async move { d.write().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(d.enter(&old).is_some() && !write.is_finished());
        drop(stall);
        write.await.unwrap();
        let written = std::fs::read_to_string(dir.join(FILE)).unwrap();
        assert!(written.contains("old"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
