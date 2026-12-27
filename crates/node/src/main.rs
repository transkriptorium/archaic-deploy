use std::path::PathBuf;
use std::sync::Arc;

use archaic_deploy_agent::nvml::{Nvml, NvmlGpus};
use archaic_deploy_agent::{AgentPolicy, HttpProbe};
use archaic_deploy_catalogue::Store;
use archaic_deploy_core::{CombinedHost, ContainerRuntime, SystemClock};
use archaic_deploy_docker::DockerRuntime;
use archaic_deploy_node::update::{self, Role};
use archaic_deploy_node::{
    Charge, End, NETWORK, NodeState, OptionalGpus, PolicyHost, RunCfg, UpdateCfg, Updater,
    hardware, pair, read_pin, read_registry_auth, run_to_end, unpair,
};
use clap::{Parser, Subcommand};

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Pair with a control using the bundle its admin created.
    Pair {
        bundle: String,
        #[arg(
            long,
            env = "ARCHAIC_NODE_STATE_DIR",
            default_value = "/var/lib/archaic-deploy-node"
        )]
        state_dir: PathBuf,
    },
    /// Dial the control and keep the tunnel up.
    Run {
        #[arg(
            long,
            env = "ARCHAIC_NODE_STATE_DIR",
            default_value = "/var/lib/archaic-deploy-node"
        )]
        state_dir: PathBuf,
        /// The one registry (`host[:port]`) images come from, pinned by digest.
        #[arg(long = "allow-registry")]
        registry: String,
        /// Host directories a container may mount read-only, itself and below (repeatable).
        #[arg(long = "allow-mount-root")]
        mount_roots: Vec<PathBuf>,
        /// Directories under which the node makes one writable directory per
        /// deployment, `<root>/<deployment>`, the only writable mount (repeatable).
        #[arg(long = "allow-rw-root")]
        rw_roots: Vec<PathBuf>,
        /// Where the models lie that the control hands over, mounted read-only into services. Without it the node takes none.
        #[arg(long)]
        model_root: Option<PathBuf>,
        /// Never let the models leave less than this free on that disk, in GB.
        #[arg(long, default_value_t = 100)]
        weights_reserve_gb: u64,
        /// The most all models together may take there, in GB. No limit but the reserve without it.
        #[arg(long)]
        weights_max_gb: Option<u64>,
        /// File holding `user:password` for the registry; must not be readable by others.
        #[arg(long)]
        registry_auth_file: Option<PathBuf>,
        #[arg(long, default_value_t = 5)]
        heartbeat_secs: u64,
        /// Also tell the control what the machine's other containers use: their names, ports, RAM, processor and card
        /// memory. Without it only this fleet's are told.
        #[arg(long)]
        tell_all_containers: bool,
        /// How long one image pull may take (GPU images are large).
        #[arg(long, default_value_t = 1800)]
        pull_timeout_secs: u64,
        /// How long an old container may go on with its last calls after a new one of its deployment has taken over.
        #[arg(long, default_value_t = 600)]
        drain_secs: u64,
        /// This node never replaces itself, whatever the control asks.
        #[arg(long)]
        no_self_update: bool,
        /// The one repository on the allowed registry that this node may be replaced from. Without it, the repository of its own image.
        #[arg(long)]
        self_update_repository: Option<String>,
        /// How long a new node has to be accepted by the control before it is removed.
        #[arg(long, default_value_t = 300)]
        update_accept_secs: u64,
        /// How long the new node has to take the charge once the old one gave it up.
        #[arg(long, default_value_t = 60)]
        update_take_secs: u64,
        /// The longest that the old node waits for the calls that run through it.
        #[arg(long, default_value_t = 600)]
        update_calls_secs: u64,
        /// How long the new node has to stay up in charge before the old one is told that it can end.
        #[arg(long, default_value_t = 60)]
        update_prove_secs: u64,
        /// The bridge network that services join; make one per node when several nodes share a machine.
        #[arg(long, env = "ARCHAIC_NODE_NETWORK", default_value = NETWORK)]
        network: String,
        /// Set by the node that made this one.
        #[arg(long, env = "ARCHAIC_NODE_SUCCESSOR_OF", hide = true)]
        successor_of: Option<String>,
    },
    /// Forget the control and this node's key.
    Unpair {
        #[arg(
            long,
            env = "ARCHAIC_NODE_STATE_DIR",
            default_value = "/var/lib/archaic-deploy-node"
        )]
        state_dir: PathBuf,
        /// Also stop the containers this node manages.
        #[arg(long)]
        stop: bool,
    },
    /// Make a new node key; the running daemon announces it to the control,
    /// reconnects on it once acknowledged, and then deletes the old one.
    Rotate {
        #[arg(
            long,
            env = "ARCHAIC_NODE_STATE_DIR",
            default_value = "/var/lib/archaic-deploy-node"
        )]
        state_dir: PathBuf,
    },
}

