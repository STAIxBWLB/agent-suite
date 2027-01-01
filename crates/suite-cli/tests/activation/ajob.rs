use super::{Fixture, Value, binary_release::BinaryRelease, find, home_snapshot, json};
use std::fs;

pub(super) const VERSION: &str = "0.5.0";
/// The last release without a console plugin.
pub(super) const OLDER: &str = "0.4.0";
pub(super) const MANIFEST: &str =
    include_str!("../../../../contracts/agent-jobs-v0.5.0/manifest.json");
pub(super) const OLDER_MANIFEST: &str =
    include_str!("../../../../contracts/agent-jobs-v0.4.0/manifest.json");

const AJOB: BinaryRelease = BinaryRelease {
    id: "ajob",
    source: "STAIxBWLB/agent-jobs",
};

#[test]
fn ajob_bundled_preview() {
    AJOB.bundled_preview();
}

#[test]
fn ajob_manifest_lifecycle() {
    AJOB.lifecycle("0.1.0", VERSION, |manifest, version, actions| {
        if version == "0.1.0" {
            assert!(manifest.is_none());
            assert_eq!(actions, &json!([]));
            return;
        }
        let manifest = manifest.unwrap();
        assert_eq!(
            manifest.console_plugin.as_ref().unwrap().path,
            "console/plugin.ts"
        );
        let mcp = manifest.mcp.as_ref().unwrap();
        let published: Value = serde_json::from_str(MANIFEST).unwrap();
        assert_eq!(json!(mcp.tools), published["mcp"]["tools"]);
        assert_eq!(actions.as_array().unwrap().len(), 3, "{actions}");
        // The sync names the console, so the preview also registers the panel.
        for target in ["claude", "codex", "console"] {
            assert_eq!(find(actions, target, "ajob")["change"], "add");
        }
    });
}

/// A release without a console plugin, so that a sync concerns the hosts only.
/// `ajob_console` adds the plugin.
pub(super) fn installed() -> Fixture {
    let f = AJOB.fixture();
    AJOB.install_version_into(&f, OLDER);
    fs::create_dir(f.home.join(".claude")).unwrap();
    f
}

pub(super) fn sync(f: &Fixture, args: &[&str]) -> Value {
    let mut actions = f.checked(&[&["sync", "--json"][..], args].concat());
    actions
        .as_array_mut()
        .unwrap()
        .retain(|a| a["code"] != "host-not-installed");
    actions
}

/// The actions of a sync that refused at least one target.
pub(super) fn refused(f: &Fixture, args: &[&str]) -> Value {
    let out = f.run(&[&["sync", "--json"][..], args].concat());
    assert!(!out.status.success());
    serde_json::from_slice(&out.stdout).unwrap()
}

pub(super) fn assert_changes(actions: &Value, change: &str) {
    assert_eq!(actions.as_array().unwrap().len(), 2, "{actions}");
    for host in ["claude", "codex"] {
        assert_eq!(find(actions, host, "ajob")["change"], change);
    }
}

pub(super) fn assert_entries(f: &Fixture, args: Value) {
    let claude: Value =
        serde_json::from_slice(&fs::read(f.home.join(".claude.json")).unwrap()).unwrap();
    let codex: Value =
        toml::from_str(&fs::read_to_string(f.home.join(".codex/config.toml")).unwrap()).unwrap();
    assert_eq!(claude["mcpServers"]["foreign"]["command"], "keep");
    for entry in [&claude["mcpServers"]["ajob"], &codex["mcp_servers"]["ajob"]] {
        assert_eq!(entry["command"], json!(f.store.home().join("bin/ajob")));
        assert_eq!(entry["args"], args);
    }
    let grants = codex["mcp_servers"]["ajob"]["tools"].as_object().unwrap();
    assert_eq!(grants.len(), 3);
    for name in ["ajob_status", "ajob_next", "ajob_receipts"] {
        assert_eq!(grants[name]["approval_mode"], "approve");
    }
}

