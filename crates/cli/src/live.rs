//! Reading what is running: every host, or the lease counts of a server.

use std::collections::BTreeMap;
use std::sync::Arc;

use archaic_deploy_core::{DeploymentName, Host, HostName, Live, Placed, Status, requested_mib};

use crate::{R, Remote};

/// Every labelled container on every host. An unreachable host is an error naming it, never an
/// empty list: "nothing running" and "could not look" must not be confused.
pub async fn read_live(hosts: &BTreeMap<HostName, Arc<dyn Host>>) -> R<Vec<Live>> {
    let mut out = Vec::new();
    for (name, host) in hosts {
        let found = host
            .list_managed()
            .await
            .map_err(|e| format!("host {name}: {e}"))?;
        out.extend(found.iter().map(|m| Live::from_managed(name.clone(), m)));
    }
    Ok(out)
}

pub async fn read_leases(server: &Remote) -> R<BTreeMap<DeploymentName, u32>> {
    let rows: Vec<Status> = server
        .json(reqwest::Method::GET, "/v1/deployments", None)
        .await?;
    Ok(rows.into_iter().map(|s| (s.name, s.leases)).collect())
}

/// MiB in use on each card by something other than this fleet's running containers:
/// `total - free - what our live containers there are planned to take`. An unreachable
/// host is an error naming it.
pub async fn read_outside_use(
    hosts: &BTreeMap<HostName, Arc<dyn Host>>,
    placed: &Placed,
    live: &[Live],
    fleet: &str,
) -> R<BTreeMap<(HostName, u32), u64>> {
    let mut out = BTreeMap::new();
    for (name, host) in hosts {
        let cards = host.gpus().await.map_err(|e| format!("host {name}: {e}"))?;
        for c in cards {
            let ours: u64 = placed
                .deployments
                .iter()
                .filter(|d| {
                    d.placement.host == *name
                        && d.placement.gpu == c.index
                        && live
                            .iter()
                            .any(|l| l.is_ours(fleet) && l.host == *name && l.deployment == d.name)
                })
                .map(|d| requested_mib(d, &c))
                .sum();
            let used = c.total_mib.saturating_sub(c.free_mib).saturating_sub(ours);
            out.insert((name.clone(), c.index), used);
        }
    }
    Ok(out)
}
