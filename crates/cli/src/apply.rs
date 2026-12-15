//! `apply`: the step that changes machines. Only this fleet's containers are ever stopped.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_core::{
    Action, DeploymentsFile, Live, Manager, Plan, PlanItem, PolicyKind, SystemClock, Timing,
    container_spec,
};

use crate::{Backend, Computed, Probe, R, wait_all};

pub(crate) struct Opts<'a> {
    pub saved: Option<&'a Path>,
    pub allow_moves: bool,
    pub force_leases: bool,
    pub wait: Duration,
    pub poll: Duration,
}

/// The exact container the plan recorded for an item, on the host it was read from.
fn victim<'a>(live: &'a [Live], it: &PlanItem) -> Option<&'a Live> {
    let host = it.from.as_ref().map_or(&it.host, |f| &f.host);
    let id = it.container.as_ref()?;
    live.iter().find(|l| l.id == *id && l.host == *host)
}

/// Stops each item's container, one by one; a failure names what is already down.
async fn stop_items(
    items: &[&PlanItem],
    c: &Computed,
    stopped: &mut Vec<String>,
    out: &mut dyn Write,
) -> R<()> {
    for it in items {
        let Some(l) = victim(&c.live, it) else {
            continue;
        };
        // The fleet label must match, or it is an unlabelled adoption.
        let adopt = it.action == Action::Adopt;
        let r = if !(l.is_ours(&c.plan.fleet) || (adopt && l.fleet.is_none())) {
            Err(format!("refused to stop {} (not this fleet's)", l.id.0))
        } else {
            match c.hosts.get(&l.host) {
                Some(h) => h
                    .stop(&l.id)
                    .await
                    .map_err(|e| format!("host {}: {e}", l.host)),
                None => Err(format!("host {}: not configured", l.host)),
            }
        };
        if let Err(e) = r {
            return Err(if stopped.is_empty() {
                e
            } else {
                format!("{e}; already stopped and down: {}", stopped.join(", "))
            });
        }
        stopped.push(format!("{} on {}", it.name, l.host));
        writeln!(out, "stopped {} on {}", it.name, l.host).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(crate) async fn apply(c: Computed, probe: Probe, o: &Opts<'_>, out: &mut dyn Write) -> R<i32> {
    let plan = &c.plan;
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
        let bare = |p: &Plan| -> Vec<PlanItem> {
            p.items
                .iter()
                .cloned()
                .map(|mut i| {
                    i.leases = None;
                    i
                })
                .collect()
        };
        if bare(&saved) != bare(plan) {
            return Err("plan is stale: the planned items differ".into());
        }
    }
    let w = |e: std::io::Error| e.to_string();
    for m in &plan.warnings {
        writeln!(out, "warning: {m}").map_err(w)?;
    }
    let fleet = plan.fleet.as_str();
    let changing = |i: &&PlanItem| !matches!(i.action, Action::Keep | Action::Create);
    let managed: Vec<String> = plan
        .items
        .iter()
        .filter(changing)
        .filter(|i| c.managed.contains(&i.name))
        .map(|i| i.name.to_string())
        .collect();
    if !managed.is_empty() {
        return Err(format!(
            "a running server manages {}: stop it first (plan with --server to see leases, drain, stop the server, apply --force-leases, then start the server on the rendered file)",
            managed.join(", ")
        ));
    }
    let unknown: Vec<String> = plan
        .items
        .iter()
        .filter(changing)
        .filter(|i| i.leases.is_none())
        .map(|i| i.name.to_string())
        .collect();
    if !unknown.is_empty() && !o.force_leases {
        return Err(format!(
            "lease counts unknown: run with --server or --force-leases (refused: {})",
            unknown.join(", ")
        ));
    }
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
    let on_demand = |i: &PlanItem| {
        c.d.file
            .deployments
            .iter()
            .any(|x| x.name == i.name && x.policy.kind != PolicyKind::AlwaysOn)
    };
    let (left, starts): (Vec<&PlanItem>, Vec<&PlanItem>) = starts
        .into_iter()
        .partition(|i| i.action == Action::Create && on_demand(i));
    for it in &left {
        writeln!(out, "{}: left to start on demand", it.name).map_err(w)?;
    }
    // Nothing is touched when a start would land on a container that is not ours.
    for it in &starts {
        let Some(to) = &it.to else { continue };
        let cname =
            c.d.file
                .deployments
                .iter()
                .find(|x| x.name == it.name)
                .and_then(|x| container_spec(x, None).ok())
                .map(|s| s.name);
        if let Some(f) = plan.foreign.iter().find(|f| {
            f.deployment == it.name
                || cname.as_deref().is_some_and(|n| n == f.name)
                || (f.host == to.host && f.port == Some(to.port.into_inner()))
        }) {
            return Err(format!(
                "refused: {} on {}:{} collides with foreign container {} ({}); nothing was changed",
                it.name, to.host, to.port, f.id.0, f.deployment
            ));
        }
    }
    // A move to another host starts beside the old container; everything else shares the old
    // container's name, so the old one must go first.
    let cross = |i: &&PlanItem| {
        i.action == Action::Move
            && i.from
                .as_ref()
                .zip(i.to.as_ref())
                .is_some_and(|(f, t)| f.host != t.host)
    };
    let (beside, first): (Vec<&PlanItem>, Vec<&PlanItem>) = starts
        .iter()
        .copied()
        .filter(|i| i.action != Action::Create)
        .partition(cross);
    let mut stopped = Vec::new();
    stop_items(&first, &c, &mut stopped, out).await?;
    let started: R<bool> = async {
        if starts.is_empty() {
            return Ok(true);
        }
        let file = DeploymentsFile {
            deployments: c
                .d
                .file
                .deployments
                .iter()
                .filter(|x| starts.iter().any(|i| i.name == x.name))
                .cloned()
                .collect(),
            ..c.d.file.clone()
        };
        let probe = probe.unwrap_or_else(|| Arc::new(archaic_deploy_agent::HttpProbe::new()));
        let timing = Timing {
            start_timeout_secs: o.wait.as_secs(),
            ..Timing::default()
        };
        let m = Arc::new(Manager::new(
            c.hosts.clone(),
            c.d.file.hosts.clone(),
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
        wait_all(&Backend::Local(m), &names, o.poll, o.wait, out).await
    }
    .await;
    let ready = match started {
        Ok(r) => r,
        Err(e) => {
            for it in &first {
                writeln!(out, "{} is down: {e}", it.name).map_err(w)?;
            }
            return Err(e);
        }
    };
    if !ready {
        for it in &first {
            writeln!(out, "{} is down unless it reported ready above", it.name).map_err(w)?;
        }
        writeln!(out, "starts are not ready: nothing more was stopped").map_err(w)?;
        return Ok(1);
    }
    let mut late: Vec<&PlanItem> = beside.into_iter().chain(deletes).collect();
    // Leases may have appeared while the new containers were starting.
    if let (Some(r), false) = (&c.server, o.force_leases) {
        let fresh = crate::live::read_leases(r).await?;
        late.retain(|i| {
            let n = fresh.get(&i.name).copied().unwrap_or(0);
            if n > 0 {
                skipped = true;
                let _ = writeln!(out, "skipped stopping {}: {n} lease(s) appeared", i.name);
            }
            n == 0
        });
    }
    stop_items(&late, &c, &mut stopped, out).await?;
    Ok(i32::from(skipped))
}
