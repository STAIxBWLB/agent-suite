//! A matching apply settles an edited registration without rewriting the host.
use super::{
    Fixture, Target, Value,
    abot::ABOT,
    ajob::{installed, refused, sync},
    find, json, receipt_path,
    workspace_advice::{register_shim, snapshot},
};
use std::{fs, os::unix::fs::MetadataExt, path::Path};
use suite_hosts::receipt::read_receipt;

fn edited(host: &str, container: &str) -> (Fixture, Target, String) {
    let f = installed();
    let file = f.home.join(match host {
        "claude" => ".claude.json",
        "codex" => ".codex/config.toml",
        "jcode" => ".jcode/mcp.json",
        _ => unreachable!(),
    });
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let original = if host == "codex" {
        "# keep\nstyle = 'old'\n[mcp_servers.other]\ncommand = 'before'\n".to_owned()
    } else {
        format!(
            "{{ \"style\": \"old\", \"{container}\": {{\"other\": {{\"command\":\"before\"}}}} }}\n"
        )
    };
    fs::write(&file, &original).unwrap();
    let setting = |name: &str| {
        let dir = f.home.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(
            f.store.home().join("config.toml"),
            format!("[tools.ajob]\nworkspace = {}\n", json!(dir)),
        )
        .unwrap();
    };
    setting("first");
    let added = sync(&f, &["--hosts", host, "--tools", "ajob", "--apply"]);
    assert_eq!(find(&added, host, "ajob")["change"], "add");
    let foreign = |text: &str| {
        text.replace("'old'", "'new'")
            .replace("'before'", "'after'")
            .replace("\"old\"", "\"new\"")
            .replace("\"before\"", "\"after\"")
    };
    let mut live = foreign(&fs::read_to_string(&file).unwrap());
    if host == "jcode" && container == "mcpServers" {
        live = live.replace("\"servers\"", "\"mcpServers\"");
    }
    setting("second");
    let matching = live.replace("/first\"", "/second\"");
    assert_ne!(live, matching);
    fs::write(&file, matching).unwrap();
    (
        f,
        Target {
            host: host.into(),
            file,
            name: "ajob".into(),
        },
        foreign(&original),
    )
}

fn inode(file: &Path) -> u64 {
    fs::metadata(file).unwrap().ino()
}

fn apply_then_undo(host: &str, container: &str) {
    let (f, target, expected) = edited(host, container);
    let file = &target.file;
    let path = receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let stored = || read_receipt(&path, &target).unwrap().1.unwrap();
    let previous = stored();
    let live = fs::read(file).unwrap();
    let host_inode = inode(file);
    let args = ["--hosts", host, "--tools", "ajob"];
    let before = snapshot(&f);
    let planned = sync(&f, &args);
    assert_eq!(snapshot(&f), before);
    assert_eq!(
        find(&planned, host, "ajob")["change"],
        "unchanged",
        "{planned}"
    );
    assert_eq!(sync(&f, &[&args[..], &["--apply"]].concat()), planned);
    assert_eq!(fs::read(file).unwrap(), live);
    assert_eq!(inode(file), host_inode);
    let refreshed = stored();
    let undo = f.run(&[&["sync", "--json"][..], &args, &["--undo"]].concat());
    let actions: Value = serde_json::from_slice(&undo.stdout).unwrap();
    assert!(
        undo.status.success(),
        "receipt unchanged = {}, undo = {actions}",
        previous == refreshed
    );
    assert_eq!(find(&actions, host, "ajob")["change"], "removed");
    assert!(!path.exists());
    assert_eq!(fs::read_to_string(file).unwrap(), expected);
    assert_eq!(refreshed.origin, previous.origin);
    assert_eq!(refreshed.after.decode().unwrap().unwrap(), live);
    assert_eq!(
        refreshed.before.decode().unwrap().unwrap(),
        expected.as_bytes()
    );
}

