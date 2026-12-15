use std::path::Path;

const ENGINE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/fake-recipes.sh");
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
        "printed-docs",
        "--hosts",
        &hosts,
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

fn walk(dir: &Path, hits: &mut Vec<String>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, hits);
        } else if let Ok(text) = std::fs::read_to_string(&p) {
            for (n, l) in text.lines().enumerate() {
                // The public registry prefix is allowed on image lines only.
                let l = l.replace("registry.transkriptorium.ai/archaic/", "");
                let l = l.to_lowercase();
                if ["rmcr", "transkriptorium.ai/", "storage", "vicent"]
                    .iter()
                    .any(|d| l.contains(d))
                {
                    hits.push(format!("{}:{}", p.display(), n + 1));
                }
            }
        }
    }
}

#[test]
fn no_private_names_in_public_files() {
    let mut hits = vec![];
    for d in ["examples", "catalogue", "docs"] {
        walk(&Path::new(ROOT).join(d), &mut hits);
    }
    assert!(hits.is_empty(), "{hits:?}");
}
