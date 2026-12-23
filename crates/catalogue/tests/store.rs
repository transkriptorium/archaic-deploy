use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use archaic_deploy_catalogue::{Folder, MAX_PART, Missing, ModelSource, Store, StoreError};
use archaic_deploy_core::{ModelFile, digest_of};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use sha2::{Digest, Sha256};

const DAY: u64 = 86_400;
const NOW: u64 = 1_798_000_000;

struct Rig {
    dir: PathBuf,
    free: Arc<AtomicU64>,
    s: Store,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A store with 1000 bytes free on its disk, of which 100 must stay.
fn rig(test: &str, max: Option<u64>) -> Rig {
    let dir = std::env::temp_dir().join(format!("archaic-store-{}-{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let free = Arc::new(AtomicU64::new(1000));
    let f = free.clone();
    let s = Store::new(&dir, 100, max, Box::new(move || Some(f.load(SeqCst)))).unwrap();
    Rig { dir, free, s }
}

fn sha(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The files of a model and its digest.
fn model(files: &[(&str, &[u8])]) -> (String, Vec<ModelFile>) {
    let files: Vec<_> = files
        .iter()
        .map(|(p, b)| ModelFile {
            path: p.to_string(),
            size: b.len() as u64,
            sha256: Some(sha(b)),
        })
        .collect();
    (digest_of(&files).unwrap(), files)
}

fn body(b: &[u8]) -> impl Stream<Item = Result<Bytes, String>> + Send + Unpin + use<> {
    let parts: Vec<_> = b.chunks(3).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
    stream::iter(parts)
}

fn none() -> BTreeSet<String> {
    BTreeSet::new()
}

fn miss(path: &str, have: u64) -> Missing {
    Missing {
        path: path.into(),
        have,
    }
}

fn at(r: &Rig, digest: &str) -> PathBuf {
    r.dir.canonicalize().unwrap().join(digest.replace(':', "-"))
}

/// Everything below `p` that is a file, whatever its folder is called.
fn left(p: &Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(p).unwrap() {
        let e = e.unwrap();
        n += if e.file_type().unwrap().is_dir() {
            left(&e.path())
        } else {
            1
        };
    }
    n
}

/// Puts a whole model there, last used at `used`.
async fn put_all(r: &Rig, files: &[(&str, &[u8])], used: u64) -> String {
    let (d, f) = model(files);
    r.s.begin(&d, &f, &none(), used).await.unwrap();
    for (p, b) in files {
        r.s.put(&d, p, 0, body(b), used).await.unwrap();
    }
    assert!(r.s.whole(&d).is_some());
    d
}

#[tokio::test]
async fn a_model_arrives_in_parts_and_is_checked() {
    let r = rig("parts", None);
    let (d, f) = model(&[
        ("model.pt", b"0123456789"),
        ("sub/c.json", b"{}"),
        ("empty", b""),
    ]);
    let m = r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    assert_eq!(
        m,
        [miss("model.pt", 0), miss("sub/c.json", 0), miss("empty", 0)]
    );
    let p =
        r.s.put(&d, "model.pt", 0, body(b"01234"), NOW)
            .await
            .unwrap();
    assert_eq!((p.have, p.whole), (5, false));
    assert!(
        r.s.whole(&d).is_none(),
        "nothing is there before all of it is"
    );
    assert!(!at(&r, &d).exists());
    let p =
        r.s.put(&d, "model.pt", 5, body(b"56789"), NOW)
            .await
            .unwrap();
    assert_eq!((p.have, p.whole), (10, false));
    r.s.put(&d, "empty", 0, body(b""), NOW).await.unwrap();
    let p =
        r.s.put(&d, "sub/c.json", 0, body(b"{}"), NOW)
            .await
            .unwrap();
    assert!(p.whole);
    let there = r.s.whole(&d).unwrap();
    assert_eq!(there, at(&r, &d));
    assert_eq!(
        std::fs::read(there.join("model.pt")).unwrap(),
        b"0123456789"
    );
    assert_eq!(std::fs::read(there.join("sub/c.json")).unwrap(), b"{}");
    assert_eq!(left(&there), 3, "the model's files and nothing of ours");
    // a service runs as another user
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        (
            mode(&there),
            mode(&there.join("sub")),
            mode(&there.join("model.pt"))
        ),
        (0o755, 0o755, 0o644)
    );
    // asked for again, by this machine or by who shares the folder: checked and not copied
    assert_eq!(r.s.begin(&d, &f, &none(), NOW).await.unwrap(), []);
}

#[tokio::test]
async fn after_a_break_only_the_rest_is_asked() {
    let r = rig("break", None);
    let (d, f) = model(&[("a", b"0123456789"), ("b", b"xy")]);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    r.s.put(&d, "b", 0, body(b"xy"), NOW).await.unwrap();
    let broken = stream::iter([
        Ok(Bytes::from_static(b"0123")),
        Err("the line broke".to_string()),
    ]);
    let e = r.s.put(&d, "a", 0, broken, NOW).await.unwrap_err();
    assert!(e.to_string().contains("the line broke"), "{e}");
    // another program, or this one started again
    let free = r.free.clone();
    let again = Store::new(&r.dir, 100, None, Box::new(move || Some(free.load(SeqCst)))).unwrap();
    assert_eq!(
        again.begin(&d, &f, &none(), NOW).await.unwrap(),
        [miss("a", 4)]
    );
    // what does not follow on is not written, and the answer says where to go on
    for wrong in [0, 3, 5] {
        match again.put(&d, "a", wrong, body(b"zzz"), NOW).await {
            Err(StoreError::GoOnAt(4)) => {}
            r => panic!("{wrong}: {r:?}"),
        }
    }
    assert!(matches!(
        again.put(&d, "b", 0, body(b"xy"), NOW).await,
        Err(StoreError::GoOnAt(2))
    ));
    assert!(
        again
            .put(&d, "a", 4, body(b"456789"), NOW)
            .await
            .unwrap()
            .whole
    );
}

#[tokio::test]
async fn a_wrong_byte_is_refused_and_removed() {
    let r = rig("wrong", None);
    let (d, f) = model(&[("a", b"0123456789"), ("b", b"xy")]);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    r.s.put(&d, "b", 0, body(b"xy"), NOW).await.unwrap();
    let e =
        r.s.put(&d, "a", 0, body(b"012345678X"), NOW)
            .await
            .unwrap_err();
    assert!(
        matches!(&e, StoreError::Wrong(w) if w.contains('a')),
        "{e:?}"
    );
    assert!(r.s.whole(&d).is_none());
    // that file begins anew, the good one stays
    assert_eq!(
        r.s.begin(&d, &f, &none(), NOW).await.unwrap(),
        [miss("a", 0)]
    );
    // more than it said is not taken in
    let e =
        r.s.put(&d, "a", 0, body(b"0123456789ABC"), NOW)
            .await
            .unwrap_err();
    assert!(e.to_string().contains("more than"), "{e:?}");
    assert_eq!(
        r.s.begin(&d, &f, &none(), NOW).await.unwrap(),
        [miss("a", 0)]
    );
    assert!(
        r.s.put(&d, "a", 0, body(b"0123456789"), NOW)
            .await
            .unwrap()
            .whole
    );
}

/// A folder of models is listed by its sums as they stand; here is where a file is held against them.
#[tokio::test]
async fn a_file_that_is_not_what_its_folders_sums_say_does_not_get_in() {
    let r = rig("folder", None);
    let from = std::env::temp_dir().join(format!("archaic-store-{}-from", std::process::id()));
    let v = from.join("sep/1");
    std::fs::create_dir_all(&v).unwrap();
    std::fs::write(v.join("SHA256SUMS"), format!("{}  m\n", sha(b"abc"))).unwrap();
    std::fs::write(v.join("m"), "abX").unwrap();
    let source = Folder::new(&from).unwrap();
    let m = source.list().await.unwrap().models.remove(0);
    let files = source.files(&m).await.unwrap();
    let d = digest_of(&files).unwrap();
    r.s.begin(&d, &files, &none(), NOW).await.unwrap();
    let body = source.read(&m, &files[0], 0).await.unwrap();
    let e = r.s.put(&d, "m", 0, body, NOW).await.unwrap_err();
    assert!(e.to_string().contains("not what its sha256 says"), "{e}");
    // and one that is
    std::fs::write(v.join("m"), "abc").unwrap();
    let body = source.read(&m, &files[0], 0).await.unwrap();
    assert!(r.s.put(&d, "m", 0, body, NOW).await.unwrap().whole);
    std::fs::remove_dir_all(&from).unwrap();
}

#[tokio::test]
async fn only_what_was_announced_is_taken() {
    let r = rig("announced", None);
    let (d, f) = model(&[("a", b"0123")]);
    assert!(matches!(
        r.s.put(&d, "a", 0, body(b"0123"), NOW).await,
        Err(StoreError::NotBegun)
    ));
    let other = format!("sha256:{}", "0".repeat(64));
    assert!(matches!(
        r.s.begin(&other, &f, &none(), NOW).await,
        Err(StoreError::Wrong(_))
    ));
    for bad in ["sha256:../../etc", "sha256:", "md5:0", "", "../x"] {
        assert!(r.s.begin(bad, &f, &none(), NOW).await.is_err(), "{bad}");
        assert!(
            r.s.put(bad, "a", 0, body(b"0"), NOW).await.is_err(),
            "{bad}"
        );
        assert!(r.s.whole(bad).is_none(), "{bad}");
    }
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    for bad in ["../a", "b", "/a", "manifest.json", ""] {
        assert!(
            matches!(
                r.s.put(&d, bad, 0, body(b"0"), NOW).await,
                Err(StoreError::Wrong(_))
            ),
            "{bad}"
        );
    }
    assert_eq!(MAX_PART, 64 << 20);
}

#[tokio::test]
async fn no_room_is_said_before_the_first_byte() {
    let r = rig("room", None);
    let big = vec![b'x'; 901];
    let (d, f) = model(&[("a", &big)]);
    match r.s.begin(&d, &f, &none(), NOW).await {
        Err(StoreError::NoRoom {
            needs: 901,
            free: 1000,
            keeps: 100,
        }) => {}
        r => panic!("{r:?}"),
    }
    assert_eq!(left(&r.dir), 0);
    // exactly what may be used
    let (d, f) = model(&[("a", &big[..900])]);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    // what is there already needs no room again
    r.s.put(&d, "a", 0, body(&big[..800]), NOW).await.unwrap();
    r.free.store(200, SeqCst);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    // a disk that does not say how much is free gets nothing
    let s = Store::new(&r.dir, 100, None, Box::new(|| None)).unwrap();
    assert!(s.begin(&d, &f, &none(), NOW).await.is_err());
}

#[tokio::test]
async fn a_disk_that_fills_up_meanwhile_leaves_no_half_model() {
    let r = rig("full", None);
    let kept = put_all(&r, &[("k", b"kept")], NOW).await;
    let (d, f) = model(&[("a", b"0123456789")]);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    r.s.put(&d, "a", 0, body(b"01234"), NOW).await.unwrap();
    r.free.store(102, SeqCst);
    match r.s.put(&d, "a", 5, body(b"56789"), NOW).await {
        Err(StoreError::NoRoom {
            needs: 5,
            free: 102,
            keeps: 100,
        }) => {}
        r => panic!("{r:?}"),
    }
    assert_eq!(r.s.held().unwrap().len(), 1);
    assert!(r.s.whole(&kept).is_some());
    assert!(matches!(
        r.s.put(&d, "a", 5, body(b"56789"), NOW).await,
        Err(StoreError::NotBegun)
    ));
}

#[tokio::test]
async fn room_is_made_from_what_nobody_wants_the_oldest_first() {
    let r = rig("evict", Some(100));
    let old = put_all(&r, &[("m", &[b'o'; 30])], NOW - 9 * DAY).await;
    let older = put_all(&r, &[("m", &[b'p'; 30])], NOW - 10 * DAY).await;
    let wanted = put_all(&r, &[("m", &[b'w'; 30])], NOW - 11 * DAY).await;
    let want: BTreeSet<_> = [wanted.clone()].into();
    // 90 of the 100 are taken: one has to go
    let (d, f) = model(&[("m", &[b'n'; 40])]);
    r.s.begin(&d, &f, &want, NOW).await.unwrap();
    assert!(r.s.whole(&older).is_none());
    assert!(r.s.whole(&old).is_some() && r.s.whole(&wanted).is_some());
    // when even all of them would not do, none is lost for nothing
    let (d, f) = model(&[("m", &[b'z'; 80])]);
    match r.s.begin(&d, &f, &want, NOW).await {
        Err(StoreError::OverLimit {
            needs: 80,
            held: 100,
            limit: 100,
        }) => {}
        r => panic!("{r:?}"),
    }
    assert!(r.s.whole(&old).is_some());
    // one that was in use today may still be running somewhere
    let fresh = rig("evict-fresh", Some(100));
    let today = put_all(&fresh, &[("m", &[b't'; 90])], NOW - DAY / 2).await;
    let (d, f) = model(&[("m", &[b'n'; 40])]);
    assert!(fresh.s.begin(&d, &f, &none(), NOW).await.is_err());
    assert!(fresh.s.whole(&today).is_some());
}

#[tokio::test]
async fn room_promised_to_one_model_is_not_promised_to_another() {
    let r = rig("promised", None);
    let (a, fa) = model(&[("m", &[b'a'; 600])]);
    let (b, fb) = model(&[("m", &[b'b'; 600])]);
    r.s.begin(&a, &fa, &none(), NOW).await.unwrap();
    match r.s.begin(&b, &fb, &none(), NOW).await {
        Err(StoreError::NoRoom {
            needs: 600,
            free: 400,
            keeps: 100,
        }) => {}
        r => panic!("{r:?}"),
    }
    // it can be announced again itself
    r.s.begin(&a, &fa, &none(), NOW).await.unwrap();
    // and one that never came gives its room back after a day
    r.s.begin(&b, &fb, &none(), NOW + 2 * DAY).await.unwrap();
    assert_eq!(r.s.held().unwrap()[0].bytes, 0, "nothing of it is here");
}

#[tokio::test]
async fn what_is_wanted_is_never_cleaned() {
    let r = rig("clean", None);
    let wanted = put_all(&r, &[("m", b"wanted")], NOW - 100 * DAY).await;
    let stale = put_all(&r, &[("m", b"stale")], NOW - 15 * DAY).await;
    let recent = put_all(&r, &[("m", b"recent")], NOW - 13 * DAY).await;
    let (half, f) = model(&[("m", b"half")]);
    r.s.begin(&half, &f, &none(), NOW - 15 * DAY).await.unwrap();
    let want: BTreeSet<_> = [wanted.clone()].into();
    assert_eq!(r.s.clean(&want, NOW).await.unwrap(), 2);
    let held: BTreeSet<_> = r.s.held().unwrap().into_iter().map(|h| h.digest).collect();
    assert_eq!(held, [wanted.clone(), recent].into());
    assert!(r.s.whole(&stale).is_none());
    // its fourteen days begin when nobody wants it any more
    assert_eq!(
        r.s.clean(&none(), NOW + 13 * DAY).await.unwrap(),
        1,
        "the recent one"
    );
    assert!(r.s.whole(&wanted).is_some());
    assert_eq!(r.s.clean(&none(), NOW + 15 * DAY).await.unwrap(), 1);
    assert_eq!(left(&r.dir), 0, "nothing of ours stays behind");
}

#[tokio::test]
async fn what_is_not_ours_in_the_folder_stays() {
    let r = rig("foreign", None);
    std::fs::create_dir(r.dir.join("photos")).unwrap();
    std::fs::write(r.dir.join("photos/1.jpg"), "x").unwrap();
    std::fs::write(r.dir.join("notes"), "x").unwrap();
    assert_eq!(r.s.held().unwrap(), []);
    r.s.clean(&none(), NOW + 1000 * DAY).await.unwrap();
    assert_eq!(left(&r.dir), 2);
}

#[tokio::test]
async fn a_model_changed_on_the_disk_is_not_passed_off_as_whole() {
    let r = rig("damaged", None);
    let files: [(&str, &[u8]); 1] = [("m", b"0123456789")];
    let d = put_all(&r, &files, NOW).await;
    let (_, f) = model(&files);
    std::fs::write(at(&r, &d).join("m"), b"0123").unwrap();
    let e = r.s.begin(&d, &f, &none(), NOW).await.unwrap_err();
    assert!(
        matches!(&e, StoreError::Wrong(w) if w.contains("damaged")),
        "{e:?}"
    );
}

#[test]
fn a_store_needs_its_folder() {
    let free = || Some(1000);
    assert!(Store::new(Path::new("/does/not/exist"), 0, None, Box::new(free)).is_err());
    assert!(Store::new(Path::new("relative"), 0, None, Box::new(free)).is_err());
}

/// Between the list of what could go and its going, a deployment that needs one of them is accepted.
#[tokio::test]
async fn a_model_claimed_while_room_is_made_does_not_go() {
    let r = rig("claimed", Some(100));
    let old = put_all(&r, &[("m", &[b'o'; 80])], NOW - 9 * DAY).await;
    let (dir, d) = (r.dir.clone(), old.clone());
    // asked for its free room after the list was made
    let other = Store::new(&dir, 100, None, Box::new(|| Some(1000))).unwrap();
    let free = move || {
        other.claim(&d, NOW).unwrap();
        Some(1000)
    };
    let s = Store::new(&r.dir, 100, Some(100), Box::new(free)).unwrap();
    let (new, f) = model(&[("m", &[b'n'; 40])]);
    let e = s.begin(&new, &f, &none(), NOW).await.unwrap_err();
    assert!(matches!(e, StoreError::OverLimit { .. }), "{e:?}");
    assert!(s.whole(&old).is_some());
    // what is not here cannot be claimed
    assert!(!s.claim(&new, NOW).unwrap());
    assert!(s.claim("sha256:../x", NOW).is_err());
}

#[tokio::test]
async fn free_room_that_cannot_be_read_once_costs_nothing_that_arrived() {
    let r = rig("unread", None);
    let (d, f) = model(&[("a", b"0123456789")]);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    r.s.put(&d, "a", 0, body(b"01234"), NOW).await.unwrap();
    let blind = Store::new(&r.dir, 100, None, Box::new(|| None)).unwrap();
    let e = blind
        .put(&d, "a", 5, body(b"56789"), NOW)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("cannot be told"), "{e}");
    assert_eq!(
        r.s.begin(&d, &f, &none(), NOW).await.unwrap(),
        [miss("a", 5)]
    );
    assert!(
        r.s.put(&d, "a", 5, body(b"56789"), NOW)
            .await
            .unwrap()
            .whole
    );
}

/// Whoever sends holds the only turn: one that stalls, or only trickles, must let the others in.
#[tokio::test]
async fn a_part_that_stalls_or_trickles_ends_in_time() {
    let r = rig("stalls", None);
    let limits = |stall: u64, whole: u64| {
        let ms = std::time::Duration::from_millis;
        let s = Store::new(&r.dir, 100, None, Box::new(|| Some(1000))).unwrap();
        s.with_limits(ms(stall), ms(whole))
    };
    let (d, f) = model(&[("a", b"0123456789")]);
    let first = || stream::iter([Ok::<_, String>(Bytes::from_static(b"01"))]);
    let s = limits(50, 60_000);
    s.begin(&d, &f, &none(), NOW).await.unwrap();
    let stalls = first().chain(stream::pending());
    let begun = std::time::Instant::now();
    let e = s.put(&d, "a", 0, Box::pin(stalls), NOW).await.unwrap_err();
    assert!(e.to_string().contains("in time"), "{e}");
    // what arrived stays
    assert_eq!(s.begin(&d, &f, &none(), NOW).await.unwrap(), [miss("a", 2)]);
    let s = limits(60_000, 80);
    let trickles = stream::unfold((), |()| async {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        Some((Ok::<_, String>(Bytes::from_static(b"x")), ()))
    });
    let e = s
        .put(&d, "a", 2, Box::pin(trickles), NOW)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("in time"), "{e}");
    // the other limit is a minute
    assert!(begun.elapsed().as_secs() < 50);
}

/// The disk says so only when the last bytes are written out.
#[tokio::test]
async fn a_disk_found_full_at_the_end_of_a_part_is_no_room() {
    let r = rig("flush", None);
    let (d, f) = model(&[("a", b"0123456789")]);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    let open = r.dir.join(d.replace("sha256:", ".part-")).join("open");
    std::fs::create_dir_all(&open).unwrap();
    std::os::unix::fs::symlink("/dev/full", open.join("a")).unwrap();
    let e =
        r.s.put(&d, "a", 0, body(b"0123456789"), NOW)
            .await
            .unwrap_err();
    assert!(matches!(e, StoreError::NoRoom { .. }), "{e:?}");
    assert_eq!(r.s.held().unwrap(), [], "no half model stays");
}

/// The node stopped after the last byte and before the check: an empty part has it checked.
#[tokio::test]
async fn a_file_with_all_its_bytes_is_checked_by_an_empty_part() {
    let r = rig("unchecked", None);
    let (d, f) = model(&[("a", b"0123456789")]);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    let open = r.dir.join(d.replace("sha256:", ".part-")).join("open");
    std::fs::create_dir_all(&open).unwrap();
    std::fs::write(open.join("a"), b"0123456789").unwrap();
    let again = r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    assert_eq!(again, [miss("a", 10)]);
    assert!(r.s.put(&d, "a", 10, body(b""), NOW).await.unwrap().whole);
}

/// The node stopped while a model was being removed: what is left takes room until it is cleared, and is no start of a new one.
#[tokio::test]
async fn what_is_left_of_a_removed_model_counts_and_goes() {
    let r = rig("left", Some(100));
    let d = put_all(
        &r,
        &[("m", &[b'o'; 80]), ("manifest.json", &[b'p'; 10])],
        NOW,
    )
    .await;
    let hex = d.strip_prefix("sha256:").unwrap();
    let part = r.dir.join(format!(".part-{hex}"));
    std::fs::rename(r.dir.join(format!("sha256-{hex}")), &part).unwrap();
    let held = r.s.held().unwrap();
    assert_eq!((held[0].bytes, held[0].whole), (90, false));
    let (new, f) = model(&[("m", &[b'n'; 40])]);
    let e = r.s.begin(&new, &f, &none(), NOW).await.unwrap_err();
    assert!(matches!(e, StoreError::OverLimit { held: 90, .. }), "{e:?}");
    // the same model again: from the beginning, and nothing of the old lies beside it
    let (d, f) = model(&[("m", &[b'o'; 80]), ("manifest.json", &[b'p'; 10])]);
    assert_eq!(r.s.begin(&d, &f, &none(), NOW).await.unwrap().len(), 2);
    assert!(!part.join("m").exists());
    assert_eq!(r.s.held().unwrap()[0].bytes, 0);
}

/// A crash or a full disk while the list was written: what arrived is worth more than the list, which is announced again.
#[tokio::test]
async fn a_list_that_cannot_be_read_costs_nothing_that_arrived() {
    let r = rig("list", None);
    let (d, f) = model(&[("a", b"0123456789"), ("b", b"abc")]);
    r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    r.s.put(&d, "b", 0, body(b"abc"), NOW).await.unwrap();
    r.s.put(&d, "a", 0, body(b"01234"), NOW).await.unwrap();
    let part = r.dir.join(d.replace("sha256:", ".part-"));
    std::fs::write(part.join("manifest.json"), b"[{\"pa").unwrap();
    assert_eq!(r.s.held().unwrap()[0].bytes, 8);
    let again = r.s.begin(&d, &f, &none(), NOW).await.unwrap();
    assert_eq!(again, [miss("a", 5)]);
    // the list is written beside and renamed, so nobody meets half of one
    assert!(!part.join("manifest.new").exists());
    assert!(
        r.s.put(&d, "a", 5, body(b"56789"), NOW)
            .await
            .unwrap()
            .whole
    );
}
