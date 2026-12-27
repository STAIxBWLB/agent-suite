//! Spec #273: the console plugin of ajob and the file with its workspace.
use super::{
    Fixture, Value,
    achan::ACHAN,
    ajob::{MANIFEST, installed, refused, sync},
    find, home_snapshot, json,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

mod recovery;
mod repair;

const NAMED: [&str; 2] = ["--tools", "ajob"];
const APPLY: [&str; 3] = ["--tools", "ajob", "--apply"];
const UNDO: [&str; 3] = ["--tools", "ajob", "--undo"];

/// The console home exists and ajob is at a release that declares a plugin.
fn with_plugin() -> Fixture {
    let f = installed();
    fs::create_dir_all(console(&f)).unwrap();
    stage_plugin(&f, "0.5.0");
    f
}

fn stage_plugin(f: &Fixture, version: &str) {
    stage_plugin_with(f, version, 0o755);
}

/// Returns the warnings of the install about the console.
fn stage_plugin_with(f: &Fixture, version: &str, version_mode: u32) -> Value {
    let mut manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    manifest["version"] = json!(version);
    manifest["console_plugin"] = json!({"path": "console/plugin.ts", "api": 1});
    let body = format!("echo 'ajob {version}'");
    f.stage_with("ajob", version, &body, Some(manifest), |root| {
        fs::create_dir(root.join("console")).unwrap();
        fs::write(root.join("console/plugin.ts"), "export default {}\n").unwrap();
    });
    // New staging strips other write bits. Simulate a previously installed
    // version with an unsafe ancestor. The root mode is outside the digest.
    let root = f.store.package_dir("ajob").join(version);
    fs::set_permissions(&root, fs::Permissions::from_mode(version_mode)).unwrap();
    f.checked(&["install", "ajob", "--version", version, "--json"])["console_warnings"].clone()
}

fn console(f: &Fixture) -> PathBuf {
    f._temp.path().canonicalize().unwrap().join("hub/console")
}

fn registration(f: &Fixture) -> PathBuf {
    console(f).join("plugins/ajob.json")
}

fn workspace(f: &Fixture) -> PathBuf {
    console(f).join("workspaces/ajob.json")
}

fn set(f: &Fixture, name: &str) -> PathBuf {
    let directory = f._temp.path().canonicalize().unwrap().join(name);
    fs::create_dir_all(&directory).unwrap();
    let config = format!("[tools.ajob]\nworkspace = {}\n", json!(directory));
    fs::write(f.store.home().join("config.toml"), config).unwrap();
    directory
}

fn unset(f: &Fixture) {
    fs::write(f.store.home().join("config.toml"), "version = 1\n").unwrap();
}

/// The console actions as (file, change), in order.
fn changes(actions: &Value) -> Vec<(PathBuf, String)> {
    actions
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["target"] == "console")
        .map(|action| {
            assert_eq!(action["tool"], "ajob");
            let change = action["change"].as_str().unwrap();
            if matches!(change, "add" | "replace" | "remove" | "removed") {
                let reason = action["reason"].as_str().unwrap();
                assert!(reason.contains("Restart the agent-hub console"), "{reason}");
            }
            (action["file"].as_str().unwrap().into(), change.to_owned())
        })
        .collect()
}

fn expect(
    f: &Fixture,
    workspace_change: &str,
    registration_change: &str,
) -> Vec<(PathBuf, String)> {
    vec![
        (workspace(f), workspace_change.into()),
        (registration(f), registration_change.into()),
    ]
}

fn assert_workspace(f: &Fixture, directory: &PathBuf) {
    let file = workspace(f);
    let content: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    // Exactly the two keys that the console accepts, in a private file.
    assert_eq!(content, json!({"api": 1, "workspace": directory}));
    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(file.parent().unwrap()), 0o700);
}