#[test]
fn an_alias_added_with_a_foreign_entry_survives_undo() {
    let f = installed();
    let file = f.home.join(".jcode/mcp.json");
    fs::create_dir(file.parent().unwrap()).unwrap();
    let args = ["--hosts", "jcode", "--tools", "ajob"];
    let write = [&args[..], &["--apply"]].concat();
    sync(&f, &write);
    let dir = f.home.join("jobs");
    fs::create_dir(&dir).unwrap();
    fs::write(
        f.store.home().join("config.toml"),
        format!("[tools.ajob]\nworkspace = {}\n", json!(dir)),
    )
    .unwrap();
    let mut live: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let mut entry = live["servers"]["ajob"].take();
    entry["args"] = json!(["mcp", "--workspace", dir]);
    let edited = json!({"mcpServers": {"ajob": entry, "other": {"command":"keep"}}});
    fs::write(&file, edited.to_string()).unwrap();
    assert_eq!(sync(&f, &write)[0]["change"], "unchanged");
    sync(&f, &[&args[..], &["--undo"]].concat());
    let kept: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(kept, json!({"mcpServers":{"other":{"command":"keep"}}}));
}

fn refresh_second_jcode_entry(start: &str, original_name: Option<&str>) {
    let f = super::pending_hold::pair();
    let file = f.home.join(".jcode/mcp.json");
    fs::create_dir(file.parent().unwrap()).unwrap();
    fs::write(&file, start).unwrap();
    sync(&f, &["--hosts", "jcode", "--tools", "achan", "--apply"]);
    let first = fs::read_to_string(&file).unwrap();
    let args = ["--hosts", "jcode", "--tools", "ajob"];
    let apply = [&args[..], &["--apply"]].concat();
    let workspace = |name: &str| {
        let dir = f.home.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(
            f.store.home().join("config.toml"),
            format!("[tools.ajob]\nworkspace = {}\n", json!(dir)),
        )
        .unwrap();
    };
    workspace("first");
    sync(&f, &apply);
    let target = Target {
        host: "jcode".into(),
        name: "ajob".into(),
        file: file.clone(),
    };
    let path = receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let stored = read_receipt(&path, &target).unwrap().1.unwrap();
    let origin = stored.origin.unwrap();
    assert_eq!(origin.container, original_name.is_some());
    assert_eq!(origin.container_name.as_deref(), original_name);
    assert_eq!(stored.before.decode().unwrap().unwrap(), first.as_bytes());

    // The first registration is in the second receipt's before image, even
    // when there was no container before either tool was registered.
    workspace("second");
    let live = fs::read_to_string(&file)
        .unwrap()
        .replace("\"servers\"", "\"mcpServers\"")
        .replace("/first\"", "/second\"")
        .replace("\"old\"", "\"new\"");
    fs::write(&file, &live).unwrap();
    assert_eq!(sync(&f, &apply)[0]["change"], "unchanged");
    assert_eq!(fs::read_to_string(&file).unwrap(), live);
    assert_eq!(
        sync(&f, &[&args[..], &["--undo"]].concat())[0]["change"],
        "removed"
    );
    let expected = first.replace("\"old\"", "\"new\"").replace(
        "\"servers\"",
        &json!(original_name.unwrap_or("mcpServers")).to_string(),
    );
    assert_eq!(fs::read_to_string(file).unwrap(), expected);
}

#[test]
fn shared_jcode_refresh_keeps_the_live_name_when_suite_created_the_container() {
    refresh_second_jcode_entry("{ \"style\": \"old\" }\r\n", None);
}

#[test]
fn shared_jcode_refresh_restores_the_original_container_name() {
    for key in ["servers", "mcpServers"] {
        let start = format!("{{ \"style\": \"old\", \"{key}\": {{}} }}\r\n");
        refresh_second_jcode_entry(&start, Some(key));
    }
}

/// Register one at a time so the second receipt's before image contains
/// the first tool. Only rename the live container, with no intervening apply.
fn renamed_jcode_pair(start: Option<&str>) -> (Fixture, Target, String) {
    let f = super::pending_hold::pair();
    let file = f.home.join(".jcode/mcp.json");
    fs::create_dir(file.parent().unwrap()).unwrap();
    if let Some(start) = start {
        fs::write(&file, start).unwrap();
    }
    let register = |id: &str| {
        let added = sync(&f, &["--hosts", "jcode", "--tools", id, "--apply"]);
        assert_eq!(find(&added, "jcode", id)["change"], "add");
    };
    register("achan");
    let first = fs::read_to_string(&file).unwrap();
    register("ajob");
    let both = fs::read_to_string(&file).unwrap();
    let live = both.replace("\"servers\"", "\"mcpServers\"");
    assert_ne!(live, both);
    fs::write(&file, live).unwrap();
    (
        f,
        Target {
            host: "jcode".into(),
            name: "ajob".into(),
            file,
        },
        first,
    )
}

