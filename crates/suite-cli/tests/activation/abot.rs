use super::{Value, binary_release::BinaryRelease, find, home_snapshot, json};
use std::fs;

pub(super) const MANIFEST: &str =
    include_str!("../../../../contracts/agent-bots-v0.2.0/manifest.json");

pub(super) const ABOT: BinaryRelease = BinaryRelease {
    id: "abot",
    source: "STAIxBWLB/agent-bots",
};

#[test]
fn abot_bundled_preview() {
    ABOT.bundled_preview();
}

#[test]
fn abot_manifest_lifecycle() {
    ABOT.lifecycle("0.1.1", "0.2.0", |manifest, version, actions| {
        if version == "0.1.1" {
            assert!(manifest.is_none());
            assert_eq!(actions, &json!([]));
            return;
        }
        let manifest = manifest.unwrap();
        assert_eq!(manifest.name.as_deref(), Some(ABOT.id));
        assert_eq!(manifest.version.to_string(), version);
        assert!(manifest.skills.is_none() && manifest.instruction_block.is_none());
        assert!(manifest.console_plugin.is_none());
        let mcp = manifest.mcp.as_ref().unwrap();
        assert_eq!(mcp.server, ABOT.id);
        let published: Value = serde_json::from_str(MANIFEST).unwrap();
        assert_eq!(json!(mcp.tools), published["mcp"]["tools"]);
        assert_eq!(actions.as_array().unwrap().len(), 2);
        for host in ["claude", "codex"] {
            assert_eq!(find(actions, host, ABOT.id)["change"], "add");
        }
    });
}

#[test]
fn abot_sync_only_when_named_uses_shim() {
    let f = ABOT.installed_fixture();
    fs::create_dir(f.home.join(".claude")).unwrap();
    let before = home_snapshot(f._temp.path());
    let sync = |args: &[&str]| {
        let mut actions = f.checked(&[&["sync", "--json"][..], args].concat());
        actions
            .as_array_mut()
            .unwrap()
            .retain(|a| a["code"] != "host-not-installed");
        actions
    };
    assert_eq!(sync(&[]), json!([]));
    let preview = sync(&["--tools", "abot"]);
    assert_eq!(preview.as_array().unwrap().len(), 2);
    assert!(home_snapshot(f._temp.path()) == before);
    assert_eq!(sync(&["--tools", "abot", "--apply"]), preview);
    let claude: Value =
        serde_json::from_slice(&fs::read(f.home.join(".claude.json")).unwrap()).unwrap();
    let codex: Value =
        toml::from_str(&fs::read_to_string(f.home.join(".codex/config.toml")).unwrap()).unwrap();
    for entry in [&claude["mcpServers"]["abot"], &codex["mcp_servers"]["abot"]] {
        assert_eq!(entry["command"], json!(f.store.home().join("bin/asuite")));
        assert_eq!(entry["args"], json!(["mcp-shim", "abot"]));
    }
}

#[test]
fn abot_archive_refusals() {
    ABOT.archive_refusals();
}

#[test]
fn abot_foreign_link() {
    ABOT.foreign_link();
}

#[test]
fn abot_regular_file_is_not_adoptable() {
    ABOT.regular_file_is_not_adoptable();
}
