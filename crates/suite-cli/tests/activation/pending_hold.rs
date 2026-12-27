//! Interrupted syncs own their start and result images across selections and upgrades.
use super::{
    Fixture, Value,
    abot::ABOT,
    achan::ACHAN,
    ajob::{installed, refused, sync},
    find,
    workspace_advice::{interrupt, snapshot},
};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};
use suite_hosts::{
    entry::inspect_entry,
    receipt::{self, Image, Operation, Pending, Receipt, Target},
};

#[path = "pending_hold/competition.rs"]
mod competition;

pub(super) fn pair() -> Fixture {
    let f = installed();
    // These tests isolate writes to the shared MCP file and its receipts.
    // Later achan releases also manage independent skill links.
    ACHAN.install_version_into(&f, "0.1.1");
    f
}

fn apply(f: &Fixture, id: &str) {
    sync(f, &["--hosts", "claude", "--tools", id, "--apply"]);
}

fn path(f: &Fixture, target: &Target) -> PathBuf {
    receipt::receipt_path(&f.store.home().join("receipts"), target).unwrap()
}

fn claude(f: &Fixture, id: &str) -> Target {
    Target {
        host: "claude".into(),
        file: f.home.join(".claude.json"),
        name: id.into(),
    }
}

fn pending_apply(f: &Fixture, id: &str) {
    let file = claude(f, id).file;
    let before = fs::read(&file).unwrap();
    apply(f, id);
    interrupt(f, id, &before, Operation::Apply);
    fs::write(file, before).unwrap();
}

fn reason(row: &Value) -> &str {
    assert_eq!(row["code"], "pending-operation", "{row}");
    row["reason"].as_str().unwrap()
}

fn blocked(f: &Fixture, host: &str, ids: &str) -> Value {
    let before = snapshot(f);
    let args = ["--hosts", host, "--tools", ids];
    let preview = sync(f, &args);
    assert_eq!(snapshot(f), before);
    let result = refused(f, &[&args[..], &["--apply"]].concat());
    assert_eq!(snapshot(f), before);
    assert_eq!(preview, result);
    result
}

#[test]
fn a_selected_pending_undo_finishes_before_other_removals() {
    let f = pair();
    let original = fs::read(f.home.join(".claude.json")).unwrap();
    apply(&f, "achan");
    apply(&f, "ajob");
    // Undo the older registration first, preserving the newer one.
    let target = claude(&f, "achan");
    let journal = path(&f, &target);
    let (_, stored) = receipt::read_receipt(&journal, &target).unwrap();
    let mut stored = stored.unwrap();
    let current = fs::read(&target.file).unwrap();
    sync(&f, &["--hosts", "claude", "--tools", "achan", "--undo"]);
    let result = fs::read(&target.file).unwrap();
    let mode = stored.after.mode;
    stored.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&Image::new(&current, mode)).unwrap(),
        result: receipt::image_digest(&Image::new(result, mode)).unwrap(),
    });
    fs::write(&target.file, current).unwrap();
    receipt::write_receipt(&journal, &Image::absent(), Some(&stored)).unwrap();
    sync(
        &f,
        &["--hosts", "claude", "--tools", "achan,ajob", "--undo"],
    );
    assert_eq!(fs::read(&target.file).unwrap(), original);
    assert!(!journal.exists());
}

#[test]
fn an_invalid_journal_for_this_file_is_not_silently_skipped() {
    let f = pair();
    pending_apply(&f, "ajob");
    let journal = path(&f, &claude(&f, "ajob"));
    let mut raw: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    raw["pending"]["result"] = "0".repeat(64).into();
    fs::write(&journal, raw.to_string()).unwrap();
    let actions = blocked(&f, "claude", "achan");
    assert_eq!(find(&actions, "claude", "achan")["code"], "invalid-receipt");
}

