use std::path::PathBuf;

const ENGINE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/fake-recipes.sh");
const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

async fn render(recipes: &[&str], hosts: &str, engine: &str) -> (i32, String, String) {
    let mut args: Vec<String> = [
        "archaic-deploy",
        "render",
        "--engine",
        engine,
        "--hosts",
        hosts,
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
