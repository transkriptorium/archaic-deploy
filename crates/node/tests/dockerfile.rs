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

#[test]
fn node_image_says_that_it_can_follow_another_node_and_which_version_it_is() {
    let text = include_str!("../Dockerfile");
    assert!(text.contains("archaic-deploy.node.follows=\"1\""));
    assert!(text.contains("archaic-deploy.node.version=\"${NODE_VERSION}\""));
}
