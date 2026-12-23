#[path = "support/mlflow.rs"]
mod support;

use std::time::Duration;

use archaic_deploy_catalogue::{Account, Mlflow, MlflowCfg, ModelSource, SourceError};
use archaic_deploy_core::{ModelVersion, VersionAsk};
use serde_json::json;
use support::{Fake, LOGGED, RUN, all, exact, is_as_seeded, version, weights};

fn cfg(f: &Fake) -> MlflowCfg {
    MlflowCfg {
        plain_http: true,
        ..MlflowCfg::new(f.url().parse().unwrap())
    }
}

fn mlflow(f: &Fake) -> Mlflow {
    Mlflow::new(cfg(f)).unwrap()
}

async fn listed(f: &Fake) -> Vec<ModelVersion> {
    mlflow(f).list().await.unwrap().models
}

#[tokio::test]
async fn the_seeded_models() {
    let f = Fake::start().await;
    is_as_seeded(&mlflow(&f)).await;
    assert!(
        f.asked().iter().all(|a| a.starts_with("GET ")),
        "reading only"
    );
}

#[tokio::test]
async fn all_pages() {
    let f = Fake::start().await;
    f.set(|s| s.page = 1);
    is_as_seeded(&mlflow(&f)).await;
}

#[tokio::test]
async fn pages_without_end_do_end() {
    let f = Fake::start().await;
    f.set(|s| {
        s.page = 1;
        s.models = (0..5000)
            .map(|n| json!({"name": format!("m{n}")}))
            .collect();
    });
    let e = mlflow(&f).list().await.unwrap_err();
    assert!(e.to_string().contains("pages"), "{e}");
}

#[tokio::test]
async fn a_version_without_a_run_is_listed_and_its_files_refused() {
    let f = Fake::start().await;
    let elsewhere = "s3://bucket.example/some/where";
    f.set(|s| s.versions = vec![version("1", elsewhere, "")]);
    let l = listed(&f).await;
    assert!(l[0].measures.is_empty() && l[0].facts.size_bytes.is_none());
    let m = mlflow(&f);
    match m.files(&l[0]).await {
        Err(SourceError::Unusable(w)) => assert!(w.contains("run"), "{w}"),
        r => panic!("{r:?}"),
    }
    // the address is never called, nor sent back to MLflow
    assert!(!f.asked().iter().any(|a| a.contains("bucket.example")));
}

#[tokio::test]
async fn files_are_only_those_of_the_versions_own_run() {
    let f = Fake::start().await;
    let own = |rest: &str| format!("mlflow-artifacts:/0/{RUN}/artifacts{rest}");
    f.set(|s| {
        s.versions = vec![
            version("1", &own("/model"), RUN),
            version("2", &own("-of-another/model"), RUN),
            version("3", &own("/../../other"), RUN),
            version("4", "models:/m-../../runs", RUN),
            version("5", &format!("runs:/{RUN}/../x"), RUN),
        ];
    });
    let m = mlflow(&f);
    for v in listed(&f).await {
        let r = m.files(&v).await;
        match v.version.as_str() {
            "1" => assert_eq!(r.unwrap().len(), 2),
            // refused by its address, before anything is asked for by it
            _ => match r {
                Err(SourceError::Unusable(w)) => {
                    assert!(w.contains("neither"), "{}: {w}", v.version)
                }
                r => panic!("{}: {r:?}", v.version),
            },
        }
    }
    let asked = f.asked().join("\n");
    assert!(
        !asked.contains("..") && !asked.contains("of-another"),
        "{asked}"
    );
}

#[tokio::test]
async fn a_run_that_is_gone_or_sick_hides_no_model() {
    let f = Fake::start().await;
    f.set(|s| {
        s.versions = vec![
            version("1", &format!("runs:/{RUN}/model"), RUN),
            version(
                "2",
                &format!("models:/{LOGGED}"),
                "0123456789abcdef0123456789abcdef",
            ),
        ];
        s.sick = vec![RUN.into()];
    });
    let l = mlflow(&f).list().await.unwrap();
    assert_eq!(l.models.len(), 2);
    assert_eq!(l.problems.len(), 1, "{:?}", l.problems);
    assert_eq!(l.problems[0].what, "lines-htr 1");
}

#[tokio::test]
async fn a_server_that_ignores_ranges_is_read_from_the_right_place() {
    let f = Fake::start().await;
    f.set(|s| s.no_ranges = true);
    let m = mlflow(&f);
    let v = m.resolve("lines-htr", &exact("1")).await.unwrap();
    f.set(|s| {
        let mut w = weights(b'1');
        w[8999] = b'!';
        s.files.insert(format!("{RUN}/model/model.pt"), w);
    });
    let rest = all(m.read(&v, "model.pt", 8998).await.unwrap()).await;
    assert_eq!(rest.unwrap(), b"1!");
}

