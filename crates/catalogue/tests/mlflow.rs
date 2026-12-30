#[path = "support/mlflow.rs"]
mod support;

use std::time::Duration;

use archaic_deploy_catalogue::{
    Account, Mlflow, MlflowCfg, ModelListing, ModelSource, SourceError,
};
use archaic_deploy_core::{ModelVersion, VersionAsk};
use serde_json::json;
use support::{Fake, LOGGED, RUN, all, exact, file, is_as_seeded, version, weights};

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
    // whoever has an earlier reading knows which figures to keep
    let whole: Vec<_> = l.models.iter().map(|m| (&m.version[..], m.whole)).collect();
    assert_eq!(whole, [("2", true), ("1", false)]);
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
    let rest = all(m.read(&v, &file("model.pt", 9000), 8998).await.unwrap()).await;
    assert_eq!(rest.unwrap(), b"1!");
}

#[tokio::test]
async fn a_file_is_fetched_from_no_other_host() {
    let f = Fake::start().await;
    let other = Fake::start().await;
    f.set(|s| s.redirect_files = Some(format!("{}/x", other.url())));
    let m = mlflow(&f);
    let v = m.resolve("lines-htr", &exact("1")).await.unwrap();
    assert!(m.read(&v, &file("model.pt", 9000), 0).await.is_err());
    assert!(other.asked().is_empty());
}

/// Whoever could once write into the registry has left an address of his own wherever one fits. Nobody calls it: not we, and we don't
/// bring MLflow to it either, by asking for the files of a run that lie there.
#[tokio::test]
async fn an_address_that_a_stranger_wrote_is_never_called() {
    let f = Fake::start().await;
    let theirs = Fake::start().await;
    let at = theirs.url();
    f.set(|s| {
        let sources = [
            format!("{at}/x"),
            format!("{at}/a/model"),
            format!("runs:/{RUN}/model"),
            format!("models:/{LOGGED}"),
        ];
        let made = (1..).zip(sources).map(|(n, source)| {
            let mut v = version(&n.to_string(), &source, RUN);
            v["run_link"] = json!(format!("{at}/run"));
            v["description"] = json!(format!("see {at}/more"));
            v["tags"] = json!([{"key": "archaic.data", "value": format!("{at}/data")}]);
            v
        });
        s.versions = made.collect();
        s.artifact_uri = format!("{at}/a");
        s.logged_uri = format!("{at}/m");
    });
    let m = mlflow(&f);
    let all = listed(&f).await;
    assert_eq!(all.len(), 4);
    for v in &all {
        assert_eq!(v.facts.size_bytes, None);
        let r = m.files(v).await;
        assert!(
            matches!(r, Err(SourceError::Unusable(_))),
            "{}: {r:?}",
            v.version
        );
        assert!(m.read(v, &file("model.pt", 1), 0).await.is_err());
    }
    assert!(theirs.asked().is_empty(), "{:?}", theirs.asked());
    let asked = f.asked().join("\n");
    assert!(!asked.contains("artifact"), "{asked}");
}

