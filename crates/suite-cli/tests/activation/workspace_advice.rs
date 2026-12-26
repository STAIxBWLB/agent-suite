//! What `doctor`, the preview and `--apply` say about a workspace tool that
//! needs a setting, or whose entry is not what Suite would write.
use super::{
    Fixture, Value,
    abot::ABOT,
    achan::ACHAN,
    ajob::{ajob_findings, assert_changes, assert_entries, installed, refused, sync},
    find, home_snapshot, json,
};
use std::{fs, path::PathBuf};
use suite_hosts::receipt::{self, Image, Operation, Pending, Target};

/// Leave the entries and receipts that Suite 0.1.45 wrote: its own shim with
/// the tool name.
pub(super) fn register_shim(f: &Fixture) {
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

/// Make the Claude receipt one of an operation that stopped after its journal.
/// `original` is the file that the apply found.
fn interrupt_apply(f: &Fixture, original: &[u8]) {
    interrupt(f, "ajob", original, Operation::Apply);
}

pub(super) fn interrupt(f: &Fixture, id: &str, original: &[u8], kind: Operation) {
    let target = Target {
        host: "claude".into(),
        file: f.home.join(".claude.json"),
        name: id.into(),
    };
    let path = receipt::receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let (image, mut stored) = receipt::read_receipt(&path, &target).unwrap();
    let interrupted = stored.as_mut().unwrap();
    let original = receipt::image_digest(&Image::new(original, interrupted.after.mode)).unwrap();
    let installed = receipt::image_digest(&interrupted.after).unwrap();
    let (start, result) = match kind {
        Operation::Apply => (original, installed),
        Operation::Undo => (installed, original),
    };
    interrupted.pending = Some(Pending {
        kind,
        start,
        result,
    });
    receipt::write_receipt(&path, &image, stored.as_ref()).unwrap();
}

const CLAUDE: [&str; 4] = ["--hosts", "claude", "--tools", "ajob"];

pub(super) fn snapshot(f: &Fixture) -> [std::collections::BTreeMap<PathBuf, (u32, Vec<u8>)>; 2] {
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
    // Include a second receipt that must stay untouched.
    sync(&f, &["--hosts", "codex", "--tools", "ajob", "--apply"]);
    let installed = fs::read(&file).unwrap();
    // The entry already has the new workspace. Only its receipt needs it.
    setting("second");
    let edited = String::from_utf8(installed.clone()).unwrap();
    let edited = edited.replace("/first\"", "/second\"");
    assert_ne!(edited.as_bytes(), installed);
    fs::write(&file, &edited).unwrap();
    let before = snapshot(&f);
    let preview = sync(&f, &CLAUDE);
    assert_eq!(snapshot(&f), before);
    assert_eq!(find(&preview, "claude", "ajob")["change"], "unchanged");
    assert_eq!(sync(&f, &named), preview);
    let [hosts, mut receipts] = before;
    let [after, mut updated] = snapshot(&f);
    assert_eq!(after, hosts);
    let target = Target {
        host: "claude".into(),
        file: file.clone(),
        name: "ajob".into(),
    };
    let path = receipt::receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let key = PathBuf::from(path.file_name().unwrap());
    assert_ne!(
        receipts.remove(&key).unwrap().1,
        updated.remove(&key).unwrap().1
    );
    assert_eq!(updated, receipts);

    // Start a fresh registration to interrupt between journal and host file.
    sync(&f, &[&CLAUDE[..], &["--undo"]].concat());
    setting("first");
    sync(&f, &named);
    assert_eq!(fs::read(&file).unwrap(), installed);
    interrupt_apply(&f, &original);
    // The file is neither the start nor the result.
    fs::write(&file, &edited).unwrap();
    assert_refused(&f, "pending-operation");
    // Another setting is not the interrupted command.
    fs::write(&file, &original).unwrap();
    setting("second");
    assert_refused(&f, "pending-operation");
    // Nor is a missing one, and the refusal says what to restore.
    fs::write(&config, "").unwrap();
    assert_refused(&f, "pending-operation");
    let preview = sync(&f, &CLAUDE);
    let detail = find(&preview, "claude", "ajob").to_string();
    assert!(detail.contains("workspace setting"), "{detail}");
    // The interrupted command itself can be completed, once nobody writes.
    setting("first");
    let lock = f.home.join(".claude.json.agent-hosts.lock");
    fs::write(&lock, "").unwrap();
    assert_refused(&f, "lock-held");
    fs::remove_file(lock).unwrap();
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
    // The repair would break the resume of another tool's interrupted sync.
    ACHAN.install_into(&f);
    let achan = ["--hosts", "claude", "--tools", "achan"];
    let original = fs::read(f.home.join(".claude.json")).unwrap();
    sync(&f, &[&achan[..], &["--apply"]].concat());
    interrupt(&f, "achan", &original, Operation::Apply);
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    let skewed = doctor["findings"].as_array().unwrap().iter().filter(|x| {
        x["code"] == "host-entry-skew" && x["detail"].as_str().unwrap().starts_with("ajob")
    });
    let mut repairs: Vec<_> = skewed.map(|x| x["repair"].as_str().unwrap()).collect();
    repairs.sort_unstable();
    assert_eq!(repairs.len(), 2, "{doctor}");
    assert!(
        repairs[0].contains("--hosts codex --tools ajob"),
        "{doctor}"
    );
    assert!(repairs[1].starts_with("ls -ld -- "), "{doctor}");
    sync(&f, &[&achan[..], &["--apply"]].concat());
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

/// Both tools write to one file, and only the interrupted apply depends on what
/// it holds.
#[test]
fn ajob_interrupted_apply_finishes_before_another_tool_writes() {
    let both = ["--hosts", "claude", "--tools", "achan,ajob"];
    for written in [false, true] {
        let f = installed();
        ACHAN.install_into(&f);
        let file = f.home.join(".claude.json");
        let original = fs::read(&file).unwrap();
        sync(&f, &[&CLAUDE[..], &["--apply"]].concat());
        interrupt_apply(&f, &original);
        if !written {
            fs::write(&file, &original).unwrap();
        }
        let before = snapshot(&f);
        let preview = sync(&f, &both);
        assert_eq!(snapshot(&f), before);
        assert_eq!(find(&preview, "claude", "achan")["change"], "add");
        assert_eq!(sync(&f, &[&both[..], &["--apply"]].concat()), preview);
        let config: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        for id in ["achan", "ajob", "foreign"] {
            assert!(config["mcpServers"][id].is_object(), "{written}: {config}");
        }
        let repeated = sync(&f, &both);
        for id in ["achan", "ajob"] {
            assert_eq!(find(&repeated, "claude", id)["change"], "unchanged");
        }
    }
}

/// While the interrupted operation cannot finish, nothing else writes to the
/// file, so that the original command still can.
#[test]
fn ajob_interrupted_operation_holds_the_other_tools() {
    let all = ["--hosts", "claude", "--tools", "abot,achan,ajob"];
    for (kind, written) in [
        (Operation::Apply, false),
        (Operation::Apply, true),
        (Operation::Undo, false),
        (Operation::Undo, true),
    ] {
        let f = installed();
        ACHAN.install_into(&f);
        ABOT.install_into(&f);
        let config = f.store.home().join("config.toml");
        let file = f.home.join(".claude.json");
        let original = fs::read(&file).unwrap();
        sync(&f, &[&CLAUDE[..], &["--apply"]].concat());
        let undo = matches!(kind, Operation::Undo);
        interrupt(&f, "ajob", &original, kind);
        if undo == written {
            fs::write(&file, &original).unwrap();
        }
        fs::write(
            &config,
            format!("[tools.ajob]\nworkspace = {}\n", json!(f.home)),
        )
        .unwrap();
        let before = snapshot(&f);
        let preview = sync(&f, &all);
        assert_eq!(snapshot(&f), before);
        assert_eq!(refused(&f, &[&all[..], &["--apply"]].concat()), preview);
        assert_eq!(snapshot(&f), before);
        for id in ["abot", "achan", "ajob"] {
            let action = find(&preview, "claude", id);
            assert_eq!(action["code"], "pending-operation", "{action}");
            let held = action["reason"].as_str().unwrap().contains("sync of ajob");
            assert_eq!(held, id != "ajob", "{action}");
        }
        fs::remove_file(&config).unwrap();
        if undo {
            sync(&f, &[&CLAUDE[..], &["--undo"]].concat());
        }
        sync(&f, &[&all[..], &["--apply"]].concat());
        let repeated = sync(&f, &all);
        for id in ["abot", "achan", "ajob"] {
            assert_eq!(find(&repeated, "claude", id)["change"], "unchanged");
        }
    }
}

/// The order of the tools depends on the host file, which is read only as far
/// as a sync may read it. A plain read of the pipe would wait forever.
#[test]
fn ajob_pending_apply_does_not_read_through_a_link() {
    let f = installed();
    ACHAN.install_into(&f);
    let file = f.home.join(".claude.json");
    let original = fs::read(&file).unwrap();
    sync(&f, &[&CLAUDE[..], &["--apply"]].concat());
    interrupt_apply(&f, &original);
    let pipe = f._temp.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&pipe, &file).unwrap();
    let both = ["--hosts", "claude", "--tools", "achan,ajob"];
    let preview = sync(&f, &both);
    assert_eq!(refused(&f, &[&both[..], &["--apply"]].concat()), preview);
    for id in ["achan", "ajob"] {
        let action = find(&preview, "claude", id);
        assert_eq!(action["change"], "refused", "{action}");
    }
}

/// The table can be copied from a narrow terminal, and a tool outside the shim
/// has no snapshot to refresh.
#[test]
fn ajob_doctor_prints_what_can_be_followed() {
    let f = installed();
    let out = f
        .command(env!("CARGO_BIN_EXE_asuite"))
        .env("COLUMNS", "40")
        .args(["doctor", "--read-only"])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let start = text.find("[tools.ajob]").unwrap();
    let table: String = text[start..]
        .lines()
        .take(2)
        .fold(String::new(), |t, l| t + l + "\n");
    let table: toml::Value = toml::from_str(&table).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(
        table["tools"]["ajob"]["workspace"].as_str(),
        Some("/absolute/path/to/workspace")
    );
    let version = "0.4.0".parse().unwrap();
    suite_catalog::snapshot::mark_stale(&f.store, "ajob", &version, "fixture drift").unwrap();
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    let findings = doctor["findings"].as_array().unwrap();
    assert!(
        findings.iter().all(|x| x["code"] != "stale-snapshot"),
        "{doctor}"
    );
}
