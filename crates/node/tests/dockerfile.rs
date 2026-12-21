#[test]
fn node_dockerfile_pins_every_base_by_digest() {
    let text = include_str!("../Dockerfile");
    let froms: Vec<_> = text.lines().filter(|l| l.starts_with("FROM ")).collect();
    assert!(froms.len() >= 2, "a build stage and a runtime stage");
    for line in froms {
        let digest = line
            .split_whitespace()
            .nth(1)
            .and_then(|image| image.split_once("@sha256:"))
            .map_or("", |(_, d)| d);
        assert!(
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{line} is not pinned by digest"
        );
    }
}
