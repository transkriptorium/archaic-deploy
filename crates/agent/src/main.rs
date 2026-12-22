use std::{net::IpAddr, path::PathBuf, sync::Arc};

use archaic_deploy_agent::{
    AgentPolicy, Sampler, figures_router, listen,
    nvml::{Nvml, NvmlGpus},
    read_key_file, read_only_router, router,
};
use archaic_deploy_core::{BindAddr, CombinedHost, Port};
use archaic_deploy_docker::DockerRuntime;
use clap::Parser;

#[derive(Parser)]
#[command(version)]
struct Args {
    /// Private address to listen on (loopback, 10/8, 172.16/12, 192.168/16 or fc00::/7).
    #[arg(long)]
    bind: IpAddr,
    #[arg(long, default_value_t = 7070)]
    port: u16,
    /// File holding the bearer key.
    #[arg(long)]
    key_file: PathBuf,
    /// Images a key holder may start must begin with one of these (repeatable, at least one).
    #[arg(long = "allow-image-prefix")]
    image_prefixes: Vec<String>,
    /// Host directories a container may mount, itself and below (repeatable; none by default).
    #[arg(long = "allow-mount-root")]
    mount_roots: Vec<PathBuf>,
    /// Only tell what the machine and its containers use (`GET /v1/figures`). It can't start, stop, list or read
    /// anything else, whoever holds the key; it needs no image prefix and no graphics card.
    #[arg(long, conflicts_with_all = ["image_prefixes", "mount_roots"])]
    read_only: bool,
    /// A folder whose disk `/v1/figures` tells (repeatable; default `/`).
    #[arg(long = "disk", default_value = "/")]
    disks: Vec<PathBuf>,
}

async fn run(a: Args) -> Result<(), String> {
    let bind = BindAddr::new(a.bind).map_err(|e| e.to_string())?;
    let port = Port::try_new(a.port).map_err(|e| format!("port: {e}"))?;
    let key = read_key_file(&a.key_file)?;
    let docker = || DockerRuntime::connect_local().map_err(|e| e.to_string());
    let figures = Arc::new(Sampler::new(a.disks).with_containers(Arc::new(docker()?)));
    let router = if a.read_only {
        read_only_router(figures.clone(), key.clone())
    } else {
        let policy = AgentPolicy::new(a.image_prefixes, a.mount_roots)?;
        let host = CombinedHost {
            runtime: docker()?,
            gpus: NvmlGpus(Nvml::new().map_err(|e| e.to_string())?),
        };
        router(Arc::new(host), key.clone(), policy)
            .merge(figures_router(figures.clone(), key.clone()))
    };
    tokio::spawn(figures.run());
    listen(router, &key, bind, port)
        .await
        .map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run(Args::parse()).await {
        eprintln!("archaic-deploy-agent: {e}");
        std::process::exit(1);
    }
}
