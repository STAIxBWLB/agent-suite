//! Spec #304. Older achan manifests declare the same panel but ignore the workspace.
use super::{
    super::{
        ajob::{refused, sync},
        ajob_console::stage_plugin,
    },
    ACHAN, Fixture, MANIFEST, SKILLS, Value, assert_entries, find, home_snapshot, installed, json,
};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

const NAMED: [&str; 2] = ["--tools", "achan"];
const APPLY: [&str; 3] = ["--tools", "achan", "--apply"];
const UNDO: [&str; 3] = ["--tools", "achan", "--undo"];

fn stage(f: &Fixture, version: &str) {
    // Vary only the version of the published manifest to isolate the cutoff.
    let mut manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    manifest["version"] = json!(version);
    f.stage_with(
        "achan",
        version,
        &format!("echo 'achan {version}'"),
        Some(manifest),
        |root| {
            fs::create_dir(root.join("console")).unwrap();
            fs::write(root.join("console/plugin.ts"), "// fixture\n").unwrap();
            for name in SKILLS {
                let dir = root.join("skills").join(name);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("SKILL.md"), name).unwrap();
            }
        },
    );
}

fn with_panel() -> Fixture {
    let f = installed();
    stage(&f, "0.1.12");
    f.checked(&["install", "achan", "--version", "0.1.12", "--json"]);
    f
}

fn console(f: &Fixture) -> PathBuf {
    f.home.parent().unwrap().join("hub/console")
}

fn set(f: &Fixture, name: &str) -> PathBuf {
    let directory = f.home.parent().unwrap().join(name);
    fs::create_dir(&directory).unwrap();
    let config = format!("[tools.achan]\nworkspace = {}\n", json!(directory));
    fs::write(f.store.home().join("config.toml"), config).unwrap();
    directory
}

fn changes(actions: &Value) -> Vec<(PathBuf, &str)> {
    actions
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["target"] == "console" && row["tool"] == "achan")
        .map(|row| {
            (
                row["file"].as_str().unwrap().into(),
                row["change"].as_str().unwrap(),
            )
        })
        .collect()
}

fn finding(report: &Value, code: &str) -> Option<Value> {
    report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["code"] == code)
        .cloned()
}

#[test]
fn named_sync_registers_the_panel_and_undo_restores_the_hosts() {
    let f = with_panel();
    stage_plugin(&f, "0.5.0");
    let root = console(&f);
    let file = root.join("workspaces/achan.json");
    let panel = root.join("plugins/achan.json");
    let directory = set(&f, "channel workspace");
    let before = home_snapshot(&f.home);
    let empty = home_snapshot(&root);
    let preview = sync(&f, &NAMED);
    assert_eq!(
        changes(&preview),
        [(file.clone(), "add"), (panel.clone(), "add")]
    );
    assert_eq!(home_snapshot(&root), empty);
    assert_eq!(home_snapshot(&f.home), before);
    sync(&f, &["--apply"]);
    assert_eq!(home_snapshot(&root), empty);
    assert_eq!(sync(&f, &APPLY), preview);
    let content: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(content, json!({"api": 1, "workspace": directory}));
    assert!(fs::read_to_string(&panel).unwrap().contains("0.1.12"));
    assert_entries(&f, json!(["mcp", "--workspace", directory]));
    for host in [".claude", ".codex"] {
        for name in SKILLS {
            assert!(f.home.join(host).join("skills").join(name).is_symlink());
        }
    }
    let after = home_snapshot(&f.home);
    assert!(
        sync(&f, &APPLY)
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["change"] == "unchanged")
    );
    assert_eq!(home_snapshot(&f.home), after);
    let saved = [fs::read(&file).unwrap(), fs::read(&panel).unwrap()];
    set(&f, "different");
    for args in [
        &["--apply"][..],
        &["--tools", "ajob", "--hosts", "console", "--apply"],
    ] {
        sync(&f, args);
        assert_eq!([fs::read(&file).unwrap(), fs::read(&panel).unwrap()], saved);
    }
    assert!(root.join("plugins/ajob.json").is_file());
    assert_eq!(
        changes(&sync(&f, &UNDO)),
        [(panel.clone(), "removed"), (file.clone(), "removed")]
    );
    assert!(!file.exists() && !panel.exists());
    assert!(root.join("plugins/ajob.json").is_file());
    assert_eq!(home_snapshot(&f.home), before);
}

#[test]
fn the_workspace_follows_the_setting_and_the_panel_stays_registered() {
    let f = with_panel();
    let file = console(&f).join("workspaces/achan.json");
    let panel = console(&f).join("plugins/achan.json");
    set(&f, "first");
    sync(&f, &APPLY);
    let second = set(&f, "second");
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    assert!(finding(&doctor, "achan-console-unavailable").is_none());
    assert_eq!(
        finding(&doctor, "console-workspace-skew").unwrap()["repair"],
        "asuite sync --hosts console --tools achan --apply"
    );
    assert_eq!(
        changes(&sync(&f, &APPLY)),
        [(file.clone(), "replace"), (panel.clone(), "unchanged")]
    );
    let content: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(content["workspace"], json!(second));
    fs::remove_file(f.store.home().join("config.toml")).unwrap();
    assert_eq!(
        changes(&sync(&f, &APPLY)),
        [(file.clone(), "remove"), (panel.clone(), "unchanged")]
    );
    assert!(!file.exists() && panel.is_file());
    assert_entries(&f, json!(["mcp"]));
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    assert!(finding(&doctor, "achan-console-unavailable").is_none());
    assert!(
        !finding(&doctor, "achan-workspace-unset").unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("unregistered")
    );
}

