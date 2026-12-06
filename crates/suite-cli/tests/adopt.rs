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
if [ "$1" = manifest ] && [ -n "$FIXTURE_REPOINT_LEGACY_CURRENT" ]; then
  ln -sfn 1.0.0 "$FIXTURE_REPOINT_LEGACY_CURRENT"
fi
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

fn stage_suite_version(fixture: &Fixture, version: semver::Version) -> PathBuf {
    use std::collections::BTreeMap;
    use suite_catalog::{
        catalog::Catalog,
        store::{StagedPackage, Store},
    };

    let store = Store::new(&fixture.suite);
    let catalog = Catalog::load(&fixture.suite).unwrap();
    let tool = catalog.get("fixture").unwrap();
    store
        .install_staged(tool, &version, |root| {
            let executable = root.join("fixture");
            fs::write(&executable, "#!/bin/sh\nexit 0\n")?;
            fs::set_permissions(executable, fs::Permissions::from_mode(0o755))?;
            Ok(StagedPackage {
                binaries: BTreeMap::from([("fixture".into(), PathBuf::from("fixture"))]),
                ..StagedPackage::default()
            })
        })
        .unwrap();
    store.package_dir("fixture")
}

fn stage_newer_suite_current(fixture: &Fixture) -> PathBuf {
    let package = stage_suite_version(fixture, semver::Version::new(3, 0, 0));
    let pointer = package.join("current");
    symlink("3.0.0", &pointer).unwrap();
    assert!(!package.join("2.0.0").exists());
    pointer
}

#[test]
fn adoption_skips_a_newer_active_tool_whose_path_is_already_in_the_suite() {
    let fixture = Fixture::new();
    let current = stage_newer_suite_current(&fixture);
    let bin = fixture.suite.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let launcher = bin.join("fixture");
    fs::write(&launcher, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
    let path_link = fixture.home.join(".local/bin/fixture");
    fs::remove_file(&path_link).unwrap();
    symlink(&launcher, &path_link).unwrap();
    for args in [
        ["adopt", "--json"].as_slice(),
        ["adopt", "--apply", "--json"].as_slice(),
    ] {
        let report = fixture.checked(args);
        assert_eq!(report["already_adopted"], serde_json::json!(["fixture"]));
        assert_eq!(report["tools"], serde_json::json!([]));
        assert_eq!(report["conflicts"], serde_json::json!([]));
        assert_eq!(fs::read_link(&current).unwrap(), Path::new("3.0.0"));
        assert_eq!(fs::read_link(&path_link).unwrap(), launcher);
    }
    assert!(!fixture.suite.join("pkgs/fixture/2.0.0").exists());
}

#[test]
fn adoption_repoints_a_legacy_link_even_when_the_current_version_is_installed() {
    let fixture = Fixture::new();
    let package = stage_suite_version(&fixture, semver::Version::new(2, 0, 0));
    symlink("2.0.0", package.join("current")).unwrap();
    let link = fixture.home.join(".local/bin/fixture");
    let old_link = fs::read_link(&link).unwrap();

    let preview = fixture.checked(&["adopt", "--json"]);
    assert_eq!(preview["already_adopted"], serde_json::json!([]));
    assert_eq!(preview["conflicts"], serde_json::json!([]));
    assert_eq!(preview["tools"][0]["current"], "2.0.0");
    assert_eq!(fs::read_link(&link).unwrap(), old_link);

    fixture.checked(&["adopt", "--apply", "--json"]);
    assert_eq!(
        fs::read_link(&link).unwrap(),
        fixture.suite.join("bin/fixture")
    );
    assert_eq!(
        fs::read_link(package.join("current")).unwrap(),
        Path::new("2.0.0")
    );
    assert_eq!(
        fs::read_link(package.join("previous")).unwrap(),
        Path::new("1.0.0")
    );
    let rerun = fixture.checked(&["adopt", "--json"]);
    assert_eq!(rerun["already_adopted"], serde_json::json!(["fixture"]));
    assert_eq!(rerun["tools"], serde_json::json!([]));
}

#[test]
fn adoption_reports_pointer_conflicts_and_migrates_the_other_tools() {
    let fixture = Fixture::new();
    let current = stage_newer_suite_current(&fixture);
    let package = stage_suite_version(&fixture, semver::Version::new(4, 0, 0));
    let previous = package.join("previous");
    symlink("4.0.0", &previous).unwrap();
    let fixture_link = fixture.home.join(".local/bin/fixture");
    let original = fs::read_link(&fixture_link).unwrap();
    let catalog = fixture.suite.join("catalog.toml");
    let contents = fs::read_to_string(&catalog).unwrap();
    fs::write(
        catalog,
        format!(
            r#"{contents}

[[tools]]
id = "second"
kind = "npm"
source = "@example/second"
binaries = ["second"]
"#
        ),
    )
    .unwrap();
    let second = fixture.legacy.with_file_name("second");
    let prefix = second.join("1.0.0");
    let source = prefix.join("lib/node_modules/@example/second");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join("package.json"),
        r#"{"name":"@example/second","version":"1.0.0"}"#,
    )
    .unwrap();
    fs::create_dir(prefix.join("bin")).unwrap();
    let executable = prefix.join("bin/second");
    fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("1.0.0", second.join("current")).unwrap();
    let second_link = fixture.home.join(".local/bin/second");
    symlink(second.join("current/bin/second"), &second_link).unwrap();

    let preview = fixture.checked(&["adopt", "--json"]);
    assert_eq!(preview["tools"][0]["id"], "second");
    assert_eq!(preview["conflicts"][0]["id"], "fixture");
    let reason = preview["conflicts"][0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("suite current is 3.0.0, legacy current is 2.0.0"),
        "{reason}"
    );
    assert!(
        reason.contains("suite previous is 4.0.0, legacy previous is 1.0.0"),
        "{reason}"
    );
    assert!(
        reason.contains(&format!(
            "{} points to {}",
            fixture_link.display(),
            original.display()
        )),
        "{reason}"
    );
    let repair = "asuite install fixture --adopt --version 3.0.0";
    assert!(reason.contains(repair), "{reason}");
    let human = fixture.run(&["adopt"]);
    assert!(human.status.success());
    let human = String::from_utf8(human.stdout).unwrap();
    assert!(
        human.contains("Conflicts") && human.contains(reason),
        "{human}"
    );

    let applied = fixture.checked(&["adopt", "--apply", "--json"]);
    assert_eq!(applied["conflicts"], preview["conflicts"]);
    assert_eq!(applied["activation"]["changes"][0]["id"], "second");
    assert_eq!(
        fs::read_link(&second_link).unwrap(),
        fixture.suite.join("bin/second")
    );
    assert_eq!(fs::read_link(&fixture_link).unwrap(), original);
    assert_eq!(fs::read_link(current).unwrap(), Path::new("3.0.0"));
    assert!(!fixture.suite.join("pkgs/fixture/2.0.0").exists());
    let args: Vec<_> = repair.split_whitespace().skip(1).collect();
    let output = fixture.run(&args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_link(&fixture_link).unwrap(),
        fixture.suite.join("bin/fixture")
    );
    assert_eq!(fs::read_link(previous).unwrap(), Path::new("4.0.0"));
}

