//! The same as of the small MLflow in `support`, of a real one that is empty. In a folder of its own:
//! ```sh
//! uv venv v && uv pip install --python v/bin/python mlflow
//! v/bin/mlflow server --port 5055 --backend-store-uri sqlite:///m.db --artifacts-destination ./art
//! MLFLOW_TEST_URL=http://127.0.0.1:5055 cargo test -p archaic-deploy-catalogue --test mlflow_real -- --ignored
//! ```

#[path = "support/mlflow.rs"]
#[allow(dead_code)]
mod support;

use archaic_deploy_catalogue::{Mlflow, MlflowCfg};
use reqwest::Method;
use serde_json::{Value, json};
use support::{is_as_seeded, weights};

struct Real(String, reqwest::Client);

impl Real {
    async fn send(&self, m: Method, path: &str, body: impl Into<reqwest::Body>) -> Value {
        let r = self.1.request(m, format!("{}/api/2.0/{path}", self.0));
        let r = r.header("content-type", "application/json").body(body);
        let r = r.send().await.unwrap();
        let (status, text) = (r.status(), r.text().await.unwrap());
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or_default()
    }
    async fn post(&self, path: &str, v: Value) -> Value {
        self.send(Method::POST, &format!("mlflow/{path}"), v.to_string())
            .await
    }
    /// Uploads the two files of a model below an artifact address.
    async fn files(&self, uri: &str, v: u8) {
        let at = uri.strip_prefix("mlflow-artifacts:/").unwrap();
        for (path, b) in [
            ("model.pt", weights(v)),
            ("sub/config.json", b"{}".to_vec()),
        ] {
            let to = format!("mlflow-artifacts/artifacts/{at}/{path}");
            self.send(Method::PUT, &to, b).await;
        }
    }
}

#[tokio::test]
#[ignore = "needs an empty MLflow"]
async fn a_real_mlflow_is_read() {
    let url = std::env::var("MLFLOW_TEST_URL").expect("MLFLOW_TEST_URL");
    let r = Real(url.clone(), reqwest::Client::new());
    let run = r
        .post(
            "runs/create",
            json!({"experiment_id": "0", "start_time": 1798047333805u64}),
        )
        .await;
    let info = &run["run"]["info"];
    let (run, uri) = (
        info["run_id"].clone(),
        info["artifact_uri"].as_str().unwrap(),
    );
    r.post(
        "runs/log-metric",
        json!({"run_id": run, "key": "val_cer", "value": 0.05, "timestamp": 1798047333805u64}),
    )
    .await;
    r.files(&format!("{uri}/model"), b'1').await;
    r.send(
        Method::PUT,
        &format!(
            "mlflow-artifacts/artifacts/{}/other.txt",
            uri.strip_prefix("mlflow-artifacts:/").unwrap()
        ),
        "x",
    )
    .await;
    let logged = r
        .post(
            "logged-models",
            json!({"experiment_id": "0", "name": "model", "source_run_id": run}),
        )
        .await;
    let info = &logged["model"]["info"];
    let id = info["model_id"].as_str().unwrap();
    r.files(info["artifact_uri"].as_str().unwrap(), b'2').await;
    let done = json!({"model_id": id, "status": "LOGGED_MODEL_READY"});
    r.send(
        Method::PATCH,
        &format!("mlflow/logged-models/{id}"),
        done.to_string(),
    )
    .await;

    let tag = |k: &str, v: &str| json!({"key": k, "value": v});
    r.post("registered-models/create", json!({"name": "empty-one"}))
        .await;
    r.post(
        "registered-models/create",
        json!({"name": "lines-htr", "tags": [tag("archaic.task", "line-reading"), tag("archaic.licence", "Apache-2.0"), tag("archaic.format", "of-the-model")]}),
    )
    .await;
    let run = run.as_str().unwrap();
    for (source, format) in [
        (format!("runs:/{run}/model"), "torch"),
        (format!("models:/{id}"), "onnx"),
    ] {
        let mut v = json!({"name": "lines-htr", "source": source, "run_id": run, "tags": [tag("archaic.format", format)]});
        if source.starts_with("models:/") {
            v["model_id"] = json!(id);
        }
        r.post("model-versions/create", v).await;
    }
    r.post(
        "registered-models/alias",
        json!({"name": "lines-htr", "alias": "inference", "version": "1"}),
    )
    .await;

    let cfg = MlflowCfg::new(url.parse().unwrap());
    is_as_seeded(&Mlflow::new(cfg).unwrap()).await;
}
