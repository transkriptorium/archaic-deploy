//! `apply`: the step that changes machines. The work is core's `apply_items`; this prints it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_core::{
    Action, ApplyOpts, ApplyStep, ContainerState, DeploymentName, Fail, HostName, Plan, PlanItem,
    PolicyKind, Skip, Standing, State, StepOutcome, apply_items, check_fresh, standing, state_line,
    state_str,
};

use crate::{Computed, Probe, R};

pub(crate) struct Opts<'a> {
    pub saved: Option<&'a Path>,
    pub allow_moves: bool,
    pub force_leases: bool,
    pub proceed_without: &'a [String],
    pub stop_first: &'a [String],
    pub wait: Duration,
    pub poll: Duration,
}

/// The line each step has always printed; `None` for steps the state lines already told.
fn line(s: &ApplyStep) -> Option<String> {
    let n = &s.name;
    Some(match &s.outcome {
        StepOutcome::Stopped => format!("stopped {n} on {}", s.host),
        StepOutcome::Progress { state, why } => state_line(n.as_ref(), *state, why.as_deref()),
        StepOutcome::LeftOnDemand => format!("{n}: left to start on demand"),
        StepOutcome::Skipped(Skip::LateLeases { n: k }) => {
            format!("skipped stopping {n}: {k} lease(s) appeared")
        }
        StepOutcome::Skipped(w) => format!("skipped {n}: {w}"),
        StepOutcome::Failed(Fail::Down(e)) => format!("{n} is down: {e}"),
        StepOutcome::Failed(Fail::NotStarted(e)) => format!("{n} was left as it was: {e}"),
        StepOutcome::Failed(Fail::DownUnlessReady) => {
            format!("{n} is down unless it reported ready above")
        }
        StepOutcome::Started | StepOutcome::Ready => return None,
    })
}

