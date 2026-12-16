use super::{Manifest, Value, binary_release::BinaryRelease, json};
use std::path::Path;

const ATASK: BinaryRelease = BinaryRelease {
    id: "atask",
    source: "STAIxBWLB/agent-tasks",
};
pub(super) const OLDER_MANIFEST: &str =
    include_str!("../../../../contracts/agent-tasks-v0.1.0/manifest.json");
pub(super) const MANIFEST: &str =
    include_str!("../../../../contracts/agent-tasks-v0.2.0/manifest.json");

#[test]
fn atask_bundled_preview() {
    ATASK.bundled_preview();
}

#[test]
fn atask_manifest_lifecycle() {
    ATASK.lifecycle("0.1.0", "0.2.0", assert_atask_preview);
}

fn assert_atask_preview(manifest: Option<&Manifest>, version: &str, actions: &Value) {
    let manifest = manifest.expect("atask must retain its manifest in the receipt");
    assert_eq!(manifest.name.as_deref(), Some(ATASK.id));
    assert_eq!(manifest.version.to_string(), version);
    assert!(manifest.console_plugin.is_none());
    assert!(manifest.skills.is_none() && manifest.instruction_block.is_none());
    if version == "0.1.0" {
        assert!(manifest.mcp.is_none());
        assert_eq!(actions, &json!([]));
        return;
    }

    let mcp = manifest.mcp.as_ref().expect("atask 0.2.0 declares MCP");
    let published: Value = serde_json::from_str(MANIFEST).unwrap();
    assert_eq!(mcp.server, ATASK.id);
    assert!(!mcp.shared);
    assert_eq!(mcp.tools.len(), 13);
    assert_eq!(json!(mcp.tools), published["mcp"]["tools"]);

    // The two server placements must be the only actions, including console.
    let actions = actions.as_array().unwrap();
    assert_eq!(actions.len(), 2, "{actions:?}");
    for (host, file) in [("claude", ".claude.json"), ("codex", ".codex/config.toml")] {
        let action = actions.iter().find(|a| a["target"] == host).unwrap();
        assert_eq!(action["tool"], ATASK.id);
        assert_eq!(action["change"], "add");
        assert!(Path::new(action["file"].as_str().unwrap()).ends_with(file));
    }
}

#[test]
fn atask_archive_refusals() {
    ATASK.archive_refusals();
}

#[test]
fn atask_invalid_manifest_refused() {
    ATASK.manifest_refusal(
        r#"{"name":"atask","version":"0.2.1","skills":["../outside"]}"#,
        "skills: expected a relative package path",
    );
    ATASK.manifest_refusal(
        MANIFEST,
        "atask manifest version 0.2.0 does not match 0.2.1",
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
