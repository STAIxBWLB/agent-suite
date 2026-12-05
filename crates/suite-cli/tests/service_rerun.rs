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

fn changed_path(home: &Home) -> String {
    format!(
        "{}:/opt/runtime/bin:/usr/bin:/bin",
        home.root.join("fake-bin").display()
    )
}

fn change_path_and_run(home: &Home, args: &[&str]) -> std::process::Output {
    home.command()
        .env("PATH", changed_path(home))
        .args(args)
        .output()
        .unwrap()
}

fn assert_ok(out: &std::process::Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn receipt_path(home: &Home) -> std::path::PathBuf {
    use suite_hosts::receipt::{self, Target};
    receipt::receipt_path(
        &home.suite().join("receipts"),
        &Target {
            host: "service".into(),
            file: home.unit(),
            name: suite_supervisor::service::LABEL.into(),
        },
    )
    .unwrap()
}

#[test]
fn enable_refuses_an_identical_unit_without_a_receipt() {
    let home = Home::new();
    let preview = home.ok(&["service", "enable", "--json"]);
    let unit = home.unit();
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let contents = preview["text"].as_str().unwrap();
    fs::write(&unit, contents).unwrap();
    fs::set_permissions(&unit, fs::Permissions::from_mode(0o644)).unwrap();
    for args in [
        &["service", "enable"][..],
        &["service", "enable", "--apply"][..],
    ] {
        let out = home.run(args);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("was not written by asuite"), "{error}");
        assert_eq!(fs::read_to_string(&unit).unwrap(), contents);
        assert!(!receipt_path(&home).exists());
        assert!(home.mutations().is_empty());
    }
}

#[test]
fn a_changed_reenable_interrupted_before_publish_keeps_the_unapplied_unit_owned() {
    let home = Home::new();
    fs::write(home.root.join("fail.load"), "").unwrap();
    assert!(!home.run(&["service", "enable", "--apply"]).status.success());
    let receipt = receipt_path(&home);
    assert!(!receipt.with_extension("applied").exists());
    let old_receipt = fs::read(&receipt).unwrap();
    let old_unit = fs::read(home.unit()).unwrap();

    // Fail before publication while attempting to change the unapplied unit.
    let directory = home.unit().parent().unwrap().to_path_buf();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
    let failed = change_path_and_run(&home, &["service", "enable", "--apply"]);
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!failed.status.success());
    assert_eq!(fs::read(home.unit()).unwrap(), old_unit);
    assert_eq!(fs::read(&receipt).unwrap(), old_receipt);

    fs::remove_file(home.root.join("fail.load")).unwrap();
    assert_ok(&change_path_and_run(
        &home,
        &["service", "enable", "--apply", "--json"],
    ));
    assert!(
        fs::read_to_string(home.unit())
            .unwrap()
            .contains("/opt/runtime/bin")
    );
    home.ok(&["service", "disable", "--apply", "--json"]);
    assert!(!home.unit().exists());
}

