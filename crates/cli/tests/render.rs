use std::path::PathBuf;

const ENGINE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/fake-recipes.sh");
const REG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/reg-test.yaml");
const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

async fn render(recipes: &[&str], hosts: &str, engine: &str) -> (i32, String, String) {
    let mut args: Vec<String> = [
        "archaic-deploy",
        "render",
        "--engine",
        engine,
        "--hosts",
        hosts,
        "--catalogue",
        REG,
    ]
    .map(String::from)
    .into();
    args.push("--recipes".into());
    args.extend(recipes.iter().map(|r| r.to_string()));
    let (mut out, mut err) = (vec![], vec![]);
    let code = archaic_deploy_cli::run(args, &mut out, &mut err).await;
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn hosts(name: &str) -> String {
    format!("{EXAMPLES}/{name}")
}

#[tokio::test]
async fn render_matches_checked_in_golden() {
    let (code, out, err) = render(&["transcribe-pages"], &hosts("fleet-hosts.yaml"), ENGINE).await;
    assert_eq!((code, err.as_str()), (0, ""));
    let golden = PathBuf::from(EXAMPLES).join("deployments.derived.yaml");
    // The golden carries the public placeholder; the test overlay supplies the stand-in host.
    let out = out.replace("reg.test/", "registry.example/");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&golden, &out).unwrap();
    }
    assert_eq!(out, std::fs::read_to_string(golden).unwrap());
}

#[tokio::test]
async fn rendered_file_passes_check() {
    let (_, out, _) = render(&["transcribe-pages"], &hosts("fleet-hosts.yaml"), ENGINE).await;
    let p = std::env::temp_dir().join(format!("adeploy-render-{}.yaml", std::process::id()));
    std::fs::write(&p, out).unwrap();
    let args = ["archaic-deploy", "--file", p.to_str().unwrap(), "check"].map(String::from);
    let (mut o, mut e) = (vec![], vec![]);
    let code = archaic_deploy_cli::run(args.into(), &mut o, &mut e).await;
    std::fs::remove_file(&p).unwrap();
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&e));
}

#[tokio::test]
async fn render_twice_is_identical() {
    let a = render(&["transcribe-pages"], &hosts("fleet-hosts.yaml"), ENGINE).await;
    let b = render(&["transcribe-pages"], &hosts("fleet-hosts.yaml"), ENGINE).await;
    assert_eq!(a, b);
}

#[tokio::test]
async fn engine_failure_is_exit_1_with_stderr() {
    let (code, out, err) = render(&["broken"], &hosts("fleet-hosts.yaml"), ENGINE).await;
    assert_eq!(code, 1);
    assert_eq!(out, "");
    assert!(
        err.starts_with("error: ") && err.contains("recipe is malformed"),
        "{err}"
    );
}

#[tokio::test]
async fn unfit_names_requirement_and_shortfall() {
    let small = std::env::temp_dir().join(format!("adeploy-small-{}.yaml", std::process::id()));
    std::fs::write(
        &small,
        "fleet: small\nlive_recipes: [transcribe-pages]\nhosts:\n  here:\n    kind: local\n    gpus:\n      - {index: 0, total_mib: 24000}\n    bind: 127.0.0.1\n    ports: {from: 8300, to: 8399}\n    mount_roots: [/srv]\n",
    )
    .unwrap();
    let (code, out, err) = render(&["transcribe-pages"], small.to_str().unwrap(), ENGINE).await;
    std::fs::remove_file(&small).unwrap();
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.contains("needs") && err.contains("short by"), "{err}");
}

#[tokio::test]
async fn single_local_host_one_recipe() {
    let (code, out, err) = render(&["only-qwen"], &hosts("fleet-local.yaml"), ENGINE).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.contains("qwen-qwen3-vl-8b-instruct-0"), "{out}");
}

