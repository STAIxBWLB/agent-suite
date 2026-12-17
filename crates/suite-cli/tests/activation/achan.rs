use super::{Fixture, Value, binary_release::BinaryRelease, find, home_snapshot, json};
use std::fs;

pub(super) const MANIFEST: &str =
    include_str!("../../../../contracts/agent-channels-v0.1.1/manifest.json");

const ACHAN: BinaryRelease = BinaryRelease {
    id: "achan",
    source: "STAIxBWLB/agent-channels",
};

#[test]
fn achan_bundled_preview() {
    ACHAN.bundled_preview();
}

#[test]
fn achan_manifest_lifecycle() {
    ACHAN.lifecycle("0.1.0", "0.1.1", |manifest, version, actions| {
        if version == "0.1.0" {
            assert!(manifest.is_none());
            assert_eq!(actions, &json!([]));
            return;
        }
        let manifest = manifest.unwrap();
        assert_eq!(manifest.name.as_deref(), Some("achan"));
        assert_eq!(
            manifest.console_plugin.as_ref().unwrap().path,
            "console/plugin.ts"
        );
        assert_eq!(manifest.mcp.as_ref().unwrap().tools.len(), 3);
        assert_eq!(actions.as_array().unwrap().len(), 2);
        for host in ["claude", "codex"] {
            assert_eq!(find(actions, host, "achan")["change"], "add");
        }
    });
}

fn installed() -> Fixture {
    let f = ACHAN.installed_fixture();
    fs::create_dir(f.home.join(".claude")).unwrap();
    fs::create_dir_all(f._temp.path().join("hub/console")).unwrap();
    assert!(
        f.store
            .version_dir("achan", &"0.1.1".parse().unwrap())
            .join("console/plugin.ts")
            .is_file()
    );
    f
}

fn sync(f: &Fixture, args: &[&str]) -> Value {
    let mut actions = f.checked(&[&["sync", "--json"][..], args].concat());
    actions
        .as_array_mut()
        .unwrap()
        .retain(|a| a["code"] != "host-not-installed");
    assert!(
        !f._temp
            .path()
            .join("hub/console/plugins/achan.json")
            .exists()
    );
    actions
}

fn assert_entries(f: &Fixture, args: Value) {
    let claude: Value =
        serde_json::from_slice(&fs::read(f.home.join(".claude.json")).unwrap()).unwrap();
    let codex: Value =
        toml::from_str(&fs::read_to_string(f.home.join(".codex/config.toml")).unwrap()).unwrap();
    assert_eq!(claude["mcpServers"]["foreign"]["command"], "keep");
    for entry in [
        &claude["mcpServers"]["achan"],
        &codex["mcp_servers"]["achan"],
    ] {
        assert_eq!(entry["command"], json!(f.store.home().join("bin/achan")));
        assert_eq!(entry["args"], args);
    }
    let grants = codex["mcp_servers"]["achan"]["tools"].as_object().unwrap();
    assert_eq!(grants.len(), 3);
    for name in ["achan_status", "achan_pending", "achan_inspect"] {
        assert_eq!(grants[name]["approval_mode"], "approve");
    }
}

#[test]
fn achan_without_workspace() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    fs::remove_file(&file).unwrap();
    let before = home_snapshot(&f.home);
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    let preview = sync(&f, &["--tools", "achan"]);
    assert_eq!(preview.as_array().unwrap().len(), 2);
    assert_eq!(home_snapshot(&f.home), before);
    assert_eq!(sync(&f, &["--tools", "achan", "--apply"]), preview);
    assert_entries(&f, json!(["mcp"]));
    let after = home_snapshot(&f.home);
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    let repeated = sync(&f, &["--tools", "achan", "--apply"]);
    for host in ["claude", "codex"] {
        assert_eq!(find(&repeated, host, "achan")["change"], "unchanged");
    }
    assert_eq!(home_snapshot(&f.home), after);
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    assert!(
        doctor["findings"].as_array().unwrap().iter().any(|x| {
            x["repair"]
                .as_str()
                .is_some_and(|s| s.contains("[tools.achan]\nworkspace ="))
        }),
        "{doctor}"
    );
    sync(&f, &["--tools", "achan", "--undo"]);
    assert_eq!(home_snapshot(&f.home), before);
    assert!(!file.exists());
}