fn remove_jcode(f: &Fixture, tool: &str) {
    let removed = sync(f, &["--hosts", "jcode", "--tools", tool, "--undo"]);
    assert_eq!(find(&removed, "jcode", tool)["change"], "removed");
}

#[test]
fn ordinary_jcode_undo_keeps_the_live_alias_until_the_last_entry() {
    for start in [Some("{ \"style\" : \"keep\" }\r\n"), None] {
        let (f, target, first) = renamed_jcode_pair(start);
        remove_jcode(&f, "ajob");
        let expected = first.replace("\"servers\"", "\"mcpServers\"");
        assert_eq!(fs::read_to_string(&target.file).unwrap(), expected);
        remove_jcode(&f, "achan");
        if let Some(start) = start {
            assert_eq!(fs::read_to_string(&target.file).unwrap(), start);
        } else {
            assert!(!target.file.try_exists().unwrap());
        }
    }
}

#[test]
fn ordinary_jcode_undo_restores_the_recorded_name() {
    for key in ["servers", "mcpServers"] {
        let start = format!("{{ \"{key}\": {{}} }}\r\n");
        let (f, target, first) = renamed_jcode_pair(Some(&start));
        remove_jcode(&f, "ajob");
        let expected = first.replace("\"servers\"", &json!(key).to_string());
        assert_eq!(fs::read_to_string(&target.file).unwrap(), expected);
        remove_jcode(&f, "achan");
        assert_eq!(fs::read_to_string(&target.file).unwrap(), start);
    }
}

#[test]
fn ordinary_jcode_undo_without_an_origin_uses_its_before_image() {
    let (f, target, first) = renamed_jcode_pair(None);
    let path = receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let (image, stored) = read_receipt(&path, &target).unwrap();
    let mut stored = stored.unwrap();
    stored.origin = None;
    suite_hosts::receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    remove_jcode(&f, "ajob");
    assert_eq!(fs::read_to_string(target.file).unwrap(), first);
}

#[test]
fn ordinary_jcode_undo_resumes_the_recorded_result() {
    use suite_hosts::receipt::{Image, Operation, Pending, image_digest, write_receipt};
    for key in ["servers", "mcpServers"] {
        let (f, target, first) = renamed_jcode_pair(None);
        let path = receipt_path(&f.store.home().join("receipts"), &target).unwrap();
        let (image, stored) = read_receipt(&path, &target).unwrap();
        let mut stored = stored.unwrap();
        let live = fs::read(&target.file).unwrap();
        let mode = stored.after.mode;
        let digest = |bytes: &[u8]| image_digest(&Image::new(bytes, mode)).unwrap();
        let undo = |result: &str| Pending {
            kind: Operation::Undo,
            start: digest(&live),
            result: digest(result.as_bytes()),
        };
        // Neither candidate matches this result. Keep the journal and file.
        stored.pending = Some(undo("{}"));
        let journal = write_receipt(&path, &image, Some(&stored)).unwrap();
        let before = snapshot(&f);
        let actions = refused(&f, &["--hosts", "jcode", "--tools", "ajob", "--undo"]);
        assert_eq!(find(&actions, "jcode", "ajob")["code"], "pending-operation");
        assert_eq!(snapshot(&f), before);

        // Older versions recorded servers. A new undo records the live name.
        let expected = first.replace("\"servers\"", &json!(key).to_string());
        stored.pending = Some(undo(&expected));
        write_receipt(&path, &journal, Some(&stored)).unwrap();
        remove_jcode(&f, "ajob");
        assert_eq!(fs::read_to_string(target.file).unwrap(), expected);
        assert!(!path.try_exists().unwrap());
    }
}

