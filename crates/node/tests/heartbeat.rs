mod support;

use std::sync::Arc;
use std::time::Duration;

use archaic_deploy_agent::nvml::{NvmlApi, NvmlGpus};
use archaic_deploy_core::{GpuInfo, GpuSource, HostError};
use archaic_deploy_fleet::wire::NodeEvent;
use archaic_deploy_fleet::{Limits, sse_events};
use archaic_deploy_node::{NodeState, OptionalGpus, RunCfg, hardware, run};
use axum::body::Body;
use axum::http::Request;
use futures_util::StreamExt;
use support::{FixedClock, control, paired_state, policy_host, temp_dir};

fn cfg(dir: &std::path::Path, roots: Vec<std::path::PathBuf>) -> RunCfg {
    let mut c = RunCfg::new(NodeState::load(dir).unwrap());
    c.heartbeat = Duration::from_millis(100);
    c.backoff_min = Duration::from_millis(50);
    c.backoff_max = Duration::from_millis(200);
    c.mount_roots = roots;
    c
}

fn events_req() -> Request<Body> {
    Request::get("/node/v1/events").body(Body::empty()).unwrap()
}

#[tokio::test]
async fn heartbeats_arrive_on_the_interval_with_hardware() {
    let c = control().await;
    let dir = temp_dir("hb");
    let me = paired_state(&dir, &c);
    let roots = vec![std::env::temp_dir(), "/".into()];
    let node = tokio::spawn(run(
        cfg(&dir, roots.clone()),
        policy_host(),
        Arc::new(support::fake::SwitchProbe::up()),
        Arc::new(FixedClock(1_000)),
    ));

    let conn = c.node_conn(&me, &Limits::default()).await;
    let res = conn.send(events_req()).await.unwrap();
    let mut evs = Box::pin(sse_events(res.into_body(), 1 << 20));
    let t = std::time::Instant::now();
    for want in 1..=3u64 {
        let Some(Ok(NodeEvent::Heartbeat(hb))) = evs.next().await else {
            panic!("no heartbeat {want}")
        };
        assert_eq!(hb.seq, want);
        assert_eq!(hb.at, 1_000);
        assert_eq!(hb.hardware.gpus.len(), 1);
        let ids: Vec<_> = hb.containers.iter().map(|c| c.id.0.as_str()).collect();
        assert_eq!(ids, ["mine"], "only this fleet's containers are reported");
        assert!(hb.hardware.cpu_cores >= 1);
        let listed: Vec<_> = hb.hardware.disks.iter().map(|d| d.root.as_str()).collect();
        for r in &roots {
            assert!(listed.contains(&r.to_str().unwrap()), "{listed:?}");
        }
    }
    let took = t.elapsed();
    assert!(took >= Duration::from_millis(180), "3 beats in {took:?}");
    assert!(took < Duration::from_secs(3), "3 beats in {took:?}");
    node.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn reconnects_with_backoff_after_the_control_drops() {
    let c = control().await;
    let dir = temp_dir("reconnect");
    let me = paired_state(&dir, &c);
    let node = tokio::spawn(run(
        cfg(&dir, vec![]),
        policy_host(),
        Arc::new(support::fake::SwitchProbe::up()),
        Arc::new(FixedClock(1)),
    ));

    for _ in 0..2 {
        let conn = c.node_conn(&me, &Limits::default()).await;
        let res = conn.send(events_req()).await.unwrap();
        let mut evs = Box::pin(sse_events(res.into_body(), 1 << 20));
        assert!(matches!(
            evs.next().await,
            Some(Ok(NodeEvent::Heartbeat(_)))
        ));
        // Dropping the connection is the control going away.
    }
    node.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

struct NoDevices;
impl NvmlApi for NoDevices {
    fn devices(&self) -> Result<Vec<GpuInfo>, HostError> {
        panic!("never asked")
    }
}

#[tokio::test]
async fn host_without_nvml_reports_no_cards() {
    let none = OptionalGpus::<NvmlGpus<NoDevices>>(None);
    let gpus = none.gpus().await.unwrap();
    assert!(gpus.is_empty());
    assert!(hardware(&[], &gpus).gpus.is_empty());
}

#[test]
fn hardware_reports_the_disk_of_the_longest_mount_and_no_labels() {
    let hw = hardware(&["/".into(), "/nonexistent/under/root".into()], &[]);
    assert_eq!(hw.disks.len(), 2);
    assert!(hw.ram_total_mib > 0 && hw.ram_free_mib <= hw.ram_total_mib);
    let json = serde_json::to_value(&hw).unwrap();
    let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "cpu_cores",
            "disks",
            "gpus",
            "ram_free_mib",
            "ram_total_mib"
        ]
    );
}
