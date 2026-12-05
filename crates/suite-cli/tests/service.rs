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
        executable(&root.join("suite/bin/asuite"), "#!/bin/sh\nexit 0\n");
        let home = Self { _temp: temp, root };
        home.fakes(false);
        home
    }

    /// Stateful fakes: `state` holds the file the manager loaded the label
    /// from. With `fail_unload`, bootout and disable fail and change nothing.
    fn fakes(&self, fail_unload: bool) {
        let calls = self.root.join("calls").display().to_string();
        let state = self.root.join("state").display().to_string();
        let unit = self.unit().display().to_string();
        let fail = if fail_unload { "exit 5" } else { ":" };
        // A `fail.load` file makes bootstrap and enable fail, as an
        // interruption before the job is loaded would leave it.
        let fail_load = format!(
            "[ -e '{}' ] && exit 5",
            self.root.join("fail.load").display()
        );
        executable(
            &self.root.join("fake-bin/launchctl"),
            &format!(
                r#"#!/bin/sh
echo "launchctl $*" >> '{calls}'
case "$1" in
  bootstrap) {fail_load}; [ -e '{state}' ] && {{ echo "Bootstrap failed: 5: Input/output error" >&2; exit 5; }}; printf '%s' "$3" > '{state}' ;;
  bootout) {fail}; [ -e '{state}' ] || exit 113; rm -f '{state}' ;;
  print) [ -e '{state}' ] || {{ echo "Could not find service" >&2; exit 113; }}; echo "	path = $(cat '{state}')"; echo "	state = running" ;;
esac
exit 0
"#
            ),
        );
        executable(
            &self.root.join("fake-bin/systemctl"),
            &format!(
                r#"#!/bin/sh
echo "systemctl $*" >> '{calls}'
case "$2" in
  enable) {fail_load}; printf '%s' '{unit}' > '{state}' ;;
  disable) {fail}; rm -f '{state}' ;;
  restart) {fail} ;;
  show) case "$3" in --property=ActiveState) if [ -e '{state}' ]; then echo ActiveState=active; else echo ActiveState=inactive; fi; exit 0 ;; esac
    if [ -e '{state}' ]; then echo LoadState=loaded; echo "FragmentPath=$(cat '{state}')"; elif [ -e '{unit}' ]; then echo LoadState=loaded; echo 'FragmentPath={unit}'; else echo LoadState=not-found; echo FragmentPath=; fi ;;