pub(crate) async fn apply(c: Computed, probe: Probe, o: &Opts<'_>, out: &mut dyn Write) -> R<i32> {
    let plan = &c.plan;
    if let Some(p) = o.saved {
        let text = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
        let saved: Plan =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display()))?;
        check_fresh(&saved, plan)?;
    }
    let w = |e: std::io::Error| e.to_string();
    crate::fleet::write_refused(plan, out).map_err(w)?;
    for m in &plan.warnings {
        writeln!(out, "warning: {m}").map_err(w)?;
    }
    let managed: Vec<String> = plan
        .items
        .iter()
        .filter(|i| !matches!(i.action, Action::Keep | Action::Create))
        .filter(|i| c.managed.contains(&i.name))
        .map(|i| i.name.to_string())
        .collect();
    if !managed.is_empty() {
        return Err(format!(
            "a running server manages {}: stop it first (plan with --server to see leases, drain, stop the server, apply --force-leases, then start the server on the rendered file)",
            managed.join(", ")
        ));
    }
    let probe = probe.unwrap_or_else(|| Arc::new(archaic_deploy_agent::HttpProbe::new()));
    let asks = probe.clone();
    // a mistyped name would only be noticed when the wait is over
    let mut proceed_without = BTreeSet::new();
    for n in o.proceed_without {
        let stays = |i: &&PlanItem| {
            !matches!(i.action, Action::Create | Action::Delete) && i.name.as_ref() as &str == n
        };
        let it = plan.items.iter().find(stays);
        let it = it.ok_or_else(|| {
            format!("--proceed-without {n}: nothing of that name stays; nothing was changed")
        })?;
        proceed_without.insert(it.name.clone());
    }
    let mut plan = plan.clone();
    let mut stop_first = BTreeSet::new();
    for n in o.stop_first {
        let mut names = plan.items.iter().map(|i| &i.name);
        let name = names.find(|x| x.as_ref() as &str == n).cloned();
        match name.filter(|x| plan.stop_first(x)) {
            Some(x) => stop_first.insert(x),
            None => {
                return Err(format!(
                    "--stop-first {n}: no container of that name is replaced; nothing was changed"
                ));
            }
        };
    }
    let plan = &plan;
    let ao = ApplyOpts {
        allow_moves: o.allow_moves,
        force_leases: o.force_leases,
        proceed_without,
        stop_first,
        looked_after: c.managed.clone(),
        wait: o.wait,
        poll: o.poll,
        // clients call the containers themselves
        handover: None,
    };
    let server = c.server.map(Arc::new);
    let late = || -> archaic_deploy_core::BoxFuture<'static, R<_>> {
        let s = server.clone();
        Box::pin(async move {
            match s {
                Some(r) => crate::live::read_leases(&r).await,
                None => Ok(Default::default()),
            }
        })
    };
    // Each step is printed as it arrives; `out` stays on this task.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let run = async {
        let r = apply_items(plan, &c.d.file, &c.live, &c.hosts, probe, &ao, &late, &tx).await;
        drop(tx);
        r
    };
    // what was seen running and not ready, last time it was heard of
    let mut loading = BTreeMap::new();
    let mut started = BTreeSet::new();
    // whether anything was done at all
    let mut done = false;
    // what was left alone for a reason of its own, by the flag that lets it through
    let mut flags = BTreeSet::new();
    // what stays and holds the stops up
    let mut kept = BTreeSet::new();
    let print = async {
        let mut res = Ok(());
        while let Some(s) = rx.recv().await {
            if s.action == Action::Keep
                && let StepOutcome::Progress { state, .. } = &s.outcome
            {
                match state {
                    State::Ready => drop(kept.remove(&s.name)),
                    _ => drop(kept.insert(s.name.clone())),
                }
            }
            match &s.outcome {
                StepOutcome::Stopped => done = true,
                StepOutcome::Skipped(why) => {
                    let flag = match why {
                        Skip::NeedsAllowMoves => "--allow-moves".into(),
                        Skip::HoldsLeases { .. } | Skip::LateLeases { .. } => {
                            "--force-leases, or when it has no calls".into()
                        }
                        Skip::WouldInterrupt { .. } => format!("--stop-first {}", s.name),
                        Skip::Refused { .. } => String::new(),
                    };
                    if !flag.is_empty() {
                        flags.insert(format!("{} ({flag})", s.name));
                    }
                }
                // a dead one of the plan's that was brought back
                StepOutcome::Started if s.action == Action::Keep => done = true,
                StepOutcome::Started => {
                    done = true;
                    started.insert(s.name.clone());
                    loading.insert(s.name.clone(), s.host.clone());
                }
                StepOutcome::Progress { state, .. }
                    if !matches!(state, State::Ready | State::Failed) =>
                {
                    loading.insert(s.name.clone(), s.host.clone());
                }
                StepOutcome::Progress { .. } | StepOutcome::Ready => drop(loading.remove(&s.name)),
                _ => {}
            }
            if let (Some(l), Ok(())) = (line(&s), &res) {
                res = writeln!(out, "{l}").map_err(w);
            }
        }
        res
    };
    let (r, printed) = tokio::join!(run, print);
    printed?;
    // what was started has its own lines, and what was skipped is not where the plan would have it
    let ignore = |n: &DeploymentName| {
        let changes = |i: &PlanItem| !matches!(i.action, Action::Keep | Action::Delete);
        started.contains(n)
            || plan.waiting.iter().any(|w| w.name == *n)
            || plan.items.iter().any(|i| i.name == *n && changes(i))
    };
    let now = standing(&c.d.file, &ignore, &c.hosts, &*asks).await;
    let mut say = |l: String| writeln!(out, "{l}").map_err(w);
    let memory = |n: &DeploymentName, host: &HostName| {
        format!(
            "{n} still runs on {host} and holds its memory; to stop it, on {host}: docker rm -f {}",
            c.d.file
                .deployments
                .iter()
                .find(|d| d.name == *n)
                .and_then(|d| archaic_deploy_core::container_spec(d, None).ok())
                .map_or(n.to_string(), |s| s.name)
        )
    };
    for (n, host) in &loading {
        if started.contains(n) {
            say(memory(n, host))?;
        }
    }
    let asleep = |s: &&Standing| {
        s.deployment.policy.kind != PolicyKind::AlwaysOn
            && s.container == Some(ContainerState::Missing)
    };
    let mut not_ready = Vec::new();
    for s in now.iter().filter(|s| s.state != State::Ready && !asleep(s)) {
        let n = &s.deployment.name;
        // whoever named it knows
        if !o.proceed_without.iter().any(|p| p == n.as_ref() as &str) {
            not_ready.push(n.to_string());
        }
        let why = s.why.clone().unwrap_or_else(|| state_str(s.state));
        // the wait for it ended the apply
        if kept.contains(n) && r.is_err() {
            say(format!(
                "{n} is kept and is not ready ({why}); to stop the rest all the same: --proceed-without {n}"
            ))?;
        } else {
            say(format!("{n} is kept and is not ready ({why})"))?;
        }
        if s.runs() {
            say(memory(n, &s.deployment.placement.host))?;
        }
    }
    let sum = r?;
    if !sum.ready {
        writeln!(out, "starts are not ready: nothing more was stopped").map_err(w)?;
        return Ok(1);
    }
    let stuck = !plan.refused.is_empty() || !plan.waiting.is_empty();
    if !sum.skipped && !stuck && not_ready.is_empty() {
        return Ok(0);
    }
    // the last line: whether anything was done, and what lets the rest through
    let mut last = match done {
        true => "done, but for what was left alone".to_owned(),
        false => "nothing was done".to_owned(),
    };
    let names: Vec<&str> = plan.refused.iter().map(|r| r.recipe.as_str()).collect();
    if !names.is_empty() {
        last += &format!("; refused: {}", names.join(", "));
    }
    if !not_ready.is_empty() {
        last += &format!("; not ready: {}", not_ready.join(", "));
    }
    if !flags.is_empty() {
        let flags: Vec<String> = flags.into_iter().collect();
        last += &format!("; can go on: {}", flags.join(", "));
    } else if stuck {
        last += "; to apply again changes nothing until the recipe or the catalogue is repaired, or the recipe is left out";
    }
    writeln!(out, "{last}").map_err(w)?;
    Ok(4)
}
