//! `apply`: the step that changes machines. The work is core's `apply_items`; this prints it.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_core::{
    Action, ApplyOpts, ApplyStep, Plan, StepOutcome, apply_items, check_fresh,
};

use crate::{Computed, Probe, R};

pub(crate) struct Opts<'a> {
    pub saved: Option<&'a Path>,
    pub allow_moves: bool,
    pub force_leases: bool,
    pub wait: Duration,
    pub poll: Duration,
}

/// The line each step has always printed.
fn line(s: &ApplyStep) -> String {
    let n = &s.name;
    match &s.outcome {
        StepOutcome::Stopped => format!("stopped {n} on {}", s.host),
        StepOutcome::Started => format!("{n}: starting"),
        StepOutcome::Ready => format!("{n}: ready"),
        StepOutcome::LeftOnDemand => format!("{n}: left to start on demand"),
        StepOutcome::Skipped(w) if w.ends_with("lease(s) appeared") => {
            format!("skipped stopping {n}: {w}")
        }
        StepOutcome::Skipped(w) => format!("skipped {n}: {w}"),
        StepOutcome::Failed(w) if w.starts_with("is down") => format!("{n} {w}"),
        StepOutcome::Failed(w) => format!("{n}: {w}"),
    }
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
    let ao = ApplyOpts {
        allow_moves: o.allow_moves,
        force_leases: o.force_leases,
        wait: o.wait,
        poll: o.poll,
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
    // The sink must be Send and `out` is not, so the lines are printed once the steps are done.
    let mut steps = Vec::new();
    let r = apply_items(
        plan,
        &c.d.file,
        &c.live,
        &c.hosts,
        probe,
        &ao,
        &late,
        &mut |s| steps.push(s),
    )
    .await;
    for s in &steps {
        writeln!(out, "{}", line(s)).map_err(w)?;
    }
    let sum = r?;
    if !sum.ready {
        writeln!(out, "starts are not ready: nothing more was stopped").map_err(w)?;
    }
    Ok(i32::from(sum.skipped || !sum.ready))
}
