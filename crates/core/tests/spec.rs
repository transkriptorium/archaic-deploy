use archaic_deploy_core::*;

fn dep(service: &str, settings: &str) -> Deployment {
    let y = format!(
        "hosts:\n  here: {{kind: local}}\ndeployments:\n  - {{name: d, service: {service}, image: \"v/v:1\", settings: {settings}, \
         placement: {{host: here, gpu: 1, port: 8300, bind: 127.0.0.1}}, policy: always_on}}\n"
    );
    DeploymentsFile::from_yaml(&y)
        .unwrap()
        .deployments
        .remove(0)
}

fn hash(s: &ContainerSpec) -> String {
    spec_hash(s).unwrap()
}

fn cs(d: &Deployment) -> ContainerSpec {
    container_spec(d, None).unwrap()
}

const VLLM: &str = "{model: Qwen/Qwen3-VL-8B-Instruct, max_model_len: 49152, gpu_memory_utilization: 0.55, limit_mm_per_prompt: {image: 1}}";

#[test]
fn vllm_args_match_supervise() {
    let s = cs(&dep("vllm", VLLM));
    assert_eq!(
        s.args,
        [
            "--model",
            "Qwen/Qwen3-VL-8B-Instruct",
            "--host",
            "0.0.0.0",
            "--port",
            "8000",
            "--max-model-len",
            "49152",
            "--gpu-memory-utilization",
            "0.55",
            "--max-num-seqs",
            "256",
            "--limit-mm-per-prompt",
            "{\"image\":1}",
            "--generation-config",
            "vllm"
        ]
    );
}

#[test]
fn mnbt_only_when_set() {
    let with = VLLM.replace("limit_mm", "max_num_batched_tokens: 8192, limit_mm");
    let a = cs(&dep("vllm", &with)).args;
    let i = a
        .iter()
        .position(|x| x == "--max-num-batched-tokens")
        .unwrap();
    assert_eq!(a[i + 1], "8192");
    assert_eq!(a[i + 2], "--limit-mm-per-prompt");
    assert!(
        !cs(&dep("vllm", VLLM))
            .args
            .contains(&"--max-num-batched-tokens".to_string())
    );
}

#[test]
fn pero_args_start_with_the_port() {
    let s = cs(&dep(
        "pero",
        "{gpu_memory_mib: 2000, args: [--x], env: {A: b}, mounts: [{host_path: /h, container_path: /models}]}",
    ));
    assert_eq!(s.args, ["8000", "--x"]);
    assert_eq!(s.env["A"], "b");
    assert_eq!(s.mounts.len(), 1);
}

#[test]
fn publish_uses_bind_and_port() {
    let s = cs(&dep("vllm", VLLM));
    assert_eq!(s.publish, Some(("127.0.0.1".parse().unwrap(), 8300, 8000)));
    assert_eq!(s.gpu, 1);
}

#[test]
fn label_and_name() {
    let s = cs(&dep("vllm", VLLM));
    assert_eq!(&s.name[..17], "archaic-deploy-d-");
    assert_eq!(s.name.len(), 17 + DIGITS);
    assert_eq!(s.labels[LABEL_DEPLOYMENT], "d");
}

#[test]
fn vllm_mounts_env_and_extra_args_are_copied() {
    let st = VLLM.replace(
        "limit_mm",
        "extra_args: [--foo], env: {HF_HUB_OFFLINE: \"1\"}, mounts: [{host_path: /h, container_path: /models/hf}], limit_mm",
    );
    let s = cs(&dep("vllm", &st));
    assert_eq!(s.args.last().unwrap(), "--foo");
    assert_eq!(s.env["HF_HUB_OFFLINE"], "1");
    assert_eq!(s.mounts.len(), 1);
    assert!(s.mounts[0].read_only);
}

#[test]
fn empty_limit_mm_is_omitted() {
    let st = VLLM.replace(", limit_mm_per_prompt: {image: 1}", "");
    assert!(
        !cs(&dep("vllm", &st))
            .args
            .contains(&"--limit-mm-per-prompt".to_string())
    );
}

