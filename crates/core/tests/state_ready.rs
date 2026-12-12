use archaic_deploy_core::*;

fn run(from: State, evs: &[Event]) -> State {
    evs.iter().fold(from, |s, e| transition(s, e).unwrap())
}

#[test]
fn ready_walks_the_happy_path() {
    use Event::*;
    assert_eq!(
        run(State::Pending, &[ContainerStarted, HealthUp, BecameReady]),
        State::Ready
    );
}

#[test]
fn health_drop_returns_to_loading() {
    assert_eq!(run(State::Ready, &[Event::HealthDown]), State::Loading);
}

#[test]
fn stopped_restart_goes_pending() {
    assert_eq!(
        run(State::Ready, &[Event::StopRequested, Event::Restart]),
        State::Pending
    );
}

#[test]
fn failures_are_terminal_until_restart() {
    for ev in [
        Event::Mismatch("x".into()),
        Event::StartTimeout,
        Event::ContainerGone("x".into()),
    ] {
        assert_eq!(transition(State::Loading, &ev).unwrap(), State::Failed);
    }
    assert_eq!(
        transition(State::Pending, &Event::FitRefused("x".into())).unwrap(),
        State::Failed
    );
    assert_eq!(run(State::Failed, &[Event::Restart]), State::Pending);
}

#[test]
fn bad_transition_is_an_error() {
    let e = transition(State::Stopped, &Event::HealthUp).unwrap_err();
    assert_eq!(e.from, State::Stopped);
    assert!(transition(State::Stopped, &Event::StopRequested).is_err());
}

fn vllm(model: &str, len: u32) -> Expect {
    Expect {
        kind: ServiceKind::Vllm,
        model: Some(ModelId::try_new(model).unwrap()),
        min_context: Some(MaxModelLen::try_new(len).unwrap()),
    }
}

fn up(models: Option<Vec<(&str, Option<u32>)>>) -> Observed {
    Observed {
        health: Some(HealthReport {
            ok: true,
            model: None,
        }),
        models: models.map(|m| {
            m.into_iter()
                .map(|(id, l)| ModelEntry {
                    id: id.into(),
                    max_model_len: l,
                })
                .collect()
        }),
    }
}

#[test]
fn vllm_wrong_model_is_mismatch_naming_both() {
    let Readiness::Mismatch(m) = evaluate(&vllm("a/a", 1000), &up(Some(vec![("b/b", Some(1000))])))
    else {
        panic!("mismatch")
    };
    assert!(m.contains("a/a") && m.contains("b/b"), "{m}");
}

#[test]
fn vllm_short_context_is_mismatch() {
    let r = evaluate(&vllm("a/a", 8000), &up(Some(vec![("a/a", Some(4096))])));
    assert!(matches!(r, Readiness::Mismatch(m) if m.contains("4096") && m.contains("8000")));
}

#[test]
fn vllm_empty_model_list_is_loading() {
    assert_eq!(
        evaluate(&vllm("a/a", 1000), &up(Some(vec![]))),
        Readiness::Loading
    );
    assert_eq!(evaluate(&vllm("a/a", 1000), &up(None)), Readiness::Loading);
}

#[test]
fn vllm_ok_is_ready() {
    assert_eq!(
        evaluate(&vllm("a/a", 1000), &up(Some(vec![("a/a", Some(1000))]))),
        Readiness::Ready
    );
    assert_eq!(
        evaluate(&vllm("a/a", 1000), &up(Some(vec![("a/a", None)]))),
        Readiness::Ready
    );
}

#[test]
fn pero_health_ok_is_ready() {
    let e = Expect {
        kind: ServiceKind::Pero,
        model: None,
        min_context: None,
    };
    assert_eq!(evaluate(&e, &up(None)), Readiness::Ready);
}

#[test]
fn service_model_report_mismatch() {
    let e = Expect {
        kind: ServiceKind::Layout,
        model: Some(ModelId::try_new("a/a").unwrap()),
        min_context: None,
    };
    let seen = Observed {
        health: Some(HealthReport {
            ok: true,
            model: Some("b/b".into()),
        }),
        models: None,
    };
    assert!(matches!(evaluate(&e, &seen), Readiness::Mismatch(_)));
}

#[test]
fn no_health_is_down() {
    assert_eq!(
        evaluate(&vllm("a/a", 1), &Observed::default()),
        Readiness::Down
    );
    let sick = Observed {
        health: Some(HealthReport {
            ok: false,
            model: None,
        }),
        models: None,
    };
    assert_eq!(evaluate(&vllm("a/a", 1), &sick), Readiness::Down);
}

#[test]
fn expect_of_reads_the_deployment() {
    let f = DeploymentsFile::from_yaml(include_str!("../../../examples/deployments.yaml")).unwrap();
    let e = Expect::of(&f.deployments[0]);
    assert_eq!(e.kind, ServiceKind::Vllm);
    assert!(e.model.is_some() && e.min_context.is_some());
}
