//! `asuite service` rerun convergence at interruption boundaries (#6, T2).

#[path = "support/service_home.rs"]
mod service_home;
use service_home::*;
use std::{fs, os::unix::fs::PermissionsExt};

#[test]
fn a_first_enable_interrupted_before_load_is_completed_by_a_rerun() {
    let home = Home::new();
    fs::write(home.root.join("fail.load"), "").unwrap();
    let out = home.run(&["service", "enable", "--apply"]);
    assert!(!out.status.success());
    assert!(home.unit().exists());
    fs::remove_file(home.root.join("fail.load")).unwrap();
    let before = home.calls().len();
    home.ok(&["service", "enable", "--apply", "--json"]);
    let rerun = home.calls()[before..].to_owned();
    if cfg!(target_os = "macos") {
        assert!(rerun.contains("launchctl bootstrap gui/"), "{rerun}");
    } else {
        assert!(rerun.contains("systemctl --user enable --now"), "{rerun}");
    }
    let status = home.ok(&["service", "status", "--json"]);
    assert_eq!(status["state"], "enabled");
    assert_eq!(status["loaded"]["state"], "loaded");
}

#[test]
fn a_changed_reenable_interrupted_before_the_rename_stays_owned() {
    let home = Home::new();
    home.ok(&["service", "enable", "--apply", "--json"]);
    let old = fs::read_to_string(home.unit()).unwrap();
    // A read-only unit directory fails the publish after the receipt was
    // written, as an interruption between them would.
    let directory = home.unit().parent().unwrap().to_path_buf();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
    let changed = format!(
        "{}:/opt/runtime/bin:/usr/bin:/bin",
        home.root.join("fake-bin").display()
    );
    let out = home
        .command()
        .env("PATH", &changed)
        .args(["service", "enable", "--apply"])
        .output()
        .unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(home.unit()).unwrap(), old);
    assert_eq!(
        home.ok(&["service", "status", "--json"])["state"],
        "interrupted"
    );
    // Both a rerun and a disable accept the old, applied image.
    let out = home
        .command()
        .env("PATH", &changed)
        .args(["service", "enable", "--apply", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        fs::read_to_string(home.unit())
            .unwrap()
            .contains("/opt/runtime/bin")
    );
    home.ok(&["service", "disable", "--apply", "--json"]);
    assert!(!home.unit().exists());
}

#[test]
fn a_disable_interrupted_after_the_unload_is_completed_by_a_rerun() {
    let home = Home::new();
    home.ok(&["service", "enable", "--apply", "--json"]);
    // The manager already dropped the job, as after an interrupted disable.
    fs::remove_file(home.root.join("state")).unwrap();
    let before = home.calls().len();
    let disabled = home.ok(&["service", "disable", "--apply", "--json"]);
    assert_eq!(disabled["applied"], true);
    assert!(!home.unit().exists());
    if cfg!(target_os = "macos") {
        assert!(!home.calls()[before..].contains("bootout"));
    }
}

#[test]
fn a_relative_agenthub_home_is_refused_by_enable() {
    let home = Home::new();
    let out = home
        .command()
        .env("AGENTHUB_HOME", "relative/hub")
        .args(["service", "enable", "--apply"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("AGENTHUB_HOME"));
    assert!(!home.unit().exists());
}
