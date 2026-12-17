use std::fs;
use std::path::PathBuf;

fn images_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../images")
}

fn dockerfiles() -> Vec<(String, String)> {
    let mut found = vec![];
    for entry in fs::read_dir(images_dir()).unwrap() {
        let path = entry.unwrap().path().join("Dockerfile");
        if let Ok(text) = fs::read_to_string(&path) {
            let name = path.parent().unwrap().file_name().unwrap();
            found.push((name.to_string_lossy().into_owned(), text));
        }
    }
    found.sort();
    found
}

fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[test]
fn every_dockerfile_base_is_pinned_by_digest() {
    let all = dockerfiles();
    assert_eq!(all.len(), 4, "pero, layout, tatr and kraken");
    for (name, text) in all {
        let froms: Vec<_> = text.lines().filter(|l| l.starts_with("FROM ")).collect();
        assert!(!froms.is_empty(), "{name}: no FROM");
        for line in froms {
            let image = line.split_whitespace().nth(1).unwrap();
            let digest = image.split_once('@').map(|(_, d)| d).unwrap_or("");
            assert!(is_digest(digest), "{name}: {line} is not pinned by digest");
        }
    }
}

#[test]
fn images_lock_lists_every_dockerfile() {
    let lock = fs::read_to_string(images_dir().join("images.lock")).unwrap();
    let rows: Vec<Vec<&str>> = lock
        .lines()
        .map(|l| l.split_whitespace().collect())
        .collect();
    for (name, text) in dockerfiles() {
        let row = rows
            .iter()
            .find(|r| r[0].ends_with(&format!("archaic/deploy-{name}")))
            .unwrap_or_else(|| panic!("{name} missing from images.lock"));
        assert_eq!(
            row.len(),
            3,
            "{name}: want <image> <base digest> <built digest>"
        );
        assert!(is_digest(row[1]), "{name}: bad base digest");
        assert!(is_digest(row[2]), "{name}: bad built digest");
        assert!(
            text.contains(row[1]),
            "{name}: lock base digest differs from the Dockerfile"
        );
    }
    // Our images match one Dockerfile each; pulled third-party images are pinned as <image> <tag> <digest>.
    let ours = rows
        .iter()
        .filter(|r| r[0].contains("/archaic/deploy-"))
        .count();
    assert_eq!(ours, dockerfiles().len());
    for r in rows.iter().filter(|r| !r[0].contains("/archaic/deploy-")) {
        assert!(
            r.len() == 3 && is_digest(r[2]),
            "{}: want <image> <tag> <digest>",
            r[0]
        );
    }
}

#[test]
fn models_source_is_a_commit_sha() {
    let s = fs::read_to_string(images_dir().join("models/SOURCE")).unwrap();
    let s = s.trim();
    assert!(
        s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()),
        "SOURCE: {s}"
    );
}
