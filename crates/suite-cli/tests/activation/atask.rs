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

fn install_atask_with_mcp(f: &Fixture) {
    let server = super::offline_release::lifecycle::SERVER.replace('\'', "'\\''");
    let data = MANIFEST.replace('\'', "'\\''");
    f.stage(
        "atask",
        "0.2.0",
        &format!("exec python3 -I -u -c '{server}' '{data}'"),
        Some(serde_json::from_str(MANIFEST).unwrap()),
    );
    f.checked(&["install", "atask", "--version", "0.2.0", "--json"]);
}

#[test]
fn atask_named_undo_after_rollback() {
    for direct in [false, true] {
        let f = Fixture::new(DEFAULT_CATALOG);
        f.stage(
            "atask",
            "0.1.0",
            "exit 0",
            Some(serde_json::from_str(OLDER_MANIFEST).unwrap()),
        );
        f.checked(&["install", "atask", "--version", "0.1.0", "--json"]);
        install_atask_with_mcp(&f);
        let claude = f.home.join(".claude.json");
        let codex = f.home.join(".codex/config.toml");
        // OpenCode stores the launcher and arguments in a single array.
        let opencode = f.home.join(".config/opencode/opencode.json");
        fs::create_dir_all(opencode.parent().unwrap()).unwrap();
        fs::create_dir(f.home.join(".codex")).unwrap();
        fs::write(&claude, b"{ \"custom\": true }\r\n").unwrap();
        fs::write(&codex, b"# keep\r\ncustom = true\r\n").unwrap();
        fs::write(&opencode, b"{ \"mcp\": {} }\n").unwrap();
        let configs = || [&claude, &codex, &opencode].map(|file| fs::read(file).unwrap());
        let original = configs();
        let hosts = "claude,codex,opencode";
        let mut apply = vec![
            "sync", "--hosts", hosts, "--tools", "atask", "--apply", "--json",
        ];
        if direct {
            apply.push("--direct");
        }
        let applied = f.checked(&apply);
        for host in hosts.split(',') {
            assert_eq!(super::find(&applied, host, "atask")["change"], "add");
        }
        let installed = configs();
        for (after, before) in installed.iter().zip(&original) {
            assert_ne!(after, before);
        }
        f.checked(&["rollback", "atask", "--json"]);
        assert_eq!(configs(), installed);
        assert_eq!(
            f.checked(&["sync", "--hosts", hosts, "--tools", "atask", "--json"]),
            json!([])
        );
        // The Claude config remains reachable even when its root is gone.
        let root = f.home.join(".claude");
        if root.exists() {
            fs::remove_dir(&root).unwrap();
        }
        let undo = f.checked(&["sync", "--tools", "atask", "--undo", "--json"]);
        for host in hosts.split(',') {
            assert_eq!(super::find(&undo, host, "atask")["change"], "removed");
        }
        assert_eq!(configs(), original);
        assert!(!root.exists());
    }
}

#[test]
fn named_undo_ignores_unselected_receipts() {
    // The other tool owns a server named after the selected tool.
    let f = super::two_tool_fixture_with([("fixture", "old-name"), ("second", "fixture")]);
    fs::create_dir_all(f.home.join(".claude")).unwrap();
    let sync = |id, mode| {
        f.checked(&[
            "sync",
            "--hosts",
            "claude,codex",
            "--tools",
            id,
            mode,
            "--json",
        ])
    };
    sync("second", "--apply");
    let configs =
        || [".claude.json", ".codex/config.toml"].map(|file| fs::read(f.home.join(file)).unwrap());
    let receipts = f.store.home().join("receipts");
    fs::write(
        receipts.join(format!("entry-{}.json", "0".repeat(64))),
        "not json",
    )
    .unwrap();
    let before = configs();
    let unrelated = home_snapshot(&receipts);
    sync("fixture", "--apply");
    f.stage("fixture", "2.0.0", "exit 0", None);
    f.checked(&["install", "fixture", "--version", "2.0.0", "--json"]);
    let undo = sync("fixture", "--undo");
    assert_eq!(undo.as_array().unwrap().len(), 2, "{undo}");
    for host in ["claude", "codex"] {
        assert_eq!(super::find(&undo, host, "fixture")["change"], "removed");
    }
    assert_eq!(configs(), before);
    assert_eq!(home_snapshot(&receipts), unrelated);

    // Even a new declaration with that name cannot claim the other tool's receipt.
    f.stage(
        "fixture",
        "3.0.0",
        "exit 0",
        Some(json!({"version":"3.0.0","mcp":{"server":"fixture"}})),
    );
    f.checked(&["install", "fixture", "--version", "3.0.0", "--json"]);
    assert_eq!(sync("fixture", "--undo"), json!([]));
    assert_eq!(configs(), before);
    assert_eq!(home_snapshot(&receipts), unrelated);
}

#[test]
fn named_undo_keeps_declared_server_after_binary_rename() {
    let catalog = super::tool_catalog("1.0.0");
    let f = Fixture::new(&catalog);
    f.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version":"1.0.0","mcp":{"server":"stable-server"}})),
    );
    f.checked(&["install", "fixture", "--version", "1.0.0", "--json"]);
    let config = f.home.join(".claude.json");
    let original = b"{ \"custom\": true }\r\n";
    fs::write(&config, original).unwrap();
    let sync = ["sync", "--hosts", "claude", "--tools", "fixture", "--json"];
    f.checked(&[&sync[..], &["--direct", "--apply"]].concat());
    let applied: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(
        applied["mcpServers"]["stable-server"]["command"],
        json!(f.store.home().join("bin/fixture"))
    );

    // The manifest still declares the server, but the old direct launcher
    // can no longer be mapped to a tool by the current catalog.
    let renamed = catalog.replace(r#"binaries = ["fixture"]"#, r#"binaries = ["renamed"]"#);
    assert_ne!(renamed, catalog);
    f.set_catalog(&renamed);
    let undo = f.checked(&[&sync[..], &["--undo"]].concat());
    assert_eq!(super::find(&undo, "claude", "fixture")["change"], "removed");
    assert_eq!(fs::read(config).unwrap(), original);
}

#[test]
fn atask_opt_in_sync() {
    let f = Fixture::new(DEFAULT_CATALOG);
    install_atask_with_mcp(&f);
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
