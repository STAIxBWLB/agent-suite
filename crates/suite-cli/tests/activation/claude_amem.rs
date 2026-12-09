use super::{Fixture, tool_catalog};
use serde_json::{Value, json};
use std::fs;
use suite_hosts::{
    entry::{apply_entry, plan_entry},
    paths::{Environment, HostPaths},
};

#[test]
fn claude_amem_sync_repairs_legacy_origin_marker() {
    let catalog = format!(
        "{}mcp = {{ server = \"amem\" }}\n",
        tool_catalog("1.0.0").replace("fixture", "amem")
    );
    let fixture = Fixture::new(&catalog);
    fixture.stage("amem", "1.0.0", "exit 0", None);
    fixture.checked(&["install", "amem", "--json"]);

    let config = fixture.home.join(".claude.json");
    let receipts = fixture.store.home().join("receipts");
    let paths = HostPaths {
        paths: [("claude".to_owned(), vec![config.clone()])].into(),
        suite_receipts: Some(receipts.clone()),
        ..HostPaths::default()
    };
    let legacy = json!({
        "command": fixture.store.home().canonicalize().unwrap().join("bin/asuite"),
        "args": ["mcp-shim", "amem"],
        "type": "stdio"
    });
    let plan = plan_entry(
        &paths,
        "claude",
        "amem",
        Some(legacy.clone()),
        Some("asuite"),
    )
    .unwrap();
    apply_entry(&plan, &receipts, &Environment::default()).unwrap();

    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(status["tools"][0]["hosts"][0]["state"], "host-entry-drift");
    let doctor = fixture.checked(&["doctor", "--json"]);
    let drift = doctor["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "host-entry-drift")
        .unwrap();
    assert!(
        drift["detail"]
            .as_str()
            .unwrap()
            .contains("AMEM_ORIGIN_HOST")
    );
    assert_eq!(
        drift["repair"],
        "asuite sync --hosts claude --tools amem --apply"
    );

    fixture.checked(&[
        "sync", "--hosts", "claude", "--tools", "amem", "--apply", "--json",
    ]);
    let repaired: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    let mut expected = legacy;
    expected["env"] = json!({"AMEM_ORIGIN_HOST": "claude"});
    assert_eq!(repaired["mcpServers"]["amem"], expected);
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(status["tools"][0]["hosts"][0]["state"], "aligned");

    let other = fixture.checked(&[
        "sync",
        "--hosts",
        "codex,kimi,gemini",
        "--tools",
        "amem",
        "--apply",
        "--json",
    ]);
    for host in ["codex", "kimi", "gemini"] {
        let row = other
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == host)
            .unwrap();
        assert_eq!(row["change"], "add", "{row}");
        let applied = fs::read_to_string(row["file"].as_str().unwrap()).unwrap();
        assert!(!applied.contains("AMEM_ORIGIN_HOST"), "{host}");
    }
}
