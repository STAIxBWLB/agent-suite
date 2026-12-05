//! `asuite service` acceptance tests (#6, T2). Every test uses temporary
//! homes and fake `launchctl` and `systemctl` that record their arguments.

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

struct Home {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Home {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["home", "hub", "suite", "suite/bin", "fake-bin"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            root.join("suite/catalog.toml"),
            include_str!("../../../catalog/v1.toml"),
        )
        .unwrap();
        let calls = root.join("calls");
        for name in ["launchctl", "systemctl"] {
            executable(
                &root.join("fake-bin").join(name),
                &format!(
                    "#!/bin/sh\necho \"{name} $*\" >> '{}'\nexit 0\n",
                    calls.display()
                ),
            );
        }
        Self { _temp: temp, root }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn suite(&self) -> PathBuf {
        self.root.join("suite")
    }

    fn unit(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.home()
                .join("Library/LaunchAgents/ai.staix.agent-suite.plist")
        } else {
            self.home().join(".config/systemd/user/agent-suite.service")
        }
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.root.join("calls")).unwrap_or_default()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_asuite"));
        command
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("fake-bin").display()),
            )
            .env("HOME", self.home())
            .env("AGENTHUB_HOME", self.root.join("hub"))
            .env("AGENT_SUITE_HOME", self.suite())
            .env("NO_COLOR", "1");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> serde_json::Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn wait_for(deadline: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    done()
}

#[test]
fn runner_restarts_an_exiting_service_and_stops_on_sigterm() {
    let home = Home::new();
    let starts = home.root.join("starts");
    // The fixture records its argument and working directory, then exits.
    executable(
        &home.suite().join("bin/ahub"),
        &format!(
            "#!/bin/sh\necho \"$1 $(pwd)\" >> '{}'\necho fixture-log\nexit 3\n",
            starts.display()
        ),
    );
    fs::write(
        home.suite().join("config.toml"),
        "version = 1\n[[services]]\nname = \"hub\"\ntool = \"ahub\"\nargs = [\"{address}\"]\naddress = \"127.0.0.1:4999\"\n",
    )
    .unwrap();
    let mut child = home
        .command()
        .args(["service", "run"])
        .env("AGENT_SUITE_SERVICE_BACKOFF_MS", "50")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let restarted = wait_for(Duration::from_secs(20), || {
        fs::read_to_string(&starts).is_ok_and(|text| text.lines().count() >= 3)
    });
    let signalled = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(signalled.success());
    let stopped = wait_for(Duration::from_secs(10), || {
        child.try_wait().unwrap().is_some()
    });
    if !stopped {
        child.kill().unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(restarted, "{stderr}");
    assert!(stopped, "runner ignored SIGTERM: {stderr}");
    assert!(out.status.success(), "{stderr}");
    let text = fs::read_to_string(&starts).unwrap();
    for line in text.lines() {
        assert_eq!(
            line,
            format!("127.0.0.1:4999 {}", home.suite().display()),
            "{text}"
        );
    }
    assert!(stderr.contains("hub exited"), "{stderr}");
    assert!(stderr.contains("asuite service: stopped"), "{stderr}");
    let log = fs::read_to_string(home.suite().join("logs/service-hub.log")).unwrap();
    assert!(log.contains("fixture-log"), "{log}");
}

#[test]
fn enable_previews_without_writing_then_apply_and_disable_round_trip() {
    let home = Home::new();
    let preview = home.ok(&["service", "enable", "--json"]);
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["change"], "add");
    let text = preview["text"].as_str().unwrap();
    assert!(
        text.contains(&home.suite().join("bin/asuite").display().to_string()),
        "{text}"
    );
    assert!(!home.unit().exists());
    assert!(!home.suite().join("receipts").exists());
    assert_eq!(home.calls(), "");

    let applied = home.ok(&["service", "enable", "--apply", "--json"]);
    assert_eq!(applied["applied"], true);
    assert_eq!(fs::read_to_string(home.unit()).unwrap(), text);
    assert!(fs::read_dir(home.suite().join("receipts")).unwrap().count() > 0);
    let calls = home.calls();
    if cfg!(target_os = "macos") {
        assert!(calls.contains("launchctl bootstrap gui/"), "{calls}");
    } else {
        assert!(calls.contains("systemctl --user daemon-reload"), "{calls}");
        assert!(
            calls.contains("systemctl --user enable --now agent-suite.service"),
            "{calls}"
        );
    }

    let again = home.ok(&["service", "enable", "--json"]);
    assert_eq!(again["change"], "unchanged");

    let status = home.ok(&["service", "status", "--json"]);
    assert_eq!(status["present"], true);
    assert_eq!(status["matches"], true);
    if cfg!(target_os = "macos") {
        assert_eq!(status["loaded"], true);
    }

    let restart = home.ok(&["service", "restart", "--apply", "--json"]);
    assert_eq!(restart["applied"], true);

    let disabled = home.ok(&["service", "disable", "--apply", "--json"]);
    assert_eq!(disabled["change"], "remove");
    assert!(!home.unit().exists());
    let calls = home.calls();
    if cfg!(target_os = "macos") {
        assert!(calls.contains("launchctl bootout gui/"), "{calls}");
        assert!(calls.contains("launchctl kickstart -k gui/"), "{calls}");
    } else {
        assert!(
            calls.contains("systemctl --user disable --now agent-suite.service"),
            "{calls}"
        );
        assert!(
            calls.contains("systemctl --user restart agent-suite.service"),
            "{calls}"
        );
    }
}

