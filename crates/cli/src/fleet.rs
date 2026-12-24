//! Loading the hosts file, catalogue and recipe requirements, and deriving the deployments.

use std::path::{Path, PathBuf};
use std::process::Command;

use archaic_deploy_core::{
    Action, Catalogue, DeploymentName, DeploymentsFile, FleetFile, Live, Placed, Plan, RecipeReqs,
    Refused, derive_placed_each,
};

type R<T> = Result<T, String>;

pub struct Derived {
    pub fleet: FleetFile,
    pub file: DeploymentsFile,
    pub placed: Placed,
    pub refused: Vec<Refused>,
    /// Functions that run, and whose entry the catalogue lacks.
    pub missing: Vec<DeploymentName>,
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

pub fn load_fleet(hosts: &Path) -> R<FleetFile> {
    FleetFile::from_yaml(&read(hosts)?).map_err(|e| format!("{}: {e}", hosts.display()))
}

/// Recipes, hosts and catalogue to a placed, validated deployments file; what `live`
/// already runs keeps its card while it still fits.
pub fn derive_all(
    recipes: &[PathBuf],
    hosts: &Path,
    overlays: &[PathBuf],
    engine: &str,
    live: &[Live],
) -> R<Derived> {
    let fleet = load_fleet(hosts)?;
    // Later files merge over earlier ones; the result is validated once, so an entry may be filled by a later file.
    let cat = Catalogue::from_layers(&overlays.iter().map(|p| read(p)).collect::<R<Vec<_>>>()?)
        .map_err(|e| format!("catalogue: {e}"))?;
    let reqs = recipes
        .iter()
        .map(|r| requirements_of(engine, r))
        .collect::<R<Vec<_>>>()?;
    let (file, placed, refused, missing) = derive_placed_each(&reqs, &cat, &fleet, live)?;
    Ok(Derived {
        fleet,
        file,
        placed,
        refused,
        missing,
    })
}

/// The recipes that the plan is not for, before anything else.
pub fn write_refused(plan: &Plan, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    for r in &plan.refused {
        writeln!(out, "REFUSED recipe {}: {}", r.recipe, r.why)?;
        let left: Vec<&str> = r.left_alone.iter().map(|n| n.as_ref()).collect();
        if !left.is_empty() {
            writeln!(
                out,
                "  left as it is, as this recipe needs it: {}",
                left.join(", ")
            )?;
        }
    }
    for n in &plan.without_entry {
        writeln!(
            out,
            "WITHOUT ENTRY {n}: the catalogue lacks this published function; it stays as it runs, put its entry back"
        )?;
    }
    for w in &plan.waiting {
        writeln!(out, "WAITS {}: {}", w.name, w.why)?;
    }
    if !plan.refused.is_empty() {
        writeln!(
            out,
            "what follows is for the other recipes; nothing is deleted while a recipe is refused"
        )?;
    }
    Ok(())
}

/// The plan as a table: items, one line per card, warnings, foreign containers.
pub fn write_plan(plan: &Plan, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    write_refused(plan, out)?;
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
            i.name,
            match (&i.interrupts, i.action, i.beside()) {
                (Some(why), ..) => format!(
                    "{}; the old one has to stop first: {why} (apply --stop-first {})",
                    i.reason, i.name
                ),
                (None, Action::Update, true) => {
                    format!("{}; the old one works until the new one is ready", i.reason)
                }
                _ => i.reason.clone(),
            }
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
