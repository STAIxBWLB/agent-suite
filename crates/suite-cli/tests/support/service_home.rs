//! Shared harness for the `asuite service` tests.
#![allow(dead_code)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

pub struct Home {
    pub _temp: tempfile::TempDir,
    pub root: PathBuf,
}

pub fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Home {
    pub fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["home", "hub", "suite", "suite/bin", "fake-bin"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            root.join("suite/catalog.toml"),
            include_str!("../../../../catalog/v1.toml"),
        )
        .unwrap();
        executable(&root.join("suite/bin/asuite"), "#!/bin/sh\nexit 0\n");
        let home = Self { _temp: temp, root };
        home.fakes(false);
        home
    }

    /// Stateful fakes: `state` holds the file the manager loaded the label
    /// from. With `fail_unload`, bootout and disable fail and change nothing.
    pub fn fakes(&self, fail_unload: bool) {
        let calls = self.root.join("calls").display().to_string();
        let state = self.root.join("state").display().to_string();
        let missing_fragment = self.root.join("missing.fragment").display().to_string();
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
    if [ -e '{missing_fragment}' ]; then
      printf '%s\n' LoadState=not-found FragmentPath= ActiveState=active
    elif [ -e '{state}' ]; then
      printf '%s\n' LoadState=loaded "FragmentPath=$(cat '{state}')" ActiveState=active
    elif [ -e '{unit}' ]; then
      printf '%s\n' LoadState=loaded 'FragmentPath={unit}' ActiveState=inactive
    else
      printf '%s\n' LoadState=not-found FragmentPath= ActiveState=inactive
    fi ;;
esac
exit 0
"#
            ),
        );
    }

    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    pub fn suite(&self) -> PathBuf {
        self.root.join("suite")
    }

    pub fn unit(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.home()
                .join("Library/LaunchAgents/ai.staix.agent-suite.plist")
        } else {
            self.home().join(".config/systemd/user/agent-suite.service")
        }
    }

    /// Manager calls that change state; `print` and `show` are read-only.
    pub fn mutations(&self) -> String {
        self.calls()
            .lines()
            .filter(|line| !line.contains(" print ") && !line.contains(" show "))
            .map(|line| format!("{line}\n"))
            .collect()
    }

    pub fn mutations_since(&self, start: usize) -> String {
        self.calls()[start..]
            .lines()
            .filter(|line| !line.contains(" print ") && !line.contains(" show "))
            .map(|line| format!("{line}\n"))
            .collect()
    }

    pub fn calls(&self) -> String {
        fs::read_to_string(self.root.join("calls")).unwrap_or_default()
    }

    pub fn command(&self) -> Command {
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

    pub fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    pub fn ok(&self, args: &[&str]) -> serde_json::Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

pub fn wait_for(deadline: Duration, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        if done() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    done()
}
