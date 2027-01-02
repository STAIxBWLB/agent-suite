use super::{Fixture, Value, binary_release::BinaryRelease, find, home_snapshot, json};
use std::fs;

mod achan_console;

pub(super) const VERSION: &str = "0.1.5";
pub(super) const SKILLS: [&str; 4] = ["achan-fetch", "achan-file", "achan-send", "achan-triage"];
pub(super) const MANIFEST: &str =
    include_str!("../../../../contracts/agent-channels-v0.1.5/manifest.json");
pub(super) const OLDER_MANIFEST: &str =
    include_str!("../../../../contracts/agent-channels-v0.1.1/manifest.json");

pub(super) const ACHAN: BinaryRelease = BinaryRelease {
    id: "achan",
    source: "STAIxBWLB/agent-channels",
};

#[test]
fn achan_bundled_preview() {
    ACHAN.bundled_preview();
}

#[test]
fn achan_manifest_lifecycle() {
    ACHAN.lifecycle("0.1.0", VERSION, |manifest, version, actions| {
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
        assert_eq!(manifest.mcp.as_ref().unwrap().tools.len(), 6);
        assert_eq!(actions.as_array().unwrap().len(), 2 * (1 + SKILLS.len()));
        for host in ["claude", "codex"] {
            assert_eq!(find(actions, host, "achan")["change"], "add");
        }
    });
}

fn installed() -> Fixture {
    let f = ACHAN.installed_fixture();
    for host in [".claude", ".codex"] {
        fs::create_dir_all(f.home.join(host).join("skills")).unwrap();
    }
    fs::create_dir_all(f._temp.path().join("hub/console")).unwrap();
    assert!(
        f.store
            .version_dir("achan", &VERSION.parse().unwrap())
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
    for name in ["plugins", "workspaces"] {
        let file = format!("hub/console/{name}/achan.json");
        assert!(!f._temp.path().join(file).exists());
    }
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
    assert_grants(&codex, MANIFEST);
}

fn assert_grants(codex: &Value, manifest: &str) {
    let published: Value = serde_json::from_str(manifest).unwrap();
    let tools = published["mcp"]["tools"].as_array().unwrap();
    let grants = codex["mcp_servers"]["achan"]["tools"].as_object().unwrap();
    assert_eq!(grants.len(), tools.len());
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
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
    assert_eq!(preview.as_array().unwrap().len(), 2 * (1 + SKILLS.len()));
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
            x["code"] == "achan-workspace-unset"
                && x["repair"].as_str().is_some_and(|s| {
                    s.contains("asuite sync --tools achan")
                        && s.contains("[tools.achan]\nworkspace =")
                })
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
    fs::create_dir_all(opencode.parent().unwrap().join("skills")).unwrap();
    fs::write(&opencode, b"{ \"mcp\": {} }\n").unwrap();
    let before = home_snapshot(&f.home);
    for (dir, change) in [("first workspace", "add"), ("second", "replace")] {
        let root = f._temp.path().join(dir);
        fs::create_dir(&root).unwrap();
        let config = format!("version = 1\n[tools.achan]\nworkspace = {}\n", json!(root));
        fs::write(&file, &config).unwrap();
        let previous = home_snapshot(&f.home);
        assert_eq!(sync(&f, &[]), json!([]));
        assert_eq!(sync(&f, &["--apply"]), json!([]));
        let preview = sync(&f, &["--tools", "achan"]);
        assert_eq!(home_snapshot(&f.home), previous);
        for host in ["claude", "codex"] {
            assert_eq!(find(&preview, host, "achan")["change"], change);
        }
        assert_eq!(sync(&f, &["--tools", "achan", "--apply"]), preview);
        assert_entries(&f, json!(["mcp", "--workspace", root]));
        let config_json: Value = serde_json::from_slice(&fs::read(&opencode).unwrap()).unwrap();
        assert_eq!(
            config_json["mcp"]["achan"]["command"],
            json!([f.store.home().join("bin/achan"), "mcp", "--workspace", root])
        );
        let after = home_snapshot(&f.home);
        let repeated = sync(&f, &["--tools", "achan", "--apply"]);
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
                    && x["detail"].as_str().unwrap().contains("ACHAN_WORKSPACE")
                    && x["repair"] == "asuite update achan")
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
    let preview = sync(&f, &["--tools", "achan"]);
    assert_eq!(home_snapshot(&f.home), installed);
    for host in ["claude", "codex"] {
        assert_eq!(find(&preview, host, "achan")["change"], "replace");
    }
    assert_eq!(sync(&f, &["--tools", "achan", "--apply"]), preview);
    assert_entries(&f, json!(["mcp"]));
    sync(&f, &["--tools", "achan", "--undo"]);
    assert_eq!(home_snapshot(&f.home), before);
}

#[test]
fn achan_upgrade_links_only_selected_host() {
    let f = ACHAN.fixture();
    ACHAN.install_version_into(&f, "0.1.1");
    fs::create_dir(f.home.join(".claude")).unwrap();
    let root = f.home.join(".codex/skills");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("keep"), "foreign").unwrap();
    let before = home_snapshot(&f.home);
    let claude = f.home.join(".claude.json");
    let untouched = fs::read(&claude).unwrap();
    let codex =
        || toml::from_str(&fs::read_to_string(f.home.join(".codex/config.toml")).unwrap()).unwrap();
    let named = |args: &[&str]| {
        sync(
            &f,
            &[&["--tools", "achan", "--hosts", "codex"][..], args].concat(),
        )
    };
    let first = named(&["--apply"]);
    assert_eq!(first.as_array().unwrap().len(), 1);
    assert_eq!(find(&first, "codex", "achan")["change"], "add");
    assert_grants(&codex(), OLDER_MANIFEST);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    ACHAN.archive(&f, VERSION, &["achan"]);
    f.checked(&["update", "achan", "--json"]);
    let old = home_snapshot(&f.home);
    let preview = named(&[]);
    assert_eq!(home_snapshot(&f.home), old);
    assert_eq!(preview.as_array().unwrap().len(), 1 + SKILLS.len());
    assert_eq!(find(&preview, "codex", "achan")["change"], "replace");
    assert_eq!(named(&["--apply"]), preview);
    assert_grants(&codex(), MANIFEST);
    let package = f.store.version_dir("achan", &VERSION.parse().unwrap());
    let status = f.checked(&["status", "--json"]);
    let tool = status["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "achan")
        .unwrap();
    let aligned = tool["skills"].as_array().unwrap();
    for name in SKILLS {
        let link = root.join(name);
        assert_eq!(find(&preview, "skill:codex", name)["change"], "add");
        assert!(link.is_symlink() && link.join("SKILL.md").is_file());
        assert_eq!(
            link.canonicalize().unwrap(),
            package.join("skills").join(name)
        );
        assert!(
            aligned
                .iter()
                .any(|row| row["file"] == json!(link) && row["state"] == "aligned")
        );
    }
    assert!(!f.home.join(".claude/skills").exists());
    assert_eq!(fs::read(claude).unwrap(), untouched);
    let after = home_snapshot(&f.home);
    let repeated = named(&["--apply"]);
    assert_eq!(repeated.as_array().unwrap().len(), 1 + SKILLS.len());
    assert!(
        repeated
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["change"] == "unchanged")
    );
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    assert_eq!(home_snapshot(&f.home), after);
    named(&["--undo"]);
    assert_eq!(home_snapshot(&f.home), before);
}

