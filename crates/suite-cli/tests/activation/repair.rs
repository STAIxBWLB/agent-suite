//! Follow the diagnostics as a user of a pre-existing loose install would.
use super::*;
use std::os::unix::fs::MetadataExt;
use suite_catalog::{
    process,
    store::{RECEIPT, first_loose_path},
};

fn mode(path: &Path, bits: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
}

fn advice(f: &Fixture, path: &Path) -> String {
    let get = |args: &[&str]| {
        let report = f.checked(args);
        let row = report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["code"] == "console-module-unsafe")
            .expect("missing unsafe panel");
        assert!(
            row["detail"]
                .as_str()
                .unwrap()
                .contains(path.to_str().unwrap()),
            "{row}"
        );
        row["repair"].as_str().unwrap().to_owned()
    };
    let command = get(&["doctor", "--read-only", "--json"]);
    assert_eq!(get(&["status", "--json"]), command);
    command
}

#[test]
fn printed_repairs_register_the_panel_and_preserve_rollback() {
    let f = with_plugin();
    stage_plugin(&f, "0.6.0");
    set(&f, "jobs");
    let package = f.store.package_dir("ajob");
    let previous = package.join("0.5.0");
    let current = package.join("0.6.0");
    let pointers = || {
        ["current", "previous"].map(|link| {
            let path = package.join(link);
            (
                fs::symlink_metadata(&path).unwrap().ino(),
                fs::read_link(path).unwrap(),
            )
        })
    };
    let before = pointers();
    let packages = package.parent().unwrap();
    for parent in [packages, &package] {
        mode(parent, 0o777);
        let command = advice(&f, parent);
        assert_eq!(command, format!("chmod go-w '{}'", parent.display()));
        assert!(
            f.command("/bin/sh")
                .args(["-c", &command])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(parent.metadata().unwrap().mode() & 0o777, 0o755);
    }
    // Neither the root nor the receipt mode belongs to the tree digest.
    mode(&previous, 0o775);
    let part = current.join(RECEIPT);
    mode(&part, 0o664);
    let command = advice(&f, &part);
    assert_eq!(command, "asuite repair ajob");
    let failed = refused(&f, &APPLY);
    let row = find(&failed, "console", "ajob");
    assert_eq!(row["file"], json!(part));
    assert!(row["reason"].as_str().unwrap().contains(&command));
    assert!(!registration(&f).exists());
    let args = command.split_whitespace().skip(1).collect::<Vec<_>>();
    let result = f.run(&args);
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(
        result.status.success(),
        "{text} {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(text.matches("repaired").count(), 2, "{text}");
    assert!(text.contains("unchanged"), "{text}");
    assert_eq!(pointers(), before);
    assert_eq!(first_loose_path(&current).unwrap(), None);
    assert_eq!(first_loose_path(&previous).unwrap(), None);
    let after = home_snapshot(&package);
    let report = f.checked(&["repair", "ajob", "--json"]);
    assert!(report["permission_denied_pids"].is_array());
    let rows = report["versions"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r["state"] == "unchanged"));
    assert_eq!(home_snapshot(&package), after);
    sync(&f, &APPLY);
    assert!(registration(&f).is_file());
    let clean = || {
        let doctor = f.checked(&["doctor", "--read-only", "--json"]);
        for row in doctor["findings"].as_array().unwrap() {
            assert!(
                !matches!(
                    row["code"].as_str(),
                    Some("store-integrity" | "console-module-unsafe")
                ),
                "{row}"
            );
        }
    };
    clean();
    f.checked(&["rollback", "ajob", "--json"]);
    assert_eq!(pointers()[0].1, Path::new("0.5.0"));
    assert!(
        fs::read_to_string(registration(&f))
            .unwrap()
            .contains("0.5.0")
    );
    clean();
}

#[test]
fn repair_names_a_live_holder_and_refuses_a_bad_digest_without_changes() {
    let f = with_plugin();
    let package = f.store.package_dir("ajob");
    let live = package.join("0.5.0");
    mode(&live, 0o775);
    let _lease =
        process::lease(&f.store.lock().unwrap(), "ajob", &"0.5.0".parse().unwrap()).unwrap();
    let bad = package.join("0.4.0");
    mode(&bad, 0o775);
    fs::write(bad.join("ajob"), "corrupt").unwrap();
    let before = home_snapshot(&package);
    let result = f.run(&["repair", "ajob", "--json"]);
    assert!(!result.status.success());
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert!(report["permission_denied_pids"].is_array());
    let rows = &report["versions"];
    assert_eq!(rows[0]["state"], "refused");
    assert!(
        rows[0]["reason"]
            .as_str()
            .unwrap()
            .contains("SHA-256 mismatch"),
        "{rows}"
    );
    assert_eq!(rows[1]["state"], "refused");
    assert!(
        rows[1]["reason"]
            .as_str()
            .unwrap()
            .contains(&std::process::id().to_string()),
        "{rows}"
    );
    assert_eq!(home_snapshot(&package), before);
}

#[test]
fn repair_inspection_failure_leaves_every_candidate_in_place() {
    let f = with_plugin();
    let package = f.store.package_dir("ajob");
    for version in ["0.4.0", "0.5.0"] {
        mode(&package.join(version), 0o775);
    }
    let before = home_snapshot(&package);
    let leases = f.store.home().join("leases/ajob/0.5.0");
    fs::create_dir_all(&leases).unwrap();
    fs::write(leases.join("invalid-pid"), "").unwrap();
    let result = f.run(&["repair", "ajob", "--json"]);
    assert!(!result.status.success());
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    let rows = report["versions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["state"], "refused");
        assert!(
            row["reason"]
                .as_str()
                .unwrap()
                .contains("launcher lease inspection failed"),
            "{row}"
        );
    }
    assert_eq!(home_snapshot(&package), before);
}

#[test]
fn repair_reports_an_unrelated_file_but_default_sync_still_registers_the_panel() {
    let f = Fixture::new(
        r#"version = 1
[[tools]]
id = "addon"
kind = "release"
source = "example/addon"
pin = "1.0.0"
binaries = ["addon"]
console_plugin = { path = "plugin.js", api = 1 }
"#,
    );
    fs::create_dir_all(console(&f)).unwrap();
    f.stage_with("addon", "1.0.0", "exit 0", None, |root| {
        fs::write(root.join("plugin.js"), "plugin").unwrap();
        fs::create_dir(root.join("other")).unwrap();
        fs::write(root.join("other/data"), "data").unwrap();
    });
    f.checked(&["install", "addon", "--version", "1.0.0", "--json"]);
    let normal = f.checked(&["sync", "--json"]);
    let normal_apply = f.checked(&["sync", "--apply", "--json"]);
    f.checked(&["sync", "--undo", "--json"]);
    assert!(!console(&f).join("plugins/addon.json").exists());
    let file = f.store.package_dir("addon").join("1.0.0/other/data");
    mode(&file, 0o666);
    assert_eq!(advice(&f, &file), "asuite repair addon");
    assert_eq!(f.checked(&["sync", "--json"]), normal);
    assert_eq!(f.checked(&["sync", "--apply", "--json"]), normal_apply);
    assert!(console(&f).join("plugins/addon.json").is_file());
    assert_eq!(advice(&f, &file), "asuite repair addon");
}

#[test]
fn repair_advice_only_inspects_a_directory_above_the_store() {
    let f = with_plugin();
    let parent = f.store.home().parent().unwrap();
    mode(parent, 0o775);
    assert_eq!(
        advice(&f, parent),
        format!("ls -ld -- '{}'", parent.display())
    );
    mode(parent, 0o700);
}
