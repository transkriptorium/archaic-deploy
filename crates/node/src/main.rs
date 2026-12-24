use std::path::PathBuf;
use std::sync::Arc;

use archaic_deploy_agent::nvml::{Nvml, NvmlGpus};
use archaic_deploy_agent::{AgentPolicy, HttpProbe};
use archaic_deploy_catalogue::Store;
use archaic_deploy_core::{CombinedHost, ContainerRuntime, SystemClock};
use archaic_deploy_docker::DockerRuntime;
use archaic_deploy_node::{
    NETWORK, NodeState, OptionalGpus, PolicyHost, RunCfg, hardware, pair, read_registry_auth, run,
    unpair,
};
use clap::{Parser, Subcommand};

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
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
        } => {
            let state = NodeState::load(&state_dir)?;
            let mut docker = DockerRuntime::connect_local()
                .map_err(|e| e.to_string())?
                .with_network(NETWORK);
            let data_root = docker.data_root().await.map_err(|e| e.to_string())?;
            const GB: u64 = 1_000_000_000;
            let weights = model_root.map(|root| {
                let on = root.clone();
                let free = move || {
                    let h = hardware(std::slice::from_ref(&on), &[]);
                    h.disks.first().map(|d| d.free_mib << 20)
                };
                let max = weights_max_gb.map(|g| g.saturating_mul(GB));
                let reserve = weights_reserve_gb.saturating_mul(GB);
                Store::new(&root, reserve, max, Box::new(free))
                    .map(Arc::new)
                    .map_err(|e| format!("--model-root {}: {e}", root.display()))
            });
            let weights = weights.transpose()?;
            let mut mount_roots = mount_roots;
            mount_roots.extend(weights.as_ref().map(|s| s.root().to_path_buf()));
            let policy = AgentPolicy::for_node(&registry, mount_roots.clone(), rw_roots.clone())?
                .keep_off(&data_root)?;
            // Read now so a loose file stops the node before it dials.
            if let Some(auth) = registry_auth_file.as_deref().map(read_registry_auth) {
                let auth = auth?;
                let (user, password) = auth
                    .split_once(':')
                    .ok_or("the registry auth file must hold user:password")?;
                docker = docker.with_auth(user, password);
            }
            let fleet = state.control.fleet.clone();
            let host = Arc::new(PolicyHost::new(
                CombinedHost {
                    runtime: docker,
                    gpus: OptionalGpus(Nvml::new().ok().map(NvmlGpus)),
                },
                policy,
                fleet,
            )?);
            let mut cfg = RunCfg::new(state);
            cfg.heartbeat = std::time::Duration::from_secs(heartbeat_secs.max(1));
            cfg.pull_timeout = std::time::Duration::from_secs(pull_timeout_secs.max(1));
            cfg.containers = Some(Arc::new(
                DockerRuntime::connect_local().map_err(|e| e.to_string())?,
            ));
            cfg.tell_all_containers = tell_all_containers;
            cfg.drain = std::time::Duration::from_secs(drain_secs);
            cfg.weights = weights;
            cfg.allow_registries = vec![registry];
            cfg.mount_roots = mount_roots.into_iter().chain(rw_roots).collect();
            run(cfg, host, Arc::new(HttpProbe::new()), Arc::new(SystemClock)).await;
            // `run` only returns when the control unpaired this node.
            eprintln!("unpaired by the control; exiting");
            std::process::exit(archaic_deploy_node::EXIT_UNPAIRED);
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
