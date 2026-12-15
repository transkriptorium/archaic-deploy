//! Reading what is running: every host, or the lease counts of a server.

use std::collections::BTreeMap;
use std::sync::Arc;

use archaic_deploy_core::{DeploymentName, Host, HostName, Live, Status};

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
