use super::{Fixture, tool_catalog};
use semver::Version;
use serde_json::{Value, json};
use std::fs;
use suite_hosts::receipt::{Target, receipt_path};

#[test]
fn doctor_reports_no_host_or_console_version_skew_after_update() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    for version in ["1.0.0", "2.0.0"] {
        fixture.stage_with(
            "fixture",
            version,
            "exit 0",
            Some(json!({
                "version": version,
                "mcp": {"server": "fixture"},
                "consolePlugin": {"path": "plugin.js", "api": 1}
            })),
            |root| fs::write(root.join("plugin.js"), version).unwrap(),
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "console,claude", "--apply", "--json"]);

    let console = fixture
        ._temp
        .path()
        .join("hub/console/plugins/fixture.json");
    let old_console = fs::read(&console).unwrap();
    let config = fixture.home.join(".claude.json");

    fixture.set_catalog(&tool_catalog("2.0.0"));
    let update = fixture.checked(&["update", "fixture", "--json"]);
    assert_eq!(update["changes"][0]["current"], "2.0.0");
    let mut host: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert_eq!(
        host["mcpServers"]["fixture"]["command"],
        json!(fixture.store.home().join("bin/asuite"))
    );
    assert_eq!(
        host["mcpServers"]["fixture"]["args"],
        json!(["mcp-shim", "fixture"])
    );
    let mut installed: Value = serde_json::from_slice(&fs::read(&console).unwrap()).unwrap();
    assert_eq!(
        installed["module"],
        json!(
            fixture
                .store
                .version_dir("fixture", &Version::new(2, 0, 0))
                .join("plugin.js")
        )
    );

    let assert_findings = |expected: &[&str]| {
        let doctor = fixture.checked(&["doctor", "--json"]);
        let findings = doctor["findings"].as_array().unwrap();
        for code in [
            "host-entry-skew",
            "host-entry-drift",
            "console-version-skew",
            "console-hash-skew",
        ] {
            assert_eq!(
                findings.iter().any(|finding| {
                    finding["code"] == code
                        && finding["detail"].as_str().unwrap().starts_with("fixture ")
                }),
                expected.contains(&code),
                "{code}: {findings:?}",
            );
        }
    };
    assert_findings(&[]);

    let old: Value = serde_json::from_slice(&old_console).unwrap();
    installed["sha256"] = old["sha256"].clone();
    fs::write(&console, serde_json::to_vec(&installed).unwrap()).unwrap();
    assert_findings(&["console-hash-skew"]);

    fs::write(&console, old_console).unwrap();
    host["mcpServers"]["fixture"]["command"] = json!(
        fixture
            .store
            .version_dir("fixture", &Version::new(1, 0, 0))
            .join("fixture")
    );
    host["mcpServers"]["fixture"]["args"] = json!(["mcp"]);
    fs::write(&config, serde_json::to_vec(&host).unwrap()).unwrap();
    assert_findings(&["host-entry-drift", "console-version-skew"]);

    // A managed edit reports receipt drift first. Without the receipt,
    // doctor checks the legacy command itself and reports host skew.
    let receipt = receipt_path(
        &fixture.store.home().join("receipts"),
        &Target {
            host: "claude".into(),
            file: config,
            name: "fixture".into(),
        },
    )
    .unwrap();
    fs::remove_file(receipt).unwrap();
    assert_findings(&["host-entry-skew", "console-version-skew"]);
}
