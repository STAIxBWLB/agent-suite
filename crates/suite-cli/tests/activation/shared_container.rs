//! Sharing mcp.json must not make another host's registration unreadable.
use super::{
    Fixture, Value, abot::ABOT, find, json, pending_hold::pair, workspace_advice::snapshot,
};
use std::{fs, path::PathBuf};

fn shared() -> (Fixture, PathBuf) {
    let f = pair();
    let dir = f.home.join("shared");
    fs::create_dir(&dir).unwrap();
    fs::create_dir_all(f.store.home().join("receipts")).unwrap();
    (f, dir.join("mcp.json"))
}

fn sync(f: &Fixture, hosts: &str, tools: &str, flags: &[&str]) -> (bool, Value) {
    let dir = f.home.join("shared");
    let out = f
        .command(env!("CARGO_BIN_EXE_asuite"))
        .env("JCODE_HOME", &dir)
        .env("KIMI_CODE_HOME", &dir)
        .env("PI_CODING_AGENT_DIR", &dir)
        .args(["sync", "--hosts", hosts, "--tools", tools, "--json"])
        .args(flags)
        .output()
        .unwrap();
    (
        out.status.success(),
        serde_json::from_slice(&out.stdout).unwrap(),
    )
}

fn checked(f: &Fixture, host: &str, tools: &str, flag: &str) -> Value {
    let (ok, rows) = sync(f, host, tools, &[flag]);
    assert!(ok, "{rows}");
    rows
}

fn advice(row: &Value, first: &str, tool: &str, second: &str) {
    assert_eq!(row["change"], "refused", "{row}");
    let reason = row["reason"].as_str().unwrap();
    for part in [
        row["file"].as_str().unwrap(),
        "mcp.json",
        first,
        second,
        "different directories",
        &format!("asuite sync --hosts {first} --tools {tool} --undo"),
    ] {
        assert!(reason.contains(part), "missing {part} in {reason}");
    }
}

fn refuses(first: &str, second: &str, tool: &str, next: &str) {
    let (f, file) = shared();
    if tool == "abot" {
        ABOT.install_into(&f);
    }
    assert_eq!(checked(&f, first, tool, "--apply")[0]["change"], "add");
    let before = snapshot(&f);
    let (ok, preview) = sync(&f, second, next, &[]);
    assert!(ok, "{preview}");
    assert_eq!(snapshot(&f), before);
    let (ok, applied) = sync(&f, second, next, &["--apply"]);
    let after = snapshot(&f);
    // Before the guard, the second add renamed mcpServers to servers.
    // Undo then failed with managed-entry-changed.
    let undo = sync(&f, first, tool, &["--undo"]);
    assert!(
        undo.0,
        "preview {preview}, apply {applied}, undo {}",
        undo.1
    );
    assert!(!file.exists());
    assert_eq!(after, before);
    assert!(!ok, "{applied}");
    assert_eq!(preview, applied);
    advice(find(&applied, second, next), first, tool, second);
    assert_eq!(checked(&f, second, next, "--apply")[0]["change"], "add");
}

#[test]
fn shared_container_refuses_an_unreadable_kimi_entry() {
    refuses("kimi", "jcode", "achan", "ajob");
}

#[test]
fn refuses_two_containers_and_a_rename_for_pi() {
    refuses("jcode", "kimi", "achan", "ajob");
    refuses("jcode", "pi", "achan", "ajob");
    refuses("pi", "jcode", "achan", "ajob");
}

#[test]
fn a_shared_receipt_path_names_the_other_host_and_its_undo() {
    for host in ["kimi", "pi"] {
        for (first, second) in [(host, "jcode"), ("jcode", host)] {
            refuses(first, second, "ajob", "ajob");
        }
    }
    // An ordinary shim has no workspace ownership lookup.
    refuses("kimi", "jcode", "abot", "abot");
}

#[test]
fn one_command_sees_registrations_previewed_earlier() {
    for host in ["kimi", "pi"] {
        let (f, file) = shared();
        let both = format!("{host},jcode");
        let tools = "achan,ajob";
        let before = snapshot(&f);
        let (ok, preview) = sync(&f, &both, tools, &[]);
        assert!(ok, "{preview}");
        assert_eq!(snapshot(&f), before);
        let (ok, applied) = sync(&f, &both, tools, &["--apply"]);
        assert!(!ok, "{applied}");
        assert_eq!(preview, applied);
        assert_eq!(applied.as_array().unwrap().len(), 4);
        // Hosts are visited in sorted order.
        let live: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert!(live.get("mcpServers").is_none());
        for tool in ["achan", "ajob"] {
            assert_eq!(find(&applied, "jcode", tool)["change"], "add");
            assert_eq!(
                live["servers"][tool]["command"],
                json!(f.store.home().join("bin").join(tool))
            );
            advice(find(&applied, host, tool), "jcode", tool, host);
        }
        checked(&f, "jcode", tools, "--undo");
        assert_eq!(snapshot(&f), before);
    }
}

#[test]
fn a_stale_receipt_does_not_own_the_foreign_alias() {
    let (f, file) = shared();
    checked(&f, "kimi", "achan", "--apply");
    let foreign = "{ \"mcpServers\": { \"other\": {\"command\":\"keep\"} } }\r\n";
    fs::write(&file, foreign).unwrap();
    let before = snapshot(&f);
    let preview = sync(&f, "jcode", "ajob", &[]);
    assert!(preview.0);
    assert_eq!(preview.1[0]["change"], "add");
    assert_eq!(checked(&f, "jcode", "ajob", "--apply"), preview.1);
    checked(&f, "jcode", "ajob", "--undo");
    assert_eq!(snapshot(&f), before);
}