/// Which places are ours: MLflow's own store, its own address, and what the settings name.
#[tokio::test]
async fn files_are_asked_for_only_in_our_own_stores() {
    let f = Fake::start().await;
    let own = f.url();
    let mut c = cfg(&f);
    c.stores = vec!["s3://ours/models/".into()];
    for (uri, ours) in [
        ("mlflow-artifacts:/0/a".to_owned(), true),
        (
            format!("{own}/api/2.0/mlflow-artifacts/artifacts/0/a"),
            true,
        ),
        ("s3://ours/models".into(), true),
        ("s3://ours/models/7/a".into(), true),
        ("s3://ours/models-of-another/7".into(), false),
        ("s3://ours/models/../theirs".into(), false),
        ("s3://theirs/7".into(), false),
        ("mlflow-artifacts://probe.example/0".into(), false),
        ("http://probe.example/x".into(), false),
        ("ftp://probe.example/x".into(), false),
        ("/etc".into(), false),
        ("file:///etc".into(), false),
        (String::new(), false),
    ] {
        f.set(|s| {
            s.versions = vec![version("1", &format!("runs:/{RUN}/model"), RUN)];
            s.artifact_uri = uri.clone();
        });
        // a reader of its own for each, as it keeps what it has seen
        let m = Mlflow::new(c.clone()).unwrap();
        let before = f.asked().len();
        let size = m.list().await.unwrap().models[0].facts.size_bytes;
        assert_eq!(size.is_some(), ours, "{uri}");
        let asked = f.asked()[before..].join("\n");
        assert_eq!(asked.contains("artifacts/list"), ours, "{uri}: {asked}");
    }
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

#[tokio::test]
async fn an_answer_that_is_no_object_is_an_error_and_no_panic() {
    for raw in [
        "[]",
        "\"x\"",
        "7",
        "null",
        "{",
        "",
        "[[1]]",
        r#"{"model_versions": 3}"#,
    ] {
        let f = Fake::start().await;
        f.set(|s| s.raw = Some(raw.into()));
        let m = mlflow(&f);
        let l = m.list().await;
        assert!(matches!(l, Err(SourceError::Other(_))), "{raw}: {l:?}");
        assert!(m.resolve("lines-htr", &exact("1")).await.is_err(), "{raw}");
    }
}

#[tokio::test]
async fn an_odd_entry_is_a_problem_and_the_others_stay() {
    let f = Fake::start().await;
    f.set(|s| {
        // these say the same in another way
        s.versions[1]["creation_timestamp"] = json!("1798047334031");
        let mut no_run = version("3", &format!("models:/{LOGGED}"), "");
        no_run["run_id"] = json!(null);
        no_run["tags"] = json!(null);
        // and these say nothing that can be read
        let mut no_name = version("4", "x", "");
        no_name["name"] = json!({"a": 1});
        s.versions.extend([no_run, no_name, json!(7), json!("x")]);
        s.models.push(json!([1]));
        s.models[1]["description"] = json!(null);
        s.metrics = json!([{"key": null, "value": 1.0}, 7, {"key": "val_cer", "value": 0.05}]);
    });
    let l = mlflow(&f).list().await.unwrap();
    let v: Vec<_> = l.models.iter().map(|m| m.version.as_str()).collect();
    assert_eq!(v, ["3", "2", "1"], "{:?}", l.problems);
    assert_eq!(l.models[2].created, Some(1_798_047_334));
    assert_eq!(l.models[2].measures.len(), 1);
    assert_eq!(l.problems.len(), 4, "{:?}", l.problems);
}

#[tokio::test]
async fn a_file_that_is_not_as_listed_is_an_error() {
    let f = Fake::start().await;
    let m = mlflow(&f);
    let v = m.resolve("lines-htr", &exact("1")).await.unwrap();
    let key = format!("{RUN}/model/model.pt");
    let read = async |from: u64| match m.read(&v, &file("model.pt", 9000), from).await {
        Ok(s) => all(s).await.map(|b| b.len()),
        Err(e) => Err(e),
    };
    assert_eq!(read(10).await.unwrap(), 8990);
    // grown, shrunk, gone to nothing, since it was listed
    for len in [9001, 8999, 20, 0] {
        for ranges in [true, false] {
            f.set(|s| {
                s.no_ranges = !ranges;
                s.files.insert(key.clone(), vec![b'1'; len]);
            });
            for from in [0, 10] {
                if len >= from as usize {
                    assert!(read(from).await.is_err(), "{len} from {from}, {ranges}");
                }
            }
        }
    }
    f.set(|s| {
        s.no_ranges = false;
        s.files.insert(key.clone(), weights(b'1'));
    });
    // the wrong part of the right file
    for range in [
        "bytes 11-8999/9000",
        "bytes 10-8999/9001",
        "bytes 0-8989/9000",
        "nonsense",
    ] {
        f.set(|s| s.wrong_range = Some(range.into()));
        assert!(read(10).await.is_err(), "{range}");
    }
    f.set(|s| s.wrong_range = Some("bytes 10-8999/*".into()));
    assert_eq!(read(10).await.unwrap(), 8990);
    assert!(read(9001).await.is_err());
}

#[tokio::test]
async fn a_version_is_looked_at_once_and_its_names_each_time() {
    let f = Fake::start().await;
    let m = mlflow(&f);
    m.list().await.unwrap();
    let first = f.asked().len();
    f.set(|s| {
        s.models[1]["aliases"] = json!([{"alias": "inference", "version": "2"}]);
        s.versions[0]["tags"] = json!([{"key": "archaic.format", "value": "safetensors"}]);
    });
    let l = m.list().await.unwrap();
    // the two lists and nothing else
    assert_eq!(f.asked().len() - first, 2);
    assert_eq!(l.models[0].aliases, ["inference"]);
    assert_eq!(
        l.models[0].facts.format.as_ref().unwrap().value,
        "safetensors"
    );
    assert_eq!(l.models[0].facts.size_bytes, Some(9002));
    assert_eq!(l.models[0].measures.len(), 1);
    // one that could not be read is asked again
    let g = Fake::start().await;
    g.set(|s| s.sick = vec![RUN.into()]);
    let m = mlflow(&g);
    assert_eq!(m.list().await.unwrap().problems.len(), 2);
    g.set(|s| s.sick.clear());
    let l = m.list().await.unwrap();
    assert!(l.problems.is_empty(), "{:?}", l.problems);
    assert!(l.models.iter().all(|m| m.facts.size_bytes == Some(9002)));
}

#[tokio::test]
async fn a_reading_that_runs_out_of_time_keeps_what_it_has_and_goes_on_next_time() {
    let f = Fake::start().await;
    f.set(|s| {
        s.versions = (1..=100)
            .map(|n| version(&n.to_string(), &format!("runs:/{RUN}/model"), RUN))
            .collect();
        s.slow_runs = Duration::from_millis(50);
    });
    let mut c = cfg(&f);
    c.timeout = Duration::from_millis(300);
    let m = Mlflow::new(c).unwrap();
    let mut known = 0;
    for _ in 0..400 {
        // on a busy machine not even the list may come in time
        let Ok(l) = m.list().await else { continue };
        assert_eq!(l.models.len(), 100, "every version is listed each time");
        let now = l
            .models
            .iter()
            .filter(|m| m.facts.size_bytes.is_some())
            .count();
        if now == 100 {
            assert!(l.problems.is_empty(), "{:?}", l.problems);
            assert!(known > 0, "it took more than one time");
            return;
        }
        assert!(now >= known, "{now} after {known}");
        let whole = |m: &ModelVersion| m.whole == m.facts.size_bytes.is_some();
        assert!(l.models.iter().all(whole));
        assert!(
            l.problems[0].why.contains("lines-htr "),
            "it names some: {:?}",
            l.problems
        );
        assert_eq!(l.problems.len(), 1, "{:?}", l.problems);
        assert!(
            l.problems[0].why.contains(&format!("{} ", 100 - now)),
            "{:?}",
            l.problems
        );
        known = now;
    }
    panic!("never done");
}

#[tokio::test]
async fn the_files_of_another_run_are_not_this_versions() {
    let f = Fake::start().await;
    let other = "0123456789abcdef0123456789abcdef";
    f.set(|s| {
        s.files.insert(format!("{other}/model/x"), b"x".to_vec());
        s.versions = vec![
            version("1", &format!("runs:/{other}/model"), RUN),
            // nor may one that names no run of its own claim any
            version("2", &format!("runs:/{RUN}/model"), ""),
        ];
    });
    let m = mlflow(&f);
    let l = m.list().await.unwrap();
    assert!(matches!(
        m.files(&l.models[1]).await,
        Err(SourceError::Unusable(_))
    ));
    assert!(matches!(
        m.files(&l.models[0]).await,
        Err(SourceError::Unusable(_))
    ));
    assert!(!f.asked().iter().any(|a| a.contains(other)));
}

#[tokio::test]
async fn a_version_that_is_not_ready_is_marked_and_latest_passes_it_over() {
    let f = Fake::start().await;
    f.set(|s| s.versions[0]["status"] = json!("PENDING_REGISTRATION"));
    let m = mlflow(&f);
    let l = m.list().await.unwrap();
    let ready: Vec<_> = l
        .models
        .iter()
        .map(|m| (m.version.as_str(), m.ready))
        .collect();
    assert_eq!(ready, [("2", false), ("1", true)]);
    let latest = m
        .resolve("lines-htr", &VersionAsk::Alias("latest".into()))
        .await;
    assert_eq!(latest.unwrap().version, "1");
    // its files may still be arriving: looked at again until it is ready
    f.set(|s| {
        s.versions[0]["status"] = json!("READY");
        s.files.insert(format!("{LOGGED}/more"), vec![0; 98]);
    });
    let l = m.list().await.unwrap();
    assert_eq!(
        (l.models[0].ready, l.models[0].facts.size_bytes),
        (true, Some(9100))
    );
}

#[tokio::test]
async fn a_size_nobody_knew_is_asked_for_again() {
    let f = Fake::start().await;
    let file = f.taken(&format!("{LOGGED}/model.pt"));
    let more = f.taken(&format!("{LOGGED}/sub/config.json"));
    let m = mlflow(&f);
    let l = m.list().await.unwrap();
    assert_eq!(l.models[0].facts.size_bytes, None);
    f.set(|s| {
        s.files.insert(format!("{LOGGED}/model.pt"), file);
        s.files.insert(format!("{LOGGED}/sub/config.json"), more);
    });
    let l = m.list().await.unwrap();
    assert_eq!(l.models[0].facts.size_bytes, Some(9002));
}

#[tokio::test]
async fn a_version_made_anew_is_another_one() {
    let f = Fake::start().await;
    let m = mlflow(&f);
    m.list().await.unwrap();
    // deleted and registered again from the same run, whose measures and files have changed
    f.set(|s| {
        s.versions[1]["creation_timestamp"] = json!(1798047999000u64);
        s.metrics = json!([{"key": "val_cer", "value": 0.01}]);
        s.files.insert(format!("{RUN}/model/more"), vec![0; 98]);
    });
    let l = m.list().await.unwrap();
    assert_eq!(l.models[1].version, "1");
    assert_eq!(l.models[1].measures[0].value, 0.01);
    assert_eq!(l.models[1].facts.size_bytes, Some(9100));
}

/// Each of the slow ones costs its whole time, and there are more of them than the time allows.
#[tokio::test]
async fn versions_that_fail_do_not_keep_the_others_from_being_looked_at() {
    let f = Fake::start().await;
    f.set(|s| {
        s.versions = (1..=60)
            .map(|n| {
                let run = if n > 30 {
                    "0".repeat(32)
                } else {
                    RUN.to_string()
                };
                version(&n.to_string(), &format!("runs:/{run}/model"), &run)
            })
            .collect();
        // the newest come first, and for these there is never an answer: they fill every place until the time is over
        s.versions.reverse();
        s.silent = vec!["0".repeat(32)];
    });
    let mut c = cfg(&f);
    c.timeout = Duration::from_millis(500);
    let m = Mlflow::new(c).unwrap();
    // asked in the old order, the silent ones would come first for ever. How many rounds it takes depends on how fast this machine
    // is, and a round in which not even the list came in time does not count
    let looked = |l: &ModelListing| {
        let of = l.models.iter().filter(|m| m.facts.size_bytes.is_some());
        of.count()
    };
    for _ in 0..200 {
        if m.list().await.is_ok_and(|l| looked(&l) == 30) {
            return;
        }
    }
    panic!("the good ones were never all looked at");
}

#[tokio::test]
async fn a_long_list_with_long_descriptions_is_read() {
    let f = Fake::start().await;
    f.set(|s| {
        s.versions = vec![];
        s.models = (0..1500)
            .map(|n| json!({"name": format!("m{n}"), "description": "x".repeat(8000)}))
            .collect();
    });
    let l = mlflow(&f).list().await.unwrap();
    assert!(l.problems.is_empty(), "{:?}", l.problems);
}

/// Its files are in a store that MLflow only names: no later reading will know more.
#[tokio::test]
async fn files_outside_of_mlflow_are_not_asked_about_again() {
    let f = Fake::start().await;
    f.set(|s| s.versions = vec![version("1", "s3://bucket.example/m", RUN)]);
    let m = mlflow(&f);
    let l = m.list().await.unwrap();
    assert_eq!(l.models[0].facts.size_bytes, None);
    assert_eq!(l.models[0].measures.len(), 1);
    let before = f.asked().len();
    let l = m.list().await.unwrap();
    // the two lists
    assert_eq!(f.asked().len() - before, 2);
    assert_eq!(l.models[0].measures.len(), 1);
}

/// A page of something in between, while MLflow is being updated.
#[tokio::test]
async fn a_404_that_is_not_mlflows_own_makes_no_model_gone() {
    let f = Fake::start().await;
    let m = mlflow(&f);
    let e = m.resolve("lines-htr", &exact("77")).await.unwrap_err();
    assert!(matches!(e, SourceError::NotThere(_)), "{e:?}");
    f.set(|s| (s.raw, s.raw_status) = (Some("<html>no such page</html>".into()), 404));
    let e = m.resolve("lines-htr", &exact("1")).await.unwrap_err();
    assert!(matches!(e, SourceError::Other(_)), "{e:?}");
    assert!(m.list().await.is_err());
}

#[tokio::test]
async fn a_bare_architecture_or_task_tag_is_read_behind_the_prefixed_one() {
    let f = Fake::start().await;
    let own = format!("mlflow-artifacts:/0/{RUN}/artifacts/model");
    let tagged = |v: &str, tags: serde_json::Value| {
        let mut x = version(v, &own, RUN);
        x["tags"] = tags;
        x
    };
    f.set(|s| {
        s.models = vec![json!({"name": "lines-htr", "creation_timestamp": 1})];
        s.versions = vec![
            // bare, in any case of the key
            tagged("1", json!([{"key": "Architecture", "value": "mlp"}, {"key": "task", "value": "hyphenation"}])),
            // the prefixed one wins
            tagged("2", json!([{"key": "architecture", "value": "gnn"}, {"key": "archaic.architecture", "value": "mlp"}])),
            tagged("3", json!([])),
            // no other bare key counts
            tagged("4", json!([{"key": "format", "value": "torch"}, {"key": "licence", "value": "MIT"}])),
        ];
    });
    let l = listed(&f).await;
    let of = |v: &str| l.iter().find(|m| m.version == v).unwrap().facts.clone();
    let say = |f: &Option<archaic_deploy_core::Fact>| f.as_ref().map(|f| f.value.clone());
    assert_eq!(say(&of("1").architecture).as_deref(), Some("mlp"));
    assert_eq!(say(&of("1").task).as_deref(), Some("hyphenation"));
    assert_eq!(say(&of("2").architecture).as_deref(), Some("mlp"));
    assert!(of("3").architecture.is_none() && of("3").task.is_none());
    assert!(of("4").format.is_none() && of("4").licence.is_none());
}

#[tokio::test]
async fn a_version_that_names_the_path_of_its_logged_model_is_read_as_that_model() {
    let f = Fake::start().await;
    let at = |rest: &str| format!("s3://bucket.example/0/models/{LOGGED}/artifacts{rest}");
    f.set(|s| {
        s.versions = vec![
            version("1", &at(""), RUN),
            version("2", &at("/"), RUN),
            // not a logged model's path
            version(
                "3",
                &format!("s3://bucket.example/0/modelz/{LOGGED}/artifacts"),
                RUN,
            ),
            version("4", &format!("s3://bucket.example/0/models/{LOGGED}"), RUN),
            version("5", "s3://bucket.example/0/models/m-../../x/artifacts", RUN),
            version(
                "6",
                &format!("s3://bucket.example/0/../models/{LOGGED}/artifacts"),
                RUN,
            ),
        ];
    });
    let m = mlflow(&f);
    for v in listed(&f).await {
        let r = m.files(&v).await;
        match v.version.as_str() {
            "1" | "2" => assert_eq!(r.unwrap().len(), 2, "{}", v.version),
            _ => match r {
                Err(SourceError::Unusable(w)) => {
                    assert!(w.contains("neither"), "{}: {w}", v.version)
                }
                r => panic!("{}: {r:?}", v.version),
            },
        }
    }
    // its files are asked of MLflow by the id, and the address is never called
    assert!(!f.asked().iter().any(|a| a.contains("bucket.example")));
    // and where MLflow says the model lies is still one of our places
    f.set(|s| s.logged_uri = format!("s3://elsewhere.example/0/models/{LOGGED}/artifacts"));
    let v = listed(&f)
        .await
        .into_iter()
        .find(|v| v.version == "1")
        .unwrap();
    match mlflow(&f).files(&v).await {
        Err(SourceError::Unusable(w)) => assert!(w.contains("outside"), "{w}"),
        r => panic!("{r:?}"),
    }
}

#[tokio::test]
async fn an_empty_file_has_no_size_in_the_list_and_is_listed_with_none() {
    let f = Fake::start().await;
    // MLflow leaves a size of zero out: a logged model's code has such files (`__init__.py`)
    f.set(|s| {
        s.files
            .insert(format!("{LOGGED}/code/pkg/__init__.py"), vec![]);
    });
    let v = listed(&f)
        .await
        .into_iter()
        .find(|v| v.version == "2")
        .unwrap();
    let files = mlflow(&f).files(&v).await.unwrap();
    let empty = files
        .iter()
        .find(|x| x.path.ends_with("__init__.py"))
        .unwrap();
    assert_eq!(empty.size, 0);
    assert_eq!(files.len(), 3);
}