#[test]
fn a_legacy_journal_holds_the_resolved_personal_file() {
    let f = pair();
    let orca = f.home.join("orca");
    let profile = orca.join("codex-accounts/test/home");
    fs::create_dir_all(&profile).unwrap();
    let run = |managed: bool, id: &str, flags: &[&str]| {
        let out = f
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("CODEX_HOME", &profile)
            .env(
                "ORCA_USER_DATA_PATH",
                if managed {
                    orca.clone()
                } else {
                    f.home.join("other")
                },
            )
            .args(["sync", "--hosts", "codex", "--tools", id, "--json"])
            .args(flags)
            .output()
            .unwrap();
        (
            out.status.success(),
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        )
    };
    assert!(run(false, "ajob", &["--apply"]).0);
    let target = Target {
        host: "codex".into(),
        file: profile.join("config.toml"),
        name: "ajob".into(),
    };
    let file = f.home.join(".codex/config.toml");
    fs::copy(&target.file, &file).unwrap();
    fs::write(&target.file, "# stale\n").unwrap();
    let journal = path(&f, &target);
    let (image, stored) = receipt::read_receipt(&journal, &target).unwrap();
    let mut stored = stored.unwrap();
    stored.pending = Some(applying(&stored.before, &stored.after));
    receipt::write_receipt(&journal, &image, Some(&stored)).unwrap();
    let before = snapshot(&f);
    for flags in [&[][..], &["--apply"][..]] {
        let (ok, actions) = run(true, "achan", flags);
        assert_eq!(ok, flags.is_empty(), "{actions}");
        assert_eq!(before, snapshot(&f));
        assert!(reason(find(&actions, "codex", "achan")).contains("ajob"));
    }
    assert!(run(true, "ajob", &["--undo"]).0);
    assert!(run(true, "achan", &["--apply"]).0);
}

#[test]
fn an_ordinary_resume_precedes_a_workspace_registration() {
    let f = installed();
    ABOT.install_into(&f);
    pending_apply(&f, "abot");
    let args = ["--hosts", "claude", "--tools", "abot,ajob"];
    let before = snapshot(&f);
    let preview = sync(&f, &args);
    assert_eq!(snapshot(&f), before);
    assert_eq!(find(&preview, "claude", "ajob")["change"], "add");
    assert_eq!(sync(&f, &[&args[..], &["--apply"]].concat()), preview);
}

#[test]
fn unselected_workspace_tool_holds_the_file() {
    let f = pair();
    pending_apply(&f, "ajob");
    let actions = blocked(&f, "claude", "achan");
    let advice = reason(find(&actions, "claude", "achan"));
    assert!(advice.contains("interrupted apply of ajob"), "{advice}");
    apply(&f, "ajob");
    apply(&f, "achan");
}

#[test]
fn ordinary_tool_holds_the_file_across_selections() {
    let f = installed();
    ABOT.install_into(&f);
    pending_apply(&f, "abot");
    let actions = blocked(&f, "claude", "ajob");
    assert!(reason(find(&actions, "claude", "ajob")).contains("abot"));
    apply(&f, "abot");
    apply(&f, "ajob");
}

#[test]
fn ordinary_tool_cannot_write_over_an_unselected_operation() {
    let f = installed();
    ABOT.install_into(&f);
    pending_apply(&f, "ajob");
    let actions = blocked(&f, "claude", "abot");
    assert!(reason(find(&actions, "claude", "abot")).contains("ajob"));
}

#[test]
fn undo_cannot_write_over_another_entrys_apply() {
    let f = pair();
    apply(&f, "achan");
    pending_apply(&f, "ajob");
    let before = snapshot(&f);
    let actions = refused(&f, &["--hosts", "claude", "--tools", "achan", "--undo"]);
    assert_eq!(snapshot(&f), before);
    assert!(reason(find(&actions, "claude", "achan")).contains("ajob"));
    apply(&f, "ajob");
    sync(&f, &["--hosts", "claude", "--tools", "achan", "--undo"]);
}

#[test]
fn serverless_release_still_holds_a_pending_undo() {
    let f = pair();
    let original = fs::read(f.home.join(".claude.json")).unwrap();
    apply(&f, "ajob");
    interrupt(&f, "ajob", &original, Operation::Undo);
    f.stage("ajob", "0.1.0", "exit 0", None);
    f.checked(&["install", "ajob", "--version", "0.1.0", "--json"]);
    let actions = blocked(&f, "claude", "achan,ajob");
    let advice = reason(find(&actions, "claude", "achan"));
    let undo = ["--hosts", "claude", "--tools", "ajob", "--undo"];
    assert!(
        advice.contains(&format!("asuite sync {}", undo.join(" "))),
        "{advice}"
    );
    sync(&f, &undo);
    assert!(!path(&f, &claude(&f, "ajob")).exists());
    apply(&f, "achan");
}