#[test]
fn matching_apply_allows_immediate_undo_in_json() {
    apply_then_undo("claude", "mcpServers");
}

#[test]
fn matching_apply_allows_immediate_undo_in_toml() {
    apply_then_undo("codex", "mcp_servers");
}

#[test]
fn matching_apply_allows_immediate_undo_under_servers() {
    apply_then_undo("jcode", "servers");
}

#[test]
fn matching_apply_allows_immediate_undo_under_the_alias() {
    apply_then_undo("jcode", "mcpServers");
}

#[test]
fn matching_apply_clears_doctor_drift_and_a_second_apply_writes_nothing() {
    let (f, target, _) = edited("claude", "mcpServers");
    let path = receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let drift = || {
        let report = f.checked(&["doctor", "--read-only", "--json"]);
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| {
                finding["code"] == "host-entry-drift"
                    && finding["detail"]
                        .as_str()
                        .unwrap()
                        .contains(target.file.to_str().unwrap())
            })
    };
    assert!(drift(), "missing host-entry-drift before apply");
    let args = ["--hosts", "claude", "--tools", "ajob", "--apply"];
    let applied = sync(&f, &args);
    assert!(!drift(), "host-entry-drift persists after matching apply");
    let state = || (snapshot(&f), inode(&target.file), inode(&path));
    let settled = state();
    assert_eq!(sync(&f, &args), applied);
    assert_eq!(state(), settled);
}

#[test]
fn an_unrelated_edit_still_blocks_apply_and_undo() {
    let (f, target, _) = edited("codex", "mcp_servers");
    let text = fs::read_to_string(&target.file).unwrap();
    fs::write(&target.file, text.replace("/second\"", "/third\"")).unwrap();
    let before = snapshot(&f);
    for mode in ["--apply", "--undo"] {
        let actions = refused(&f, &["--hosts", "codex", "--tools", "ajob", mode]);
        assert_eq!(
            find(&actions, "codex", "ajob")["code"],
            "managed-entry-changed"
        );
        assert_eq!(snapshot(&f), before);
    }
}

#[test]
fn the_same_intent_can_still_have_a_stale_recorded_entry() {
    let f = installed();
    // This fixture records the old shim entry with the current direct intent.
    register_shim(&f);
    let file = f.home.join(".claude.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let entry = &mut config["mcpServers"]["ajob"];
    entry["command"] = json!(f.store.home().join("bin/ajob"));
    entry["args"] = json!(["mcp"]);
    fs::write(&file, config.to_string()).unwrap();
    let args = ["--hosts", "claude", "--tools", "ajob"];
    let applied = sync(&f, &[&args[..], &["--apply"]].concat());
    assert_eq!(applied[0]["change"], "unchanged");
    let undo = sync(&f, &[&args[..], &["--undo"]].concat());
    assert_eq!(undo[0]["change"], "removed");
}

#[test]
fn refreshing_an_ordinary_tool_restores_a_prior_entry() {
    let f = ABOT.installed_fixture();
    let file = f.home.join(".claude.json");
    let prior = r#"{ "mcpServers": {"abot": { "command": "prior" }}, "style": "old" }"#;
    fs::write(&file, prior).unwrap();
    let args = ["--hosts", "claude", "--tools", "abot"];
    let installed = sync(&f, &[&args[..], &["--apply"]].concat());
    assert_eq!(find(&installed, "claude", "abot")["change"], "replace");
    let command = json!(f.store.home().join("bin/abot"));
    let edited = prior.replace("\"old\"", "\"new\"").replace(
        r#"{ "command": "prior" }"#,
        &format!(r#"{{"type":"stdio","command":{command},"args":["mcp"]}}"#),
    );
    fs::write(&file, &edited).unwrap();
    let applied = sync(&f, &[&args[..], &["--direct", "--apply"]].concat());
    assert_eq!(find(&applied, "claude", "abot")["change"], "unchanged");
    assert_eq!(fs::read_to_string(&file).unwrap(), edited);
    let restored = sync(&f, &[&args[..], &["--undo"]].concat());
    assert_eq!(find(&restored, "claude", "abot")["change"], "restored");
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        prior.replace("\"old\"", "\"new\"")
    );
}
