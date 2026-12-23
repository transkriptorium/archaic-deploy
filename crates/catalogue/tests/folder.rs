use std::os::unix::fs::symlink;
use std::path::PathBuf;

use archaic_deploy_catalogue::{Folder, Kind, ModelSource, SourceError};
use archaic_deploy_core::{ModelFile, VersionAsk, digest_of};
use futures_util::StreamExt;

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `<root>/<name>/<version>/` with `model.pt` = "abc", `sub/c.json` = "{}" and their sums.
fn tree(test: &str) -> Tmp {
    let t = Tmp(std::env::temp_dir().join(format!("archaic-folder-{}-{test}", std::process::id())));
    let _ = std::fs::remove_dir_all(&t.0);
    let v = t.0.join("sep/7be21c0");
    std::fs::create_dir_all(v.join("sub")).unwrap();
    std::fs::write(v.join("model.pt"), "abc").unwrap();
    std::fs::write(v.join("sub/c.json"), "{}").unwrap();
    // as `sha256sum` writes it
    std::fs::write(
        v.join("SHA256SUMS"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  model.pt\n\
         44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a *sub/c.json\n",
    )
    .unwrap();
    t
}

fn exact(v: &str) -> VersionAsk {
    VersionAsk::Exact(v.into())
}

#[tokio::test]
async fn a_folder_with_its_sums_is_a_model() {
    let t = tree("ok");
    let s = Folder::new(&t.0).unwrap();
    let l = s.list().await.unwrap();
    assert!(l.problems.is_empty(), "{:?}", l.problems);
    let m = &l.models[0];
    assert_eq!(
        (m.source.as_str(), m.name.as_str(), m.version.as_str()),
        ("folder", "sep", "7be21c0")
    );
    assert_eq!(m.facts.size_bytes, Some(5));
    assert_eq!(&s.resolve("sep", &exact("7be21c0")).await.unwrap(), m);
    let f = s.files(m).await.unwrap();
    assert_eq!(f.len(), 2);
    // its sums are known without anybody reading it
    assert!(digest_of(&f).unwrap().starts_with("sha256:"));
    let pt = f.iter().find(|f| f.path == "model.pt").unwrap();
    let mut b = s.read(m, pt, 1).await.unwrap();
    assert_eq!(&b.next().await.unwrap().unwrap()[..], b"bc");
    assert!(b.next().await.is_none());
}

#[tokio::test]
async fn what_is_not_whole_is_listed_as_a_problem_and_not_given() {
    type Harm = fn(&PathBuf);
    let break_it: [(&str, Harm); 5] = [
        ("SHA256SUMS", |v| {
            std::fs::remove_file(v.join("SHA256SUMS")).unwrap()
        }),
        ("more.bin", |v| {
            std::fs::write(v.join("more.bin"), "x").unwrap()
        }),
        ("model.pt", |v| {
            std::fs::remove_file(v.join("model.pt")).unwrap()
        }),
        ("line 1", |v| {
            std::fs::write(v.join("SHA256SUMS"), "abc model.pt\n").unwrap()
        }),
        ("link", |v| {
            symlink("/etc/hostname", v.join("sub/link")).unwrap()
        }),
    ];
    for (word, f) in break_it {
        let t = tree("broken");
        f(&t.0.join("sep/7be21c0"));
        let s = Folder::new(&t.0).unwrap();
        let l = s.list().await.unwrap();
        assert!(l.models.is_empty(), "{word}");
        assert_eq!(l.problems[0].what, "sep 7be21c0");
        assert_eq!(l.problems[0].kind, Kind::Gone, "{word}");
        assert!(l.problems[0].why.contains(word), "{word}: {:?}", l.problems);
        let r = s.resolve("sep", &exact("7be21c0")).await;
        assert!(matches!(r, Err(SourceError::Unusable(_))), "{word}: {r:?}");
    }
}

#[tokio::test]
async fn nothing_outside_the_folder_is_reached() {
    let t = tree("out");
    let s = Folder::new(&t.0).unwrap();
    let m = s.resolve("sep", &exact("7be21c0")).await.unwrap();
    for p in ["../../../etc/passwd", "/etc/passwd", "sub/../../x"] {
        let f = ModelFile {
            path: p.into(),
            size: 1,
            sha256: None,
        };
        assert!(s.read(&m, &f, 0).await.is_err(), "{p}");
    }
    symlink("/etc", t.0.join("sep/etc")).unwrap();
    symlink("/etc", t.0.join("etc")).unwrap();
    let l = s.list().await.unwrap();
    assert_eq!(l.models.len(), 1);
    assert!(s.resolve("..", &exact("sep")).await.is_err());
    assert!(s.resolve("sep", &exact("..")).await.is_err());
    // a link to a whole model is no model either
    symlink(t.0.join("sep"), t.0.join("link")).unwrap();
    symlink(t.0.join("sep/7be21c0"), t.0.join("sep/link")).unwrap();
    for (name, version) in [("link", "7be21c0"), ("sep", "link")] {
        let r = s.resolve(name, &exact(version)).await;
        assert!(matches!(r, Err(SourceError::NotThere(_))), "{name}: {r:?}");
    }
    assert_eq!(s.list().await.unwrap().models.len(), 1);
    // an alias is something a registry has
    let r = s.resolve("sep", &VersionAsk::Alias("latest".into())).await;
    assert!(matches!(r, Err(SourceError::NotThere(_))), "{r:?}");
}

#[tokio::test]
async fn a_folder_that_is_gone_is_an_error_not_an_empty_list() {
    let t = tree("gone");
    let s = Folder::new(&t.0).unwrap();
    std::fs::remove_dir_all(&t.0).unwrap();
    assert!(s.list().await.is_err());
    assert!(Folder::new(&t.0).is_err());
}

#[tokio::test]
async fn a_folder_that_cannot_be_read_hides_no_other() {
    use std::os::unix::fs::PermissionsExt;
    let t = tree("closed");
    let closed = t.0.join("closed");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&closed).is_ok() {
        return; // as root nothing is closed
    }
    let l = Folder::new(&t.0).unwrap().list().await.unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(l.models.len(), 1);
    assert_eq!(l.problems[0].what, "closed");
    assert_eq!(l.problems[0].kind, Kind::Unread);
}