type Made = (
    Option<Arc<Store>>,
    Arc<PolicyHost<CombinedHost<DockerRuntime, OptionalGpus<NvmlGpus<Nvml>>>>>,
);

/// The folder for models and the policy host of a node of `fleet`.
#[allow(clippy::too_many_arguments)]
async fn make_host(
    registry: &str,
    mount_roots: &[PathBuf],
    rw_roots: &[PathBuf],
    model_root: Option<&std::path::Path>,
    weights_reserve_gb: u64,
    weights_max_gb: Option<u64>,
    fleet: &str,
    network: &str,
    auth: &Option<(String, String)>,
) -> Result<Made, String> {
    let mut docker = DockerRuntime::connect_local()
        .map_err(|e| e.to_string())?
        .with_network(network);
    let data_root = docker.data_root().await.map_err(|e| e.to_string())?;
    const GB: u64 = 1_000_000_000;
    let weights = model_root.map(|root| {
        let on = root.to_path_buf();
        let free_on = on.clone();
        let free = move || {
            let h = hardware(std::slice::from_ref(&free_on), &[]);
            h.disks.first().map(|d| d.free_mib << 20)
        };
        let max = weights_max_gb.map(|g| g.saturating_mul(GB));
        let reserve = weights_reserve_gb.saturating_mul(GB);
        Store::new(&on, reserve, max, Box::new(free))
            .map(Arc::new)
            .map_err(|e| format!("--model-root {}: {e}", on.display()))
    });
    let weights = weights.transpose()?;
    let mut mount_roots = mount_roots.to_vec();
    mount_roots.extend(weights.as_ref().map(|s| s.root().to_path_buf()));
    let policy =
        AgentPolicy::for_node(registry, mount_roots, rw_roots.to_vec())?.keep_off(&data_root)?;
    if let Some((user, password)) = auth {
        docker = docker.with_auth(user, password);
    }
    let host = Arc::new(PolicyHost::new(
        CombinedHost {
            runtime: docker,
            gpus: OptionalGpus(Nvml::new().ok().map(NvmlGpus)),
        },
        policy,
        fleet.into(),
    )?);
    Ok((weights, host))
}

