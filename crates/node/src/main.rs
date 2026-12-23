use std::path::PathBuf;
use std::sync::Arc;

use archaic_deploy_agent::nvml::{Nvml, NvmlGpus};
use archaic_deploy_agent::{AgentPolicy, HttpProbe};
use archaic_deploy_core::{CombinedHost, ContainerRuntime, SystemClock};
use archaic_deploy_docker::DockerRuntime;
use archaic_deploy_node::{
    NETWORK, NodeState, OptionalGpus, PolicyHost, RunCfg, pair, read_registry_auth, run, unpair,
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
            registry_auth_file,
            heartbeat_secs,
            tell_all_containers,
            pull_timeout_secs,
        } => {
            let state = NodeState::load(&state_dir)?;
            let mut docker = DockerRuntime::connect_local()
                .map_err(|e| e.to_string())?
                .with_network(NETWORK);
            let data_root = docker.data_root().await.map_err(|e| e.to_string())?;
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
