#[path = "support/mlflow.rs"]
#[allow(dead_code)]
mod support;

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use archaic_deploy_catalogue::{
    Missing, Mlflow, MlflowCfg, ModelSource, NodeError, NodeWeights, Pinned, Put, SendError, Store,
    StoreError, send,
};
use archaic_deploy_core::{ModelFile, ModelVersion};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream;
use std::collections::BTreeSet;
use support::{Fake, LOGGED};

const NOW: u64 = 1_798_000_000;

/// A node's store, as the tunnel would offer it, with ways to break it.
struct Node {
    dir: PathBuf,
    s: Store,
    /// The bytes that arrived, as (path, offset, length).
    got: Mutex<Vec<(String, u64, usize)>>,
    /// Refuse every part after this many have arrived.
    break_after: AtomicU64,
    /// Say that none of a file is there, whatever the store has.
    forgets: AtomicU64,
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn node(test: &str) -> Node {
    let dir = std::env::temp_dir().join(format!("archaic-send-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let s = Store::new(&dir, 0, None, Box::new(|| Some(1 << 30))).unwrap();
    Node {
        dir,
        s,
        got: Mutex::default(),
        break_after: AtomicU64::new(u64::MAX),
        forgets: AtomicU64::new(0),
    }
}

fn is(e: StoreError) -> NodeError {
    match e {
        StoreError::GoOnAt(n) => NodeError::GoOnAt(n),
        StoreError::Wrong(w) => NodeError::Wrong(w),
        e => NodeError::Other(e.to_string()),
    }
}

#[async_trait]
impl NodeWeights for Node {
    async fn announce(&self, digest: &str, files: &[ModelFile]) -> Result<Vec<Missing>, NodeError> {
        let wanted = BTreeSet::new();
        let mut m = self
            .s
            .begin(digest, files, &wanted, NOW)
            .await
            .map_err(is)?;
        if self.forgets.load(SeqCst) > 0 {
            m.iter_mut().for_each(|m| m.have = 0);
        }
        Ok(m)
    }
    async fn part(
        &self,
        digest: &str,
        path: &str,
        offset: u64,
        bytes: Bytes,
    ) -> Result<Put, NodeError> {
        let n = self.got.lock().unwrap().len() as u64;
        if n >= self.break_after.load(SeqCst) {
            return Err(NodeError::Other("the tunnel broke".into()));
        }
        self.got
            .lock()
            .unwrap()
            .push((path.into(), offset, bytes.len()));
        let body = stream::iter([Ok::<_, String>(bytes)]);
        self.s
            .put(digest, path, offset, body, NOW)
            .await
            .map_err(is)
    }
}

async fn rig() -> (Fake, Mlflow, ModelVersion, Vec<ModelFile>) {
    let f = Fake::start().await;
    f.set(|s| {
        // what a logged model also holds, and no service takes
        s.files.insert(
            format!("{LOGGED}/python_model.pkl"),
            b"pickled code".to_vec(),
        );
        s.files
            .insert(format!("{LOGGED}/conda.yaml"), b"env".to_vec());
    });
    let m = Mlflow::new(MlflowCfg {
        plain_http: true,
        ..MlflowCfg::new(f.url().parse().unwrap())
    })
    .unwrap();
    let v = m
        .list()
        .await
        .unwrap()
        .models
        .into_iter()
        .find(|v| v.version == "2")
        .unwrap();
    let all = m.files(&v).await.unwrap();
    let taken = all
        .into_iter()
        .filter(|f| f.path == "model.pt" || f.path == "sub/config.json")
        .collect::<Vec<_>>();
    assert_eq!(taken.len(), 2);
    (f, m, v, taken)
}

#[tokio::test]
async fn the_files_a_service_takes_arrive_whole_and_nothing_else() {
    let (_f, m, v, taken) = rig().await;
    let n = node("whole");
    let pinned = Pinned::read(&m, &v, &taken, None).await.unwrap();
    send(&m, &v, &pinned, &n).await.unwrap();
    let at = n.s.whole(&pinned.digest).expect("the model is whole");
    assert_eq!(
        std::fs::read(at.join("model.pt")).unwrap(),
        support::weights(b'2')
    );
    assert_eq!(std::fs::read(at.join("sub/config.json")).unwrap(), b"{}");
    assert!(!at.join("python_model.pkl").exists() && !at.join("conda.yaml").exists());
    // the node was asked nothing again for a model that is there
    let before = n.got.lock().unwrap().len();
    send(&m, &v, &pinned, &n).await.unwrap();
    assert_eq!(n.got.lock().unwrap().len(), before);
}

#[tokio::test]
async fn kept_sums_are_not_read_again() {
    let (f, m, v, taken) = rig().await;
    let pinned = Pinned::read(&m, &v, &taken, None).await.unwrap();
    let asked = f.asked().len();
    let again = Pinned::read(&m, &v, &taken, Some(&pinned)).await.unwrap();
    assert_eq!(again, pinned);
    assert_eq!(f.asked().len(), asked, "no file was read for the sums");
}

#[tokio::test]
async fn a_break_goes_on_where_the_file_stopped() {
    let (_f, m, v, taken) = rig().await;
    let n = node("resume");
    let pinned = Pinned::read(&m, &v, &taken, None).await.unwrap();
    n.break_after.store(1, SeqCst);
    assert!(matches!(
        send(&m, &v, &pinned, &n).await,
        Err(SendError::Node(_))
    ));
    n.break_after.store(u64::MAX, SeqCst);
    send(&m, &v, &pinned, &n).await.unwrap();
    assert!(n.s.whole(&pinned.digest).is_some());
    // nothing was sent twice
    let got = n.got.lock().unwrap();
    let all: u64 = got.iter().map(|g| g.2 as u64).sum();
    assert_eq!(all, pinned.files.iter().map(|f| f.size).sum::<u64>());
}

#[tokio::test]
async fn a_part_is_taken_up_again_where_the_node_says() {
    let (_f, m, v, taken) = rig().await;
    let n = node("goon");
    let pinned = Pinned::read(&m, &v, &taken, None).await.unwrap();
    // 4000 bytes of the weights are there already, but the announcement says none
    let wanted = BTreeSet::new();
    n.s.begin(&pinned.digest, &pinned.files, &wanted, NOW)
        .await
        .unwrap();
    let first = support::weights(b'2')[..4000].to_vec();
    let body = stream::iter([Ok::<_, String>(Bytes::from(first))]);
    n.s.put(&pinned.digest, "model.pt", 0, body, NOW)
        .await
        .unwrap();
    n.forgets.store(1, SeqCst);
    send(&m, &v, &pinned, &n).await.unwrap();
    assert!(n.s.whole(&pinned.digest).is_some());
    let got = n.got.lock().unwrap();
    assert!(got.contains(&("model.pt".into(), 4000, 5000)), "{got:?}");
}

#[tokio::test]
async fn bytes_that_differ_from_the_kept_sums_are_refused() {
    let (f, m, v, taken) = rig().await;
    let n = node("changed");
    let pinned = Pinned::read(&m, &v, &taken, None).await.unwrap();
    // same length, other bytes
    f.set(|s| {
        let w = s.files.get_mut(&format!("{LOGGED}/model.pt")).unwrap();
        w[0] ^= 1;
    });
    match send(&m, &v, &pinned, &n).await {
        Err(SendError::Changed(w)) => assert!(w.contains("model.pt"), "{w}"),
        r => panic!("{r:?}"),
    }
    assert!(n.s.whole(&pinned.digest).is_none());
    // a file that is longer is refused when the sums are asked again
    f.set(|s| {
        s.files
            .get_mut(&format!("{LOGGED}/sub/config.json"))
            .unwrap()
            .push(b' ');
    });
    let longer = m.files(&v).await.unwrap();
    let taken: Vec<_> = longer
        .into_iter()
        .filter(|f| f.path == "model.pt" || f.path == "sub/config.json")
        .collect();
    assert!(matches!(
        Pinned::read(&m, &v, &taken, Some(&pinned)).await,
        Err(SendError::Changed(_))
    ));
}
