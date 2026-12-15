//! `apply`: the step that changes machines. Only this fleet's containers are ever stopped.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_core::{
    Action, Deployment, DeploymentsFile, Live, Manager, Plan, PlanItem, PolicyKind, SystemClock,
    Timing,
};

use crate::{Backend, Computed, Probe, R, wait_all};

pub(crate) struct Opts<'a> {
    pub saved: Option<&'a Path>,
    pub allow_moves: bool,
    pub force_leases: bool,
    pub wait: Duration,
    pub poll: Duration,
}

/// The container an item replaces or removes. `None` for a create.
fn victim<'a>(live: &'a [Live], it: &PlanItem, fleet: &str) -> Option<&'a Live> {
    let from = it.from.as_ref();
    match it.action {
        Action::Delete => live
            .iter()
            .find(|l| l.is_ours(fleet) && l.deployment == it.name && l.host == it.host),
        Action::Update | Action::Move => live.iter().find(|l| {
            l.is_ours(fleet) && l.deployment == it.name && from.is_some_and(|f| l.host == f.host)
        }),
        Action::Adopt => live.iter().find(|l| {
            l.fleet.is_none()
                && l.spec_hash.is_none()
                && from.is_some_and(|f| {
                    l.host == f.host
                        && (l.deployment == it.name || l.port == Some(f.port.into_inner()))
                })
        }),
        Action::Create | Action::Keep => None,
    }
}

pub(crate) async fn apply(c: Computed, probe: Probe, o: &Opts<'_>, out: &mut dyn Write) -> R<i32> {
    let Computed {
        d,
        hosts,
        live,
        plan,
        ..
    } = c;
    if let Some(p) = o.saved {
        let text = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
        let saved: Plan =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
        if saved.derived_hash != plan.derived_hash {
            return Err("plan is stale: derived state changed".into());
        }
        if saved.live_hash != plan.live_hash {
            return Err("plan is stale: live state changed".into());
        }
    }
    let w = |e: std::io::Error| e.to_string();
    for m in &plan.warnings {
        writeln!(out, "warning: {m}").map_err(w)?;
    }
    let fleet = plan.fleet.as_str();
    let mut skipped = false;
    let (mut starts, mut deletes): (Vec<&PlanItem>, Vec<&PlanItem>) = (vec![], vec![]);
    for it in plan.items.iter().filter(|i| i.action != Action::Keep) {
        let why = if matches!(it.action, Action::Move | Action::Adopt) && !o.allow_moves {
            Some("needs --allow-moves".to_string())
        } else if it.action != Action::Create && it.leases.unwrap_or(0) > 0 && !o.force_leases {
            Some(format!(
                "holds {} active lease(s), needs --force-leases",
                it.leases.unwrap_or(0)
            ))
        } else {
            None
        };
        match why {
            Some(why) => {
                skipped = true;
                writeln!(out, "skipped {}: {why}", it.name).map_err(w)?;
            }
            None if it.action == Action::Delete => deletes.push(it),
            None => starts.push(it),
        }
    }
    // Nothing is touched when a start would land on a container that is not ours.
    for it in &starts {
        let Some(to) = &it.to else { continue };
        if let Some(f) = plan.foreign.iter().find(|f| {
            f.deployment == it.name || (f.host == to.host && f.port == Some(to.port.into_inner()))
        }) {
            return Err(format!(
                "refused: {} on {}:{} collides with foreign container {} ({}); nothing was changed",
                it.name, to.host, to.port, f.id.0, f.deployment
            ));
        }
    }
    // Every stop goes through here: the fleet label must match, or it is an unlabelled adoption.
    let stop = |l: &Live, adopt: bool| {
        let host = hosts.get(&l.host).cloned();
        let ok = l.is_ours(fleet) || (adopt && l.fleet.is_none());
        let id = l.id.clone();
        let name = l.host.to_string();
        async move {
            if !ok {
                return Err(format!("refused to stop {} (not this fleet's)", id.0));
            }
            let h = host.ok_or(format!("host {name}: not configured"))?;
            h.stop(&id).await.map_err(|e| format!("host {name}: {e}"))
        }
    };
    for it in starts.iter().filter(|i| i.action != Action::Create) {
        if let Some(l) = victim(&live, it, fleet) {
            stop(l, it.action == Action::Adopt).await?;
            writeln!(out, "stopped {} on {}", it.name, l.host).map_err(w)?;
        }
    }
    let mut ready = true;
    if !starts.is_empty() {
        let deployments: Vec<Deployment> = d
            .file
            .deployments
            .iter()
            .filter(|x| starts.iter().any(|i| i.name == x.name))
            .cloned()
            .collect();
        let file = DeploymentsFile {
            deployments,
            ..d.file.clone()
        };
        let probe = probe.unwrap_or_else(|| Arc::new(archaic_deploy_agent::HttpProbe::new()));
        let timing = Timing {
            start_timeout_secs: o.wait.as_secs(),
            ..Timing::default()
        };
        let m = Arc::new(Manager::new(
            hosts.clone(),
            d.file.hosts.clone(),
            probe,
            Arc::new(SystemClock),
            timing,
        ));
        m.set_fleet(Some(fleet.to_string()));
        m.apply(&file).await.map_err(|e| e.to_string())?;
        for x in file
            .deployments
            .iter()
            .filter(|x| x.policy.kind != PolicyKind::AlwaysOn)
        {
            m.start(&x.name)
                .await
                .map_err(|e| format!("{}: {e}", x.name))?;
        }
        let names: Vec<String> = file
            .deployments
            .iter()
            .map(|x| x.name.to_string())
            .collect();
        let b = Backend::Local(m);
        ready = wait_all(&b, &names, o.poll, o.wait, out).await?;
    }
    if !ready {
        writeln!(out, "starts are not ready: nothing was deleted").map_err(w)?;
        return Ok(1);
    }
    for it in &deletes {
        if let Some(l) = victim(&live, it, fleet) {
            stop(l, false).await?;
            writeln!(out, "deleted {} on {}", it.name, l.host).map_err(w)?;
        }
    }
    Ok(i32::from(skipped))
}