#[test]
fn a_shared_alias_that_both_hosts_can_read_is_safe() {
    let (f, file) = shared();
    checked(&f, "jcode", "ajob", "--apply");
    let alias = fs::read_to_string(&file)
        .unwrap()
        .replace("\"servers\"", "\"mcpServers\"");
    fs::write(&file, &alias).unwrap();
    assert_eq!(checked(&f, "kimi", "achan", "--apply")[0]["change"], "add");
    let before = snapshot(&f);
    let preview = sync(&f, "jcode", "ajob", &[]);
    assert_eq!(preview.1[0]["change"], "unchanged");
    assert_eq!(checked(&f, "jcode", "ajob", "--apply"), preview.1);
    assert_eq!(snapshot(&f), before);
    checked(&f, "kimi", "achan", "--undo");
    assert_eq!(fs::read_to_string(&file).unwrap(), alias);
    checked(&f, "jcode", "ajob", "--undo");
    assert!(!file.exists());
}

#[test]
fn the_advice_covers_every_unreadable_registration() {
    let (f, file) = shared();
    ABOT.install_into(&f);
    checked(&f, "kimi", "achan", "--apply");
    checked(&f, "pi", "ajob", "--apply");
    let before = snapshot(&f);
    let preview = sync(&f, "jcode", "abot", &[]);
    let applied = sync(&f, "jcode", "abot", &["--apply"]);
    assert_eq!(preview.1, applied.1);
    assert!(!applied.0);
    assert_eq!(snapshot(&f), before);
    for (host, tool) in [("kimi", "achan"), ("pi", "ajob")] {
        advice(&applied.1[0], host, tool, "jcode");
        checked(&f, host, tool, "--undo");
    }
    assert!(!file.exists());
    assert_eq!(checked(&f, "jcode", "abot", "--apply")[0]["change"], "add");
}

#[test]
fn a_legacy_path_receipt_protects_the_resolved_file() {
    use suite_hosts::{
        entry::{Preview, apply_entry},
        paths::{Environment, HostPaths},
    };
    let (f, old) = shared();
    checked(&f, "kimi", "achan", "--apply");
    let file = f.home.join("mcp.json");
    fs::rename(&old, &file).unwrap();
    let dir = f.store.home().join("receipts");
    // Simulate a profile redirect. These hosts currently have no such route.
    let paths = HostPaths {
        paths: [("jcode".into(), vec![file])].into(),
        legacy_paths: [("jcode".into(), vec![old])].into(),
        suite_receipts: Some(dir.clone()),
        ..HostPaths::default()
    };
    let before = snapshot(&f);
    for name in ["ajob", "achan"] {
        let mut preview = Preview::default();
        let make_plan = || {
            preview
                .plan(
                    &paths,
                    "jcode",
                    name,
                    Some(json!({"command":"test"})),
                    Some("asuite"),
                )
                .unwrap()
        };
        let apply = apply_entry(&make_plan(), &dir, &Environment::new())
            .err()
            .unwrap();
        let plan = make_plan();
        let error = preview.accept(plan, &dir).unwrap_err();
        assert_eq!(error.to_string(), apply.to_string());
        assert!(
            error
                .to_string()
                .contains("asuite sync --hosts kimi --tools achan --undo"),
            "{error}"
        );
        assert_eq!(snapshot(&f), before);
    }
}

#[test]
fn an_old_rename_can_settle_but_must_not_be_published_again() {
    use suite_hosts::receipt::{self, Image, Operation, Pending, Target};
    let (f, file) = shared();
    checked(&f, "kimi", "achan", "--apply");
    let dir = f.store.home().join("receipts");
    let path = |host: &str, name: &str| {
        let target = Target {
            host: host.into(),
            file: file.clone(),
            name: name.into(),
        };
        receipt::receipt_path(&dir, &target).unwrap()
    };
    // Without the Kimi receipt the old write can be produced by the CLI.
    let kimi = path("kimi", "achan");
    let saved = fs::read(&kimi).unwrap();
    fs::remove_file(&kimi).unwrap();
    checked(&f, "jcode", "ajob", "--apply");
    fs::write(kimi, saved).unwrap();
    let renamed = snapshot(&f);
    assert_eq!(
        checked(&f, "jcode", "ajob", "--apply")[0]["change"],
        "unchanged"
    );
    assert_eq!(snapshot(&f), renamed);

    let journal = path("jcode", "ajob");
    let mut stored: receipt::Receipt =
        serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    stored.pending = Some(Pending {
        kind: Operation::Apply,
        start: receipt::image_digest(&stored.before).unwrap(),
        result: receipt::image_digest(&stored.after).unwrap(),
    });
    let write = |image: &Image| {
        fs::write(&journal, serde_json::to_vec(&stored).unwrap()).unwrap();
        fs::write(&file, image.decode().unwrap().unwrap()).unwrap();
    };
    write(&stored.after);
    checked(&f, "jcode", "ajob", "--apply");
    assert_eq!(snapshot(&f), renamed);

    write(&stored.before);
    let before = snapshot(&f);
    let preview = sync(&f, "jcode", "ajob", &[]);
    let applied = sync(&f, "jcode", "ajob", &["--apply"]);
    assert!(!applied.0);
    assert_eq!(preview.1, applied.1);
    assert_eq!(snapshot(&f), before);
    advice(&applied.1[0], "kimi", "achan", "jcode");
    assert!(
        applied.1[0]["reason"]
            .as_str()
            .unwrap()
            .contains("asuite sync --hosts jcode --tools ajob --undo to cancel")
    );
    checked(&f, "jcode", "ajob", "--undo");
    checked(&f, "kimi", "achan", "--undo");
    assert!(!file.exists());
}