#[test]
fn a_handwritten_workspace_is_skipped_and_an_edited_one_is_refused() {
    let f = with_panel();
    let configured = set(&f, "channels");
    let root = console(&f).join("workspaces");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let file = root.join("achan.json");
    let manual = json!({"api": 1, "workspace": configured}).to_string();
    fs::write(&file, &manual).unwrap();
    let actions = sync(&f, &APPLY);
    let skipped = find(&actions, "console", "achan");
    assert_eq!(skipped["change"], "skipped");
    assert_eq!(skipped["code"], "existing-console-workspace");
    assert!(console(&f).join("plugins/achan.json").is_file());
    sync(&f, &UNDO);
    assert_eq!(fs::read_to_string(&file).unwrap(), manual);

    fs::remove_file(&file).unwrap();
    sync(&f, &APPLY);
    fs::write(&file, "edited").unwrap();
    assert_eq!(changes(&refused(&f, &APPLY)), [(file.clone(), "refused")]);
    assert_eq!(fs::read_to_string(file).unwrap(), "edited");
}

#[test]
fn an_unsafe_panel_blocks_achan_entries_and_links_before_the_first_write() {
    let f = with_panel();
    set(&f, "channels");
    fs::set_permissions(
        f.store.package_dir("achan"),
        fs::Permissions::from_mode(0o775),
    )
    .unwrap();
    let hosts = home_snapshot(&f.home);
    let panels = home_snapshot(&console(&f));
    for actions in [sync(&f, &NAMED), refused(&f, &APPLY)] {
        assert_eq!(
            find(&actions, "console", "achan")["code"],
            "console-module-unsafe"
        );
        assert_eq!(find(&actions, "codex", "achan")["change"], "skipped");
    }
    assert_eq!(home_snapshot(&f.home), hosts);
    assert_eq!(home_snapshot(&console(&f)), panels);
}

#[test]
fn only_a_supported_active_release_can_register_the_panel() {
    let f = installed();
    let root = console(&f);
    let empty = home_snapshot(&root);
    set(&f, "channels");
    stage(&f, "0.1.11");
    f.checked(&["install", "achan", "--version", "0.1.11", "--json"]);
    assert!(changes(&sync(&f, &APPLY)).is_empty());
    assert_eq!(home_snapshot(&root), empty);
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    let advice = finding(&doctor, "achan-console-unavailable").unwrap();
    assert!(
        advice["detail"]
            .as_str()
            .unwrap()
            .contains("does not read the workspace")
    );
    assert_eq!(advice["repair"], "asuite update achan");

    stage(&f, "0.1.12");
    fs::write(f.home.parent().unwrap().join("assets/latest"), "0.1.12").unwrap();
    f.checked(&["update", "achan", "--json"]);
    assert_eq!(home_snapshot(&root), empty);
    sync(&f, &APPLY);
    assert!(
        root.join("plugins/achan.json").is_file() && root.join("workspaces/achan.json").is_file()
    );
    let registered = home_snapshot(&root);
    let rollback = f.run(&["rollback", "achan"]);
    let undo = "asuite sync --hosts console --tools achan --undo";
    assert!(rollback.status.success());
    assert!(
        String::from_utf8([rollback.stdout, rollback.stderr].concat())
            .unwrap()
            .contains(undo)
    );
    assert_eq!(home_snapshot(&root), registered);
    for args in [
        &["status", "--json"][..],
        &["doctor", "--read-only", "--json"],
    ] {
        assert_eq!(
            finding(&f.checked(args), "console-version-skew").unwrap()["repair"],
            undo
        );
    }
    sync(&f, &UNDO);
    assert!(
        !root.join("plugins/achan.json").exists() && !root.join("workspaces/achan.json").exists()
    );
}

#[test]
fn undo_also_removes_a_workspace_left_without_a_registration() {
    let f = with_panel();
    set(&f, "channels");
    sync(&f, &APPLY);
    let root = console(&f);
    let receipts = f.store.home().join("receipts");
    suite_hosts::console::undo_unshared(&root.join("plugins"), &receipts, "achan", || true)
        .unwrap();
    f.checked(&["rollback", "achan", "--json"]);
    assert!(root.join("workspaces/achan.json").is_file());
    sync(&f, &UNDO);
    assert!(!root.join("workspaces/achan.json").exists());
}

#[test]
fn a_binary_only_release_also_gets_update_advice() {
    let f = ACHAN.fixture();
    ACHAN.install_version_into(&f, "0.1.0");
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    assert_eq!(
        finding(&doctor, "achan-console-unavailable").unwrap()["repair"],
        "asuite update achan"
    );
}
