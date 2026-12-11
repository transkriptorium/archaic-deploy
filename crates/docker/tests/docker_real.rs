//! Needs a local Docker daemon and the busybox image:
//! `cargo test -p archaic-deploy-docker -- --ignored`.
use archaic_deploy_core::{ContainerId, ContainerRuntime, ContainerState};
use archaic_deploy_docker::DockerRuntime;
use bollard::{Docker, models::ContainerCreateBody};

#[tokio::test]
#[ignore = "needs a Docker daemon"]
async fn real_stop_of_a_stopped_container_removes_it() {
    // Created directly: the box under test may have no GPU for the device request.
    let docker = Docker::connect_with_local_defaults().unwrap();
    let body = ContainerCreateBody {
        image: Some("busybox".into()),
        cmd: Some(vec!["sleep".into(), "30".into()]),
        ..Default::default()
    };
    let id = docker.create_container(None, body).await.unwrap().id;
    docker.start_container(&id, None).await.unwrap();
    docker.stop_container(&id, None).await.unwrap(); // now stopped: the next stop answers 304
    let rt = DockerRuntime::connect_local().unwrap();
    let id = ContainerId(id);
    assert!(matches!(
        rt.state(&id).await.unwrap(),
        ContainerState::Exited { .. }
    ));
    rt.stop(&id).await.unwrap();
    rt.stop(&id).await.unwrap(); // gone: 404
    assert_eq!(rt.state(&id).await.unwrap(), ContainerState::Missing);
}