pub(super) fn ajob_findings(f: &Fixture) -> Vec<Value> {
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    let findings = doctor["findings"].as_array().unwrap();
    assert!(
        !findings
            .iter()
            .any(|x| x["code"].as_str().unwrap().starts_with("host-entry")),
        "{doctor}"
    );
    findings
        .iter()
        .filter(|x| x["code"].as_str().unwrap().starts_with("ajob-"))
        .cloned()
        .collect()
}

#[test]
fn ajob_named_sync_follows_the_workspace_setting() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let before = home_snapshot(&f.home);
    let first = f._temp.path().join("first workspace");
    let second = f._temp.path().join("second");
    for (workspace, change) in [
        (None, "add"),
        (Some(&first), "replace"),
        (Some(&second), "replace"),
        (None, "replace"),
    ] {
        let (config, args) = match workspace {
            Some(dir) => {
                fs::create_dir(dir).unwrap();
                (
                    format!("version = 1\n[tools.ajob]\nworkspace = {}\n", json!(dir)),
                    json!(["mcp", "--workspace", dir]),
                )
            }
            None => ("version = 1\n".into(), json!(["mcp"])),
        };
        fs::write(&file, &config).unwrap();
        let previous = home_snapshot(&f.home);
        // Default sync neither adds the entry nor follows the setting.
        assert_eq!(sync(&f, &["--apply"]), json!([]));
        let preview = sync(&f, &["--tools", "ajob"]);
        assert_changes(&preview, change);
        assert_eq!(home_snapshot(&f.home), previous);
        assert_eq!(sync(&f, &["--tools", "ajob", "--apply"]), preview);
        assert_entries(&f, args);
        let after = home_snapshot(&f.home);
        assert_changes(&sync(&f, &["--tools", "ajob", "--apply"]), "unchanged");
        assert_eq!(home_snapshot(&f.home), after);
        let findings = ajob_findings(&f);
        if workspace.is_some() {
            assert!(findings.is_empty(), "{findings:?}");
        } else {
            assert_eq!(findings.len(), 1, "{findings:?}");
            assert_eq!(findings[0]["code"], "ajob-workspace-unset");
            assert!(!findings[0]["detail"].as_str().unwrap().contains("console"));
            let repair = findings[0]["repair"].as_str().unwrap();
            assert!(
                repair.contains("asuite sync --tools ajob")
                    && repair.contains("[tools.ajob]\nworkspace ="),
                "{repair}"
            );
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), config);
    }
    sync(&f, &["--tools", "ajob", "--undo"]);
    assert_eq!(home_snapshot(&f.home), before);
}

#[test]
fn ajob_invalid_setting_stops_only_named_sync() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let receipts = f.store.home().join("receipts");
    sync(&f, &["--tools", "ajob", "--apply"]);
    let snapshot = || (home_snapshot(&f.home), home_snapshot(&receipts));
    let before = snapshot();
    let missing = f.home.join("missing");
    let link = f._temp.path().join("link");
    std::os::unix::fs::symlink(&f.home, &link).unwrap();
    for (setting, cause) in [
        ("workspace = \"relative\"", "tools.ajob.workspace"),
        (
            &*format!("workspace = {}", json!(missing)),
            "tools.ajob.workspace",
        ),
        (
            &format!("workspace = {}", json!(file)),
            "tools.ajob.workspace",
        ),
        (
            &format!("workspace = \"{}/\"", link.display()),
            "tools.ajob.workspace is a symbolic link",
        ),
        ("workspace = 1", "tools.ajob.workspace"),
        ("workdir = \"private-input\"", "unknown field `workdir`"),
        ("workspace = \"private-input", "TOML parse error"),
        // Not a table, although its first element could be the workspace.
        (
            &*format!("[{}, {}]", json!(f.home), json!(f.home)),
            "line 2, column 8: tools.ajob must be a table",
        ),
    ] {
        let table = if setting.starts_with('[') {
            format!("[tools]\najob = {setting}\n")
        } else {
            format!("[tools.ajob]\n{setting}\n")
        };
        fs::write(&file, table).unwrap();
        assert_eq!(sync(&f, &["--apply"]), json!([]), "{setting}");
        for args in [
            &["sync", "--tools", "ajob"][..],
            &["sync", "--tools", "ajob", "--apply"],
        ] {
            let out = f.run(args);
            let message = String::from_utf8(out.stderr).unwrap();
            assert!(
                !out.status.success()
                    && message.contains(file.to_str().unwrap())
                    && message.contains(cause)
                    && !message.contains("private-input"),
                "{setting}: {message}"
            );
        }
        assert_eq!(snapshot(), before, "{setting}");
        let findings = ajob_findings(&f);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0]["code"], "ajob-workspace-invalid");
        let detail = findings[0]["detail"].as_str().unwrap();
        assert!(
            detail.contains(cause) && !detail.contains("private-input"),
            "{detail}"
        );
    }
    // Undo uses the receipt, so it works with settings that cannot be parsed.
    assert_changes(&sync(&f, &["--tools", "ajob", "--undo"]), "removed");
}

