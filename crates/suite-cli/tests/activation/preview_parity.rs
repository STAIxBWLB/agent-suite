//! Compare the public preview and apply paths, including their on-disk effects.
use super::{
    Fixture, Value,
    abot::ABOT,
    ajob::{installed, refused, sync},
    find, home_snapshot, json,
    pending_hold::pair,
};
use std::fs;
use suite_hosts::receipt::CONFIG_LIMIT;

fn preview(f: &Fixture, args: &[&str]) -> Value {
    let receipts = f.store.home().join("receipts");
    let snapshot = || {
        (
            home_snapshot(&f.home),
            receipts.exists().then(|| home_snapshot(&receipts)),
        )
    };
    let before = snapshot();
    let actions = sync(f, args);
    assert!(snapshot() == before, "preview changed a host or receipt");
    actions
}

#[test]
fn preview_charges_the_first_add_against_the_second() {
    let f = pair();
    let file = f.home.join(".claude.json");
    let args = ["--hosts", "claude", "--tools", "achan,ajob"];
    // Measure with the actual launcher path. Each entry fits alone.
    let small = fs::read(&file).unwrap();
    sync(&f, &["--hosts", "claude", "--tools", "achan", "--apply"]);
    let added = fs::read(&file).unwrap().len() - small.len();
    sync(&f, &["--hosts", "claude", "--tools", "achan", "--undo"]);
    let mut padded = small;
    padded.resize(CONFIG_LIMIT - added, b' ');
    fs::write(&file, padded).unwrap();
    let planned = preview(&f, &args);
    let applied = refused(&f, &[&args[..], &["--apply"]].concat());
    assert_eq!(
        find(&applied, "claude", "achan")["change"],
        "add",
        "{applied}"
    );
    assert_eq!(
        find(&applied, "claude", "ajob")["code"],
        "size-limit",
        "{applied}"
    );
    assert_eq!(planned, applied);
    assert_eq!(fs::metadata(file).unwrap().len(), CONFIG_LIMIT as u64);
}

#[test]
fn preview_does_not_charge_a_refused_replacement_to_the_next_entry() {
    let f = pair();
    let file = f.home.join(".claude.json");
    sync(&f, &["--hosts", "claude", "--tools", "achan", "--apply"]);
    let registered = fs::read(&file).unwrap();
    sync(&f, &["--hosts", "claude", "--tools", "ajob", "--apply"]);
    let added = fs::read(&file).unwrap().len() - registered.len();
    sync(&f, &["--hosts", "claude", "--tools", "ajob", "--undo"]);
    // Replacing the edited command would consume some of ajob's space.
    // Only the actual, unmodified file still has room for ajob.
    let mut edited: Value = serde_json::from_slice(&registered).unwrap();
    edited["mcpServers"]["achan"]["command"] = "keep".into();
    let mut bytes = serde_json::to_vec(&edited).unwrap();
    bytes.resize(CONFIG_LIMIT - added, b' ');
    fs::write(&file, bytes).unwrap();
    let args = ["--hosts", "claude", "--tools", "achan,ajob"];
    let planned = preview(&f, &args);
    assert_eq!(
        find(&planned, "claude", "achan")["code"],
        "managed-entry-changed",
        "{planned}"
    );
    assert_eq!(
        find(&planned, "claude", "ajob")["change"],
        "add",
        "{planned}"
    );
    assert_eq!(refused(&f, &[&args[..], &["--apply"]].concat()), planned);
    let current: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(current["mcpServers"]["achan"]["command"], "keep");
    assert!(current["mcpServers"]["ajob"].is_object());
}

#[test]
fn preview_checks_an_ordinary_tools_lock_without_creating_one() {
    let f = ABOT.installed_fixture();
    let args = ["--hosts", "claude", "--tools", "abot", "--direct"];
    let lock = f.home.join(".claude.json.agent-hosts.lock");
    let unlocked = preview(&f, &args);
    assert_eq!(find(&unlocked, "claude", "abot")["change"], "add");
    assert!(!lock.exists());
    fs::write(&lock, "keep").unwrap();
    let planned = preview(&f, &args);
    let applied = refused(&f, &[&args[..], &["--apply"]].concat());
    assert_eq!(fs::read(&lock).unwrap(), b"keep");
    assert_eq!(find(&applied, "claude", "abot")["code"], "lock-held");
    assert_eq!(planned, applied);
}

const JCODE: [&str; 4] = ["--hosts", "jcode", "--tools", "ajob"];

fn jcode_with_new_workspace() -> (Fixture, std::path::PathBuf, std::path::PathBuf) {
    let f = installed();
    let file = f.home.join(".jcode/mcp.json");
    fs::create_dir(file.parent().unwrap()).unwrap();
    sync(&f, &[&JCODE[..], &["--apply"]].concat());
    let workspace = f.home.join("jobs");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        f.store.home().join("config.toml"),
        format!("[tools.ajob]\nworkspace = {}\n", json!(workspace)),
    )
    .unwrap();
    (f, file, workspace)
}