#[test]
fn achan_preserves_unmanaged_skill() {
    let f = installed();
    let dir = f.home.join(".codex/skills/achan-fetch");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), "foreign").unwrap();
    let before = home_snapshot(&f.home);
    let args = ["--hosts", "codex", "--tools", "achan"];
    let preview = sync(&f, &args);
    let collision = find(&preview, "skill:codex", "achan-fetch");
    assert_eq!(collision["change"], "refused");
    assert_eq!(collision["code"], "unmanaged-skill-target");
    assert_eq!(home_snapshot(&f.home), before);
    let applied = super::ajob::refused(&f, &[&args[..], &["--apply"]].concat());
    assert_eq!(find(&applied, "skill:codex", "achan-fetch"), collision);
    assert_eq!(fs::read_to_string(dir.join("SKILL.md")).unwrap(), "foreign");
    sync(&f, &[&args[..], &["--undo"]].concat());
    assert_eq!(home_snapshot(&f.home), before);
}

#[test]
fn achan_default_sync_skips_skills_and_undo_removes_owned_links() {
    let f = installed();
    let before = home_snapshot(&f.home);
    assert_eq!(sync(&f, &[]), json!([]));
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    assert_eq!(home_snapshot(&f.home), before);

    let applied = sync(&f, &["--tools", "achan", "--apply"]);
    let after = home_snapshot(&f.home);
    assert_eq!(sync(&f, &[]), json!([]));
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    assert_eq!(home_snapshot(&f.home), after);
    let undo = sync(&f, &["--undo"]);
    for host in ["claude", "codex"] {
        let target = format!("skill:{host}");
        for name in SKILLS {
            assert_eq!(find(&applied, &target, name)["change"], "add");
            assert_eq!(find(&undo, &target, name)["change"], "removed");
        }
    }
    assert_eq!(home_snapshot(&f.home), before);
}

#[test]
fn achan_default_sync_preserves_owned_entry() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let workspace = f.home.join("project");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        &file,
        format!("[tools.achan]\nworkspace = {}\n", json!(workspace)),
    )
    .unwrap();
    // 0.1.29 used the same launcher, arguments and receipt for default and named sync.
    sync(&f, &["--tools", "achan", "--apply"]);
    assert_entries(&f, json!(["mcp", "--workspace", workspace]));
    let receipts = f.store.home().join("receipts");
    let snapshot = || (home_snapshot(&f.home), home_snapshot(&receipts));
    let before = snapshot();
    for config in [
        format!("[tools.achan]\nworkspace = {}\n", json!(f.home)),
        "version = 1\n".into(),
        "[tools.achan]\nworkspace = 1\n".into(),
        "[broken".into(),
    ] {
        fs::write(&file, &config).unwrap();
        assert_eq!(sync(&f, &[]), json!([]));
        assert_eq!(sync(&f, &["--tools", "all", "--apply"]), json!([]));
        assert_eq!(snapshot(), before);
        assert_eq!(fs::read_to_string(&file).unwrap(), config);
    }
    // Explicit undo still uses the receipt even if the settings cannot be parsed.
    let undo = sync(&f, &["--tools", "achan", "--undo"]);
    for host in ["claude", "codex"] {
        assert_eq!(find(&undo, host, "achan")["change"], "removed");
    }
}