#[tokio::test]
async fn a_file_that_changes_while_it_is_read_is_an_error() {
    let t = tree("changes");
    let s = Folder::new(&t.0).unwrap();
    let m = s.resolve("sep", &exact("7be21c0")).await.unwrap();
    let f = s.files(&m).await.unwrap();
    let pt = f.iter().find(|f| f.path == "model.pt").unwrap();
    let at = t.0.join("sep/7be21c0/model.pt");
    for now in ["ab", "abcd"] {
        std::fs::write(&at, "abc").unwrap();
        let mut b = s.read(&m, pt, 0).await.unwrap();
        std::fs::write(&at, now).unwrap();
        let mut end = Ok(());
        while let Some(c) = b.next().await {
            end = c.map(drop);
        }
        assert!(end.is_err(), "{now}");
    }
}

/// A disk that is not mounted leaves its folder, empty.
#[tokio::test]
async fn an_empty_folder_is_no_answer() {
    let t = tree("unmounted");
    let s = Folder::new(&t.0).unwrap();
    assert_eq!(s.list().await.unwrap().models.len(), 1);
    let away = t.0.with_extension("away");
    std::fs::rename(t.0.join("sep"), &away).unwrap();
    for e in std::fs::read_dir(&t.0).unwrap() {
        std::fs::remove_file(e.unwrap().path()).unwrap();
    }
    let e = s.list().await.unwrap_err();
    assert!(e.to_string().contains("mounted"), "{e}");
    let e = s.resolve("sep", &exact("7be21c0")).await.unwrap_err();
    assert!(matches!(e, SourceError::Other(_)), "{e:?}");
    // with anything in it, a model that is missing is missing
    std::fs::write(t.0.join("README"), "").unwrap();
    assert!(s.list().await.unwrap().models.is_empty());
    let e = s.resolve("sep", &exact("7be21c0")).await.unwrap_err();
    assert!(matches!(e, SourceError::NotThere(_)), "{e:?}");
    std::fs::remove_dir_all(away).unwrap();
}