#[test]
fn ajob_sync_skips_foreign_entries() {
    let f = installed();
    let file = f.home.join(".claude.json");
    let entry = r#"{ "mcpServers": { "ajob": {"command":"keep"} } }"#;
    fs::write(&file, entry).unwrap();
    for _ in 0..2 {
        let actions = sync(&f, &["--tools", "ajob", "--apply"]);
        let skipped = find(&actions, "claude", "ajob");
        assert_eq!(skipped["change"], "skipped");
        assert_eq!(skipped["code"], "existing-mcp-entry");
        let reason = skipped["reason"].as_str().unwrap();
        assert!(reason.contains("existing ajob MCP entry"), "{reason}");
        assert_eq!(fs::read_to_string(&file).unwrap(), entry);
        // doctor must not advise the sync that skips this entry.
        let doctor = f.checked(&["doctor", "--read-only", "--json"]);
        let skewed: Vec<_> = doctor["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| x["code"] == "host-entry-skew")
            .collect();
        assert_eq!(skewed.len(), 1, "{doctor}");
        let repair = skewed[0]["repair"].as_str().unwrap();
        assert!(repair.starts_with("ls -ld -- "), "{repair}");
        let detail = skewed[0]["detail"].as_str().unwrap();
        assert!(detail.contains("no valid Suite receipt"), "{detail}");
    }
    sync(&f, &["--tools", "ajob", "--undo"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), entry);
}

#[test]
fn ajob_sync_skips_a_foreign_inline_entry() {
    let f = installed();
    let file = f.home.join(".codex/config.toml");
    let args = ["--hosts", "codex", "--tools", "ajob", "--apply"];
    let foreign = "mcp_servers = { ajob = { command = \"keep\" } }\n";
    fs::write(&file, foreign).unwrap();
    let actions = sync(&f, &args);
    let skipped = find(&actions, "codex", "ajob");
    assert_eq!(skipped["change"], "skipped", "{skipped}");
    assert_eq!(skipped["code"], "existing-mcp-entry");
    assert!(
        skipped["reason"]
            .as_str()
            .unwrap()
            .contains("no Suite receipt")
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), foreign);
    // Without an ajob entry there is one to add, which this table prevents.
    let other = "mcp_servers = { other = { command = \"keep\" } }\n";
    fs::write(&file, other).unwrap();
    let actions = refused(&f, &args);
    let action = find(&actions, "codex", "ajob");
    assert_eq!(action["change"], "refused", "{action}");
    assert_eq!(action["code"], "invalid-configuration");
    assert_eq!(fs::read_to_string(&file).unwrap(), other);
}