#[test]
fn hash_is_stable_and_ignores_labels() {
    let s = cs(&dep("vllm", VLLM));
    assert_eq!(hash(&s), hash(&cs(&dep("vllm", VLLM))));
    let mut l = s.clone();
    l.labels.insert("x".into(), "y".into());
    assert_eq!(hash(&s), hash(&l));
    assert_eq!(s.labels[LABEL_SPEC_HASH], hash(&s));
    assert_eq!(hash(&s).len(), 64);
}

#[test]
fn hash_changes_with_image_port_env_mount_gpu() {
    let base = cs(&dep("vllm", VLLM));
    let h0 = hash(&base);
    let mut m = base.clone();
    m.image = "v/v:2".into();
    assert_ne!(hash(&m), h0);
    let mut m = base.clone();
    m.publish = Some(("127.0.0.1".parse().unwrap(), 8301, 8000));
    assert_ne!(hash(&m), h0);
    let mut m = base.clone();
    m.env.insert("A".into(), "b".into());
    assert_ne!(hash(&m), h0);
    let mut m = base.clone();
    m.mounts.push(base_mount());
    assert_ne!(hash(&m), h0);
    let mut m = base.clone();
    m.gpu = 2;
    assert_ne!(hash(&m), h0);
}

fn base_mount() -> Mount {
    serde_json::from_str(r#"{"host_path":"/a","container_path":"/b","read_only":true}"#).unwrap()
}

#[test]
fn container_spec_carries_hash_and_fleet_labels() {
    let s = container_spec(&dep("vllm", VLLM), Some("f1")).unwrap();
    assert_eq!(s.labels[LABEL_FLEET], "f1");
    assert_eq!(s.labels[LABEL_DEPLOYMENT], "d");
    // The fleet label is outside the hash.
    assert_eq!(s.labels[LABEL_SPEC_HASH], hash(&cs(&dep("vllm", VLLM))));
}

#[test]
fn fleet_label_absent_without_fleet() {
    assert!(!cs(&dep("vllm", VLLM)).labels.contains_key(LABEL_FLEET));
}

#[test]
fn hash_golden_vector() {
    let s = ContainerSpec {
        name: "archaic-deploy-d".into(),
        image: "v/v:1".into(),
        args: vec!["--port".into(), "8000".into()],
        env: [("A".to_string(), "b".to_string())].into(),
        labels: Default::default(),
        publish: Some(("127.0.0.1".parse().unwrap(), 8300, 8000)),
        gpu: 1,
        cpu_only: false,
        mounts: vec![base_mount()],
        closed: None,
    };
    assert_eq!(
        hash(&s),
        "4e3398a0425dd3c9226c0a0f52d0927086469fe3377fe9140883e5b1cfe017ef"
    );
}

#[test]
fn a_model_path_is_the_only_model_flag_and_the_id_is_served_as_the_name() {
    let s = cs(&dep(
        "vllm",
        "{model: tuned-vl, model_path: /models/tuned, max_model_len: 4096, gpu_memory_utilization: 0.5}",
    ));
    assert_eq!(s.args.iter().filter(|a| *a == "--model").count(), 1);
    assert_eq!(&s.args[..2], ["--model", "/models/tuned"]);
    let i = s
        .args
        .iter()
        .position(|a| a == "--served-model-name")
        .unwrap();
    assert_eq!(s.args[i + 1], "tuned-vl");
    // without a path nothing changes
    assert!(
        !cs(&dep("vllm", VLLM))
            .args
            .contains(&"--served-model-name".to_string())
    );
}

#[test]
fn spec_hash_unchanged_for_gpu_specs() {
    let s = cs(&dep("vllm", VLLM));
    assert!(!s.cpu_only);
    assert_eq!(
        hash(&s),
        "939df0aabb8e380e19624d16d68c526c6b3b887280554501538522060e108467"
    );
    // the field is absent from the wire body unless set
    assert!(!serde_json::to_string(&s).unwrap().contains("cpu_only"));
}

/// The same content has the same container name, so nothing is replaced without need. Any other can run beside it.
#[test]
fn a_containers_name_ends_in_digits_of_what_runs() {
    let d = dep("vllm", VLLM);
    let name = |d: &Deployment| cs(d).name;
    let own = name(&d);
    let mut other_port = d.clone();
    other_port.placement.port = Port::try_new(8301).unwrap();
    assert_eq!(name(&other_port), own);
    let mut changes = [d.clone(), d.clone(), d.clone()];
    changes[0].image = ImageRef::try_new("v/v:2").unwrap();
    changes[1].placement.gpu = 0;
    changes[2] = dep("vllm", &VLLM.replace("49152", "49153"));
    let mut names: Vec<_> = changes.iter().map(name).collect();
    names.push(own.clone());
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 4, "{names:?}");
    // whose it is can be told from the name, with the digits and, of a time before them, without
    assert_eq!(deployment_in(&own, "d"), Some("d"));
    assert_eq!(deployment_in("archaic-deploy-d", "d"), Some("d"));
    for n in [
        "archaic-deploy-d-x",
        "archaic-deploy-d-0-1234abcd",
        "archaic-deploy-dd",
        "d",
        "archaic-deploy-d-1234ABCD",
    ] {
        assert_eq!(deployment_in(n, "d"), None, "{n}");
    }
}

