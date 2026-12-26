//! What `doctor`, the preview and `--apply` say about a workspace tool that
//! needs a setting, or whose entry is not what Suite would write.
use super::{
    Fixture, Value,
    ajob::{ajob_findings, assert_changes, assert_entries, installed, refused, sync},
    find, home_snapshot, json,
};
use std::{fs, path::PathBuf};

/// Leave the entries and receipts that Suite 0.1.45 wrote: its own shim with
/// the tool name.
fn register_shim(f: &Fixture) {
    use suite_hosts::receipt::{self, Image, Target};

    sync(f, &["--tools", "ajob", "--apply"]);
    let shim = json!(f.store.home().join("bin/asuite"));
    for (host, file) in [
        ("claude", f.home.join(".claude.json")),
        ("codex", f.home.join(".codex/config.toml")),
    ] {
        let text = fs::read_to_string(&file).unwrap();
        let bytes = if host == "claude" {
            let mut config: Value = serde_json::from_str(&text).unwrap();
            config["mcpServers"]["ajob"]["command"] = shim.clone();
            config["mcpServers"]["ajob"]["args"] = json!(["mcp-shim", "ajob"]);
            serde_json::to_vec_pretty(&config).unwrap()
        } else {
            let mut config: toml::Value = toml::from_str(&text).unwrap();
            let entry = &mut config["mcp_servers"]["ajob"];
            entry["command"] = toml::Value::String(shim.as_str().unwrap().into());
            entry["args"] = toml::Value::Array(vec!["mcp-shim".into(), "ajob".into()]);
            toml::to_string(&config).unwrap().into_bytes()
        };
        fs::write(&file, &bytes).unwrap();
        let target = Target {
            host: host.into(),
            file,
            name: "ajob".into(),
        };
        let path = receipt::receipt_path(&f.store.home().join("receipts"), &target).unwrap();
        let (image, mut stored) = receipt::read_receipt(&path, &target).unwrap();
        let receipt = stored.as_mut().unwrap();
        receipt.after = Image::new(&bytes, receipt.after.mode);
        receipt::write_receipt(&path, &image, stored.as_ref()).unwrap();
    }
}

const CLAUDE: [&str; 4] = ["--hosts", "claude", "--tools", "ajob"];

fn snapshot(f: &Fixture) -> [std::collections::BTreeMap<PathBuf, (u32, Vec<u8>)>; 2] {
    [
        home_snapshot(&f.home),
        home_snapshot(&f.store.home().join("receipts")),
    ]
}

/// Preview and `--apply` refuse alike, and neither writes.
fn assert_refused(f: &Fixture, code: &str) {
    let before = snapshot(f);
    let preview = sync(f, &CLAUDE);
    assert_eq!(snapshot(f), before);
    let applied = refused(f, &[&CLAUDE[..], &["--apply"]].concat());
    assert_eq!(snapshot(f), before);
    assert_eq!(applied, preview);
    let action = find(&applied, "claude", "ajob");
    assert_eq!(action["change"], "refused", "{action}");
    assert_eq!(action["code"], code, "{action}");
}