async fn go(a: Args) -> Result<(), String> {
    match a.cmd {
        Cmd::Pair { bundle, state_dir } => {
            let clock = archaic_deploy_core::Clock::now(&SystemClock);
            let p = pair(&bundle, &state_dir, clock).await?;
            println!("paired as {} in fleet {}", p.node, p.fleet);
        }
        Cmd::Run {
            state_dir,
            registry,
            mount_roots,
            rw_roots,
            model_root,
            weights_reserve_gb,
            weights_max_gb,
            registry_auth_file,
            heartbeat_secs,
            tell_all_containers,
            pull_timeout_secs,
            drain_secs,
            no_self_update,
            self_update_repository,
            update_accept_secs,
            update_take_secs,
            update_calls_secs,
            update_prove_secs,
            network,
            successor_of,
        } => {
            // Read now so a loose file stops the node before it dials.
            let auth = match registry_auth_file.as_deref().map(read_registry_auth) {
                Some(auth) => {
                    let auth = auth?;
                    let (user, password) = auth
                        .split_once(':')
                        .ok_or("the registry auth file must hold user:password")?;
                    Some((user.to_string(), password.to_string()))
                }
                None => None,
            };
            // As process 1 of a container a node ignores SIGTERM, and every `docker stop` waits 30 s for it.
            tokio::spawn(async {
                if let Ok(mut t) =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                {
                    t.recv().await;
                    std::process::exit(0);
                }
            });
            let pin = read_pin(&state_dir)?;
            let secs = std::time::Duration::from_secs;
            // what this node may do about itself
            let own_docker = {
                let d = DockerRuntime::connect_local().map_err(|e| e.to_string())?;
                Arc::new(match &auth {
                    Some((u, p)) => d.with_auth(u, p),
                    None => d,
                })
            };
            let own = own_docker.own_container().await;
            let (cfg_update, off) = match &own {
                _ if no_self_update => (None, Some("switched off in this node's settings".to_string())),
                Err(e) => (None, Some(format!("the container of this node is not known: {e}"))),
                Ok(o) if o.compose => (None, Some("a compose project owns its container: update it with compose".to_string())),
                Ok(o) if !o.restarts => (None, Some("its container has no restart policy (or is removed when it ends): see \"Updating the node itself\" in docs/node.md".to_string())),
                Ok(o) => match self_update_repository.clone().or_else(|| update::repository_of(&o.image, &registry)) {
                    None => (None, Some(format!("its image {} is not from the registry this node allows ({registry})", o.image))),
                    Some(repository) => {
                        let mut c = UpdateCfg::new(own_docker.clone(), registry.clone(), repository);
                        c.accept = secs(update_accept_secs);
                        c.take = secs(update_take_secs);
                        c.calls = secs(update_calls_secs);
                        c.prove = secs(update_prove_secs);
                        c.pull = secs(pull_timeout_secs.max(1));
                        (Some(c), None)
                    }
                },
            };
            let charge = Arc::new(Charge::new(&state_dir));
            let updater = Updater::new(&state_dir, charge.clone(), cfg_update, own.ok(), off);
            let host = make_host(
                &registry,
                &mount_roots,
                &rw_roots,
                model_root.as_deref(),
                weights_reserve_gb,
                weights_max_gb,
                &pin.fleet,
                &network,
                &auth,
            )
            .await?;
            let heartbeat = secs(heartbeat_secs.max(1));
            // A new node of an update proves itself beside the old one; its record may be written a moment after it starts.
            let mut tries = 0;
            let successor = loop {
                updater.reload();
                match updater.role() {
                    Role::New => break true,
                    Role::Unknown if successor_of.is_some() && tries < 40 => {
                        tries += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    }
                    _ => break false,
                }
            };
            if successor {
                if let Err(e) = update::successor_checks() {
                    eprintln!("archaic-deploy-node: {e}");
                    std::process::exit(update::EXIT_REFUSED);
                }
                let roots = mount_roots.iter().chain(&rw_roots).cloned().collect();
                let h: Arc<dyn archaic_deploy_core::Host> = host.1.clone();
                archaic_deploy_node::standby::standby(
                    &state_dir,
                    h,
                    roots,
                    heartbeat,
                    &charge,
                    updater.token(),
                    updater.attempt(),
                    updater.own_id().unwrap_or_default().to_string(),
                )
                .await?;
                eprintln!("this node took the charge from the one it follows");
            }
            while !charge.try_take().map_err(|e| format!("charge.lock: {e}"))? {
                updater.reload();
                if updater.role() == Role::Old {
                    updater.watch_successor().await;
                }
                eprintln!("waiting: another node holds the charge of this state directory");
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            }
            update::check_format(&state_dir)?;
            updater.reload();
            let state = NodeState::load(&state_dir)?;
            let (weights, host) = host;
            let mut mount_roots = mount_roots;
            mount_roots.extend(weights.as_ref().map(|s| s.root().to_path_buf()));
            let mut cfg = RunCfg::new(state);
            cfg.updater = updater.clone();
            cfg.heartbeat = heartbeat;
            cfg.pull_timeout = secs(pull_timeout_secs.max(1));
            cfg.containers = Some(Arc::new(
                DockerRuntime::connect_local().map_err(|e| e.to_string())?,
            ));
            cfg.tell_all_containers = tell_all_containers;
            cfg.drain = secs(drain_secs);
            cfg.weights = weights;
            cfg.allow_registries = vec![registry];
            cfg.mount_roots = mount_roots.into_iter().chain(rw_roots).collect();
            match run_to_end(cfg, host, Arc::new(HttpProbe::new()), Arc::new(SystemClock)).await {
                End::Unpaired if updater.restarts() => {
                    // an exit would be a restart, for ever: the node stays, doing nothing, and says so
                    eprintln!(
                        "unpaired by the control: this node stays idle (an exit would be restarted by Docker). Remove this container; `archaic-deploy-node unpair --stop` ends the services"
                    );
                    std::future::pending::<()>().await;
                }
                End::Unpaired => {
                    eprintln!("unpaired by the control; exiting");
                    std::process::exit(archaic_deploy_node::EXIT_UNPAIRED);
                }
                End::Retired => {
                    eprintln!("a new node is in charge; this one waits to be stopped");
                    updater.watch_successor().await;
                }
            }
        }
        Cmd::Unpair { state_dir, stop } => {
            let docker = stop
                .then(DockerRuntime::connect_local)
                .transpose()
                .map_err(|e| e.to_string())?;
            unpair(
                &state_dir,
                docker.as_ref().map(|d| d as &dyn ContainerRuntime),
            )
            .await?;
        }
        Cmd::Rotate { state_dir } => {
            let fp = archaic_deploy_node::rotate(&state_dir)?;
            println!("next key {fp}; the running node announces it to the control");
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = go(Args::parse()).await {
        eprintln!("archaic-deploy-node: {e}");
        std::process::exit(1);
    }
}