fn skew(f: &Fixture) -> Option<Value> {
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    doctor["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "console-workspace-skew")
        .cloned()
}

#[test]
fn a_named_sync_writes_the_plugin_and_its_workspace() {
    let f = with_plugin();
    ACHAN.install_into(&f);
    let directory = set(&f, "jobs");
    let before = home_snapshot(&console(&f));
    let preview = sync(&f, &NAMED);
    assert_eq!(changes(&preview), expect(&f, "add", "add"));
    assert_eq!(home_snapshot(&console(&f)), before);
    // Neither the default sync nor the sync of another tool writes them.
    sync(&f, &["--apply"]);
    assert!(
        !sync(&f, &["--tools", "achan", "--apply"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(home_snapshot(&console(&f)), before);

    assert_eq!(sync(&f, &APPLY), preview);
    assert_workspace(&f, &directory);
    assert!(registration(&f).is_file());
    assert_eq!(skew(&f), None);
    let applied = home_snapshot(&console(&f));
    assert_eq!(
        changes(&sync(&f, &APPLY)),
        expect(&f, "unchanged", "unchanged")
    );
    sync(&f, &["--apply"]);
    assert_eq!(home_snapshot(&console(&f)), applied);

    // An update refreshes the registration only.
    let file = fs::read(workspace(&f)).unwrap();
    stage_plugin(&f, "0.5.1");
    assert!(
        fs::read_to_string(registration(&f))
            .unwrap()
            .contains("0.5.1")
    );
    assert_eq!(fs::read(workspace(&f)).unwrap(), file);

    assert_eq!(
        changes(&sync(&f, &UNDO)),
        [
            (registration(&f), "removed".into()),
            (workspace(&f), "removed".into())
        ]
    );
    assert!(!workspace(&f).exists() && !registration(&f).exists());
    assert_eq!(changes(&sync(&f, &UNDO)), []);
}

#[test]
fn the_workspace_file_follows_the_setting() {
    let f = with_plugin();
    set(&f, "first");
    sync(&f, &APPLY);
    let second = set(&f, "second");
    let finding = skew(&f).unwrap();
    assert_eq!(
        finding["repair"],
        "asuite sync --hosts console --tools ajob --apply"
    );
    let status = f.checked(&["status", "--json"]);
    assert!(status.to_string().contains("console-workspace-skew"));
    // The repair settles the finding.
    let actions = sync(&f, &["--hosts", "console", "--tools", "ajob", "--apply"]);
    assert_eq!(changes(&actions), expect(&f, "replace", "unchanged"));
    assert_workspace(&f, &second);
    assert_eq!(skew(&f), None);

    unset(&f);
    assert!(skew(&f).is_some());
    let preview = sync(&f, &NAMED);
    assert_eq!(changes(&preview), expect(&f, "remove", "unchanged"));
    assert!(workspace(&f).is_file());
    assert_eq!(sync(&f, &APPLY), preview);
    assert!(!workspace(&f).exists() && registration(&f).is_file());
    assert_eq!(skew(&f), None);
    assert_eq!(
        changes(&sync(&f, &APPLY)),
        [(registration(&f), "unchanged".into())]
    );

    // An invalid setting stops the sync before the first write.
    let before = home_snapshot(&console(&f));
    fs::write(
        f.store.home().join("config.toml"),
        "[tools.ajob]\nworkspace = \"relative\"\n",
    )
    .unwrap();
    assert!(
        !f.run(&["sync", "--tools", "ajob", "--apply"])
            .status
            .success()
    );
    assert_eq!(home_snapshot(&console(&f)), before);
}

#[test]
fn a_workspace_file_without_a_receipt_is_kept() {
    let f = with_plugin();
    let directory = set(&f, "jobs");
    let root = console(&f).join("workspaces");
    fs::create_dir(&root).unwrap();
    // The console ignores a directory that a loose umask leaves writable.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    // Even the content that Suite would write is not adopted, or read.
    let content = format!("{}\n", json!({"api": 1, "workspace": directory}));
    fs::write(workspace(&f), &content).unwrap();
    let mode = |mode| fs::set_permissions(workspace(&f), fs::Permissions::from_mode(mode)).unwrap();
    mode(0o000);
    let preview = sync(&f, &NAMED);
    assert_eq!(changes(&preview), expect(&f, "skipped", "add"));
    assert_eq!(sync(&f, &APPLY), preview);
    let skipped = &preview
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["change"] == "skipped")
        .unwrap();
    assert_eq!(skipped["code"], "existing-console-workspace");
    assert_eq!(skew(&f), None);
    unset(&f);
    assert_eq!(
        changes(&sync(&f, &APPLY)),
        expect(&f, "skipped", "unchanged")
    );
    assert_eq!(
        changes(&sync(&f, &UNDO)),
        [
            (registration(&f), "removed".into()),
            (workspace(&f), "skipped".into())
        ]
    );
    // Nothing writes the file again after an undo, so nothing asks to delete it.
    let actions = sync(&f, &UNDO);
    let reason = actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["change"] == "skipped")
        .unwrap()["reason"]
        .as_str()
        .unwrap();
    assert!(!reason.contains("delete"), "{reason}");
    mode(0o600);
    assert_eq!(fs::read_to_string(workspace(&f)).unwrap(), content);
}

#[test]
fn a_directory_that_the_console_ignores_is_refused() {
    let f = with_plugin();
    let directory = set(&f, "jobs");
    let root = console(&f).join("workspaces");
    let mode = |mode| fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
    fs::create_dir(&root).unwrap();
    mode(0o775);
    let before = home_snapshot(&console(&f));
    assert_eq!(
        changes(&sync(&f, &NAMED)),
        [(root.clone(), "refused".into())]
    );
    refused(&f, &APPLY);
    assert_eq!(home_snapshot(&console(&f)), before);
    // The advice in the refusal.
    mode(0o700);
    sync(&f, &APPLY);
    assert_workspace(&f, &directory);
    assert_eq!(skew(&f), None);
    mode(0o775);
    let detail = skew(&f).unwrap()["detail"].as_str().unwrap().to_owned();
    assert!(detail.contains("0700"), "{detail}");
    // The console reports the directory without a setting too.
    unset(&f);
    refused(&f, &APPLY);
    assert!(workspace(&f).is_file());
    // An undo needs no console that reads the directory.
    sync(&f, &UNDO);
    assert!(!workspace(&f).exists() && !registration(&f).exists());
    // A file of someone else is kept, and no plugin is registered beside it.
    fs::write(workspace(&f), "{}\n").unwrap();
    refused(&f, &APPLY);
    assert!(!registration(&f).exists());
    assert_eq!(fs::read_to_string(workspace(&f)).unwrap(), "{}\n");
}

/// The console loads no plugin below a directory that others can write to.
/// The console findings of status and doctor, which must agree, as (code, repair).
fn console_findings(f: &Fixture) -> Vec<(String, String)> {
    let found = |command: &[&str]| -> Vec<(String, String)> {
        let report = f.checked(command);
        let findings = report["findings"].as_array().unwrap().iter();
        let text = |finding: &Value, key: &str| finding[key].as_str().unwrap().to_owned();
        findings
            .map(|finding| (text(finding, "code"), text(finding, "repair")))
            .filter(|(code, _)| code.starts_with("console-"))
            .collect()
    };
    let doctor = found(&["doctor", "--read-only", "--json"]);
    assert_eq!(found(&["status", "--json"]), doctor);
    doctor
}

fn unsafe_module(part: &Path) -> Vec<(String, String)> {
    let part = part.canonicalize().unwrap();
    let repair = if part.ends_with("pkgs/ajob") || part.ends_with("pkgs") {
        format!("chmod go-w '{}'", part.display())
    } else {
        "asuite repair ajob".into()
    };
    vec![("console-module-unsafe".into(), repair)]
}

/// Everything a sync could write: the hosts, the console and the suite home.
fn everything(f: &Fixture) -> std::collections::BTreeMap<PathBuf, (u32, Vec<u8>)> {
    let mut all = home_snapshot(&f._temp.path().canonicalize().unwrap());
    all.retain(|path, _| path.extension().is_none_or(|extension| extension != "lock"));
    all
}

#[test]
fn a_module_that_others_can_replace_is_not_registered() {
    let f = with_plugin();
    let directory = set(&f, "jobs");
    let package = f.store.package_dir("ajob");
    let mode = |mode| fs::set_permissions(&package, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o775);
    let before = everything(&f);
    let preview = sync(&f, &NAMED);
    let mut actions = refused(&f, &APPLY);
    assert_eq!(everything(&f), before);
    // The other rows are hosts that are not installed.
    let rows = actions.as_array_mut().unwrap();
    rows.retain(|row| row["code"] != "host-not-installed");
    assert_eq!(actions, preview);
    for host in ["claude", "codex"] {
        assert_eq!(find(&actions, host, "ajob")["change"], "skipped");
        assert_eq!(
            find(&actions, host, "ajob")["code"],
            "console-module-unsafe"
        );
    }
    let panel = find(&actions, "console", "ajob");
    assert_eq!(panel["change"], "refused");
    assert_eq!(panel["code"], "console-module-unsafe");
    assert_eq!(panel["file"], json!(package.canonicalize().unwrap()));
    assert!(
        panel["reason"]
            .as_str()
            .unwrap()
            .contains(&unsafe_module(&package)[0].1)
    );
    // Before the first registration, too.
    assert_eq!(console_findings(&f), unsafe_module(&package));
    // Without the console, the hosts do not depend on its panel.
    sync(&f, &["--hosts", "claude", "--tools", "ajob", "--apply"]);
    mode(0o755);
    sync(&f, &APPLY);
    assert_workspace(&f, &directory);
    assert_eq!(console_findings(&f), []);
    // A repair that is refused is no repair, also for the workspace file.
    mode(0o775);
    set(&f, "other");
    assert_eq!(console_findings(&f), unsafe_module(&package));
}

#[test]
fn an_unsafe_module_of_an_update_is_reported_before_an_apply() {
    let f = with_plugin();
    set(&f, "jobs");
    sync(&f, &APPLY);
    let registered = home_snapshot(&console(&f));
    let warnings = stage_plugin_with(&f, "0.6.0", 0o775);
    // The refresh of the install kept the previous registration.
    assert_eq!(home_snapshot(&console(&f)), registered);
    let part = f.store.package_dir("ajob").join("0.6.0");
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.contains(part.canonicalize().unwrap().to_str().unwrap()));
    assert!(!warning.contains("asuite sync"), "{warning}");
    assert_eq!(console_findings(&f), unsafe_module(&part));
    let before = everything(&f);
    refused(&f, &APPLY);
    assert_eq!(everything(&f), before);
}

#[test]
fn an_unsafe_active_panel_is_reported_even_before_the_console_is_installed() {
    let f = installed();
    stage_plugin_with(&f, "0.5.0", 0o775);
    set(&f, "jobs");
    assert_eq!(
        console_findings(&f),
        unsafe_module(&f.store.package_dir("ajob").join("0.5.0"))
    );
    // The hosts do not wait for a console that is not there.
    let actions = sync(&f, &APPLY);
    assert_eq!(find(&actions, "claude", "ajob")["change"], "add");
}

#[test]
fn a_plugin_that_cannot_be_registered_gets_no_workspace_file() {
    let f = with_plugin();
    set(&f, "jobs");
    fs::create_dir(console(&f).join("plugins")).unwrap();
    fs::write(registration(&f), "{}\n").unwrap();
    let before = home_snapshot(&console(&f));
    f.run(&["sync", "--tools", "ajob", "--apply"]);
    assert_eq!(home_snapshot(&console(&f)), before);
}

#[test]
fn the_text_output_names_both_files_and_the_restart() {
    let f = with_plugin();
    set(&f, "jobs");
    for args in [&NAMED[..], &APPLY, &UNDO] {
        let out = f.run(&[&["sync"][..], args].concat());
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        for part in [
            "workspaces/ajob.json",
            "plugins/ajob.json",
            "Restart the agent-hub console",
        ] {
            assert_eq!(text.matches(part).count(), 1, "{part}: {text}");
        }
    }
}

#[test]
fn an_edited_workspace_file_is_refused() {
    let f = with_plugin();
    let directory = set(&f, "jobs");
    sync(&f, &APPLY);
    fs::write(workspace(&f), "{}\n").unwrap();
    let before = home_snapshot(&console(&f));
    let preview = sync(&f, &NAMED);
    assert_eq!(changes(&preview), [(workspace(&f), "refused".into())]);
    assert_eq!(changes(&refused(&f, &APPLY)), changes(&preview));
    assert_eq!(home_snapshot(&console(&f)), before);
    let repair = skew(&f).unwrap()["repair"].as_str().unwrap().to_owned();
    assert!(repair.starts_with("ls -ld -- "), "{repair}");
    // The advice in the refusal: delete the file, then rerun.
    fs::remove_file(workspace(&f)).unwrap();
    assert_eq!(changes(&sync(&f, &APPLY)), expect(&f, "add", "unchanged"));
    assert_workspace(&f, &directory);
}

fn repairs(f: &Fixture) -> Vec<(String, String)> {
    let doctor = f.checked(&["doctor", "--read-only", "--json"]);
    let status = f.checked(&["status", "--json"]);
    let read = |report: &Value| -> Vec<_> {
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|finding| ["code", "repair"].map(|key| finding[key].as_str().unwrap().to_owned()))
            .filter(|[code, _]| code.starts_with("console-"))
            .map(|[code, repair]| (code, repair))
            .collect()
    };
    assert_eq!(read(&doctor), read(&status));
    read(&doctor)
}