#[test]
fn ajob_preview_agrees_with_apply_on_an_edited_entry() {
    use suite_hosts::receipt::{self, Image, Operation, Pending, Target};

    let f = installed();
    let config = f.store.home().join("config.toml");
    let file = f.home.join(".claude.json");
    let named = [&CLAUDE[..], &["--apply"]].concat();
    let original = fs::read(&file).unwrap();
    let setting = |name: &str| {
        let dir = f._temp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &config,
            format!("[tools.ajob]\nworkspace = {}\n", json!(dir)),
        )
        .unwrap();
    };
    setting("first");
    sync(&f, &named);
    let installed = fs::read(&file).unwrap();
    // The entry already has the new workspace, so there is nothing to write.
    setting("second");
    let edited = String::from_utf8(installed.clone()).unwrap();
    let edited = edited.replace("/first\"", "/second\"");
    assert_ne!(edited.as_bytes(), installed);
    fs::write(&file, &edited).unwrap();
    let before = snapshot(&f);
    let preview = sync(&f, &CLAUDE);
    assert_eq!(find(&preview, "claude", "ajob")["change"], "unchanged");
    assert_eq!(sync(&f, &named), preview);
    assert_eq!(snapshot(&f), before);

    // An apply that stopped between the journal and the host file.
    setting("first");
    let target = Target {
        host: "claude".into(),
        file: file.clone(),
        name: "ajob".into(),
    };
    let path = receipt::receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let (image, mut stored) = receipt::read_receipt(&path, &target).unwrap();
    let interrupted = stored.as_mut().unwrap();
    interrupted.pending = Some(Pending {
        kind: Operation::Apply,
        start: receipt::image_digest(&Image::new(&original, interrupted.after.mode)).unwrap(),
        result: receipt::image_digest(&interrupted.after).unwrap(),
    });
    receipt::write_receipt(&path, &image, stored.as_ref()).unwrap();
    // The file is neither the start nor the result.
    assert_refused(&f, "pending-operation");
    // Another setting is not the interrupted command.
    fs::write(&file, &original).unwrap();
    setting("second");
    assert_refused(&f, "pending-operation");
    // The interrupted command itself can be completed.
    setting("first");
    let before = snapshot(&f);
    let preview = sync(&f, &CLAUDE);
    assert_eq!(snapshot(&f), before);
    assert_eq!(find(&preview, "claude", "ajob")["change"], "add");
    assert_eq!(sync(&f, &named), preview);
    assert_eq!(fs::read(&file).unwrap(), installed);
}

#[test]
fn ajob_named_sync_replaces_the_shim_entry() {
    for configured in [false, true] {
        let f = installed();
        let before = home_snapshot(&f.home);
        register_shim(&f);
        let jobs = f._temp.path().join("jobs");
        let mut args = json!(["mcp"]);
        if configured {
            fs::create_dir(&jobs).unwrap();
            let config = format!("[tools.ajob]\nworkspace = {}\n", json!(jobs));
            fs::write(f.store.home().join("config.toml"), config).unwrap();
            args = json!(["mcp", "--workspace", jobs]);
        }
        let shimmed = home_snapshot(&f.home);
        // Default sync leaves the entry and doctor names the command that repairs it.
        assert_eq!(sync(&f, &["--apply"]), json!([]));
        assert_eq!(home_snapshot(&f.home), shimmed);
        let doctor = f.checked(&["doctor", "--read-only", "--json"]);
        let skewed = doctor["findings"].as_array().unwrap().iter().filter(|x| {
            x["code"] == "host-entry-skew" && x["repair"].as_str().unwrap().contains("--tools ajob")
        });
        assert_eq!(skewed.count(), 2, "{doctor}");
        // An entry edited since then is still not overwritten.
        let file = f.home.join(".claude.json");
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replace("mcp-shim", "edited")).unwrap();
        assert_refused(&f, "managed-entry-changed");
        fs::write(&file, text).unwrap();
        assert_eq!(home_snapshot(&f.home), shimmed);

        assert_changes(&sync(&f, &["--tools", "ajob", "--apply"]), "replace");
        assert_entries(&f, args);
        assert_changes(&sync(&f, &["--tools", "ajob", "--apply"]), "unchanged");
        sync(&f, &["--tools", "ajob", "--undo"]);
        assert_eq!(home_snapshot(&f.home), before);
    }
}

