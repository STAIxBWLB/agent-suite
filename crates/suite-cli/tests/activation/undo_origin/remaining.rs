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
    let prefix = installed.strip_suffix('}').unwrap();
    fs::write(file, format!("{prefix},{FOREIGN_ALIAS}}}")).unwrap();
}

#[test]
fn undo_jcode_keeps_a_reintroduced_alias_without_an_empty_suite_container() {
    let hosts = Hosts::new();
    let dir = hosts.f.home.join(".jcode");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mcp.json");
    for (start, remaining) in [
        (r#"{"mcpServers":{}}"#, ""),
        (r#"{"servers":{}}"#, r#""servers":{},"#),
        (
            r#"{"mcpServers":{"other":{}}}"#,
            r#""servers":{"other":{}},"#,
        ),
    ] {
        for (tools, order) in ORDERS
            .into_iter()
            .map(|order| ("achan,ajob", order))
            .chain([("achan", &["achan"][..])])
        {
            fs::write(&file, start).unwrap();
            jcode(&hosts, tools, "--apply");
            reintroduce_alias(&file);
            for (index, undo) in order.iter().enumerate() {
                jcode(&hosts, undo, "--undo");
                let text = fs::read_to_string(&file).unwrap();
                if index + 1 == order.len() {
                    assert_eq!(
                        text,
                        format!("{{{remaining}{FOREIGN_ALIAS}}}"),
                        "{start} {order:?}"
                    );
                } else {
                    assert!(text.ends_with(&format!(",{FOREIGN_ALIAS}}}")), "{text}");
                    let live: Value = serde_json::from_str(&text).unwrap();
                    assert!(live["servers"].get(*undo).is_none());
                    assert!(live["servers"][order[1]].is_object());
                }
            }
        }
    }
}

#[test]
fn undo_jcode_without_an_origin_name_preserves_the_legacy_result() {
    check_jcode_compatibility(false, true);
}

// Adopt the MCP change from the tagged agent-mem receipt under Jcode's alias.
fn jcode_prior(alias: &str, other: &str) -> (Hosts, PathBuf, PathBuf) {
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

    let hosts = Hosts { f };
    let actions = jcode(&hosts, "amem", "--apply");
    assert_eq!(actions[0]["change"], "replace", "{actions}");
    let path = hosts.entry_receipts().pop().unwrap();
    let receipt: Receipt = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        receipt.origin.unwrap().container_name.as_deref(),
        Some("mcpServers")
    );
    let live: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let managed = &live["servers"]["amem"];
    assert!(managed.is_object());
    fs::write(
        &file,
        format!(r#"{{"servers":{{{other}"amem":{managed}}},{alias}}}"#),
    )
    .unwrap();
    (hosts, file, path)
}

const PRIOR: &str = r#"{"command":"/fixture/prior","args":["mcp"]}"#;

#[test]
fn undo_jcode_prior_entry_returns_to_the_reintroduced_alias() {
    for (other, remaining) in [
        ("", ""),
        (
            r#""other": { "command": "keep" },"#,
            r#""servers":{"other": { "command": "keep" }},"#,
        ),
    ] {
        let (hosts, file, path) = jcode_prior(FOREIGN_ALIAS, other);
        jcode(&hosts, "amem", "--undo");
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            format!(
                r#"{{{remaining}"mcpServers": {{ "foreign": {{"command":"keep"}},"amem":{PRIOR} }}}}"#
            )
        );
        assert!(!path.exists());
    }
}

#[test]
fn undo_jcode_prior_entry_survives_another_replacement_and_foreign_edit() {
    let (hosts, file, path) = jcode_prior(FOREIGN_ALIAS, r#""other":{},"#);
    let actions = sync(
        &hosts.f,
        &["--hosts", "jcode", "--tools", "amem", "--direct", "--apply"],
    );
    assert_eq!(actions[0]["change"], "replace", "{actions}");
    let edited = fs::read_to_string(&file)
        .unwrap()
        .replace(r#""keep""#, r#""edited""#);
    fs::write(&file, edited).unwrap();
    jcode(&hosts, "amem", "--undo");
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        format!(
            r#"{{"servers":{{"other":{{}}}},"mcpServers": {{ "foreign": {{"command":"edited"}},"amem":{PRIOR} }}}}"#
        )
    );
    assert!(!path.exists());
}

#[test]
fn undo_jcode_replacement_does_not_claim_a_foreign_alias_entry() {
    let hosts = Hosts::new();
    let file = hosts.f.home.join(".jcode/mcp.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, r#"{"mcpServers":{}}"#).unwrap();
    jcode(&hosts, "achan", "--apply");
    reintroduce_alias(&file);
    let same_name = fs::read_to_string(&file)
        .unwrap()
        .replace(r#""foreign""#, r#""achan""#);
    fs::write(&file, same_name).unwrap();
    hosts.workspace(1);
    let actions = jcode(&hosts, "achan", "--apply");
    assert_eq!(actions[0]["change"], "replace", "{actions}");
    let edited = fs::read_to_string(&file)
        .unwrap()
        .replace(r#""keep""#, r#""edited""#);
    fs::write(&file, edited).unwrap();
    jcode(&hosts, "achan", "--undo");
    assert_eq!(
        fs::read_to_string(file).unwrap(),
        r#"{"mcpServers": { "achan": {"command":"edited"} }}"#
    );
}

#[test]
fn undo_jcode_prior_entry_refuses_an_occupied_alias_slot() {
    let (hosts, file, path) = jcode_prior(r#""mcpServers":{"amem":{"command":"foreign"}}"#, "");
    let config = fs::read(&file).unwrap();
    let receipt = fs::read(&path).unwrap();
    let actions = ajob::refused(&hosts.f, &["--hosts", "jcode", "--tools", "amem", "--undo"]);
    assert!(actions.to_string().contains("mcpServers.amem"), "{actions}");
    assert_eq!(fs::read(file).unwrap(), config);
    assert_eq!(fs::read(path).unwrap(), receipt);
}

#[test]
fn undo_jcode_prior_entry_honors_the_pending_canonical_result() {
    let (hosts, file, path) = jcode_prior(FOREIGN_ALIAS, "");
    let expected = format!(r#"{{"servers":{{"amem":{PRIOR}}},{FOREIGN_ALIAS}}}"#);
    record_pending_undo(&file, &path, &expected);
    jcode(&hosts, "amem", "--undo");
    assert_eq!(fs::read_to_string(file).unwrap(), expected);
    assert!(!path.exists());
}

fn record_pending_undo(file: &Path, path: &Path, expected: &str) {
    let mut stored: Receipt = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    stored.pending = Some(receipt::Pending {
        kind: receipt::Operation::Undo,
        start: receipt::image_digest(&Image::new(fs::read(file).unwrap(), 0o600)).unwrap(),
        result: receipt::image_digest(&Image::new(expected, 0o600)).unwrap(),
    });
    fs::write(path, serde_json::to_vec(&stored).unwrap()).unwrap();
}

#[test]
fn undo_jcode_resumes_the_journalled_container_layout() {
    check_jcode_compatibility(true, true);
    check_jcode_compatibility(true, false);
}

fn check_jcode_compatibility(pending: bool, keep_empty: bool) {
    use std::os::unix::fs::PermissionsExt;
    let hosts = Hosts::new();
    let dir = hosts.f.home.join(".jcode");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("mcp.json");
    fs::write(&file, r#"{"mcpServers":{}}"#).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    jcode(&hosts, "achan", "--apply");
    reintroduce_alias(&file);
    let prefix = if keep_empty { r#""servers":{},"# } else { "" };
    let expected = format!("{{{prefix}{FOREIGN_ALIAS}}}");
    let path = hosts.entry_receipts().pop().unwrap();
    if pending {
        record_pending_undo(&file, &path, &expected);
    } else {
        let mut stored: Receipt = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        stored.origin.as_mut().unwrap().container_name = None;
        fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
    }
    jcode(&hosts, "achan", "--undo");
    assert_eq!(fs::read_to_string(file).unwrap(), expected);
    assert!(!path.exists());
}

#[test]
fn undo_jcode_canonical_and_both_names() {
    jcode_round_trips("{ \"servers\": {} }\n");
    jcode_round_trips("{\"servers\": {}, \"mcpServers\": {\"foreign\":{\"command\":\"keep\"}}}\n");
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
