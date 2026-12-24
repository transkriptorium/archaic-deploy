//! The `archaic-deploy` command line. `run` is the whole program, so tests call it directly.
//! Results go to `out`, errors and usage errors to `err`; keys are never printed.

mod apply;
pub mod fleet;
pub mod live;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_core::{
    Deployment, DeploymentName, DeploymentsFile, Host, HostName, Manager, Need, PolicyKind, State,
    Status, StatusSource, make_plan, state_line, state_str, wait_ready,
};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "archaic-deploy", version)]
struct Cli {
    /// The deployments file.
    #[arg(long, global = true, default_value = "deployments.yaml")]
    file: PathBuf,
    /// Talk to a running archaic-deploy-server instead of acting on this machine.
    #[arg(long, global = true)]
    server: Option<String>,
    /// File holding the server's operator key (mode 600). Without it ARCHAIC_DEPLOY_SERVER_KEY is used.
    #[arg(long, global = true)]
    key_file: Option<PathBuf>,
    /// Milliseconds between state polls.
    #[arg(long, global = true, default_value_t = 2000, hide = true)]
    poll_ms: u64,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Parse and validate the file.
    Check,
    /// Start the named deployments (all always_on by default) and wait until each is ready or failed.
    Up {
        names: Vec<String>,
        /// Give up waiting after this many seconds.
        #[arg(long, default_value_t = 1200)]
        wait_secs: u64,
    },
    /// One row per deployment.
    Ls,
    Status {
        name: String,
    },
    Stop {
        name: String,
    },
    Logs {
        name: String,
        #[arg(long, default_value_t = 200)]
        tail: usize,
    },
    /// Print the URL once the deployment is ready.
    Url {
        name: String,
        #[arg(long, default_value_t = 0)]
        wait_secs: u64,
    },
    /// Find or start a deployment that fits, and print its URL.
    Need {
        #[arg(long)]
        service: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        min_context: Option<u32>,
        #[arg(long, default_value_t = 0)]
        wait_secs: u64,
    },
    /// Derive deployments.yaml from recipes and a hosts file; prints it to stdout. Without --live no machine is asked, and what
    /// runs already may have another port or card than the file says.
    Render {
        /// Ask the machines first, so that what is there keeps its port and card. Use this for the file of a server.
        #[arg(long)]
        live: bool,
        #[arg(long, num_args = 1.., required = true)]
        recipes: Vec<PathBuf>,
        #[arg(long)]
        hosts: PathBuf,
        /// Catalogue entries that replace the shipped ones; repeat the flag to layer files, later ones win.
        #[arg(long)]
        catalogue: Vec<PathBuf>,
        #[arg(long, default_value = "archaic-recipes", env = "ARCHAIC_RECIPES_BIN")]
        engine: String,
    },
    /// Compare what the recipes derive with what runs; exit 3 when changes are pending.
    Plan {
        #[arg(long, num_args = 1.., required = true)]
        recipes: Vec<PathBuf>,
        #[arg(long)]
        hosts: PathBuf,
        #[arg(long)]
        catalogue: Vec<PathBuf>,
        #[arg(long, default_value = "archaic-recipes", env = "ARCHAIC_RECIPES_BIN")]
        engine: String,
        /// Print the plan as JSON.
        #[arg(long)]
        json: bool,
        /// Write the plan JSON here, for `apply --plan`.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Make what runs match what the recipes derive. Exit 1 when anything failed or was skipped.
    Apply {
        #[arg(long, num_args = 1.., required = true)]
        recipes: Vec<PathBuf>,
        #[arg(long)]
        hosts: PathBuf,
        #[arg(long)]
        catalogue: Vec<PathBuf>,
        #[arg(long, default_value = "archaic-recipes", env = "ARCHAIC_RECIPES_BIN")]
        engine: String,
        /// A plan saved with `plan --out`; refused when derived or live state has changed.
        #[arg(long)]
        plan: Option<PathBuf>,
        /// Allow moves and adoptions (the container is recreated).
        #[arg(long)]
        allow_moves: bool,
        /// Touch deployments that hold active leases.
        #[arg(long)]
        force_leases: bool,
        /// Stop what is to be stopped although this service, which stays, is not ready (repeatable). If it is to take over the
        /// work of what is stopped, nobody does that work until it is ready.
        #[arg(long)]
        proceed_without: Vec<String>,
        /// Replace this service although its old container has to stop before the new one is ready (repeatable): the plan says
        /// why. If the new one does not get ready, the service stays down.
        #[arg(long)]
        stop_first: Vec<String>,
        #[arg(long, default_value_t = 1200)]
        wait_secs: u64,
    },
}

type R<T> = Result<T, String>;

pub struct Remote {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl Remote {
    pub fn new(url: &str, key: &str) -> Remote {
        Remote {
            http: reqwest::Client::new(),
            base: url.trim_end_matches('/').to_string(),
            key: key.to_string(),
        }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: u64,
    ) -> R<reqwest::Response> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.key)
            .timeout(Duration::from_secs(timeout));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("server {}: {}", self.base, e.without_url()))?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_string))
            .unwrap_or(text);
        Err(format!("{status}: {msg}"))
    }

    async fn json<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> R<T> {
        self.call(method, path, body, 60)
            .await?
            .json()
            .await
            .map_err(|e| e.without_url().to_string())
    }
}