#[tokio::test]
async fn a_file_is_fetched_from_no_other_host() {
    let f = Fake::start().await;
    let other = Fake::start().await;
    f.set(|s| s.redirect_files = Some(format!("{}/x", other.url())));
    let m = mlflow(&f);
    let v = m.resolve("lines-htr", &exact("1")).await.unwrap();
    assert!(m.read(&v, "model.pt", 0).await.is_err());
    assert!(other.asked().is_empty());
}

#[tokio::test]
async fn text_from_outside_is_cleaned_and_odd_names_are_left_out() {
    let f = Fake::start().await;
    f.set(|s| {
        s.versions = vec![version("1", &format!("models:/{LOGGED}"), RUN)];
        s.versions[0]["tags"] = json!([{"key": "archaic.data", "value": "min\u{202e}utes\n"}, {"key": "archaic.licence", "value": "\u{200b}"}]);
        s.models.push(json!({"name": "a\u{202e}b"}));
        let mut odd = version("1", "x", "");
        odd["name"] = json!("a\u{202e}b");
        s.versions.push(odd);
        s.metrics = json!([{"key": "a\u{202e}", "value": 1.5}, {"key": "b", "value": "NaN"}, {"key": "c", "value": "Infinity"}]);
    });
    let l = mlflow(&f).list().await.unwrap();
    assert_eq!(l.models.len(), 1);
    let m = &l.models[0];
    assert_eq!(m.facts.data.as_ref().unwrap().value, "minutes");
    // nothing is left of the version's, so the model's holds
    assert_eq!(m.facts.licence.as_ref().unwrap().value, "Apache-2.0");
    assert_eq!(m.measures.len(), 1);
    assert_eq!(m.measures[0].name, "a");
    assert_eq!(l.problems.len(), 1);
    assert!(!format!("{:?}", l.problems).contains("202e"));
}

#[tokio::test]
async fn a_version_that_is_not_ready_is_not_given() {
    let f = Fake::start().await;
    f.set(|s| s.versions[1]["status"] = json!("PENDING_REGISTRATION"));
    let r = mlflow(&f).resolve("lines-htr", &exact("1")).await;
    assert!(matches!(r, Err(SourceError::Unusable(_))), "{r:?}");
}

#[tokio::test]
async fn a_name_cannot_reach_into_the_question() {
    let f = Fake::start().await;
    let m = mlflow(&f);
    let r = m
        .resolve("x' OR name='lines-htr", &VersionAsk::Alias("latest".into()))
        .await;
    assert!(matches!(r, Err(SourceError::NotThere(_))), "{r:?}");
    assert!(f.asked().is_empty());
}

#[tokio::test]
async fn the_account_is_sent_and_never_said() {
    let f = Fake::start().await;
    f.set(|s| s.basic = Some(("reader".into(), "s3cret-word".into())));
    let mut c = cfg(&f);
    let r = Mlflow::new(c.clone()).unwrap().list().await;
    assert_eq!(r.unwrap_err(), SourceError::Refused);
    c.account = Some(Account::new("reader", "wrong-word"));
    let e = Mlflow::new(c.clone()).unwrap().list().await.unwrap_err();
    assert!(!format!("{e} {e:?} {c:?}").contains("wrong-word"));
    c.account = Some(Account::new("reader", "s3cret-word"));
    is_as_seeded(&Mlflow::new(c.clone()).unwrap()).await;
    // not over an open line, unless the settings say so
    c.plain_http = false;
    assert!(matches!(Mlflow::new(c), Err(SourceError::Settings(_))));
}

#[tokio::test]
async fn a_silent_or_missing_server_is_an_error_in_time() {
    let f = Fake::start().await;
    f.set(|s| s.hang = true);
    let mut c = cfg(&f);
    c.timeout = Duration::from_millis(300);
    assert_eq!(
        Mlflow::new(c.clone()).unwrap().list().await.unwrap_err(),
        SourceError::Silent
    );
    let r = Mlflow::new(c)
        .unwrap()
        .resolve("lines-htr", &exact("1"))
        .await;
    assert_eq!(r.unwrap_err(), SourceError::Silent);
    let gone = MlflowCfg {
        plain_http: true,
        ..MlflowCfg::new("http://127.0.0.1:9".parse().unwrap())
    };
    let e = Mlflow::new(gone).unwrap().list().await.unwrap_err();
    assert!(matches!(e, SourceError::Other(_)), "{e:?}");
}
