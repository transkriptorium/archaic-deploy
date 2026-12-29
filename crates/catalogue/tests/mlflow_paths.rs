#[path = "support/mlflow.rs"]
#[allow(dead_code)]
mod support;

use archaic_deploy_catalogue::{Mlflow, MlflowCfg, ModelSource};
use support::Fake;

#[tokio::test]
async fn the_paths_of_a_models_files_are_among_what_is_known_of_it() {
    let f = Fake::start().await;
    let l = Mlflow::new(MlflowCfg {
        plain_http: true,
        ..MlflowCfg::new(f.url().parse().unwrap())
    })
    .unwrap()
    .list()
    .await
    .unwrap()
    .models;
    let two = l.iter().find(|m| m.version == "2").unwrap();
    assert_eq!(
        two.facts.files.as_deref(),
        Some(&["model.pt".to_owned(), "sub/config.json".to_owned()][..])
    );
}
