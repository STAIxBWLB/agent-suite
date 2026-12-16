use super::binary_release::BinaryRelease;

const ATASK: BinaryRelease = BinaryRelease {
    id: "atask",
    source: "STAIxBWLB/agent-tasks",
};
pub(super) const MANIFEST: &str =
    include_str!("../../../../contracts/agent-tasks-v0.1.0/manifest.json");

#[test]
fn atask_bundled_preview() {
    ATASK.bundled_preview();
}

#[test]
fn atask_manifest_lifecycle() {
    ATASK.lifecycle(|manifest, version| {
        let manifest = manifest.expect("atask must retain its manifest in the receipt");
        assert_eq!(manifest.name.as_deref(), Some(ATASK.id));
        assert_eq!(manifest.version.to_string(), version);
        assert!(manifest.mcp.is_none() && manifest.console_plugin.is_none());
        assert!(manifest.skills.is_none() && manifest.instruction_block.is_none());
    });
}

#[test]
fn atask_archive_refusals() {
    ATASK.archive_refusals();
}

#[test]
fn atask_invalid_manifest_refused() {
    ATASK.manifest_refusal(
        r#"{"name":"atask","version":"0.1.1","skills":["../outside"]}"#,
        "skills: expected a relative package path",
    );
    ATASK.manifest_refusal(
        MANIFEST,
        "atask manifest version 0.1.0 does not match 0.1.1",
    );
}

#[test]
fn atask_foreign_link() {
    ATASK.foreign_link();
}

#[test]
fn atask_regular_file_is_not_adoptable() {
    ATASK.regular_file_is_not_adoptable();
}