#[test]
fn symlinked_or_foreign_units_are_refused() {
    let home = Home::new();
    let unit = home.unit();
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let elsewhere = home.root.join("elsewhere");
    fs::write(&elsewhere, "foreign").unwrap();
    symlink(&elsewhere, &unit).unwrap();
    let out = home.run(&["service", "enable", "--apply"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is a symlink"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "foreign");
    assert_eq!(home.calls(), "");

    // A unit asuite did not write is not removed by disable.
    fs::remove_file(&unit).unwrap();
    fs::write(&unit, "foreign").unwrap();
    let out = home.run(&["service", "disable", "--apply"]);
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(&unit).unwrap(), "foreign");

    // Enable replaces it, and disable restores the before image.
    let replaced = home.ok(&["service", "enable", "--apply", "--json"]);
    assert_eq!(replaced["change"], "replace");
    let restored = home.ok(&["service", "disable", "--apply", "--json"]);
    assert_eq!(restored["change"], "restore");
    assert_eq!(fs::read_to_string(&unit).unwrap(), "foreign");

    // A unit edited after enable is refused, not overwritten.
    fs::remove_file(&unit).unwrap();
    home.ok(&["service", "enable", "--apply", "--json"]);
    fs::write(&unit, "edited").unwrap();
    for action in ["enable", "disable"] {
        let out = home.run(&["service", action, "--apply"]);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("changed since asuite wrote it"), "{stderr}");
        assert_eq!(fs::read_to_string(&unit).unwrap(), "edited");
    }
}

#[test]
fn disable_keeps_unit_and_receipt_when_unload_fails() {
    let home = Home::new();
    home.ok(&["service", "enable", "--apply", "--json"]);
    let calls = home.root.join("calls");
    for name in ["launchctl", "systemctl"] {
        executable(
            &home.root.join("fake-bin").join(name),
            &format!(
                "#!/bin/sh\necho \"{name} $*\" >> '{}'\ncase \"$*\" in *bootout*|*disable*) exit 5 ;; esac\nexit 0\n",
                calls.display()
            ),
        );
    }
    let out = home.run(&["service", "disable", "--apply"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("the unit and its receipt were kept"),
        "{stderr}"
    );
    assert!(home.unit().exists());
    assert!(fs::read_dir(home.suite().join("receipts")).unwrap().count() > 0);
}

#[test]
fn invalid_config_is_refused_before_any_write() {
    let home = Home::new();
    fs::write(
        home.suite().join("config.toml"),
        "version = 1\n[[services]]\nname = \"x\"\ntool = \"nope\"\n",
    )
    .unwrap();
    let out = home.run(&["service", "enable", "--apply"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not a catalog tool"), "{stderr}");
    assert!(!home.unit().exists());
}
