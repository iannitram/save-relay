//! Keep the code map's Apple deployment targets aligned with the release builds.
#[test]
fn apple_deployment_targets_match_the_release_workflow() {
    let workflow = include_str!("../.github/workflows/release.yml");
    let map = include_str!("../docs/code-map.md");
    for (platform, variable) in [
        ("macOS", "MACOSX_DEPLOYMENT_TARGET"),
        ("iOS", "IPHONEOS_DEPLOYMENT_TARGET"),
    ] {
        let target = workflow
            .lines()
            .find_map(|line| line.trim().strip_prefix(&format!("{variable}:")))
            .expect("release workflow sets the deployment target")
            .trim()
            .trim_matches('"');
        let row = map
            .lines()
            .find(|line| line.starts_with(&format!("| {platform} |")))
            .expect("code map has the platform row");
        assert!(
            row.contains(&format!("`{variable}` {target} (`release.yml`)")),
            "{platform} row must document {variable} {target} from release.yml"
        );
        assert!(
            !row.to_lowercase().contains("no deployment target"),
            "{platform} row must not deny the deployment target"
        );
    }
}