#[tokio::test]
async fn catalogue_overlay_replaces_a_shipped_entry() {
    let o = std::env::temp_dir().join(format!("adeploy-overlay-{}.yaml", std::process::id()));
    std::fs::write(&o, "services:\n  pero:\n    image: \"reg.test/archaic/deploy-pero@sha256:d3ad1cc23f87f03ee487b99e9585059f910609a258f8ab22388534af929bb884\"\n    gpu_memory_mib: 2500\n    replicas: 1\n").unwrap();
    let args = |extra: &[&str]| -> Vec<String> {
        let mut a: Vec<String> = ["archaic-deploy", "render", "--engine", ENGINE, "--hosts"]
            .map(String::from)
            .into();
        a.push(hosts("fleet-hosts.yaml"));
        a.extend(["--recipes", "transcribe-pages"].map(String::from));
        a.extend(["--catalogue".into(), REG.into()]);
        a.extend(extra.iter().map(|s| s.to_string()));
        a
    };
    let go = |a: Vec<String>| async move {
        let (mut out, mut err) = (vec![], vec![]);
        let code = archaic_deploy_cli::run(a, &mut out, &mut err).await;
        (code, String::from_utf8(out).unwrap())
    };
    let (c0, plain) = go(args(&[])).await;
    let (c1, over) = go(args(&["--catalogue", o.to_str().unwrap()])).await;
    std::fs::remove_file(&o).unwrap();
    assert_eq!((c0, c1), (0, 0));
    assert!(
        plain.contains("pero-2") && !over.contains("pero-2"),
        "{over}"
    );
}

#[tokio::test]
async fn catalogue_files_layer_in_order_and_merge_by_name() {
    let dir = std::env::temp_dir().join(format!("adeploy-layers-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pero = |n: u32| {
        format!(
            "services:\n  pero:\n    image: \"reg.test/archaic/deploy-pero@sha256:d3ad1cc23f87f03ee487b99e9585059f910609a258f8ab22388534af929bb884\"\n    gpu_memory_mib: 2500\n    replicas: {n}\n"
        )
    };
    let (a, b) = (dir.join("a.yaml"), dir.join("b.yaml"));
    std::fs::write(&a, pero(1)).unwrap();
    std::fs::write(&b, pero(2)).unwrap();
    let run = |files: Vec<&std::path::Path>| {
        let mut args: Vec<String> = ["archaic-deploy", "render", "--engine", ENGINE, "--hosts"]
            .map(String::from)
            .into();
        args.push(hosts("fleet-hosts.yaml"));
        args.extend(["--recipes", "transcribe-pages"].map(String::from));
        args.extend(["--catalogue".into(), REG.into()]);
        for f in files {
            args.extend(["--catalogue".into(), f.to_str().unwrap().into()]);
        }
        async move {
            let (mut out, mut err) = (vec![], vec![]);
            let code = archaic_deploy_cli::run(args, &mut out, &mut err).await;
            (code, String::from_utf8(out).unwrap())
        }
    };
    let (c1, ab) = run(vec![&a, &b]).await;
    let (c2, ba) = run(vec![&b, &a]).await;
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!((c1, c2), (0, 0));
    assert!(
        ab.contains("pero-1") && !ab.contains("pero-2"),
        "b wins: {ab}"
    );
    assert!(
        ba.contains("pero-0") && !ba.contains("pero-1"),
        "a wins: {ba}"
    );
}

#[tokio::test]
async fn a_filled_model_path_overlay_renders_one_path_and_an_unfilled_one_is_refused() {
    let dir = std::env::temp_dir().join(format!("adeploy-tuned-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let digest = "sha256:d825baf9ce4b1b6bfc5ecc7b79880c7e6748c65a72d697ce3d47607aafa84c6e";
    let y = |len: u32, path: &str| {
        format!(
            "vllm:\n  tuned-vl:\n    image: \"v/v@{digest}\"\n    model_path: \"{path}\"\n    default_max_model_len: {len}\n    fractions: [{{min_card_mib: 1, fraction: 0.5}}]\n"
        )
    };
    let run = |text: String| {
        let f = dir.join("c.yaml");
        std::fs::write(&f, text).unwrap();
        let args: Vec<String> = [
            "archaic-deploy",
            "render",
            "--engine",
            ENGINE,
            "--hosts",
            &hosts("fleet-hosts.yaml"),
            "--recipes",
            "tuned",
            "--catalogue",
            REG,
            "--catalogue",
            f.to_str().unwrap(),
        ]
        .map(String::from)
        .into();
        async move {
            let (mut out, mut err) = (vec![], vec![]);
            let code = archaic_deploy_cli::run(args, &mut out, &mut err).await;
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        }
    };
    let (c, out, _) = run(y(4096, "/models/tuned")).await;
    assert_eq!(c, 0);
    assert!(
        out.contains("model: tuned-vl") && out.contains("model_path: /models/tuned"),
        "{out}"
    );
    let (c, _, err) = run(y(0, "/models/tuned")).await;
    assert!(c != 0 && err.contains("vllm tuned-vl"), "{err}");
    let (c, _, err) = run(y(4096, "")).await;
    assert!(c != 0 && err.contains("vllm tuned-vl"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}