#[test]
fn adoption_reports_a_previous_only_conflict_without_claiming_no_work_exists() {
    let fixture = Fixture::new();
    let package = stage_suite_version(&fixture, semver::Version::new(3, 0, 0));
    let previous = package.join("previous");
    symlink("3.0.0", &previous).unwrap();
    for args in [&["adopt"][..], &["adopt", "--apply"][..]] {
        let output = fixture.run(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains("No tools adopted. 1 conflict needs attention."),
            "{stdout}"
        );
        assert!(
            !stdout.contains("No legacy tool versions to adopt"),
            "{stdout}"
        );
        assert!(
            stdout.contains("suite previous is 3.0.0, legacy previous is 1.0.0"),
            "{stdout}"
        );
        assert!(!stdout.contains("suite current is"), "{stdout}");
    }
    assert!(!package.join("current").exists());
    assert_eq!(fs::read_link(previous).unwrap(), Path::new("3.0.0"));
}

#[test]
fn adoption_refuses_to_promote_if_the_legacy_plan_changes_during_preparation() {
    let fixture = Fixture::new();
    let legacy_current = fixture.legacy.join("current");
    let user_bin = fixture.home.join(".local/bin/fixture");
    let original_link = fs::read_link(&user_bin).unwrap();
    let output = fixture
        .command(env!("CARGO_BIN_EXE_asuite"))
        .env("FIXTURE_REPOINT_LEGACY_CURRENT", &legacy_current)
        .args(["adopt", "--apply"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("The adoption plan changed before activation"),
        "{error}"
    );
    assert_eq!(fs::read_link(legacy_current).unwrap(), Path::new("1.0.0"));
    assert_eq!(fs::read_link(user_bin).unwrap(), original_link);
    assert!(!fixture.suite.join("bin/fixture").exists());
    for name in ["current", "previous", "1.0.0", "2.0.0"] {
        assert!(!fixture.suite.join("pkgs/fixture").join(name).exists());
    }
}

#[test]
fn gc_names_the_invalid_environment_before_inspecting_the_hub_boundary() {
    let fixture = Fixture::new();
    let binary = env!("CARGO_BIN_EXE_asuite");
    let output = fixture
        .command(binary)
        .env_remove("HOME")
        .arg("gc")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("HOME is not set")
            && error.contains("Set HOME to your absolute home directory"),
        "{error}"
    );
    let output = fixture
        .command(binary)
        .env("AGENTHUB_HOME", "relative/hub")
        .arg("gc")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("AGENTHUB_HOME must be absolute") && error.contains("use an absolute path"),
        "{error}"
    );
    assert!(
        !error.contains("Cannot verify the hub release directory boundary"),
        "{error}"
    );
    assert!(!fixture.suite.join("pkgs").exists());
}