#[test]
fn a_scratch_folder_is_the_containers_own() {
    let one = |v: &str| {
        let mounts = format!(
            "mounts: [{{host_path: /w/d/, container_path: /w, read_only: false, scratch: true}}], env: {{V: \"{v}\"}}, limit_mm"
        );
        cs(&dep("vllm", &VLLM.replace("limit_mm", &mounts)))
    };
    let (a, b) = (one("1"), one("2"));
    let digits = |s: &ContainerSpec| s.name.rsplit('-').next().unwrap().to_owned();
    assert_eq!(a.mounts[0].host_path, format!("/w/d/{}", digits(&a)));
    assert_ne!(a.mounts[0].host_path, b.mounts[0].host_path);
    // an agent of before does not know the word, and need not
    assert!(!serde_json::to_string(&a).unwrap().contains("scratch"));
    // the same content has the same folder and the same hash, which its label has
    assert_eq!(one("1"), a);
}

/// While one replaces the other both are there, in any order.
#[test]
fn of_two_containers_a_deployments_own_is_the_one_with_its_content() {
    let d = dep("vllm", VLLM);
    let c = |id: &str, hash: &str, fleet: Option<&str>| {
        let mut labels =
            std::collections::BTreeMap::from([(LABEL_SPEC_HASH.to_string(), hash.to_string())]);
        labels.extend(fleet.map(|f| (LABEL_FLEET.to_string(), f.to_string())));
        ManagedContainer {
            name: String::new(),
            id: ContainerId(id.into()),
            deployment: d.name.clone(),
            state: ContainerState::Running,
            labels,
            image: String::new(),
            port: None,
            port_ip: None,
            address: None,
        }
    };
    let hash = hash_of(&d).unwrap();
    let f = "f".to_string();
    let (new, old) = (
        c("new", &hash, Some("f")),
        c("old", "of another content", Some("f")),
    );
    let theirs = c("theirs", &hash, None);
    for all in [
        [theirs.clone(), new.clone(), old.clone()],
        [old.clone(), new.clone(), theirs.clone()],
    ] {
        assert_eq!(own_container(&all, &d, Some(&f)), Some(&new));
    }
    // it is still that deployment's when there is no better
    assert_eq!(
        own_container(&[theirs, old.clone()], &d, Some(&f)),
        Some(&old)
    );
}

/// A dead one of a version before the digits has the same content under another name.
#[test]
fn of_two_alike_a_deployments_own_is_the_one_that_runs() {
    let d = dep("vllm", VLLM);
    let s = container_spec(&d, None).unwrap();
    let c = |id: &str, state| ManagedContainer {
        name: String::new(),
        id: ContainerId(id.into()),
        deployment: d.name.clone(),
        state,
        labels: s.labels.clone(),
        image: String::new(),
        port: None,
        port_ip: None,
        address: None,
    };
    let (good, dead) = (
        c("good", ContainerState::Running),
        c("dead", ContainerState::Exited { code: 1 }),
    );
    for all in [[good.clone(), dead.clone()], [dead, good]] {
        assert_eq!(own_container(&all, &d, None).unwrap().id.0, "good");
    }
}
