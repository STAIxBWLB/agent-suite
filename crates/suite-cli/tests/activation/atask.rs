use super::{Fixture, Manifest, Value, binary_release::BinaryRelease, home_snapshot, json};
use std::{fs, path::Path};
use suite_catalog::catalog::DEFAULT_CATALOG;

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

#[test]
fn atask_opt_in_sync() {
    let f = Fixture::new(DEFAULT_CATALOG);
    let server = super::offline_release::lifecycle::SERVER.replace('\'', "'\\''");
    let data = MANIFEST.replace('\'', "'\\''");
    f.stage(
        "atask",
        "0.2.0",
        &format!("exec python3 -I -u -c '{server}' '{data}'"),
        Some(serde_json::from_str(MANIFEST).unwrap()),
    );
    f.checked(&["install", "atask", "--version", "0.2.0", "--json"]);
    for host in [".claude", ".codex"] {
        fs::create_dir(f.home.join(host)).unwrap();
    }
    let claude = f.home.join(".claude.json");
    let codex = f.home.join(".codex/config.toml");
    fs::write(&claude, r#"{ "custom": true }"#).unwrap();
    fs::write(&codex, "# keep this comment\n").unwrap();
    let configs = || [&claude, &codex].map(|file| fs::read_to_string(file).unwrap());
    let original = configs();
    let sync = |args: &[&str]| {
        let mut actions = f.checked(&[&["sync", "--json"][..], args].concat());
        // Default host selection also reports hosts absent from this home.
        actions
            .as_array_mut()
            .unwrap()
            .retain(|a| a["code"] != "host-not-installed");
        actions
    };

    let before = home_snapshot(f._temp.path());
    assert_eq!(sync(&[]), json!([]));
    assert_eq!(sync(&["--tools", "all"]), json!([]));
    let preview = sync(&["--tools", "atask"]);
    assert_atask_adds(&preview);
    assert!(
        home_snapshot(f._temp.path()) == before,
        "preview wrote files"
    );

    assert_eq!(sync(&["--tools", "atask", "--apply"]), preview);
    let installed = configs();
    let claude_config: Value = serde_json::from_str(&installed[0]).unwrap();
    let codex_config: Value = toml::from_str(&installed[1]).unwrap();
    for entry in [
        &claude_config["mcpServers"]["atask"],
        &codex_config["mcp_servers"]["atask"],
    ] {
        assert_eq!(entry["command"], json!(f.store.home().join("bin/asuite")));
        assert_eq!(entry["args"], json!(["mcp-shim", "atask"]));
    }
    assert_eq!(sync(&["--apply"]), json!([]));
    assert_eq!(configs(), installed);
    let undo = sync(&["--undo"]);
    for host in ["claude", "codex"] {
        assert_eq!(super::find(&undo, host, "atask")["change"], "removed");
    }
    assert_eq!(configs(), original);

    // An ordinary MCP tool still participates in default sync alongside atask.
    let catalog = super::Catalog::parse(DEFAULT_CATALOG).unwrap();
    let version = catalog
        .get("ares")
        .unwrap()
        .pin
        .as_ref()
        .unwrap()
        .to_string();
    f.stage("ares", &version, "exit 0", None);
    f.checked(&["install", "ares", "--version", &version, "--json"]);
    let regular = sync(&["--tools", "ares"]);
    assert_eq!(regular.as_array().unwrap().len(), 2);
    for host in ["claude", "codex"] {
        assert_eq!(super::find(&regular, host, "ares")["change"], "add");
    }
    assert_eq!(sync(&[]), regular);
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
    assert_atask_adds(actions);
}

fn assert_atask_adds(actions: &Value) {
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