/// Following the advice gives a config that loads, however the table is written.
#[test]
fn ajob_workspace_advice_fits_an_existing_table() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let workspace = json!(f.home).to_string();
    // `{lines}` marks where the printed lines go.
    for (config, place, followed) in [
        ("", "this", "{lines}\n"),
        ("[tools.achan]\n", "this", "[tools.achan]\n{lines}\n"),
        ("[tools.ajob]\n", "this key", "[tools.ajob]\n{lines}\n"),
        (
            "[tools.ajob]\n[tools.achan]\n",
            "this key",
            "[tools.ajob]\n{lines}\n[tools.achan]\n",
        ),
        (
            "[tools]\najob = {}\n",
            "this key",
            "[tools]\najob = { {lines} }\n",
        ),
        (
            "tools = { ajob = {} }\n",
            "this key",
            "tools = { ajob = { {lines} } }\n",
        ),
        (
            "tools = { achan = {} }\n",
            "this entry",
            "tools = { achan = {}, {lines} }\n",
        ),
        ("tools = {}\n", "this entry", "tools = { {lines} }\n"),
    ] {
        fs::write(&file, config).unwrap();
        let findings = ajob_findings(&f);
        assert_eq!(findings.len(), 1, "{config}: {findings:?}");
        assert_eq!(findings[0]["code"], "ajob-workspace-unset");
        let repair = findings[0]["repair"].as_str().unwrap();
        let (text, lines) = repair.split_once(":\n").unwrap();
        assert!(
            text.contains(&format!("add {place} to ")),
            "{config}: {repair}"
        );
        let lines = lines.replace("\"/absolute/path/to/workspace\"", &workspace);
        fs::write(&file, followed.replace("{lines}", &lines)).unwrap();
        assert!(ajob_findings(&f).is_empty(), "{config}");
        assert_changes(&sync(&f, &["--tools", "ajob"]), "add");
    }
}

/// Suite 0.1.45 left ajob in the shim, and a kept catalog.toml still does.
#[test]
fn ajob_shim_entry_is_skewed_with_an_older_catalog() {
    let f = installed();
    register_shim(&f);
    let config = format!("[tools.ajob]\nworkspace = {}\n", json!(f.home));
    fs::write(f.store.home().join("config.toml"), config).unwrap();
    let catalog = include_str!("../../../../catalog/v1.toml");
    let (before, entry) = catalog.split_once("id = \"ajob\"\n").unwrap();
    let (entry, after) = entry.split_once("[[tools]]").unwrap();
    let (entry, _) = entry.split_once("shim = false\n").unwrap();
    let older = format!("{before}id = \"ajob\"\n{entry}\n[[tools]]{after}");
    fs::write(f.store.home().join("catalog.toml"), older).unwrap();
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    let skewed = doctor["findings"].as_array().unwrap().iter().filter(|x| {
        x["code"] == "host-entry-skew" && x["repair"].as_str().unwrap().contains("--tools ajob")
    });
    assert_eq!(skewed.count(), 2, "{doctor}");
    assert_changes(&sync(&f, &["--tools", "ajob", "--apply"]), "replace");
    assert_entries(&f, json!(["mcp", "--workspace", f.home]));
    assert!(ajob_findings(&f).is_empty());
}

/// A setting that became invalid says nothing about the registered entry.
#[test]
fn ajob_doctor_separates_an_invalid_setting_from_skew() {
    let f = installed();
    let file = f.store.home().join("config.toml");
    let jobs = f.home.join("jobs");
    fs::create_dir(&jobs).unwrap();
    let config = format!("[tools.ajob]\nworkspace = {}\n", json!(jobs));
    fs::write(&file, &config).unwrap();
    sync(&f, &["--tools", "ajob", "--apply"]);
    assert_entries(&f, json!(["mcp", "--workspace", jobs]));
    assert!(ajob_findings(&f).is_empty());
    fs::remove_dir(&jobs).unwrap();
    let findings = ajob_findings(&f);
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0]["code"], "ajob-workspace-invalid");
    // An entry that does need a sync gets no command that the setting stops.
    fs::create_dir(&jobs).unwrap();
    register_shim(&f);
    let skewed = || {
        let doctor = f.checked(&["doctor", "--read-only", "--json"]);
        let findings = doctor["findings"].as_array().unwrap();
        let skewed: Vec<_> = findings
            .iter()
            .filter(|x| x["code"] == "host-entry-skew")
            .cloned()
            .collect();
        assert_eq!(skewed.len(), 2, "{doctor}");
        skewed
    };
    for finding in skewed() {
        let repair = finding["repair"].as_str().unwrap();
        assert!(repair.contains("--tools ajob --apply"), "{repair}");
    }
    fs::remove_dir(&jobs).unwrap();
    for finding in skewed() {
        let repair = finding["repair"].as_str().unwrap();
        assert!(repair.starts_with("ls -ld -- "), "{repair}");
        let detail = finding["detail"].as_str().unwrap();
        assert!(detail.contains("correct tools.ajob.workspace"), "{detail}");
    }
}