#[test]
fn achan_workspace_sync() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let opencode = f.home.join(".config/opencode/opencode.json");
    fs::create_dir_all(opencode.parent().unwrap()).unwrap();
    fs::write(&opencode, b"{ \"mcp\": {} }\n").unwrap();
    let before = home_snapshot(&f.home);
    for (dir, change) in [("first workspace", "add"), ("second", "replace")] {
        let root = f._temp.path().join(dir);
        fs::create_dir(&root).unwrap();
        let config = format!("version = 1\n[tools.achan]\nworkspace = {}\n", json!(root));
        fs::write(&file, &config).unwrap();
        let previous = home_snapshot(&f.home);
        let preview = sync(&f, &[]);
        assert_eq!(home_snapshot(&f.home), previous);
        for host in ["claude", "codex"] {
            assert_eq!(find(&preview, host, "achan")["change"], change);
        }
        assert_eq!(sync(&f, &["--apply"]), preview);
        assert_entries(&f, json!(["mcp", "--workspace", root]));
        let config_json: Value = serde_json::from_slice(&fs::read(&opencode).unwrap()).unwrap();
        assert_eq!(
            config_json["mcp"]["achan"]["command"],
            json!([f.store.home().join("bin/achan"), "mcp", "--workspace", root])
        );
        let after = home_snapshot(&f.home);
        let repeated = sync(&f, &["--apply"]);
        for host in ["claude", "codex"] {
            assert_eq!(find(&repeated, host, "achan")["change"], "unchanged");
        }
        assert_eq!(home_snapshot(&f.home), after);
        let doctor = f.checked(&["doctor", "--json"]);
        let findings = doctor["findings"].as_array().unwrap();
        assert!(
            findings
                .iter()
                .any(|x| x["code"] == "achan-console-unavailable"
                    && x["detail"].as_str().unwrap().contains("ACHAN_WORKSPACE"))
        );
        assert!(
            !findings
                .iter()
                .any(|x| x["code"].as_str().unwrap().starts_with("host-entry")),
            "{doctor}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), config);
    }
    fs::write(&file, "version = 1\n").unwrap();
    let installed = home_snapshot(&f.home);
    let preview = sync(&f, &[]);
    assert_eq!(home_snapshot(&f.home), installed);
    for host in ["claude", "codex"] {
        assert_eq!(find(&preview, host, "achan")["change"], "remove");
    }
    sync(&f, &["--apply"]);
    assert_eq!(home_snapshot(&f.home), before);
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    assert_eq!(home_snapshot(&f.home), before);
}

#[test]
fn achan_preserves_foreign_entries_and_rejects_invalid_settings() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let claude = f.home.join(".claude.json");
    let foreign = br#"{ "mcpServers": { "achan": {"command":"someone-else"} } }"#;
    fs::write(&claude, foreign).unwrap();
    let before = home_snapshot(&f.home);
    for value in [
        json!("relative"),
        json!(f.home.join("missing")),
        json!(claude),
        json!(1),
    ] {
        fs::write(&file, format!("[tools.achan]\nworkspace = {value}\n")).unwrap();
        let out = f.run(&["sync", "--apply"]);
        let message = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success()
                && message.contains("config.toml")
                && message.contains("tools.achan.workspace"),
            "{message}"
        );
        assert_eq!(home_snapshot(&f.home), before);
    }
    for dir in [&f.home, f.store.home()] {
        fs::write(
            &file,
            format!("[tools.achan]\nworkspace = {}\n", json!(dir)),
        )
        .unwrap();
        sync(&f, &["--apply"]);
        assert_eq!(fs::read(&claude).unwrap(), foreign);
    }
    fs::remove_file(file).unwrap();
    sync(&f, &["--apply"]);
    assert_eq!(home_snapshot(&f.home), before);
}