#[test]
fn preview_keeps_a_matching_owned_jcode_alias() {
    let (f, file, workspace) = jcode_with_new_workspace();
    // A person has already made the desired edit, using the accepted alias.
    let matching = format!(
        " {{ \"mcpServers\": {{ \"ajob\": {{\"shared\":false,\"args\":[\"mcp\",\"--workspace\",{}],\"command\":{}}}, \"keep\": {{}} }} }}\n",
        json!(workspace),
        json!(f.store.home().join("bin/ajob"))
    );
    fs::write(&file, &matching).unwrap();
    let planned = preview(&f, &JCODE);
    assert_eq!(
        find(&planned, "jcode", "ajob")["change"],
        "unchanged",
        "{planned}"
    );
    assert_eq!(sync(&f, &[&JCODE[..], &["--apply"]].concat()), planned);
    assert_eq!(fs::read_to_string(&file).unwrap(), matching);
    // Reverting just the entry now disagrees with both the receipt and the plan.
    let old = matching.replace(&format!(",\"--workspace\",{}", json!(workspace)), "");
    assert_ne!(old, matching);
    fs::write(&file, old).unwrap();
    let before = super::workspace_advice::snapshot(&f);
    let planned = preview(&f, &JCODE);
    assert_eq!(
        find(&planned, "jcode", "ajob")["code"],
        "managed-entry-changed"
    );
    for mode in ["--apply", "--undo"] {
        let actions = refused(&f, &[&JCODE[..], &[mode]].concat());
        assert_eq!(
            find(&actions, "jcode", "ajob")["code"],
            "managed-entry-changed"
        );
        assert_eq!(super::workspace_advice::snapshot(&f), before);
    }
}

#[test]
fn preview_replaces_a_registered_jcode_alias_when_the_workspace_changes() {
    let (f, file, workspace) = jcode_with_new_workspace();
    let previous = fs::read_to_string(&file)
        .unwrap()
        .replace("\"servers\"", "\"mcpServers\"");
    fs::write(&file, previous).unwrap();
    let replacement = preview(&f, &JCODE);
    assert_eq!(
        find(&replacement, "jcode", "ajob")["change"],
        "replace",
        "{replacement}"
    );
    assert_eq!(sync(&f, &[&JCODE[..], &["--apply"]].concat()), replacement);
    let current: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        current["servers"]["ajob"]["args"],
        json!(["mcp", "--workspace", workspace])
    );
}

#[test]
fn preview_does_not_adopt_an_unowned_jcode_alias() {
    let f = installed();
    let file = f.home.join(".jcode/mcp.json");
    fs::create_dir(file.parent().unwrap()).unwrap();
    let unowned = json!({"mcpServers":{"ajob":{"args":["mcp"],"shared":false,"command":f.store.home().join("bin/ajob")}}});
    fs::write(&file, unowned.to_string()).unwrap();
    let args = ["--hosts", "jcode", "--tools", "ajob"];
    let planned = preview(&f, &args);
    assert_eq!(
        find(&planned, "jcode", "ajob")["code"],
        "existing-mcp-entry"
    );
    assert_eq!(sync(&f, &[&args[..], &["--apply"]].concat()), planned);
    let undo = sync(&f, &[&args[..], &["--undo"]].concat());
    assert_eq!(find(&undo, "jcode", "ajob")["code"], "no-receipt");
    assert_eq!(fs::read_to_string(file).unwrap(), unowned.to_string());
}

#[test]
fn preview_of_a_resume_uses_the_recorded_length() {
    use suite_hosts::receipt::{self, Image, Operation, Pending, Target};
    let f = pair();
    let target = Target {
        host: "claude".into(),
        name: "ajob".into(),
        file: f.home.join(".claude.json"),
    };
    let before = fs::read(&target.file).unwrap();
    sync(&f, &["--hosts", "claude", "--tools", "ajob", "--apply"]);
    let path = receipt::receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let (image, stored) = receipt::read_receipt(&path, &target).unwrap();
    let mut stored = stored.unwrap();
    // Same parsed result as today's codec, with the last bytes of space used.
    let mut padded = fs::read(&target.file).unwrap();
    padded.resize(CONFIG_LIMIT, b' ');
    stored.after = Image::new(&padded, stored.after.mode);
    stored.pending = Some(Pending {
        kind: Operation::Apply,
        start: receipt::image_digest(&stored.before).unwrap(),
        result: receipt::image_digest(&stored.after).unwrap(),
    });
    receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    fs::write(&target.file, before).unwrap();
    let args = ["--hosts", "claude", "--tools", "achan,ajob"];
    let planned = preview(&f, &args);
    assert_eq!(planned[0]["tool"], "ajob", "{planned}");
    assert_eq!(planned[0]["change"], "add");
    assert_eq!(
        find(&planned, "claude", "achan")["code"],
        "size-limit",
        "{planned}"
    );
    assert_eq!(refused(&f, &[&args[..], &["--apply"]].concat()), planned);
    assert!(fs::read(&target.file).unwrap() == padded);
}

#[test]
fn preview_advice_never_sends_sync_to_an_unavailable_achan_workspace() {
    let f = pair();
    let workspace = f.home.join("channels");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        f.store.home().join("config.toml"),
        format!("[tools.achan]\nworkspace = {}\n", json!(workspace)),
    )
    .unwrap();
    let args = ["--hosts", "claude", "--tools", "achan", "--apply"];
    sync(&f, &args);
    fs::remove_dir(&workspace).unwrap();
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    let findings = doctor["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|item| item["code"] == "achan-workspace-invalid"
                && item["repair"]
                    .as_str()
                    .unwrap()
                    .contains("tools.achan.workspace")),
        "{doctor}"
    );
    assert!(
        !findings.iter().any(|item| {
            let repair = item["repair"].as_str().unwrap();
            repair.contains("asuite sync") && repair.contains("--tools achan")
        }),
        "{doctor}"
    );
    assert!(
        !findings.iter().any(|item| item["code"] == "host-entry-skew"
            && item["detail"].as_str().unwrap().starts_with("achan")),
        "{doctor}"
    );
    fs::create_dir(&workspace).unwrap();
    let fixed = f.checked(&["doctor", "--read-only", "--json"]);
    assert!(!fixed.to_string().contains("achan-workspace-invalid"));
    assert_eq!(
        find(&sync(&f, &args), "claude", "achan")["change"],
        "unchanged"
    );
}