enum Backend {
    Local(Arc<Manager>),
    Remote(Remote),
}

fn dep_name(s: &str) -> R<DeploymentName> {
    DeploymentName::try_new(s).map_err(|e| format!("deployment name {s:?}: {e}"))
}

#[async_trait::async_trait]
impl StatusSource for Backend {
    async fn poll(&self) -> R<Vec<Status>> {
        self.tick().await;
        self.list().await
    }
}

impl Backend {
    async fn list(&self) -> R<Vec<Status>> {
        match self {
            Self::Local(m) => Ok(m.statuses()),
            Self::Remote(r) => r.json(reqwest::Method::GET, "/v1/deployments", None).await,
        }
    }
    async fn status(&self, n: &str) -> R<Status> {
        match self {
            Self::Local(m) => m
                .status(&dep_name(n)?)
                .ok_or(format!("unknown deployment {n}")),
            Self::Remote(r) => {
                dep_name(n)?;
                r.json(reqwest::Method::GET, &format!("/v1/deployments/{n}"), None)
                    .await
            }
        }
    }
    async fn act(&self, n: &str, verb: &str) -> R<Status> {
        match self {
            Self::Local(m) if verb == "start" => {
                m.start(&dep_name(n)?).await.map_err(|e| e.to_string())
            }
            Self::Local(m) => m.stop(&dep_name(n)?).await.map_err(|e| e.to_string()),
            Self::Remote(r) => {
                dep_name(n)?;
                r.json(
                    reqwest::Method::POST,
                    &format!("/v1/deployments/{n}/{verb}"),
                    None,
                )
                .await
            }
        }
    }
    async fn logs(&self, n: &str, tail: usize) -> R<String> {
        match self {
            Self::Local(m) => Ok(m
                .logs(&dep_name(n)?, tail)
                .await
                .map_err(|e| e.to_string())?
                .join("\n")),
            Self::Remote(r) => {
                dep_name(n)?;
                r.call(
                    reqwest::Method::GET,
                    &format!("/v1/deployments/{n}/logs?tail={tail}"),
                    None,
                    60,
                )
                .await?
                .text()
                .await
                .map_err(|e| e.without_url().to_string())
            }
        }
    }
    /// Locally nothing runs the manager's loop for us; a server does it for itself.
    async fn tick(&self) {
        if let Self::Local(m) = self {
            m.reconcile().await;
        }
    }
    async fn need(&self, need: Value, wait_secs: u64) -> R<String> {
        match self {
            Self::Local(m) => {
                let need: Need = serde_json::from_value(need).map_err(|e| e.to_string())?;
                let ep = m
                    .ensure(&need, Duration::from_secs(wait_secs))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(ep.url.to_string())
            }
            Self::Remote(r) => {
                let mut body = need;
                body["wait_secs"] = json!(wait_secs);
                let v: Value = r
                    .call(
                        reqwest::Method::POST,
                        "/v1/needs/resolve",
                        Some(body),
                        wait_secs + 60,
                    )
                    .await?
                    .json()
                    .await
                    .map_err(|e| e.without_url().to_string())?;
                Ok(v["url"].as_str().unwrap_or_default().to_string())
            }
        }
    }
}