#[test]
fn a_foreign_edit_that_breaks_resume_releases_the_file() {
    let f = pair();
    pending_apply(&f, "ajob");
    let file = f.home.join(".claude.json");
    fs::write(&file, r#"{"keep":1}"#).unwrap();
    apply(&f, "achan");
    assert!(fs::read_to_string(file).unwrap().contains(r#""keep":1"#));
}

#[test]
fn competing_applies_name_the_same_cancellation() {
    let f = pair();
    // The two journals were made independently from exactly the same file.
    pending_apply(&f, "ajob");
    let journal = path(&f, &claude(&f, "ajob"));
    let contents = fs::read(&journal).unwrap();
    fs::remove_file(&journal).unwrap();
    pending_apply(&f, "achan");
    fs::write(&journal, contents).unwrap();
    let both = "achan,ajob";
    let actions = blocked(&f, "claude", both);
    for id in ["achan", "ajob"] {
        let advice = reason(find(&actions, "claude", id));
        assert!(
            advice.contains("asuite sync --hosts claude --tools achan --undo"),
            "{advice}"
        );
    }
    sync(&f, &["--hosts", "claude", "--tools", "achan", "--undo"]);
    apply(&f, both);
    for id in ["achan", "ajob"] {
        let target = claude(&f, id);
        let stored = receipt::read_receipt(&path(&f, &target), &target)
            .unwrap()
            .1
            .unwrap();
        assert!(stored.pending.is_none());
        assert!(inspect_entry(&target, None).unwrap().is_some());
    }
}

#[test]
fn another_host_on_the_same_file_cannot_break_resume() {
    let f = pair();
    let dir = f.home.join("shared");
    fs::create_dir(&dir).unwrap();
    let run = |host: &str, id: &str, mode: &[&str]| {
        let out = f
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("KIMI_CODE_HOME", &dir)
            .env("PI_CODING_AGENT_DIR", &dir)
            .args(["sync", "--hosts", host, "--tools", id, "--json"])
            .args(mode)
            .output()
            .unwrap();
        (
            out.status.success(),
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        )
    };
    assert!(run("kimi", "ajob", &["--apply"]).0);
    let target = Target {
        host: "kimi".into(),
        file: dir.join("mcp.json"),
        name: "ajob".into(),
    };
    let journal = path(&f, &target);
    let (image, stored) = receipt::read_receipt(&journal, &target).unwrap();
    let mut stored = stored.unwrap();
    stored.pending = Some(applying(&stored.before, &stored.after));
    receipt::write_receipt(&journal, &image, Some(&stored)).unwrap();
    let before = snapshot(&f);
    for mode in [&[][..], &["--apply"][..]] {
        let (ok, actions) = run("pi", "achan", mode);
        assert_eq!(ok, mode.is_empty(), "{actions}");
        assert_eq!(before, snapshot(&f));
        let advice = reason(find(&actions, "pi", "achan"));
        assert!(
            advice.contains("ajob") && advice.contains("kimi"),
            "{advice}"
        );
    }
    assert!(run("kimi", "ajob", &["--apply"]).0);
    assert!(run("pi", "achan", &["--apply"]).0);
}

fn applying(start: &Image, result: &Image) -> Pending {
    Pending {
        kind: Operation::Apply,
        start: receipt::image_digest(start).unwrap(),
        result: receipt::image_digest(result).unwrap(),
    }
}

// Copied at write_receipt immediately before publish in v0.1.45 (Claude,
// ajob with an MCP server) and v0.1.46 (Codex, ajob 0.4.0). Rebind the
// temporary roots and the hashes that depend on them. Neither tag had origin.
const SHIM: &str = r#"{"mcpServers":{"foreign":{"command":"keep"},"ajob":{"command":"/SUITE/bin/asuite","args":["mcp-shim","ajob"],"type":"stdio"}}}"#;
const INDENTED: &str = "  [features]\nweb = true\n";
const SPLIT: &str = concat!(
    "  \n",
    r#""mcp_servers"."ajob" = { "command" = "/SUITE/bin/ajob", "args" = ["mcp"], "tools" = { "ajob_next" = { "approval_mode" = "approve" }, "ajob_receipts" = { "approval_mode" = "approve" }, "ajob_status" = { "approval_mode" = "approve" } } }"#,
    "\n[features]\nweb = true\n"
);

fn from_tag(f: &Fixture, host: &str, written: bool) -> Receipt {
    let (file, original, result) = match host {
        "claude" => (
            ".claude.json",
            r#"{"mcpServers":{"foreign":{"command":"keep"}}}"#,
            SHIM,
        ),
        "codex" => (".codex/config.toml", INDENTED, SPLIT),
        _ => unreachable!(),
    };
    let target = Target {
        host: host.into(),
        file: f.home.join(file),
        name: "ajob".into(),
    };
    let before = Image::new(original, 0o644);
    let result = result.replace("/SUITE", f.store.home().to_str().unwrap());
    let after = Image::new(&result, 0o644);
    fs::write(&target.file, if written { &result } else { original }).unwrap();
    fs::set_permissions(&target.file, fs::Permissions::from_mode(0o644)).unwrap();
    let entry = inspect_entry(&target, Some(&after)).unwrap().unwrap();
    let stored = Receipt {
        version: 1,
        intent: receipt::digest(&(host, &target.file, "ajob", entry)).unwrap(),
        target,
        pending: Some(applying(&before, &after)),
        before,
        after,
        owner: Some("asuite".into()),
        origin: None,
    };
    let journal = path(f, &stored.target);
    fs::create_dir_all(journal.parent().unwrap()).unwrap();
    receipt::write_receipt(&journal, &Image::absent(), Some(&stored)).unwrap();
    stored
}

#[test]
fn shim_before_the_host_write() {
    settle_shim(false);
}

#[test]
fn shim_after_the_host_write() {
    settle_shim(true);
}

fn settle_shim(written: bool) {
    let f = installed();
    let stored = from_tag(&f, "claude", written);
    let actions = blocked(&f, "claude", "ajob");
    let advice = reason(find(&actions, "claude", "ajob"));
    assert!(
        advice.contains("asuite sync --hosts claude --tools ajob --undo"),
        "{advice}"
    );
    sync(&f, &["--hosts", "claude", "--tools", "ajob", "--undo"]);
    assert!(!path(&f, &stored.target).exists());
    assert_eq!(
        fs::read(&stored.target.file).unwrap(),
        stored.before.decode().unwrap().unwrap()
    );
    apply(&f, "ajob");
}

#[test]
fn indented_toml_retry_publishes_the_recorded_bytes() {
    let f = installed();
    let stored = from_tag(&f, "codex", false);
    let args = ["--hosts", "codex", "--tools", "ajob"];
    let preview = sync(&f, &args);
    assert_eq!(
        find(&preview, "codex", "ajob")["change"],
        "add",
        "{preview}"
    );
    assert_eq!(sync(&f, &[&args[..], &["--apply"]].concat()), preview);
    assert_eq!(
        fs::read(&stored.target.file).unwrap(),
        stored.after.decode().unwrap().unwrap()
    );
    let journal = path(&f, &stored.target);
    let completed = receipt::read_receipt(&journal, &stored.target)
        .unwrap()
        .1
        .unwrap();
    assert_eq!(
        completed,
        Receipt {
            pending: None,
            ..stored
        }
    );
}

#[test]
fn indentation_exception_requires_start_intent_and_full_result() {
    for change in ["start", "intent", "foreign value", "mode"] {
        let f = installed();
        let mut stored = from_tag(&f, "codex", false);
        let journal = path(&f, &stored.target);
        let image = receipt::read_receipt(&journal, &stored.target).unwrap().0;
        match change {
            "start" => fs::write(&stored.target.file, INDENTED.trim_start()).unwrap(),
            "intent" => stored.intent = "0".repeat(64),
            "foreign value" => {
                let text = String::from_utf8(stored.after.decode().unwrap().unwrap()).unwrap();
                stored.after = Image::new(text.replace("web = true", "web = false"), 0o644);
            }
            "mode" => stored.after.mode = 0o600,
            _ => unreachable!(),
        }
        stored.pending = Some(applying(&stored.before, &stored.after));
        receipt::write_receipt(&journal, &image, Some(&stored)).unwrap();
        let actions = blocked(&f, "codex", "ajob");
        reason(find(&actions, "codex", "ajob"));
    }
}
