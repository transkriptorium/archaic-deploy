use std::{net::IpAddr, path::PathBuf, sync::Arc};

use archaic_deploy_agent::{
    AgentPolicy,
    nvml::{Nvml, NvmlGpus},
    read_key_file, serve,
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
}

async fn run(a: Args) -> Result<(), String> {
    let bind = BindAddr::new(a.bind).map_err(|e| e.to_string())?;
    let port = Port::try_new(a.port).map_err(|e| format!("port: {e}"))?;
    let policy = AgentPolicy::new(a.image_prefixes, a.mount_roots)?;
    let key = read_key_file(&a.key_file)?;
    let host = CombinedHost {
        runtime: DockerRuntime::connect_local().map_err(|e| e.to_string())?,
        gpus: NvmlGpus(Nvml::new().map_err(|e| e.to_string())?),
    };
    serve(Arc::new(host), key, policy, bind, port)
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