fn load(path: &PathBuf) -> R<DeploymentsFile> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    DeploymentsFile::from_yaml(&text).map_err(|e| {
        // The parse error does not say which deployment it was; find the first that fails alone.
        let culprit = serde_yaml::from_str::<serde_yaml::Value>(&text)
            .ok()
            .and_then(|v| v["deployments"].as_sequence().cloned())
            .unwrap_or_default()
            .into_iter()
            .find_map(|d| {
                let name = d["name"].as_str().unwrap_or("?").to_string();
                serde_yaml::from_value::<Deployment>(d).err().map(|_| name)
            });
        culprit.map_or(e.to_string(), |n| format!("deployment {n}: {e}"))
    })
}

/// `launch` is true only for `up`: every other local command adopts what runs and starts nothing.
async fn backend(cli: &Cli, file: Option<&DeploymentsFile>, launch: bool) -> R<Backend> {
    if let Some(url) = &cli.server {
        let key = match &cli.key_file {
            Some(p) => archaic_deploy_agent::read_key_file(p)?,
            None => std::env::var("ARCHAIC_DEPLOY_SERVER_KEY")
                .map_err(|_| "give --key-file or set ARCHAIC_DEPLOY_SERVER_KEY".to_string())?
                .trim()
                .to_string(),
        };
        if key.is_empty() {
            return Err("the server key is empty".into());
        }
        return Ok(Backend::Remote(Remote::new(url, &key)));
    }
    let file = file.ok_or("a file is needed")?;
    let (m, applied) =
        archaic_deploy_server::build_manager(file, &|k| std::env::var(k).ok(), launch)
            .await
            .map_err(|e| e.to_string())?;
    if let Some(e) = applied {
        eprintln!("archaic-deploy: warning: {e}");
    }
    Ok(Backend::Local(m))
}

/// Polls until every target is ready or failed; true when all are ready.
async fn wait_all(
    b: &Backend,
    names: &[String],
    poll: Duration,
    limit: Duration,
    out: &mut dyn Write,
) -> R<bool> {
    wait_ready(b, names, poll, limit, &mut |n, s, why| {
        let _ = writeln!(out, "{}", state_line(n, s, why));
    })
    .await
}

type Hosts = Option<BTreeMap<HostName, Arc<dyn Host>>>;

struct Computed {
    d: fleet::Derived,
    hosts: BTreeMap<HostName, Arc<dyn Host>>,
    live: Vec<archaic_deploy_core::Live>,
    plan: archaic_deploy_core::Plan,
    /// The server whose lease counts were read, when `--server` was given.
    server: Option<Remote>,
    /// Deployments that server manages.
    managed: std::collections::BTreeSet<DeploymentName>,
}

/// Derive, read every host, and diff: the path `plan` and `apply` share.
/// The first lines of a file that was derived without asking any machine.
const NOT_LOOKED: &str = "\
# Derived without asking the machines. A service that is there already may have another port or card than here, and a server
# started on this file would replace it. `render --live` asks them first.
";

fn hosts_of(
    given: &Hosts,
    file: &std::path::Path,
) -> R<std::collections::BTreeMap<HostName, std::sync::Arc<dyn Host>>> {
    match given {
        Some(h) => Ok(h.clone()),
        None => archaic_deploy_server::build_hosts(&fleet::load_fleet(file)?.hosts_map(), &|k| {
            std::env::var(k).ok()
        })
        .map_err(|e| e.to_string()),
    }
}

async fn compute(
    cli: &Cli,
    hosts: &Hosts,
    recipes: &[PathBuf],
    hosts_file: &std::path::Path,
    catalogue: &[PathBuf],
    engine: &str,
) -> R<Computed> {
    let hosts = hosts_of(hosts, hosts_file)?;
    // Live first: a running deployment keeps its card, so best fit moves nothing that fits.
    let live = live::read_live(&hosts).await?;
    let d = fleet::derive_all(recipes, hosts_file, catalogue, engine, &live)?;
    let (server, leases) = if cli.server.is_some() {
        match backend(cli, None, false).await? {
            Backend::Remote(r) => {
                let l = live::read_leases(&r).await?;
                (Some(r), Some(l))
            }
            Backend::Local(_) => (None, None),
        }
    } else {
        (None, None)
    };
    let fleet_id = d.fleet.fleet.to_string();
    let outside = live::read_outside_use(&hosts, &d.placed, &live, &fleet_id).await?;
    let mut plan = make_plan(&fleet_id, &d.placed, &live, leases.as_ref(), &outside)
        .map_err(|e| e.to_string())?;
    plan.refuse(d.refused.clone(), &d.placed, &live, &outside);
    for n in &d.forgotten {
        plan.warnings.push(format!(
            "{n}: the catalogue no longer has this function, so the plan takes it away; put its entry back to keep it"
        ));
    }
    let managed = leases.iter().flat_map(|m| m.keys().cloned()).collect();
    Ok(Computed {
        d,
        hosts,
        live,
        plan,
        server,
        managed,
    })
}

