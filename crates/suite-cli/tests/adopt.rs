use serde_json::Value;
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    hub: PathBuf,
    suite: PathBuf,
    legacy: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let home = base.join("home");
        let hub = base.join("hub");
        let suite = base.join("suite");
        let legacy = home.join(".local/share/dotfiles/tools/fixture");
        for directory in [&home, &hub, &suite, &legacy] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::set_permissions(&suite, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            suite.join("catalog.toml"),
            r#"version = 1
[[tools]]
id = "fixture"
kind = "npm"
source = "@example/fixture"
binaries = ["fixture"]
mcp = { server = "fixture" }
"#,
        )
        .unwrap();
        for version in ["1.0.0", "2.0.0"] {
            let prefix = legacy.join(version);
            let package = prefix.join("lib/node_modules/@example/fixture");
            fs::create_dir_all(package.join("bin")).unwrap();
            fs::write(
                package.join("package.json"),
                format!(r#"{{"name":"@example/fixture","version":"{version}"}}"#),
            )
            .unwrap();
            let executable = package.join("bin/fixture");
            let backend = r#"
if [ "$1" = mcp ]; then
  exec /usr/bin/python3 -u -c '
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"],
                  "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fixture", "version": "VERSION"}}
    elif method == "server/discover":
        result = {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
    elif method == "tools/list":
        result = {"tools": []}
    elif method == "resources/list":
        result = {"resources": []}
    elif method == "resources/templates/list":
        result = {"resourceTemplates": []}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                          "error": {"code": -32601, "message": "unknown method"}}))
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
'
fi
printf '%s %s\n' 'VERSION' "$0"
if [ "$1" = hold ]; then exec /bin/sleep 60; fi
"#;
            fs::write(
                &executable,
                format!("#!/bin/sh{backend}").replace("VERSION", version),
            )
            .unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
            fs::create_dir(prefix.join("bin")).unwrap();
            symlink(
                "../lib/node_modules/@example/fixture/bin/fixture",
                prefix.join("bin/fixture"),
            )
            .unwrap();
        }
        symlink("2.0.0", legacy.join("current")).unwrap();
        symlink("1.0.0", legacy.join("previous")).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        symlink(
            legacy.join("current/bin/fixture"),
            home.join(".local/bin/fixture"),
        )
        .unwrap();
        fs::create_dir_all(hub.join("releases/1.0.0")).unwrap();
        fs::write(hub.join("releases/1.0.0/keep"), "hub release").unwrap();
        Self {
            _root: root,
            home,
            hub,
            suite,
            legacy,
        }
    }

    fn command(&self, path: impl AsRef<Path>) -> Command {
        let mut command = Command::new(path.as_ref());
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("AGENTHUB_HOME", &self.hub)
            .env("AGENT_SUITE_HOME", &self.suite);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_asuite"))
            .args(args)
            .output()
            .unwrap()
    }

    fn checked(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn preview_and_apply_keep_the_legacy_store_and_hub_releases_intact() {
    let fixture = Fixture::new();
    let entry = fixture.home.join(".local/bin/fixture");
    let original = fs::read_link(&entry).unwrap();
    let preview = fixture.checked(&["adopt", "--json"]);
    assert_eq!(preview["applied"], false);
    assert_eq!(preview["tools"][0]["current"], "2.0.0");
    assert_eq!(preview["tools"][0]["previous"], "1.0.0");
    assert_eq!(fs::read_link(&entry).unwrap(), original);
    assert!(!fixture.suite.join("pkgs").exists());
    assert!(!fixture.suite.join("bin").exists());
    assert!(!fixture.suite.join(".lock").exists());

    let report = fixture.checked(&["adopt", "--apply", "--json"]);
    assert_eq!(report["applied"], true);
    assert_eq!(report["activation"]["changes"][0]["id"], "fixture");
    assert!(
        suite_catalog::snapshot::load(
            &suite_catalog::store::Store::new(&fixture.suite),
            "fixture",
            &semver::Version::new(2, 0, 0)
        )
        .unwrap()
        .is_some()
    );
    assert_eq!(
        fs::read_link(&entry).unwrap(),
        fixture.suite.join("bin/fixture")
    );
    let package = fixture.suite.join("pkgs/fixture");
    assert_eq!(
        fs::read_link(package.join("current")).unwrap(),
        Path::new("2.0.0")
    );
    assert_eq!(
        fs::read_link(package.join("previous")).unwrap(),
        Path::new("1.0.0")
    );
    let output = fixture.command(&entry).output().unwrap();
    assert!(output.status.success());
    let launch = String::from_utf8(output.stdout).unwrap();
    assert!(
        launch.starts_with(&format!("2.0.0 {}/2.0.0/", package.display())),
        "{launch}"
    );
    let rerun = fixture.checked(&["adopt", "--apply", "--json"]);
    assert_eq!(rerun["tools"], serde_json::json!([]));
    assert_eq!(rerun["already_adopted"], serde_json::json!(["fixture"]));

    let child = fixture
        .command(&entry)
        .arg("hold")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut held = ChildGuard(child);
    let mut line = String::new();
    BufReader::new(held.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, launch);

    // The former current is no longer named by any pointer. Only the live
    // process (or its lease on supported systems) keeps that copy during GC.
    fs::remove_file(package.join("current")).unwrap();
    symlink("1.0.0", package.join("current")).unwrap();
    fs::remove_file(package.join("previous")).unwrap();
    let moved = fixture.checked(&["adopt", "--json"]);
    assert_eq!(moved["tools"], serde_json::json!([]));
    assert_eq!(moved["already_adopted"], serde_json::json!(["fixture"]));
    assert_eq!(
        fs::read_link(package.join("current")).unwrap(),
        Path::new("1.0.0")
    );
    let gc = fixture.checked(&["gc", "--json"]);
    assert!(package.join("2.0.0").exists(), "{gc}");
    assert_eq!(
        fs::read_link(fixture.legacy.join("current")).unwrap(),
        Path::new("2.0.0")
    );
    assert_eq!(
        fs::read_link(fixture.legacy.join("previous")).unwrap(),
        Path::new("1.0.0")
    );
    assert!(fixture.legacy.join("2.0.0/bin/fixture").exists());
    assert!(fixture.legacy.join("1.0.0/bin/fixture").exists());
    assert_eq!(
        fs::read_to_string(fixture.hub.join("releases/1.0.0/keep")).unwrap(),
        "hub release"
    );
}

#[test]
fn adoption_reports_matching_hand_written_units_without_unloading() {
    let fixture = Fixture::new();
    fs::write(
        fixture.suite.join("config.toml"),
        "version = 1\n[[services]]\nname = \"fixture\"\ntool = \"fixture\"\nargs = [\"serve\"]\n",
    )
    .unwrap();
    let (path, content, manager) = if cfg!(target_os = "macos") {
        (
            fixture
                .home
                .join("Library/LaunchAgents/local.fixture.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>Label</key><string>local.fixture</string>
<key>ProgramArguments</key><array><string>{}/current/bin/fixture</string><string>serve</string></array>
</dict></plist>"#,
                fixture.legacy.display()
            ),
            "launchctl",
        )
    } else {
        (
            fixture
                .home
                .join(".config/systemd/user/local-fixture.service"),
            format!(
                "[Service]\nExecStart=\"{}/current/bin/fixture\" serve\n",
                fixture.legacy.display()
            ),
            "systemctl",
        )
    };
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &content).unwrap();
    let report = fixture.checked(&["adopt", "--apply", "--json"]);
    assert_eq!(report["hand_written_units"].as_array().unwrap().len(), 1);
    assert_eq!(
        report["hand_written_units"][0]["path"],
        path.to_str().unwrap()
    );
    assert_eq!(report["hand_written_units"][0]["unload"][0], manager);
    assert_eq!(fs::read_to_string(path).unwrap(), content);
}

#[test]
fn adoption_and_gc_refuse_a_suite_store_inside_hub_releases() {
    let fixture = Fixture::new();
    let release = fixture.hub.join("releases/1.0.0");
    fs::set_permissions(&release, fs::Permissions::from_mode(0o700)).unwrap();
    for args in [&["adopt", "--apply"][..], &["gc"][..]] {
        let output = fixture
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("AGENT_SUITE_HOME", &release)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("hub release directory"));
    }
    assert_eq!(
        fs::read_to_string(release.join("keep")).unwrap(),
        "hub release"
    );
    assert!(!release.join("pkgs").exists());
}
