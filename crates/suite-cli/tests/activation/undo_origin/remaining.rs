use super::{Hosts, ORDERS, Value, ajob, fs, json, sync};
use std::path::{Path, PathBuf};
use suite_hosts::receipt::{self, Image, Receipt, Target, receipt_path};

fn jcode(hosts: &Hosts, tools: &str, action: &str) -> Value {
    let results = sync(&hosts.f, &["--hosts", "jcode", "--tools", tools, action]);
    assert_eq!(
        results.as_array().unwrap().len(),
        tools.split(',').count(),
        "{results}"
    );
    results
}

#[test]
fn undo_jcode_container_names() {
    jcode_round_trips("{ \"mcpServers\": {\"foreign\":{\"command\":\"keep\"}} }\r\n");
}

const FOREIGN_ALIAS: &str = r#""mcpServers": { "foreign": {"command":"keep"} }"#;

fn reintroduce_alias(file: &Path) {
    let installed = fs::read_to_string(file).unwrap();
    let prefix = installed.trim_end().strip_suffix('}').unwrap();
    fs::write(file, format!("{prefix},{FOREIGN_ALIAS}}}")).unwrap();
}

const OWNED_ACTIONS: &[&str] = &["preview", "--apply", "--undo"];

fn assert_jcode_refuses_both(hosts: &Hosts, tools: &str, actions: &[&str]) {
    let file = hosts.f.home.join(".jcode/mcp.json");
    let receipts = hosts.f.store.home().join("receipts");
    let snapshot = || {
        (
            fs::read(&file).unwrap(),
            receipts
                .exists()
                .then(|| super::super::home_snapshot(&receipts)),
        )
    };
    let before = snapshot();
    for &action in actions {
        let mut args = vec!["--hosts", "jcode", "--tools", tools];
        if tools == "amem" && action != "--undo" {
            args.push("--direct");
        }
        let results = if action == "preview" {
            sync(&hosts.f, &args)
        } else {
            args.push(action);
            ajob::refused(&hosts.f, &args)
        };
        assert_eq!(snapshot(), before, "{tools} {action}");
        let rows = results.as_array().unwrap();
        assert_eq!(rows.len(), tools.split(',').count(), "{results}");
        for row in rows {
            assert_jcode_advice(row);
        }
    }
}

fn assert_jcode_advice(row: &Value) {
    assert_eq!(row["change"], "refused", "{row}");
    let reason = row["reason"].as_str().unwrap();
    for phrase in [
        "servers",
        "mcpServers",
        "entries in one object",
        "remove the other",
        "rerun the command",
    ] {
        assert!(reason.contains(phrase), "{reason}");
    }
}

fn assert_jcode_no_receipt(hosts: &Hosts, tool: &str) {
    let file = hosts.f.home.join(".jcode/mcp.json");
    let receipts = hosts.f.store.home().join("receipts");
    let snapshot = || {
        receipts
            .exists()
            .then(|| super::super::home_snapshot(&receipts))
    };
    let before = fs::read(&file).unwrap();
    let saved = snapshot();
    let skipped = jcode(hosts, tool, "--undo");
    assert_eq!(skipped[0]["change"], "unchanged", "{skipped}");
    assert_eq!(skipped[0]["code"], "no-receipt", "{skipped}");
    assert_eq!(fs::read(file).unwrap(), before);
    assert_eq!(snapshot(), saved);
}

#[test]
fn undo_jcode_refuses_both_names_from_the_start() {
    let hosts = Hosts::new();
    let file = hosts.f.home.join(".jcode/mcp.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    for text in [
        r#"{"mcpServers":{},"servers":{}}"#,
        r#"{"servers":{},"mcpServers":{}}"#,
    ] {
        fs::write(&file, text).unwrap();
        assert_jcode_refuses_both(&hosts, "achan", &["preview", "--apply"]);
        assert_jcode_no_receipt(&hosts, "achan");
    }
}

