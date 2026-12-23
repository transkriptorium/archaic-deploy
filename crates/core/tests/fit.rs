use archaic_deploy_core::*;

fn dep(service: &str, settings: &str, gpu: u32) -> Deployment {
    let y = format!(
        "hosts:\n  here: {{kind: local}}\ndeployments:\n  - {{name: d, service: {service}, image: \"v/v:1\", settings: {settings}, \
         placement: {{host: here, gpu: {gpu}, port: 8300, bind: 127.0.0.1}}, policy: always_on}}\n"
    );
    DeploymentsFile::from_yaml(&y)
        .unwrap()
        .deployments
        .remove(0)
}

fn vllm(frac: f32, gpu: u32) -> Deployment {
    dep(
        "vllm",
        &format!("{{model: m/m, max_model_len: 1000, gpu_memory_utilization: {frac}}}"),
        gpu,
    )
}

fn gpu(total: u64, free: u64, holders: Vec<GpuHolder>) -> GpuInfo {
    GpuInfo {
        index: 0,
        total_mib: total,
        free_mib: free,
        holders,
    }
}

#[test]
fn fits_when_free_is_enough() {
    assert_eq!(
        check_fit(&vllm(0.5, 0), &[gpu(24000, 20000, vec![])]),
        Ok(12000)
    );
}

#[test]
fn exact_fit_passes() {
    assert_eq!(
        check_fit(&vllm(0.5, 0), &[gpu(24000, 12000, vec![])]),
        Ok(12000)
    );
}

#[test]
fn refuses_naming_the_holder() {
    let h = GpuHolder {
        pid: Some(4242),
        name: "python".into(),
        used_mib: 31000,
        container: None,
    };
    let e = check_fit(&vllm(0.75, 0), &[gpu(24000, 9000, vec![h])]).unwrap_err();
    assert!(matches!(
        e,
        FitError::Refused {
            gpu: 0,
            requested_mib: 18000,
            free_mib: 9000,
            ..
        }
    ));
    assert_eq!(
        e.to_string(),
        "GPU 0: 18000 MiB requested, 9000 MiB free; held by python (pid 4242, 31000 MiB)"
    );
}

#[test]
fn vllm_request_is_fraction_of_total() {
    assert_eq!(
        requested_mib(&vllm(0.55, 0), &gpu(24576, 24576, vec![])),
        13517
    );
}

#[test]
fn other_kinds_request_a_fixed_amount() {
    let d = dep("pero", "{gpu_memory_mib: 4096}", 0);
    assert_eq!(requested_mib(&d, &gpu(24576, 24576, vec![])), 4096);
}

#[test]
fn unknown_gpu_index() {
    assert_eq!(
        check_fit(&vllm(0.5, 3), &[gpu(24000, 24000, vec![])]),
        Err(FitError::NoSuchGpu(3))
    );
}

#[test]
fn cpu_only_fits_a_host_without_cards() {
    let mut d = dep("kraken", "{gpu_memory_mib: 0}", 0);
    assert_eq!(check_fit(&d, &[]), Err(FitError::NoSuchGpu(0)));
    d.placement.cpu_only = true;
    assert_eq!(check_fit(&d, &[]), Ok(0));
    // Marked cpu_only by hand, a GPU-asking deployment still needs its card.
    for mut g in [dep("kraken", "{gpu_memory_mib: 500}", 0), vllm(0.5, 0)] {
        g.placement.cpu_only = true;
        assert_eq!(check_fit(&g, &[]), Err(FitError::NoSuchGpu(0)));
    }
}