type Probe = Option<Arc<dyn archaic_deploy_core::Probe>>;

async fn exec(cli: &Cli, hosts: Hosts, probe: Probe, out: &mut dyn Write) -> R<i32> {
    let poll = Duration::from_millis(cli.poll_ms.max(50));
    // Same validation as the server applies, before anything is touched.
    let file = match (&cli.cmd, &cli.server) {
        (Cmd::Render { .. } | Cmd::Plan { .. } | Cmd::Apply { .. }, _) => None,
        (Cmd::Check | Cmd::Up { .. }, _) | (_, None) => Some(load(&cli.file)?),
        _ => None,
    };
    let w = |e: std::io::Error| e.to_string();
    if let (Cmd::Check | Cmd::Up { .. }, Some(f)) = (&cli.cmd, &file) {
        for s in f.slips() {
            writeln!(out, "warning: {s}").map_err(w)?;
        }
    }
    match &cli.cmd {
        Cmd::Render {
            live,
            recipes,
            hosts: hosts_file,
            catalogue,
            engine,
        } => {
            let there = match live {
                true => live::read_live(&hosts_of(&hosts, hosts_file)?).await?,
                false => vec![],
            };
            let d = fleet::derive_all(recipes, hosts_file, catalogue, engine, &there)?;
            // a file has no place to say that something is missing in it
            if let Some(r) = d.refused.first() {
                return Err(format!("recipe {}: {}", r.recipe, r.why));
            }
            let yaml = serde_yaml::to_string(&d.file).map_err(|e| e.to_string())?;
            if !live {
                write!(out, "{NOT_LOOKED}").map_err(w)?;
            }
            write!(out, "{yaml}").map_err(w)?;
        }
        Cmd::Plan {
            recipes,
            hosts: hosts_file,
            catalogue,
            engine,
            json,
            out: plan_out,
        } => {
            let plan = compute(cli, &hosts, recipes, hosts_file, catalogue, engine)
                .await?
                .plan;
            let text = serde_json::to_string_pretty(&plan).map_err(|e| e.to_string())?;
            if let Some(p) = plan_out {
                std::fs::write(p, &text).map_err(|e| format!("{}: {e}", p.display()))?;
            }
            if *json {
                writeln!(out, "{text}").map_err(w)?;
            } else {
                fleet::write_plan(&plan, out).map_err(w)?;
            }
            return Ok(match (plan.refused.is_empty(), plan.has_changes()) {
                (false, _) => 1,
                (true, true) => 3,
                (true, false) => 0,
            });
        }
        Cmd::Apply {
            recipes,
            hosts: hosts_file,
            catalogue,
            engine,
            plan,
            allow_moves,
            force_leases,
            proceed_without,
            stop_first,
            wait_secs,
        } => {
            let c = compute(cli, &hosts, recipes, hosts_file, catalogue, engine).await?;
            let o = apply::Opts {
                saved: plan.as_deref(),
                allow_moves: *allow_moves,
                force_leases: *force_leases,
                proceed_without,
                stop_first,
                wait: Duration::from_secs(*wait_secs),
                poll,
            };
            return apply::apply(c, probe, &o, out).await;
        }
        Cmd::Check => {
            let f = file.unwrap();
            writeln!(
                out,
                "ok: {} deployments, {} hosts",
                f.deployments.len(),
                f.hosts.len()
            )
            .map_err(w)?;
        }
        Cmd::Up { names, wait_secs } => {
            let f = file.unwrap();
            let targets: Vec<String> = if names.is_empty() {
                f.deployments
                    .iter()
                    .filter(|d| d.policy.kind == PolicyKind::AlwaysOn)
                    .map(|d| d.name.to_string())
                    .collect()
            } else {
                for n in names {
                    if !f.deployments.iter().any(|d| d.name.as_ref() as &str == n) {
                        return Err(format!("{n} is not in {}", cli.file.display()));
                    }
                }
                names.clone()
            };
            let b = backend(cli, Some(&f), true).await?;
            for n in &targets {
                if matches!(
                    b.status(n).await?.state,
                    State::Pending | State::Stopped | State::Failed
                ) {
                    b.act(n, "start").await?;
                }
            }
            return Ok(
                if wait_all(&b, &targets, poll, Duration::from_secs(*wait_secs), out).await? {
                    0
                } else {
                    1
                },
            );
        }
        Cmd::Ls => {
            let b = backend(cli, file.as_ref(), false).await?;
            // Adopted containers are Starting until a reconcile probes them.
            b.tick().await;
            let rows = b.list().await?;
            writeln!(
                out,
                "{:<20} {:<9} {:<28} {:>8}  LAST FAILURE",
                "NAME", "STATE", "URL", "GPU MIB"
            )
            .map_err(w)?;
            for s in rows {
                let url = s.url.map_or("-".into(), |u| u.to_string());
                let mib = s.gpu_memory_mib.map_or("-".into(), |m| m.to_string());
                writeln!(
                    out,
                    "{:<20} {:<9} {:<28} {:>8}  {}",
                    s.name,
                    state_str(s.state),
                    url,
                    mib,
                    s.last_failure.unwrap_or_default()
                )
                .map_err(w)?;
            }
        }
        Cmd::Status { name } => {
            let s = backend(cli, file.as_ref(), false)
                .await?
                .status(name)
                .await?;
            writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?
            )
            .map_err(w)?;
        }
        Cmd::Stop { name } => {
            let s = backend(cli, file.as_ref(), false)
                .await?
                .act(name, "stop")
                .await?;
            writeln!(out, "{}: {}", s.name, state_str(s.state)).map_err(w)?;
        }
        Cmd::Logs { name, tail } => {
            let l = backend(cli, file.as_ref(), false)
                .await?
                .logs(name, *tail)
                .await?;
            writeln!(out, "{l}").map_err(w)?;
        }
        Cmd::Url { name, wait_secs } => {
            let b = backend(cli, file.as_ref(), false).await?;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(*wait_secs);
            loop {
                b.tick().await;
                let s = b.status(name).await?;
                if s.state == State::Ready {
                    writeln!(out, "{}", s.url.map_or(String::new(), |u| u.to_string()))
                        .map_err(w)?;
                    return Ok(0);
                }
                if s.state == State::Failed || tokio::time::Instant::now() >= deadline {
                    let why = s.last_failure.map(|w| format!(": {w}")).unwrap_or_default();
                    return Err(format!("{name} is {}{why}", state_str(s.state)));
                }
                tokio::time::sleep(poll).await;
            }
        }
        Cmd::Need {
            service,
            model,
            min_context,
            wait_secs,
        } => {
            let need = json!({"service": service, "model": model, "min_context": min_context});
            let url = backend(cli, file.as_ref(), false)
                .await?
                .need(need, *wait_secs)
                .await?;
            writeln!(out, "{url}").map_err(w)?;
        }
    }
    Ok(0)
}

/// Exit codes: 0 ok, 1 error, 2 usage, 3 changes pending (`plan`).
pub async fn run(args: Vec<String>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    run_with(args, None, out, err).await
}

/// `run` with the hosts supplied (tests); `None` builds them from the hosts file.
pub async fn run_with(
    args: Vec<String>,
    hosts: Hosts,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    run_with_probe(args, hosts, None, out, err).await
}

/// `run_with` with the readiness probe supplied too (tests); `None` probes over HTTP.
pub async fn run_with_probe(
    args: Vec<String>,
    hosts: Hosts,
    probe: Probe,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            return if e.use_stderr() {
                let _ = write!(err, "{e}");
                2
            } else {
                let _ = write!(out, "{e}");
                0
            };
        }
    };
    match exec(&cli, hosts, probe, out).await {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            1
        }
    }
}