#[test]
fn undo_jcode_skips_malformed_config_without_a_receipt() {
    let hosts = Hosts::new();
    let file = hosts.f.home.join(".jcode/mcp.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, r#"{"servers":"#).unwrap();
    assert_jcode_no_receipt(&hosts, "achan");
}

fn check_jcode_receipts(hosts: &Hosts, tools: &str) {
    let paths = hosts.entry_receipts();
    assert_eq!(paths.len(), tools.split(',').count());
    assert_jcode_refuses_both(hosts, tools, OWNED_ACTIONS);
    for path in paths {
        let mut stored: Receipt = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let origin = stored.origin.as_mut().unwrap();
        assert!(origin.container_name.take().is_some());
        fs::write(path, serde_json::to_vec(&stored).unwrap()).unwrap();
    }
    assert_jcode_refuses_both(hosts, tools, OWNED_ACTIONS);
}

#[test]
fn undo_jcode_refuses_a_reintroduced_alias_for_one_and_two_tools() {
    for (start, tools) in [
        (r#"{"servers":{}}"#, "achan"),
        (r#"{"mcpServers":{}}"#, "achan"),
        (r#"{"mcpServers":{}}"#, "achan,ajob"),
    ] {
        let hosts = Hosts::new();
        let file = hosts.f.home.join(".jcode/mcp.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, start).unwrap();
        jcode(&hosts, tools, "--apply");
        hosts.workspace(1);
        reintroduce_alias(&file);
        check_jcode_receipts(&hosts, tools);
    }
}

#[test]
fn undo_jcode_refuses_both_names_before_cancelling_an_apply() {
    let hosts = Hosts::new();
    let file = hosts.f.home.join(".jcode/mcp.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, r#"{"mcpServers":{}}"#).unwrap();
    jcode(&hosts, "achan", "--apply");
    reintroduce_alias(&file);
    let path = hosts.entry_receipts().pop().unwrap();
    let mut stored: Receipt = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let current = Image::new(fs::read(&file).unwrap(), stored.after.mode);
    stored.pending = Some(receipt::Pending {
        kind: receipt::Operation::Apply,
        start: receipt::image_digest(&current).unwrap(),
        result: receipt::image_digest(&stored.after).unwrap(),
    });
    fs::write(path, serde_json::to_vec(&stored).unwrap()).unwrap();
    assert_jcode_refuses_both(&hosts, "achan", OWNED_ACTIONS);
}

// Adopt the MCP change from the tagged agent-mem receipt under Jcode's alias.
fn jcode_legacy() -> (Hosts, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let catalog = format!(
        "{}mcp = {{ server = \"amem\" }}\n",
        super::super::tool_catalog("1.0.0").replace("fixture", "amem")
    );
    let f = super::Fixture::new(&catalog);
    f.stage("amem", "1.0.0", "exit 0", None);
    f.checked(&["install", "amem", "--json"]);
    let file = f.home.join(".jcode/mcp.json");
    let receipts = f.store.home().join("receipts");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::create_dir_all(&receipts).unwrap();
    let mut fixture: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../vendor/agent-hosts/fixtures/receipts/agent-mem/v2.json"
    )))
    .unwrap();
    fs::write(&file, fixture["after"].as_str().unwrap()).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let legacy = &mut fixture["receipt"];
    legacy["target"] = json!("jcode");
    legacy["changes"].as_array_mut().unwrap().truncate(1);
    legacy["changes"][0]["key"] = json!("jcode:0");
    legacy["changes"][0]["path"] = json!(file);
    fs::write(
        receipts.join("jcode.json"),
        serde_json::to_vec(legacy).unwrap(),
    )
    .unwrap();

    (Hosts { f }, file)
}

#[test]
fn undo_jcode_refuses_both_names_with_a_prior_entry_then_recovers() {
    let (hosts, file) = jcode_legacy();
    let actions = jcode(&hosts, "amem", "--apply");
    assert_eq!(actions[0]["change"], "replace", "{actions}");
    reintroduce_alias(&file);
    check_jcode_receipts(&hosts, "amem");

    // Follow the advice to keep all entries in one object and rerun undo.
    let mut live: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let alias = live.as_object_mut().unwrap().remove("mcpServers").unwrap();
    live["servers"]["foreign"] = alias["foreign"].clone();
    fs::write(&file, serde_json::to_vec(&live).unwrap()).unwrap();
    jcode(&hosts, "amem", "--undo");
    let restored: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert!(restored.get("servers").is_none());
    assert_eq!(restored["mcpServers"]["amem"]["command"], "/fixture/prior");
    assert_eq!(restored["mcpServers"]["foreign"], alias["foreign"]);
    assert_eq!(restored["mcpServers"]["other"]["command"], "keep");
    assert!(hosts.entry_receipts().is_empty());
}

#[test]
fn undo_jcode_legacy_without_a_suite_receipt_still_prefers_servers() {
    use suite_hosts::{entry::undo_entry, paths::HostPaths};
    let (hosts, file) = jcode_legacy();
    let dir = hosts.f.store.home().join("receipts");
    let paths = HostPaths {
        paths: [("jcode".to_owned(), vec![file.clone()])].into(),
        ..HostPaths::default()
    };
    let text = fs::read_to_string(&file)
        .unwrap()
        .replace("mcpServers", "servers");
    fs::write(&file, text).unwrap();
    reintroduce_alias(&file);
    assert_jcode_no_receipt(&hosts, "amem");
    undo_entry(&paths, "jcode", "amem", &dir, None).unwrap();
    let text = fs::read_to_string(file).unwrap();
    assert!(text.contains(FOREIGN_ALIAS));
    let restored: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(restored["servers"]["amem"]["command"], "/fixture/prior");
    assert_eq!(restored["servers"]["other"]["command"], "keep");
}

#[test]
fn undo_jcode_canonical_name() {
    jcode_round_trips("{ \"servers\": {} }\n");
}

fn jcode_round_trips(start: &str) {
    let hosts = Hosts::new();
    let dir = hosts.f.home.join(".jcode");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mcp.json");
    for replacements in [1, 2] {
        for order in ORDERS {
            fs::write(&file, start).unwrap();
            for round in 0..=replacements {
                let change = hosts.workspace(round);
                let results = jcode(&hosts, "achan,ajob", "--apply");
                assert!(
                    results
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|a| a["change"] == change),
                    "{results}"
                );
            }
            for tools in order {
                jcode(&hosts, tools, "--undo");
            }
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                start,
                "{order:?}, {replacements}"
            );
        }
    }
}

#[test]
fn undo_jcode_receipts_without_the_name_use_their_own_before_image() {
    undo_after_upgrade(false, r#"{"servers":{}}"#);
}

#[test]
fn undo_jcode_replacement_recovers_the_name_from_a_verified_047_image() {
    undo_after_upgrade(true, r#"{"mcpServers":{}}"#);
}

fn undo_after_upgrade(replace: bool, expected: &str) {
    let hosts = Hosts::new();
    let dir = hosts.f.home.join(".jcode");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mcp.json");
    fs::write(&file, r#"{"mcpServers":{}}"#).unwrap();
    jcode(&hosts, "achan,ajob", "--apply");
    for path in hosts.entry_receipts() {
        let mut receipt: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(receipt["origin"]["container_name"], "mcpServers");
        receipt["origin"]
            .as_object_mut()
            .unwrap()
            .remove("container_name");
        fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    }
    if replace {
        hosts.workspace(1);
        jcode(&hosts, "achan,ajob", "--apply");
    }
    jcode(&hosts, "achan", "--undo");
    jcode(&hosts, "ajob", "--undo");
    assert_eq!(fs::read_to_string(file).unwrap(), expected);
}

#[test]
fn undo_jcode_invalid_origin_still_explains_how_to_consolidate_both_names() {
    let hosts = Hosts::new();
    let file = hosts.f.home.join(".jcode/mcp.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, r#"{"mcpServers":{}}"#).unwrap();
    jcode(&hosts, "achan", "--apply");
    reintroduce_alias(&file);
    let path = hosts.entry_receipts().pop().unwrap();
    let mut stored: Receipt = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    stored.origin.as_mut().unwrap().file = false;
    let bytes = serde_json::to_vec(&stored).unwrap();
    fs::write(&path, &bytes).unwrap();
    let before = fs::read(&file).unwrap();
    let actions = ajob::refused(
        &hosts.f,
        &["--hosts", "jcode", "--tools", "achan", "--undo"],
    );
    assert_eq!(actions[0]["code"], "invalid-receipt", "{actions}");
    assert_jcode_advice(&actions[0]);
    assert_eq!(fs::read(file).unwrap(), before);
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn undo_rejects_unrecognized_jcode_container_names() {
    let hosts = Hosts::new();
    let dir = hosts.f.home.join(".jcode");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mcp.json");
    fs::write(&file, r#"{"servers":{}}"#).unwrap();
    jcode(&hosts, "achan", "--apply");
    let before = fs::read(&file).unwrap();
    let path = hosts.entry_receipts().pop().unwrap();
    let mut receipt: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for name in [Value::Null, json!("other")] {
        receipt["origin"]["container_name"] = name;
        let bytes = serde_json::to_vec(&receipt).unwrap();
        fs::write(&path, &bytes).unwrap();
        let refused = ajob::refused(
            &hosts.f,
            &["--hosts", "jcode", "--tools", "achan", "--undo"],
        );
        assert!(refused.to_string().contains("invalid-receipt"), "{refused}");
        assert_eq!(fs::read(&file).unwrap(), before);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn undo_shared_file() {
    let hosts = Hosts::new();
    let dir = hosts.f.home.join("shared");
    fs::create_dir(&dir).unwrap();
    let file = dir.join("mcp.json");
    let run = |host: &str, tool: &str, action: &str| {
        hosts
            .f
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("KIMI_CODE_HOME", &dir)
            .env("PI_CODING_AGENT_DIR", &dir)
            .args(["sync", "--hosts", host, "--tools", tool, action, "--json"])
            .output()
            .unwrap()
    };
    let check = |host: &str, tool: &str, action: &str| {
        let out = run(host, tool, action);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    };
    for start in [
        None,
        Some("{ \"keep\": true }\n"),
        Some("{\"mcpServers\":{}}\n"),
    ] {
        for first in [0, 1] {
            if let Some(text) = start {
                fs::write(&file, text).unwrap();
            }
            let entries = [("kimi", "achan"), ("pi", "ajob")];
            for (host, tool) in entries {
                check(host, tool, "--apply");
            }
            let before = fs::read(&file).unwrap();
            let collision = run("pi", "achan", "--apply");
            assert!(!collision.status.success());
            assert!(String::from_utf8_lossy(&collision.stdout).contains("invalid-receipt"));
            assert_eq!(fs::read(&file).unwrap(), before);
            for i in [first, 1 - first] {
                check(entries[i].0, entries[i].1, "--undo");
            }
            assert_eq!(file.exists(), start.is_some(), "{first}, {start:?}");
            if let Some(text) = start {
                assert_eq!(fs::read_to_string(&file).unwrap(), text);
            }
        }
    }
}

// Captured from v0.1.46 toml::Codec::put, first achan and then ajob.
// Only the Suite home in the two launcher paths varies per test.
const ORIGINAL: &str = "  [features]\nweb = true\n";
const FIRST: &str = "  \n\"mcp_servers\".\"achan\" = { \"command\" = \"/SUITE/bin/achan\", \"args\" = [\"mcp\"] }\n[features]\nweb = true\n";
const BOTH: &str = "  \n\"mcp_servers\".\"achan\" = { \"command\" = \"/SUITE/bin/achan\", \"args\" = [\"mcp\"] }\n\"mcp_servers\".\"ajob\" = { \"command\" = \"/SUITE/bin/ajob\", \"args\" = [\"mcp\"] }\n[features]\nweb = true\n";

fn legacy_registration(hosts: &Hosts, file: &Path, name: &str, before: &str, after: &str) {
    let dir = hosts.f.store.home().join("receipts");
    fs::create_dir_all(&dir).unwrap();
    let target = Target {
        file: file.into(),
        host: "codex".into(),
        name: name.into(),
    };
    let entry = json!({"command":hosts.f.store.home().join("bin").join(name), "args":["mcp"]});
    let receipt = Receipt {
        version: 1,
        intent: receipt::digest(&("codex", file, name, entry)).unwrap(),
        target,
        before: Image::new(before, 0o640),
        after: Image::new(after, 0o640),
        owner: Some("asuite".into()),
        origin: None,
        pending: None,
    };
    let path = receipt_path(&dir, &receipt.target).unwrap();
    receipt::write_receipt(&path, &Image::absent(), Some(&receipt)).unwrap();
}

fn replace_legacy(hosts: &Hosts) {
    let file = &hosts.files()[1];
    let root = hosts.f.store.home().to_str().unwrap();
    let first = FIRST.replace("/SUITE", root);
    let both = BOTH.replace("/SUITE", root);
    hosts.start((None, Some(&both)));
    legacy_registration(hosts, file, "achan", ORIGINAL, &first);
    legacy_registration(hosts, file, "ajob", &first, &both);
    hosts.workspace(1);
    let actions = sync(
        &hosts.f,
        &["--hosts", "codex", "--tools", "achan,ajob", "--apply"],
    );
    assert_eq!(actions.as_array().unwrap().len(), 2);
    assert!(
        actions
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["change"] == "replace"),
        "{actions}"
    );
}

#[test]
fn undo_legacy_indentation() {
    let hosts = Hosts::new();
    let file = &hosts.files()[1];
    for order in ORDERS {
        replace_legacy(&hosts);
        for tools in order {
            sync(&hosts.f, &["--hosts", "codex", "--tools", tools, "--undo"]);
        }
        assert_eq!(fs::read_to_string(file).unwrap(), ORIGINAL, "{order:?}");
    }
}

#[test]
fn undo_leaves_unverified_indentation_and_resumes_a_047_undo() {
    let hosts = Hosts::new();
    let file = &hosts.files()[1];
    let split = "  \n[features]\nweb = true\n";
    for pending in [false, true] {
        replace_legacy(&hosts);
        sync(
            &hosts.f,
            &["--hosts", "codex", "--tools", "achan", "--undo"],
        );
        let current = fs::read_to_string(file).unwrap();
        let expected = if pending {
            // 0.1.47 had journalled the split result before writing the file.
            let path = receipt_path(
                &hosts.f.store.home().join("receipts"),
                &Target {
                    host: "codex".into(),
                    file: file.clone(),
                    name: "ajob".into(),
                },
            )
            .unwrap();
            let mut r: Receipt = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            r.pending = Some(receipt::Pending {
                kind: receipt::Operation::Undo,
                start: receipt::image_digest(&Image::new(&current, 0o640)).unwrap(),
                result: receipt::image_digest(&Image::new(split, 0o640)).unwrap(),
            });
            fs::write(path, serde_json::to_vec(&r).unwrap()).unwrap();
            split.to_owned()
        } else {
            fs::write(file, current + "# later\n").unwrap();
            format!("{split}# later\n")
        };
        sync(&hosts.f, &["--hosts", "codex", "--tools", "ajob", "--undo"]);
        assert_eq!(fs::read_to_string(file).unwrap(), expected);
        assert!(hosts.entry_receipts().is_empty());
    }
}

#[test]
fn undo_commented_header() {
    let hosts = Hosts::new();
    for order in ORDERS {
        hosts.start((None, None));
        hosts.apply(0);
        let file = &hosts.files()[1];
        let header = "[mcp_servers] # note\n";
        let entries = fs::read_to_string(file)
            .unwrap()
            .replace("\"mcp_servers\".", "");
        fs::write(file, format!("{header}{entries}")).unwrap();
        hosts.undo(order);
        assert_eq!(fs::read_to_string(file).unwrap(), header);
    }
}

#[test]
fn undo_refuses_invalid_origin() {
    let hosts = Hosts::new();
    hosts.start((None, None));
    hosts.apply(0);
    let file = &hosts.files()[1];
    let before = fs::read(file).unwrap();
    let path = receipt_path(
        &hosts.f.store.home().join("receipts"),
        &Target {
            host: "codex".into(),
            file: file.clone(),
            name: "achan".into(),
        },
    )
    .unwrap();
    let receipt: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for (field, value) in [
        ("container", json!(true)),
        (
            "digest",
            json!(receipt::digest(&Image::new("", 0o600).bytes).unwrap()),
        ),
        ("container_name", json!("servers")),
    ] {
        let mut bad = receipt.clone();
        bad["origin"][field] = value;
        let bytes = serde_json::to_vec(&bad).unwrap();
        fs::write(&path, &bytes).unwrap();
        let refused = ajob::refused(
            &hosts.f,
            &["--hosts", "codex", "--tools", "achan", "--undo"],
        );
        assert!(refused.to_string().contains("invalid-receipt"), "{refused}");
        assert_eq!(fs::read(file).unwrap(), before);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
