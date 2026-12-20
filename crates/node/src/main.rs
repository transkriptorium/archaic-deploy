use std::path::PathBuf;
use std::sync::Arc;

use archaic_deploy_agent::nvml::{Nvml, NvmlGpus};
use archaic_deploy_core::{CombinedHost, ContainerRuntime, SystemClock};
use archaic_deploy_docker::DockerRuntime;
use archaic_deploy_node::state::{KEY_STEM, PIN_FILE};
use archaic_deploy_node::{NodeState, OptionalGpus, RunCfg, pair, read_registry_auth, run};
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
        /// Registries the control may pull from (repeatable).
        #[arg(long = "allow-registry")]
        registries: Vec<String>,
        /// Host directories a container may mount, itself and below (repeatable).
        #[arg(long = "allow-mount-root")]
        mount_roots: Vec<PathBuf>,
        /// File with registry credentials; must not be readable by others.
        #[arg(long)]
        registry_auth_file: Option<PathBuf>,
        #[arg(long, default_value_t = 5)]
        heartbeat_secs: u64,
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
    /// Rotate the node key.
    Rotate,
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
            registries,
            mount_roots,
            registry_auth_file,
            heartbeat_secs,
        } => {
            let state = NodeState::load(&state_dir)?;
            // Read now so a loose file stops the node before it dials.
            let _auth = registry_auth_file
                .as_deref()
                .map(read_registry_auth)
                .transpose()?;
            let host = CombinedHost {
                runtime: DockerRuntime::connect_local().map_err(|e| e.to_string())?,
                gpus: OptionalGpus(Nvml::new().ok().map(NvmlGpus)),
            };
            let mut cfg = RunCfg::new(state);
            cfg.heartbeat = std::time::Duration::from_secs(heartbeat_secs.max(1));
            cfg.allow_registries = registries;
            cfg.mount_roots = mount_roots;
            run(cfg, Arc::new(host), Arc::new(SystemClock)).await;
        }
        Cmd::Unpair { state_dir, stop } => {
            if stop {
                let docker = DockerRuntime::connect_local().map_err(|e| e.to_string())?;
                for c in docker.list_managed().await.map_err(|e| e.to_string())? {
                    docker.stop(&c.id).await.map_err(|e| e.to_string())?;
                }
            }
            for f in [
                PIN_FILE.to_string(),
                format!("{KEY_STEM}.key"),
                format!("{KEY_STEM}.crt"),
            ] {
                match std::fs::remove_file(state_dir.join(&f)) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(format!("{f}: {e}"));
                    }
                    _ => {}
                }
            }
        }
        Cmd::Rotate => {
            return Err("rotate needs the control's rotation protocol, not built yet".into());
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
