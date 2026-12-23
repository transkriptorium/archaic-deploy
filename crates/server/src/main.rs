use std::{net::IpAddr, path::PathBuf, sync::Arc};

use archaic_deploy_agent::read_key_file;
use archaic_deploy_core::{BindAddr, DeploymentsFile, Port};
use archaic_deploy_server::{Resident, build_manager_with, router};
use clap::Parser;

#[derive(Parser)]
struct Args {
    /// The deployments file (hosts and deployments, YAML).
    #[arg(long)]
    deployments: PathBuf,
    /// Private address to listen on (loopback, 10/8, 172.16/12, 192.168/16 or fc00::/7).
    #[arg(long, default_value = "127.0.0.1")]
    bind: IpAddr,
    #[arg(long, default_value_t = 7071)]
    port: u16,
    /// File holding the operator key (mode 600). Without it, ARCHAIC_DEPLOY_SERVER_KEY is used.
    #[arg(long)]
    key_file: Option<PathBuf>,
}

async fn run(a: Args) -> Result<(), String> {
    let bind = BindAddr::new(a.bind).map_err(|e| e.to_string())?;
    let port = Port::try_new(a.port).map_err(|e| format!("port: {e}"))?;
    let key = match &a.key_file {
        Some(p) => read_key_file(p)?,
        None => std::env::var("ARCHAIC_DEPLOY_SERVER_KEY")
            .map_err(|_| "give --key-file or set ARCHAIC_DEPLOY_SERVER_KEY".to_string())?
            .trim()
            .to_string(),
    };
    if key.is_empty() {
        return Err("the operator key is empty".into());
    }
    let text = std::fs::read_to_string(&a.deployments)
        .map_err(|e| format!("{}: {e}", a.deployments.display()))?;
    let file = DeploymentsFile::from_yaml(&text).map_err(|e| e.to_string())?;
    for s in file.slips() {
        eprintln!("warning: {s}");
    }
    let path = a.deployments.clone();
    let source = Arc::new(move || {
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        DeploymentsFile::from_yaml(&text).map_err(|e| e.to_string())
    });
    let resident = Resident {
        owner: "archaic-deploy-server",
        source,
        held: Ok(Default::default()),
    };
    let env = |k: &str| std::env::var(k).ok();
    let (manager, applied) = build_manager_with(&file, &env, true, Some(resident))
        .await
        .map_err(|e| e.to_string())?;
    if let Some(e) = applied {
        eprintln!("archaic-deploy-server: warning: {e}");
    }

    let (stop, shutdown) = tokio::sync::watch::channel(false);
    let runner = tokio::spawn(manager.clone().run(shutdown));
    let listener = tokio::net::TcpListener::bind((IpAddr::from(bind), port.into_inner()))
        .await
        .map_err(|e| e.to_string())?;
    let (signalled, got_signal) = tokio::sync::oneshot::channel::<()>();
    let served = axum::serve(listener, router(manager, key)).with_graceful_shutdown(async move {
        shutdown_signal().await;
        let _ = signalled.send(());
    });
    let mut served = std::pin::pin!(std::future::IntoFuture::into_future(served));
    // A long request must not hold shutdown for more than 10 s.
    let r = tokio::select! {
        r = &mut served => r.map_err(|e| e.to_string()),
        _ = async {
            let _ = got_signal.await;
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        } => Ok(()),
    };
    let _ = stop.send(true);
    let _ = runner.await;
    r
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = run(Args::parse()).await {
        eprintln!("archaic-deploy-server: {e}");
        std::process::exit(1);
    }
}