#[test]
fn achan_missing_workspace_does_not_block_services() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let workspace = f.home.join("project");
    fs::create_dir(&workspace).unwrap();
    let config = format!(
        "version = 1\n[[services]]\nname = \"console\"\ntool = \"acon\"\n[tools.achan]\nworkspace = {}\n",
        json!(workspace)
    );
    fs::write(&file, &config).unwrap();
    // The release fixture supplies fake launchctl and systemctl commands.
    let status = || f.checked(&["service", "status", "--json"]);
    let original = status();
    assert_eq!(original["services"][0]["name"], "console");
    fs::remove_dir(&workspace).unwrap();
    assert_eq!(status()["services"], original["services"]);
    let preview = f.checked(&["service", "enable", "--json"]);
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["change"], "add");
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    assert!(
        doctor["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| {
                finding["code"] == "achan-workspace-invalid"
                    && finding["detail"].as_str().is_some_and(|detail| {
                        detail.contains("config.toml") && detail.contains("tools.achan.workspace")
                    })
            }),
        "{doctor}"
    );
    assert_eq!(fs::read_to_string(file).unwrap(), config);
}

#[test]
fn achan_named_sync_reports_existing_entry() {
    use suite_hosts::receipt::{self, Target};

    let f = installed();
    // Claude has a hand-written entry. Codex has a different owner's receipt.
    fs::write(
        f.home.join(".claude.json"),
        r#"{ "mcpServers": { "achan": {"command":"keep"} } }"#,
    )
    .unwrap();
    let opencode = f.home.join(".config/opencode/opencode.json");
    fs::create_dir_all(opencode.parent().unwrap()).unwrap();
    fs::write(&opencode, r#"{"mcp":{}}"#).unwrap();
    sync(
        &f,
        &["--hosts", "codex,opencode", "--tools", "achan", "--apply"],
    );
    let target = Target {
        host: "codex".into(),
        file: f.home.join(".codex/config.toml"),
        name: "achan".into(),
    };
    let receipts = f.store.home().join("receipts");
    let path = receipt::receipt_path(&receipts, &target).unwrap();
    let (image, mut stored) = receipt::read_receipt(&path, &target).unwrap();
    stored.as_mut().unwrap().owner = Some("other".into());
    receipt::write_receipt(&path, &image, stored.as_ref()).unwrap();

    // Suite recorded a different launcher for the same OpenCode server name.
    let target = Target {
        host: "opencode".into(),
        file: opencode,
        name: "achan".into(),
    };
    let path = receipt::receipt_path(&receipts, &target).unwrap();
    let (image, mut stored) = receipt::read_receipt(&path, &target).unwrap();
    let entry = br#"{"mcp":{"achan":{"command":["other","mcp"],"type":"local"}}}"#;
    fs::write(&target.file, entry).unwrap();
    stored.as_mut().unwrap().after = receipt::Image::new(entry, 0o600);
    receipt::write_receipt(&path, &image, stored.as_ref()).unwrap();
    let before = (home_snapshot(&f.home), home_snapshot(&receipts));
    for args in [&["--tools", "achan"][..], &["--tools", "achan", "--apply"]] {
        let actions = sync(&f, args);
        for (host, cause) in [
            ("claude", "no Suite receipt"),
            ("codex", "another owner"),
            ("opencode", "recorded launcher differs"),
        ] {
            let action = find(&actions, host, "achan");
            assert_eq!(action["change"], "skipped");
            assert_eq!(action["code"], "existing-mcp-entry");
            let reason = action["reason"].as_str().unwrap();
            assert!(
                reason.contains("existing achan MCP entry")
                    && reason.contains(cause)
                    && reason.contains("Review the entry"),
                "{reason}"
            );
        }
    }
    let output = f.run(&["sync", "--tools", "achan", "--hosts", "claude,codex"]);
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success() && report.contains("existing achan MCP entry"),
        "{report}"
    );
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    assert_eq!((home_snapshot(&f.home), home_snapshot(&receipts)), before);
}

#[test]
fn achan_archive_refusals() {
    ACHAN.archive_refusals();
}

#[test]
fn achan_foreign_link() {
    ACHAN.foreign_link();
}

#[test]
fn achan_regular_file_is_not_adoptable() {
    ACHAN.regular_file_is_not_adoptable();
}