/// An apply that stopped between the two files, then a rollback.
#[test]
fn a_workspace_file_without_a_plugin_is_reported() {
    let f = with_plugin();
    set(&f, "jobs");
    sync(&f, &APPLY);
    let receipts = f.store.home().join("receipts");
    let plugins = console(&f).join("plugins");
    suite_hosts::console::undo_unshared(&plugins, &receipts, "ajob", || true).unwrap();
    assert_eq!(repairs(&f), []);
    assert!(f.run(&["rollback", "ajob"]).status.success());
    let undo = "asuite sync --hosts console --tools ajob --undo";
    assert_eq!(
        repairs(&f),
        [("console-workspace-skew".into(), undo.into())]
    );
    sync(&f, &["--hosts", "console", "--tools", "ajob", "--undo"]);
    assert!(!workspace(&f).exists());
    assert_eq!(repairs(&f), []);
}

/// Without a setting, a file that cannot be looked up is not a missing one.
#[test]
fn a_directory_that_cannot_be_searched_is_refused_without_a_setting() {
    let f = with_plugin();
    let root = console(&f).join("workspaces");
    fs::create_dir(&root).unwrap();
    let mode = |mode| fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o600);
    let actions = refused(&f, &APPLY);
    let registered = registration(&f).exists();
    mode(0o700);
    assert_eq!(changes(&actions), [(workspace(&f), "refused".into())]);
    assert!(!registered);
    sync(&f, &APPLY);
    assert!(registration(&f).is_file());
}