esac
exit 0
"#
            ),
        );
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

    /// Manager calls that change state; `print` and `show` are read-only.
    fn mutations(&self) -> String {
        self.calls()
            .lines()
            .filter(|line| !line.contains(" print ") && !line.contains(" show "))
            .map(|line| format!("{line}\n"))
            .collect()
    }

    fn mutations_since(&self, start: usize) -> String {
        self.calls()[start..]
            .lines()
            .filter(|line| !line.contains(" print ") && !line.contains(" show "))
            .map(|line| format!("{line}\n"))
            .collect()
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
    let pid = home.root.join("pid");
    // The fixture records its argument and working directory, exits on its
    // first start, and stays alive on the next one.
    executable(
        &home.suite().join("bin/ahub"),
        &format!(
            "#!/bin/sh\nfirst=1; [ -e '{starts}' ] && first=0\necho \"$1 $(pwd)\" >> '{starts}'\necho fixture-log\n[ $first = 1 ] && exit 3\necho $$ > '{pid}'\nexec sleep 120\n",
            starts = starts.display(),
            pid = pid.display()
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
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The production backoff is 1 s, so the restart lands after about a second.
    let restarted = wait_for(Duration::from_secs(20), || {
        fs::read_to_string(&pid).is_ok_and(|text| !text.trim().is_empty())
    });
    let live = fs::read_to_string(&pid)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let alive = |pid: &str| {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    assert!(
        restarted && alive(&live),
        "the restarted service is not running"
    );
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
    // On macOS the runner writes its own diagnostics to logs/service.log.
    let stderr = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        fs::read_to_string(home.suite().join("logs/service.log")).unwrap_or_default()
    );
    assert!(stopped, "runner ignored SIGTERM: {stderr}");
    assert!(out.status.success(), "{stderr}");
    assert!(
        !alive(&live),
        "the live service outlived the runner: {stderr}"
    );
    let text = fs::read_to_string(&starts).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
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
    assert!(text.contains("/usr/bin:/bin"), "{text}");
    assert!(
        text.contains(&home.root.join("hub").display().to_string()),
        "{text}"
    );
    assert!(
        text.contains(&home.suite().join("bin/asuite").display().to_string()),
        "{text}"
    );
    assert!(!home.unit().exists());
    assert!(!home.suite().join("receipts").exists());
    assert_eq!(home.mutations(), "");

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

    // Re-enable after a PATH change reloads the loaded job.
    let before = home.calls().len();
    let out = home
        .command()
        .env(
            "PATH",
            format!(
                "{}:/opt/runtime/bin:/usr/bin:/bin",
                home.root.join("fake-bin").display()
            ),
        )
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
    let reload = home.calls()[before..].to_owned();
    if cfg!(target_os = "macos") {
        assert!(reload.contains("launchctl bootout gui/"), "{reload}");
        assert!(reload.contains("launchctl bootstrap gui/"), "{reload}");
    } else {
        assert!(
            reload.contains("systemctl --user restart agent-suite.service"),
            "{reload}"
        );
    }

    let status = home.ok(&["service", "status", "--json"]);
    assert_eq!(status["present"], true);
    assert_eq!(status["matches"], false);
    // The status shell's PATH lacks the runtime entry the unit recorded.
    assert_eq!(status["drift"], serde_json::json!(["PATH"]));
    assert_eq!(status["loaded"]["state"], "loaded");
    assert_eq!(
        status["loaded"]["source"],
        home.unit().display().to_string()
    );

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
    assert_eq!(home.mutations(), "");

    // A unit asuite did not write is neither replaced nor removed.
    fs::remove_file(&unit).unwrap();
    fs::write(&unit, "foreign").unwrap();
    for action in ["enable", "disable", "restart"] {
        let out = home.run(&["service", action, "--apply"]);
        assert!(!out.status.success(), "{action}");
        assert_eq!(fs::read_to_string(&unit).unwrap(), "foreign");
    }
    assert_eq!(home.mutations(), "");

    // A unit edited after enable is refused, not overwritten or restarted.
    fs::remove_file(&unit).unwrap();
    home.ok(&["service", "enable", "--apply", "--json"]);
    fs::write(&unit, "edited").unwrap();
    for action in ["enable", "disable", "restart"] {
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
    home.fakes(true);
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
fn a_failed_reload_is_reported_and_a_rerun_is_idempotent() {
    let home = Home::new();
    home.ok(&["service", "enable", "--apply", "--json"]);
    home.fakes(true);
    let changed = format!(
        "{}:/opt/runtime/bin:/usr/bin:/bin",
        home.root.join("fake-bin").display()
    );
    let enable = || {
        home.command()
            .env("PATH", &changed)
            .args(["service", "enable", "--apply", "--json"])
            .output()
            .unwrap()
    };
    let out = enable();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("rerun enable"));
    // The new image was never applied, so the rerun sends the full
    // sequence again instead of leaving the old definition loaded.
    home.fakes(false);
    let before = home.calls().len();
    let out = enable();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rerun = home.calls()[before..].to_owned();
    if cfg!(target_os = "macos") {
        assert!(rerun.contains("launchctl bootout gui/"), "{rerun}");
        assert!(rerun.contains("launchctl bootstrap gui/"), "{rerun}");
    } else {
        assert!(rerun.contains("systemctl --user enable --now"), "{rerun}");
        assert!(rerun.contains("systemctl --user restart"), "{rerun}");
    }
    // Now settled: an identical rerun sends nothing.
    let before = home.calls().len();
    let out = enable();
    assert!(out.status.success());
    assert_eq!(home.mutations_since(before), "");
}

#[test]
fn enable_requires_the_stable_launcher() {
    let home = Home::new();
    fs::remove_file(home.suite().join("bin/asuite")).unwrap();
    let out = home.run(&["service", "enable", "--apply"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stable launcher"));
    assert!(!home.unit().exists());
}

#[test]
fn a_label_loaded_from_another_file_is_not_claimed() {
    let home = Home::new();
    fs::write(home.root.join("state"), "/elsewhere/agent-suite").unwrap();
    for action in ["enable", "restart"] {
        let out = home.run(&["service", action, "--apply"]);
        assert!(!out.status.success(), "{action}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("loaded from /elsewhere/agent-suite") || stderr.contains("not enabled"),
            "{stderr}"
        );
    }
    assert!(!home.unit().exists());
    assert_eq!(home.mutations(), "");
}

#[test]
fn a_unit_that_is_not_a_regular_file_is_refused_without_reading() {
    let home = Home::new();
    let unit = home.unit();
    fs::create_dir_all(unit.parent().unwrap()).unwrap();
    let made = Command::new("mkfifo").arg(&unit).status().unwrap();
    assert!(made.success());
    for args in [
        &["service", "enable", "--apply"][..],
        &["service", "status"][..],
    ] {
        let out = home.run(args);
        assert!(!out.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("not a regular file"), "{stderr}");
    }
}

#[test]
fn a_symlinked_xdg_config_home_is_refused() {
    let home = Home::new();
    let real = home.root.join("real-config");
    fs::create_dir(&real).unwrap();
    let link = home.root.join("linked-config");
    symlink(&real, &link).unwrap();
    let out = home
        .command()
        .env("XDG_CONFIG_HOME", &link)
        .args(["service", "enable", "--apply"])
        .output()
        .unwrap();
    if cfg!(target_os = "macos") {
        // launchd ignores XDG_CONFIG_HOME.
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    } else {
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("is a symlink"));
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
    }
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

#[test]
fn a_control_character_in_path_is_refused() {
    let home = Home::new();
    let out = home
        .command()
        .env(
            "PATH",
            format!(
                "{}:/usr/bin:/bin:/odd\ndir",
                home.root.join("fake-bin").display()
            ),
        )
        .args(["service", "enable", "--apply"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("control character"));
    assert!(!home.unit().exists());
}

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