#[test]
fn a_changed_reenable_interrupted_after_publish_recovers_with_the_same_environment() {
    for repair in ["enable", "disable"] {
        let home = Home::new();
        fs::write(home.root.join("fail.load"), "").unwrap();
        assert!(!home.run(&["service", "enable", "--apply"]).status.success());
        let receipt = receipt_path(&home);
        let directory = receipt.parent().unwrap();
        let old_receipt = fs::read(&receipt).unwrap();

        // Fail after publication but before replacing the original receipt.
        fs::set_permissions(directory, fs::Permissions::from_mode(0o500)).unwrap();
        let failed = change_path_and_run(&home, &["service", "enable", "--apply"]);
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!failed.status.success());
        assert_eq!(fs::read(&receipt).unwrap(), old_receipt);
        assert!(
            fs::read_to_string(home.unit())
                .unwrap()
                .contains("/opt/runtime/bin")
        );

        let status = change_path_and_run(&home, &["service", "status", "--json"]);
        assert_ok(&status);
        let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(status["state"], "interrupted");
        fs::remove_file(home.root.join("fail.load")).unwrap();
        assert_ok(&change_path_and_run(
            &home,
            &["service", repair, "--apply", "--json"],
        ));
        if repair == "enable" {
            assert_ne!(fs::read(&receipt).unwrap(), old_receipt);
            // A later disable no longer depends on the re-enable environment.
            home.ok(&["service", "disable", "--apply", "--json"]);
        }
        assert!(!home.unit().exists());
        assert!(!receipt.exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn systemd_restarts_when_reverting_an_interrupted_change_to_the_applied_image() {
    let home = Home::new();
    let apply = ["service", "enable", "--apply", "--json"];
    home.ok(&apply);
    let original_unit = fs::read(home.unit()).unwrap();
    let applied = receipt_path(&home).with_extension("applied");
    let original_applied = fs::read(&applied).unwrap();

    let before = home.calls().len();
    assert_ok(&change_path_and_run(&home, &apply));
    assert!(
        home.mutations_since(before)
            .contains("systemctl --user restart")
    );
    assert_ne!(fs::read(home.unit()).unwrap(), original_unit);
    assert_ne!(fs::read(&applied).unwrap(), original_applied);
    // Recreate the durable state of a stop after the new runner was started
    // but before its applied digest was recorded.
    fs::write(&applied, &original_applied).unwrap();

    let before = home.calls().len();
    home.ok(&apply);
    assert_eq!(fs::read(home.unit()).unwrap(), original_unit);
    assert_eq!(fs::read(&applied).unwrap(), original_applied);
    assert_eq!(
        home.mutations_since(before),
        concat!(
            "systemctl --user daemon-reload\n",
            "systemctl --user enable --now agent-suite.service\n",
            "systemctl --user restart agent-suite.service\n"
        )
    );
}

#[cfg(target_os = "linux")]
#[test]
fn xdg_config_home_rejects_dot_components_before_path_resolution() {
    let home = Home::new();
    let outside = home.root.join("outside/inner");
    fs::create_dir_all(&outside).unwrap();
    let link = home.root.join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    for root in [link.join("../units"), home.root.join("direct/./units")] {
        let out = home
            .command()
            .env("XDG_CONFIG_HOME", root)
            .args(["service", "enable", "--apply"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("XDG_CONFIG_HOME") && error.contains("absolute directory path"),
            "{error}"
        );
    }
    assert!(!home.root.join("outside/units").exists());
    assert!(!home.root.join("direct").exists());
    assert!(home.calls().is_empty());
}

#[test]
fn restart_refuses_a_unit_not_recorded_as_applied() {
    let home = Home::new();
    let apply = ["service", "enable", "--apply", "--json"];
    home.ok(&apply);
    let applied = receipt_path(&home).with_extension("applied");
    let prior = fs::read(&applied).unwrap();
    assert_ok(&change_path_and_run(&home, &apply));
    fs::write(applied, prior).unwrap();

    let before = home.calls().len();
    let out = home.run(&["service", "restart", "--apply"]);
    assert!(!out.status.success());
    let error = String::from_utf8_lossy(&out.stderr);
    assert!(
        error.contains("run asuite service enable --apply first"),
        "{error}"
    );
    assert!(home.mutations_since(before).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn systemd_does_not_treat_an_active_label_with_no_fragment_as_absent() {
    let home = Home::new();
    fs::write(home.root.join("missing.fragment"), "").unwrap();
    for (action, cause) in [
        ("enable", "could not be asked whether this label is loaded"),
        ("disable", "has not confirmed the label absent"),
    ] {
        let out = home.run(&["service", action, "--apply"]);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains(cause), "{error}");
    }
    assert!(!home.unit().exists());
    assert!(!receipt_path(&home).exists());
    assert!(home.mutations().is_empty());
}

#[test]
fn disable_refuses_a_loaded_label_without_a_receipt() {
    let home = Home::new();
    fs::write(
        home.root.join("state"),
        home.unit().as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    let out = home.run(&["service", "disable", "--apply"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no receipt"));
    assert!(home.mutations().is_empty());
}

#[test]
fn disable_keeps_a_receipted_unit_when_the_manager_probe_fails() {
    let home = Home::new();
    home.ok(&["service", "enable", "--apply", "--json"]);
    let manager = if cfg!(target_os = "macos") {
        "launchctl"
    } else {
        "systemctl"
    };
    let failure = format!("fake-bin/{manager}");
    executable(&home.root.join(failure), "#!/bin/sh\nexit 5\n");
    let out = home.run(&["service", "disable", "--apply"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("could not confirm the label's source"));
    assert!(home.unit().exists());
    assert!(receipt_path(&home).exists());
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
fn a_set_nonabsolute_agenthub_home_is_refused_by_enable() {
    for setting in ["relative/hub", ""] {
        let home = Home::new();
        let out = home
            .command()
            .env("AGENTHUB_HOME", setting)
            .args(["service", "enable", "--apply"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("AGENTHUB_HOME"));
        assert!(!home.unit().exists());
    }
}
