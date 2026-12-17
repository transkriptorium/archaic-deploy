//! Loading the hosts file, catalogue and recipe requirements, and deriving the deployments.

use std::path::{Path, PathBuf};
use std::process::Command;

use archaic_deploy_core::{
    Action, Catalogue, DeploymentsFile, FleetFile, GpuInfo, Placed, Plan, PolicyKind, RecipeReqs,
    check_fit, derive, place, requested_mib,
};

type R<T> = Result<T, String>;

pub struct Derived {
    pub fleet: FleetFile,
    pub file: DeploymentsFile,
    pub placed: Placed,
}

/// Runs `<engine> requirements <recipe>`; a recipe's internals are never read here.
pub fn requirements_of(engine: &str, recipe: &Path) -> R<RecipeReqs> {
    let o = Command::new(engine)
        .arg("requirements")
        .arg(recipe)
        .output()
        .map_err(|e| format!("{engine}: {e}"))?;
    if !o.status.success() {
        return Err(format!(
            "{engine} requirements {}: {}",
            recipe.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    RecipeReqs::from_json(&String::from_utf8_lossy(&o.stdout))
        .map_err(|e| format!("{}: {e}", recipe.display()))
}

fn read(p: &Path) -> R<String> {
    std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))
}

/// Recipes, hosts and catalogue to a placed, validated deployments file.
pub fn derive_all(
    recipes: &[PathBuf],
    hosts: &Path,
    overlays: &[PathBuf],
    engine: &str,
) -> R<Derived> {
    let fleet =
        FleetFile::from_yaml(&read(hosts)?).map_err(|e| format!("{}: {e}", hosts.display()))?;
    // Later files merge over earlier ones; the result is validated once, so an entry may be filled by a later file.
    let cat = Catalogue::from_layers(&overlays.iter().map(|p| read(p)).collect::<R<Vec<_>>>()?)
        .map_err(|e| format!("catalogue: {e}"))?;
    let reqs = recipes
        .iter()
        .map(|r| requirements_of(engine, r))
        .collect::<R<Vec<_>>>()?;
    let wanted = derive(&reqs, &cat, &fleet).map_err(|e| e.to_string())?;
    let placed = place(&wanted, &fleet, &[]).map_err(|e| e.to_string())?;
    // Each deployment must fit beside the other always-on ones on its card.
    for d in &placed.deployments {
        let b = placed
            .budgets
            .iter()
            .find(|b| b.host == d.placement.host && b.gpu == d.placement.gpu)
            .ok_or_else(|| format!("{}: its card is not in the budgets", d.name))?;
        let mut card = GpuInfo {
            index: b.gpu,
            total_mib: b.total_mib,
            free_mib: b.total_mib,
            holders: vec![],
        };
        if d.policy.kind == PolicyKind::AlwaysOn {
            card.free_mib -= b.always_on_mib - requested_mib(d, &card);
        } else {
            card.free_mib -= b.always_on_mib;
        }
        check_fit(d, &[card]).map_err(|e| format!("{}: {e}", d.name))?;
    }
    let file = DeploymentsFile {
        fleet: Some(fleet.fleet.clone()),
        hosts: fleet.hosts_map(),
        deployments: placed.deployments.clone(),
    };
    // The rendered text must be what `check` and `up` will accept.
    let yaml = serde_yaml::to_string(&file).map_err(|e| e.to_string())?;
    DeploymentsFile::from_yaml(&yaml).map_err(|e| format!("rendered file is invalid: {e}"))?;
    Ok(Derived {
        fleet,
        file,
        placed,
    })
}

/// The plan as a table: items, one line per card, warnings, foreign containers.
pub fn write_plan(plan: &Plan, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    writeln!(
        out,
        "{:<7} {:<28} {:<10} {:<6} NOTE",
        "ACTION", "NAME", "HOST:GPU", "PORT"
    )?;
    for i in &plan.items {
        let p = i.to.as_ref().or(i.from.as_ref());
        let (hg, port) = p.map_or((i.host.to_string(), "-".into()), |p| {
            (format!("{}:{}", p.host, p.gpu), p.port.to_string())
        });
        let act = match i.action {
            Action::Create => "create",
            Action::Keep => "keep",
            Action::Update => "update",
            Action::Move => "move",
            Action::Adopt => "adopt",
            Action::Delete => "delete",
        };
        writeln!(
            out,
            "{act:<7} {:<28} {hg:<10} {port:<6} {}",
            i.name, i.reason
        )?;
    }
    for b in &plan.budgets {
        writeln!(
            out,
            "{} gpu{}: {} -> {} / {} MiB",
            b.host, b.gpu, b.before_mib, b.after_mib, b.total_mib
        )?;
    }
    for w in &plan.warnings {
        writeln!(out, "warning: {w}")?;
    }
    for f in &plan.foreign {
        writeln!(out, "foreign: {} on {} ({})", f.deployment, f.host, f.id.0)?;
    }
    if !plan.has_changes() {
        writeln!(out, "no changes")?;
    }
    Ok(())
}
