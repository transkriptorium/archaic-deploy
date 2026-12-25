//! The figures: what two readings say, what is not known, and that nothing that hangs holds up the rest.
use std::sync::{Arc, Mutex};

use archaic_deploy_agent::Sampler;
use archaic_deploy_agent::nvml::{CardReading, ReadCards};
use archaic_deploy_core::*;
use async_trait::async_trait;

/// One model server on a card and one container that is on none; the processor time grows with each reading.
#[derive(Default)]
struct Two(Mutex<u64>);

#[async_trait]
impl ReadContainers for Two {
    async fn readings(
        &self,
        fleet: Option<&str>,
        pids: bool,
    ) -> Result<Vec<ContainerReading>, HostError> {
        assert_eq!(fleet, Some("fleet-a"));
        let mut n = self.0.lock().unwrap();
        *n += 1;
        let one = |id: &str, own: u64, pid: u32| ContainerReading {
            id: id.into(),
            figures: ContainerFigures {
                name: id.into(),
                ram_mib: Some(512),
                ..Default::default()
            },
            cpu: Some((*n * own, *n * 1_000)),
            pids: pids.then(|| vec![pid]),
        };
        Ok(vec![one("model", 250, 40), one("front", 10, 41)])
    }
}

struct OneCard;

impl ReadCards for OneCard {
    fn cards(&self) -> Result<Vec<CardReading>, HostError> {
        let card = CardFigures {
            name: Some("Card X".into()),
            total_mib: Some(24_000),
            ..Default::default()
        };
        Ok(vec![(card, Some(vec![(40, Some(9_000)), (77, Some(1))]))])
    }
}

struct Broken;

#[async_trait]
impl ReadContainers for Broken {
    async fn readings(&self, _: Option<&str>, _: bool) -> Result<Vec<ContainerReading>, HostError> {
        Err(HostError::Unreachable("no daemon".into()))
    }
}

impl ReadCards for Broken {
    fn cards(&self) -> Result<Vec<CardReading>, HostError> {
        Err(HostError::Other("driver mismatch".into()))
    }
}

#[tokio::test]
async fn two_readings_say_what_each_container_uses() {
    let s = Sampler::new(vec!["/".into()])
        .with_containers(Arc::new(Two::default()), Some("fleet-a".into()))
        .with_cards(Arc::new(OneCard), true);
    assert!(s.latest().is_none());
    s.sample().await;
    let first = s.latest().unwrap().containers.unwrap();
    assert!(
        first.iter().all(|c| c.cpu_percent.is_none()),
        "one reading says no use, and not 0"
    );
    // the running total is there from the first one on
    let total = |own, machine| Some(CpuTotal { own, machine });
    assert_eq!(first[1].cpu_total, total(250, 1_000));
    s.sample().await;
    let f = s.latest().unwrap();
    let all = f.containers.unwrap();
    let of = |n: &str| all.iter().find(|c| c.name == n).unwrap();
    assert_eq!(
        (of("model").cpu_percent, of("model").card_mib),
        (Some(25.0), Some(9_000))
    );
    assert_eq!(
        (of("front").cpu_percent, of("front").card_mib),
        (Some(1.0), Some(0))
    );
    assert_eq!(of("model").cpu_total, total(500, 2_000));
    assert_eq!(f.cards.unwrap()[0].name.as_deref(), Some("Card X"));
    // the machine this test runs on
    assert!(f.ram_total_mib.unwrap() > 0 && f.cpu_cores.unwrap() > 0);
    assert!(f.at > 0 && f.disks[0].total_mib.unwrap() >= f.disks[0].free_mib.unwrap());
}

#[tokio::test]
async fn what_can_not_be_read_is_not_known() {
    let s = Sampler::new(vec!["/nonexistent/no/mount".into()])
        .with_containers(Arc::new(Broken), None)
        .with_cards(Arc::new(Broken), true);
    s.sample().await;
    let f = s.latest().unwrap();
    assert_eq!((f.cards, f.containers), (None, None));
    // a folder that is not there is on no disk, least of all on the first one
    let d = &f.disks[0];
    assert_eq!(
        (d.root.as_str(), d.total_mib, d.free_mib),
        ("/nonexistent/no/mount", None, None)
    );
}

/// The cards this gives, whatever they are.
struct Cards(Vec<CardReading>);

impl ReadCards for Cards {
    fn cards(&self) -> Result<Vec<CardReading>, HostError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn card_memory_is_never_0_when_it_is_not_known() {
    let card = |held| (CardFigures::default(), held);
    let mine = || Some(vec![(40, Some(9_000))]);
    for (why, cards, host_pids, want) in [
        ("known", vec![card(mine())], true, Some(9_000)),
        (
            "nothing runs on it",
            vec![card(Some(vec![]))],
            true,
            Some(0),
        ),
        ("the driver refused the list", vec![card(None)], true, None),
        (
            "one of two cards can't be read",
            vec![card(mine()), card(None)],
            true,
            None,
        ),
        (
            "the numbers are not the machine's",
            vec![card(Some(vec![]))],
            false,
            None,
        ),
        ("there is no card", vec![], true, None),
    ] {
        let s = Sampler::new(vec![])
            .with_containers(Arc::new(Two::default()), Some("fleet-a".into()))
            .with_cards(Arc::new(Cards(cards)), host_pids);
        s.sample().await;
        let f = s.latest().unwrap();
        let model = f
            .containers
            .unwrap()
            .into_iter()
            .find(|c| c.name == "model");
        assert_eq!(model.unwrap().card_mib, want, "{why}");
    }
}

/// A driver that answers once and then hangs.
#[derive(Default)]
struct Hangs(std::sync::atomic::AtomicUsize);

impl ReadCards for Hangs {
    fn cards(&self) -> Result<Vec<CardReading>, HostError> {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
            std::thread::sleep(std::time::Duration::from_secs(8));
        }
        Ok(vec![(CardFigures::default(), Some(vec![]))])
    }
}

#[tokio::test]
async fn a_driver_that_hangs_is_not_known_and_not_asked_again_meanwhile() {
    let driver = Arc::new(Hangs::default());
    let s = Sampler::new(vec!["/".into()]).with_cards(driver.clone(), true);
    s.sample().await;
    assert!(s.latest().unwrap().cards.is_some());
    let t = std::time::Instant::now();
    s.sample().await;
    let f = s.latest().unwrap();
    assert!(t.elapsed().as_secs() < 5, "it ends in time");
    assert_eq!(f.cards, None, "the last answer is not served as today's");
    assert!(
        f.ram_total_mib.is_some() && f.disks[0].free_mib.is_some(),
        "the rest stays"
    );
    s.sample().await;
    assert_eq!(driver.0.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn either_side_may_be_newer() {
    let newer = r#"{"at": 5, "os": "X 1", "fans": 3, "cards": [{"index": 0, "watts": 200}]}"#;
    let f: Figures = serde_json::from_str(newer).unwrap();
    assert_eq!((f.at, f.os.as_deref()), (5, Some("X 1")));
    assert_eq!((f.ram_total_mib, f.containers), (None, None));
    assert_eq!(
        serde_json::from_str::<Figures>("{}").unwrap(),
        Figures::default()
    );
}
