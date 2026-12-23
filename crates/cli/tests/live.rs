use std::collections::BTreeMap;
use std::sync::Arc;

use archaic_deploy_cli::live::read_live;
use archaic_deploy_core::*;
use async_trait::async_trait;

struct Fake(Result<Vec<ManagedContainer>, HostError>);

#[async_trait]
impl ContainerRuntime for Fake {
    async fn start(&self, _: &ContainerSpec) -> Result<ContainerId, HostError> {
        unimplemented!()
    }
    async fn stop(&self, _: &ContainerId) -> Result<(), HostError> {
        unimplemented!()
    }
    async fn state(&self, _: &ContainerId) -> Result<ContainerState, HostError> {
        unimplemented!()
    }
    async fn logs(&self, _: &ContainerId, _: usize) -> Result<Vec<String>, HostError> {
        unimplemented!()
    }
    async fn list_managed(&self) -> Result<Vec<ManagedContainer>, HostError> {
        self.0.clone()
    }
    async fn pull(&self, _: &str) -> Result<(), HostError> {
        Ok(())
    }
}

#[async_trait]
impl GpuSource for Fake {
    async fn gpus(&self) -> Result<Vec<GpuInfo>, HostError> {
        Ok(vec![])
    }
}

fn one(dep: &str) -> ManagedContainer {
    ManagedContainer {
        name: String::new(),
        id: ContainerId(format!("c-{dep}")),
        deployment: DeploymentName::try_new(dep).unwrap(),
        state: ContainerState::Running,
        labels: Default::default(),
        port: None,
        port_ip: None,
        image: String::new(),
        address: None,
    }
}

fn hosts(v: Vec<(&str, Fake)>) -> BTreeMap<HostName, Arc<dyn Host>> {
    v.into_iter()
        .map(|(n, f)| (HostName::try_new(n).unwrap(), Arc::new(f) as Arc<dyn Host>))
        .collect()
}

#[tokio::test]
async fn unreachable_host_is_an_error_naming_it() {
    let h = hosts(vec![
        ("gpu0", Fake(Ok(vec![]))),
        ("gpu1", Fake(Err(HostError::Unreachable("down".into())))),
    ]);
    let e = read_live(&h).await.unwrap_err();
    assert!(e.starts_with("host gpu1: host unreachable"), "{e}");
}

#[tokio::test]
async fn read_live_merges_hosts() {
    let h = hosts(vec![
        ("gpu0", Fake(Ok(vec![one("a")]))),
        ("gpu1", Fake(Ok(vec![one("b")]))),
    ]);
    let l = read_live(&h).await.unwrap();
    let got: Vec<_> = l
        .iter()
        .map(|l| (l.host.to_string(), l.deployment.to_string()))
        .collect();
    assert_eq!(
        got,
        [("gpu0".into(), "a".into()), ("gpu1".into(), "b".into())]
    );
}
