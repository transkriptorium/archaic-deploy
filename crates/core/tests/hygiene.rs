use std::path::PathBuf;
use std::process::Command;

// Words are assembled from pieces so this file does not match itself.
fn forbidden() -> Vec<String> {
    let j = |p: &[&str]| p.concat();
    vec![
        j(&["transkriptorium", ".ai"]),
        j(&["rmc", "r"]),
        j(&["rust", "ico"]),
        j(&["marbe", "lla"]),
        j(&["stora", "ge1"]),
        j(&["stora", "ge2"]),
        j(&["vic", "ent"]),
        j(&["vbo", "sch"]),
        j(&["bo", "sch"]),
    ]
}

/// The host of every `registry.<host>` mention that is not the placeholder or the neutral test host.
fn foreign_registries(text: &str) -> Vec<String> {
    text.match_indices("registry.")
        .map(|(i, _)| {
            let rest = &text[i + "registry.".len()..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
                .unwrap_or(rest.len());
            rest[..end].trim_end_matches('.').to_string()
        })
        .filter(|h| h.contains('.') && h != "example")
        .collect()
}

#[test]
fn public_repo_carries_no_private_name() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let files = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(files.status.success());
    let words = forbidden();
    let mut hits = vec![];
    for name in String::from_utf8(files.stdout).unwrap().split('\0') {
        // Binary files do not read as text and are skipped.
        let Ok(text) = std::fs::read_to_string(root.join(name)) else {
            continue;
        };
        for (n, line) in text.lines().enumerate() {
            let low = line.to_lowercase();
            if words.iter().any(|w| low.contains(w.as_str()))
                || !foreign_registries(&low).is_empty()
            {
                hits.push(format!("{name}:{}", n + 1));
            }
        }
    }
    assert!(hits.is_empty(), "private names in public files: {hits:#?}");
}