#[test]
fn achan_invalid_workspace_does_not_block_default_sync() {
    let f = installed();
    let catalog = super::Catalog::load(f.store.home()).unwrap();
    let version = catalog
        .get("ares")
        .unwrap()
        .pin
        .as_ref()
        .unwrap()
        .to_string();
    f.stage("ares", &version, "exit 0", None);
    f.checked(&["install", "ares", "--version", &version, "--json"]);
    fs::write(
        f.store.home().join("config.toml"),
        "[tools.achan]\nworkspace = \"relative\"\n",
    )
    .unwrap();
    let before = home_snapshot(&f.home);
    let preview = sync(&f, &[]);
    assert_eq!(preview.as_array().unwrap().len(), 2);
    for host in ["claude", "codex"] {
        assert_eq!(find(&preview, host, "ares")["change"], "add");
    }
    // Explicit selection must fail before even the other tool writes.
    let named = f.run(&["sync", "--tools", "ares,achan", "--apply"]);
    assert!(!named.status.success());
    assert!(String::from_utf8_lossy(&named.stderr).contains("tools.achan.workspace"));
    assert_eq!(home_snapshot(&f.home), before);
    assert!(!f.store.home().join("receipts").exists());
    assert_eq!(sync(&f, &["--apply"]), preview);
}

#[test]
fn achan_named_sync_reports_toml_cause() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    fs::write(&file, "[tools.achan]\nworkdir = \"private-parse-input\"\n").unwrap();
    let out = f.run(&["sync", "--tools", "achan", "--apply"]);
    let message = String::from_utf8(out.stderr).unwrap();
    assert!(!out.status.success());
    assert!(
        message.contains(file.to_str().unwrap())
            && message.contains("line 2, column 1")
            && message.contains("unknown field `workdir`, expected `workspace`")
            && !message.contains("workdir =")
            && !message.contains("private-parse-input")
            && !message.contains('^'),
        "{message}"
    );
}

#[test]
fn achan_named_sync_rejects_invalid_config() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let before = home_snapshot(&f.home);
    for setting in [
        json!("relative"),
        json!(f.home.join("missing")),
        json!(file),
        json!(1),
    ] {
        fs::write(&file, format!("[tools.achan]\nworkspace = {setting}\n")).unwrap();
        assert_invalid_config(&f, "tools.achan.workspace");
    }
    fs::write(&file, "[[services]]\nname = \"console\"\ntool = \"acon\"\n").unwrap();
    assert_invalid_config(&f, "missing version = 1 for services");
    fs::write(&file, "[tools.achan]\nworkspace = \"private-parse-input").unwrap();
    assert_invalid_config(&f, "TOML parse error");
    assert_eq!(home_snapshot(&f.home), before);
    assert!(!f.store.home().join("receipts").exists());
}

fn assert_invalid_config(f: &Fixture, cause: &str) {
    for args in [
        &["sync", "--tools", "achan"][..],
        &["sync", "--tools", "achan", "--apply"],
    ] {
        let out = f.run(args);
        let message = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success()
                && message.contains("config.toml")
                && message.contains(cause)
                && !message.contains("private-parse-input"),
            "{args:?}: {message}"
        );
    }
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

fn blocked_registrations() -> Fixture {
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
    // Settle the skill links so the subsequent sync isolates foreign entries.
    sync(&f, &["--tools", "achan", "--apply"]);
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
    f
}

#[test]
fn achan_configured_sync_preserves_foreign_entries() {
    let f = blocked_registrations();
    let receipts = f.store.home().join("receipts");
    let before = (home_snapshot(&f.home), home_snapshot(&receipts));
    assert_eq!(sync(&f, &[]), json!([]));
    fs::write(
        f.store.home().join("config.toml"),
        format!("[tools.achan]\nworkspace = {}\n", json!(f.home)),
    )
    .unwrap();
    let named = sync(&f, &["--tools", "achan"]);
    assert_eq!(named.as_array().unwrap().len(), 3 * (1 + SKILLS.len()));
    assert_eq!(sync(&f, &["--tools", "achan", "--apply"]), named);
    assert_eq!(sync(&f, &[]), json!([]));
    assert_eq!(sync(&f, &["--apply"]), json!([]));
    fs::remove_file(f.store.home().join("config.toml")).unwrap();
    assert_eq!(sync(&f, &["--tools", "achan", "--apply"]), named);
    assert_eq!((home_snapshot(&f.home), home_snapshot(&receipts)), before);
}

#[test]
fn achan_named_sync_reports_existing_entry() {
    let f = blocked_registrations();
    let receipts = f.store.home().join("receipts");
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