#[test]
fn a_release_without_a_plugin_gets_no_files() {
    let f = installed();
    fs::create_dir_all(console(&f)).unwrap();
    set(&f, "jobs");
    let before = home_snapshot(&console(&f));
    assert_eq!(changes(&sync(&f, &APPLY)), []);
    assert_eq!(home_snapshot(&console(&f)), before);
}

#[test]
fn undo_removes_the_workspace_file_after_a_rollback() {
    let f = with_plugin();
    set(&f, "jobs");
    sync(&f, &APPLY);
    let out = f.run(&["rollback", "ajob"]);
    assert!(out.status.success());
    let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    let repair = "asuite sync --hosts console --tools ajob --undo";
    assert!(text.contains(repair), "{text}");
    let finding = |f: &Fixture| {
        let doctor = f.checked(&["doctor", "--read-only", "--json"]);
        let findings = doctor["findings"].as_array().unwrap().clone();
        findings
            .into_iter()
            .find(|finding| finding["code"] == "console-version-skew")
    };
    assert_eq!(finding(&f).unwrap()["repair"], repair);
    sync(&f, &["--hosts", "console", "--tools", "ajob", "--undo"]);
    assert!(!workspace(&f).exists() && !registration(&f).exists());
    assert_eq!(finding(&f), None);
}
