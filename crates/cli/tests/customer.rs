const ENGINE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/fake-recipes.sh");
const REG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/reg-test.yaml");
const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

async fn run(args: &[&str]) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let (mut o, mut e) = (vec![], vec![]);
    let code = archaic_deploy_cli::run(args, &mut o, &mut e).await;
    (
        code,
        String::from_utf8(o).unwrap(),
        String::from_utf8(e).unwrap(),
    )
}

#[tokio::test]
async fn customer_flow_render_then_check() {
    let hosts = format!("{ROOT}/examples/fleet-local.yaml");
    let render = [
        "archaic-deploy",
        "render",
        "--engine",
        ENGINE,
        "--recipes",
        "pages-ocr",
        "--hosts",
        &hosts,
        "--catalogue",
        REG,
    ];
    let (code, out, err) = run(&render).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(run(&render).await.1, out);
    let p = std::env::temp_dir().join(format!("adeploy-customer-{}.yaml", std::process::id()));
    std::fs::write(&p, &out).unwrap();
    let (code, _, err) = run(&["archaic-deploy", "--file", p.to_str().unwrap(), "check"]).await;
    std::fs::remove_file(&p).unwrap();
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("pero"), "{out}");
}