#[test]
fn ajob_and_achan_sync_together() {
    let f = installed();
    super::achan::ACHAN.install_into(&f);
    let jobs = f.home.join("jobs");
    fs::create_dir(&jobs).unwrap();
    let file = f.store.home().join("config.toml");
    let config = format!("[tools.ajob]\nworkspace = {}\n", json!(jobs));
    fs::write(&file, &config).unwrap();
    let actions = sync(&f, &["--tools", "achan,ajob", "--apply"]);
    assert_eq!(actions.as_array().unwrap().len(), 12, "{actions}");
    assert_entries(&f, json!(["mcp", "--workspace", jobs]));
    let claude: Value =
        serde_json::from_slice(&fs::read(f.home.join(".claude.json")).unwrap()).unwrap();
    // Each tool reads its own table.
    assert_eq!(claude["mcpServers"]["achan"]["args"], json!(["mcp"]));
    // achan comes first and has a change to write. The invalid ajob table still
    // stops the named sync before any write.
    let achan = format!("[tools.achan]\nworkspace = {}\n", json!(jobs));
    fs::write(
        &file,
        format!("{achan}[tools.ajob]\nworkspace = \"relative\"\n"),
    )
    .unwrap();
    let receipts = f.store.home().join("receipts");
    let snapshot = || (home_snapshot(&f.home), home_snapshot(&receipts));
    let before = snapshot();
    let out = f.run(&["sync", "--tools", "ajob,achan", "--apply"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("tools.ajob.workspace"));
    assert_eq!(snapshot(), before);
    let actions = sync(&f, &["--tools", "achan"]);
    for host in ["claude", "codex"] {
        assert_eq!(find(&actions, host, "achan")["change"], "replace");
    }
    // An unknown key in one table stops only the tool of that table.
    let second = f.home.join("second");
    fs::create_dir(&second).unwrap();
    for (valid, invalid) in [("achan", "ajob"), ("ajob", "achan")] {
        let table = format!("[tools.{valid}]\nworkspace = {}\n", json!(second));
        fs::write(&file, format!("{table}[tools.{invalid}]\nworkdir = 1\n")).unwrap();
        let actions = sync(&f, &["--tools", valid, "--apply"]);
        for host in ["claude", "codex"] {
            assert_eq!(find(&actions, host, valid)["change"], "replace");
        }
        let before = snapshot();
        for tools in [invalid, "achan,ajob"] {
            let out = f.run(&["sync", "--tools", tools, "--apply"]);
            assert!(!out.status.success(), "{tools}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("unknown field `workdir`"));
        }
        assert_eq!(snapshot(), before);
        let doctor = f.checked(&["doctor", "--read-only", "--json"]);
        let findings = doctor["findings"].as_array().unwrap();
        let codes: Vec<_> = findings
            .iter()
            .filter_map(|x| x["code"].as_str())
            .filter(|code| code.contains("-workspace-"))
            .collect();
        assert_eq!(codes, [format!("{invalid}-workspace-invalid")], "{doctor}");
    }
}

/// ajob 0.1.0 has no server to register, but it is still a named tool.
#[test]
fn ajob_setting_is_checked_without_a_server() {
    let f = installed();
    super::achan::ACHAN.install_into(&f);
    f.stage("ajob", "0.1.0", "exit 0", None);
    f.checked(&["install", "ajob", "--version", "0.1.0", "--json"]);
    let file = f.store.home().join("config.toml");
    let receipts = f.store.home().join("receipts");
    let before = home_snapshot(&f.home);
    fs::write(&file, "[tools.ajob]\nworkspace = \"relative\"\n").unwrap();
    for tools in ["ajob", "achan,ajob"] {
        let out = f.run(&["sync", "--tools", tools, "--apply"]);
        assert!(!out.status.success(), "{tools}");
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(message.contains("tools.ajob.workspace"), "{message}");
        assert_eq!(home_snapshot(&f.home), before);
        assert!(!receipts.exists());
    }
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    let findings = ajob_findings(&f);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0]["code"], "ajob-workspace-invalid");
    assert!(!findings[0]["repair"].as_str().unwrap().contains("sync"));
    // A valid setting changes nothing for the release without a server.
    fs::write(&file, "version = 1\n").unwrap();
    assert!(ajob_findings(&f).is_empty());
    let actions = sync(&f, &["--tools", "achan,ajob", "--apply"]);
    assert_eq!(actions.as_array().unwrap().len(), 10, "{actions}");
    for host in ["claude", "codex"] {
        assert_eq!(find(&actions, host, "achan")["change"], "add");
    }
}

#[test]
fn ajob_archive_refusals() {
    AJOB.archive_refusals();
}

#[test]
fn ajob_foreign_link() {
    AJOB.foreign_link();
}

#[test]
fn ajob_regular_file_is_not_adoptable() {
    AJOB.regular_file_is_not_adoptable();
}
