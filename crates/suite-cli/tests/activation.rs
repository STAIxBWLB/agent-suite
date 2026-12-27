#[path = "activation/abot.rs"]
mod abot;
#[path = "activation/achan.rs"]
mod achan;
#[path = "activation/ajob.rs"]
mod ajob;
#[path = "activation/ajob_console.rs"]
mod ajob_console;
#[path = "activation/alean.rs"]
mod alean;
#[path = "activation/arev.rs"]
mod arev;
#[path = "activation/atask.rs"]
mod atask;
#[path = "activation/binary_release.rs"]
mod binary_release;
#[path = "activation/claude_amem.rs"]
mod claude_amem;
#[path = "activation/doctor_update.rs"]
mod doctor_update;
#[path = "activation/offline_release.rs"]
mod offline_release;
#[path = "activation/pending_hold.rs"]
mod pending_hold;
#[path = "activation/preview_parity.rs"]
mod preview_parity;
#[path = "activation/receipt_refresh.rs"]
mod receipt_refresh;
#[path = "activation/shared_container.rs"]
mod shared_container;
#[path = "activation/undo_origin.rs"]
mod undo_origin;
#[path = "activation/workspace_advice.rs"]
mod workspace_advice;

use semver::Version;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};
use suite_catalog::{
    activate::{self, pointer},
    catalog::Catalog,
    manifest::Manifest,
    store::{StagedPackage, Store},
};
use suite_hosts::receipt::{Target, receipt_path};
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    store: Store,
    home: PathBuf,
}

impl Fixture {
    fn new(catalog: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        // Like a home directory, whatever the umask: the console loads no
        // module below a directory that others can write to.
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = temp.path().canonicalize().unwrap();
        let catalog_path = root.join("suite");
        fs::create_dir(&catalog_path).unwrap();
        fs::set_permissions(&catalog_path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(catalog_path.join("catalog.toml"), catalog).unwrap();
        let home = root.join("home");
        fs::create_dir(&home).unwrap();
        let registry_bin = root.join("registry-bin");
        fs::create_dir(&registry_bin).unwrap();
        for name in ["curl", "bun"] {
            let stub = registry_bin.join(name);
            fs::write(&stub, "#!/bin/sh\nexit 22\n").unwrap();
            fs::set_permissions(stub, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self {
            _temp: temp,
            store: Store::new(catalog_path),
            home,
        }
    }

    fn set_catalog(&self, content: &str) {
        fs::write(self.store.home().join("catalog.toml"), content).unwrap();
    }

    fn bin(&self, name: &str) -> PathBuf {
        self.home.join(".local/bin").join(name)
    }

    fn command(&self, path: impl AsRef<Path>) -> Command {
        let mut command = Command::new(path.as_ref());
        command
            .env_clear()
            .env(
                "PATH",
                std::env::join_paths(
                    std::iter::once(self.home.parent().unwrap().join("registry-bin"))
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            )
            .env("HOME", &self.home)
            .env("AGENT_SUITE_HOME", self.store.home())
            .env("AGENTHUB_HOME", self._temp.path().join("hub"));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(env!("CARGO_BIN_EXE_asuite"))
            .args(args)
            .output()
            .unwrap()
    }

    fn checked(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn set_release_latest(&self, version: &str) {
        fs::write(
            self.home.parent().unwrap().join("registry-bin/curl"),
            format!("#!/bin/sh\nfor arg do case \"$arg\" in --head) head=1 ;; esac; done\n[ \"$head\" = 1 ] || exit 22\nprintf '200\\n%s' https://github.com/example/fixture/releases/tag/v{version}\n"),
        )
        .unwrap();
    }

    fn set_release_lookup_failure(&self) {
        fs::write(
        self.home.parent().unwrap().join("registry-bin/curl"),
        "#!/bin/sh\nprintf '429\\nhttps://secret-fixture@example.invalid/'\nprintf '%s' 'Authorization: secret-fixture' >&2\nexit 22\n",
    ).unwrap();
    }

    fn stage(&self, id: &str, version: &str, body: &str, manifest: Option<Value>) {
        self.stage_with(id, version, body, manifest, |_| {});
    }

    fn stage_with(
        &self,
        id: &str,
        version: &str,
        body: &str,
        manifest: Option<Value>,
        before_write: impl FnOnce(&Path),
    ) {
        let catalog = Catalog::load(self.store.home()).unwrap();
        let tool = catalog.get(id).unwrap();
        let version = Version::parse(version).unwrap();
        self.store
            .install_staged(tool, &version, |root| {
                before_write(root);
                let path = root.join(id);
                fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
                let manifest = manifest
                    .as_ref()
                    .map(|data| Manifest::parse(&serde_json::to_vec(data)?))
                    .transpose()?;
                Ok(StagedPackage {
                    binaries: [(id.into(), PathBuf::from(id))].into(),
                    manifest,
                    ..StagedPackage::default()
                })
            })
            .unwrap();
    }
}

fn tool_catalog(version: &str) -> String {
    format!(
        r#"version = 1
[[tools]]
id = "fixture"
kind = "release"
source = "example/fixture"
pin = "{version}"
binaries = ["fixture"]
requires = [{{ tool = "missing", version = "^1.0" }}]
"#
    )
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn list_skips_registry_lookups_for_inactive_tools() {
    let fixture = Fixture::new(
        r#"version = 1
[[tools]]
id = "inactive"
kind = "npm"
source = "inactive"
pin = "1.0.0"
binaries = ["inactive"]
"#,
    );
    let bun = fixture.bin("bun");
    fs::create_dir_all(bun.parent().unwrap()).unwrap();
    fs::write(
        &bun,
        r#"#!/bin/sh
touch "$HOME/lookup-ran"
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&bun, fs::Permissions::from_mode(0o755)).unwrap();
    let result = fixture
        .command(env!("CARGO_BIN_EXE_asuite"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", bun.parent().unwrap().display()),
        )
        .args(["list", "--json"])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(!fixture.home.join("lookup-ran").exists());
    let list: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(list["tools"][0]["latest"], "1.0.0");
}

#[test]
fn implicit_install_and_update_hold_newer_active_versions() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.set_release_latest("1.5.0");
    fixture.stage("fixture", "1.0.0", "exit 0", None);
    fixture.stage("fixture", "2.0.0", "exit 0", None);
    fixture.checked(&["install", "fixture", "--version", "2.0.0", "--json"]);

    let plan = fixture.checked(&["update", "--dry-run", "--json"]);
    assert_eq!(plan["activate"], json!({}));
    assert_eq!(plan["held"][0]["current"], "2.0.0");
    assert_eq!(plan["held"][0]["pin"], "1.0.0");
    let text = fixture.run(&["update", "--dry-run"]);
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("would downgrade"));
    assert!(text.contains("asuite install fixture --version 1.5.0"));
    let install = fixture.checked(&["install", "fixture", "--json"]);
    assert_eq!(install["held"], plan["held"]);

    let list = fixture.checked(&["list", "--json"]);
    let tool = &list["tools"][0];
    assert_eq!(tool["held"], true);
    assert_eq!(tool["latest"], "2.0.0");
    assert_eq!(tool["pin"], "1.0.0");
    assert_eq!(tool["target"], "1.5.0");
    let text = fixture.run(&["list"]);
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("latest 2.0.0"));
    assert!(text.contains("held (target 1.5.0)"));

    let lowered = fixture.checked(&["install", "fixture", "--version", "1.0.0", "--json"]);
    assert_eq!(lowered["changes"][0]["current"], "1.0.0");
    let plan = fixture.checked(&["update", "--dry-run", "--json"]);
    assert_eq!(plan["activate"], json!({"fixture": "1.5.0"}));
    assert_eq!(plan["held"], json!([]));
    let list = fixture.checked(&["list", "--json"]);
    assert_eq!(list["tools"][0]["latest"], "1.5.0");
}

#[test]
fn all_held_install_and_update_use_activation_json() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.set_release_latest("1.0.0");
    fixture.stage("fixture", "2.0.0", "exit 0", None);
    fixture.checked(&["install", "fixture", "--version", "2.0.0", "--json"]);

    for args in [&["update", "--json"][..], &["install", "fixture", "--json"]] {
        let output = fixture.checked(args);
        assert_eq!(output["changes"], json!([]));
        assert_eq!(output["console_warnings"], json!([]));
        assert_eq!(output["held"][0]["current"], "2.0.0");
        assert!(output.get("dry_run").is_none());
        assert!(output.get("activate").is_none());
    }
}

#[test]
fn held_adoption_links_to_the_current_version() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.set_release_latest("1.0.0");
    fixture.stage("fixture", "3.0.0", "printf 'current'", None);
    fixture.checked(&["install", "fixture", "--version", "3.0.0", "--json"]);
    let user = fixture.bin("fixture");
    let legacy = fixture.home.join("legacy/fixture/2.0.0/bin/fixture");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(&legacy, "legacy executable").unwrap();
    fs::remove_file(&user).unwrap();
    symlink(&legacy, &user).unwrap();

    let plan = fixture.run(&["install", "fixture", "--adopt", "--dry-run"]);
    assert!(plan.status.success());
    assert!(String::from_utf8_lossy(&plan.stdout).contains("--adopt --version 3.0.0"));
    assert_eq!(fs::read_link(&user).unwrap(), legacy);

    let output = fixture.checked(&["install", "fixture", "--adopt", "--json"]);
    assert_eq!(output["changes"], json!([]));
    assert_eq!(output["held"][0]["current"], "3.0.0");
    assert_eq!(output["held"][0]["candidate"], "2.0.0");
    assert_eq!(
        fs::read_link(&user).unwrap(),
        fixture.store.home().join("bin/fixture")
    );
    assert_eq!(fixture.command(&user).output().unwrap().stdout, b"current");
}

#[test]
fn asuite_activation_repoints_the_dotfiles_link() {
    let fixture = Fixture::new(
        r#"version = 1
[[tools]]
id = "asuite"
kind = "release"
source = "example/fixture"
pin = "1.0.0"
binaries = ["asuite"]
"#,
    );
    fixture.set_release_latest("1.0.0");
    fixture.stage("asuite", "1.0.0", "exit 0", None);
    let user = fixture.bin("asuite");
    let dotfiles = fixture.home.join(".local/share/dotfiles/asuite/bin/asuite");
    fs::create_dir_all(dotfiles.parent().unwrap()).unwrap();
    fs::write(&dotfiles, "dotfiles copy").unwrap();
    fs::create_dir_all(user.parent().unwrap()).unwrap();
    let stable = fixture.store.home().join("bin/asuite");

    for args in [
        &["install", "asuite", "--version", "1.0.0"][..],
        &[
            "install",
            "asuite",
            "--version",
            "1.0.0",
            "--adopt",
            "--json",
        ],
    ] {
        let _ = fs::remove_file(&user);
        symlink(&dotfiles, &user).unwrap();
        let output = fixture.run(args);
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        if args.contains(&"--json") {
            let report: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(report["repointed_links"], json!([user]));
            assert_eq!(report["preserved_links"], json!([]));
        } else {
            assert!(
                stdout.contains(&format!(
                    "repointed {} from the dotfiles copy",
                    user.display()
                )),
                "{stdout}"
            );
        }
        assert_eq!(fs::read_link(&user).unwrap(), stable);
        assert_eq!(fs::read_to_string(&dotfiles).unwrap(), "dotfiles copy");
    }
}

#[test]
fn asuite_activation_manages_the_ast_alias() {
    let fixture = Fixture::new(
        r#"version = 1
[[tools]]
id = "asuite"
kind = "release"
source = "example/fixture"
pin = "1.0.0"
binaries = ["asuite"]
"#,
    );
    fixture.set_release_latest("1.0.0");
    fixture.stage(
        "asuite",
        "1.0.0",
        "printf 'staged asuite %s\\n' \"$*\"",
        None,
    );
    let alias = fixture.bin("ast");
    let dotfiles = fixture.home.join(".local/share/dotfiles/asuite/bin/asuite");
    fs::create_dir_all(dotfiles.parent().unwrap()).unwrap();
    fs::write(&dotfiles, "dotfiles copy").unwrap();
    let stable = fixture.store.home().join("bin/ast");
    let install = ["install", "asuite", "--version", "1.0.0", "--json"];
    let adopt = [
        "install",
        "asuite",
        "--version",
        "1.0.0",
        "--adopt",
        "--json",
    ];

    // Absent: created, and runs the current asuite through bin/asuite.
    let report = fixture.checked(&install);
    assert_eq!(report["repointed_links"], json!([]));
    assert_eq!(report["preserved_links"], json!([]));
    assert_eq!(fs::read_link(&alias).unwrap(), stable);
    assert!(fs::symlink_metadata(&stable).unwrap().is_file());
    let output = fixture.command(&alias).arg("--version").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"staged asuite --version\n");

    // A launcher with no alias support still serves it: the script names asuite.
    let script = fs::read_to_string(&stable).unwrap();
    assert!(
        script.contains(&format!(
            "exec '{}' \"$@\"",
            fixture
                .store
                .home()
                .canonicalize()
                .unwrap()
                .join("bin/asuite")
                .display()
        )),
        "{script}"
    );

    // Dotfiles copy: repointed.
    fs::remove_file(&alias).unwrap();
    symlink(&dotfiles, &alias).unwrap();
    let report = fixture.checked(&install);
    assert_eq!(report["repointed_links"], json!([alias]));
    assert_eq!(fs::read_link(&alias).unwrap(), stable);
    assert_eq!(fs::read_to_string(&dotfiles).unwrap(), "dotfiles copy");

    // Another link or a regular file: preserved, even with --adopt.
    let foreign = fixture.home.join("elsewhere");
    fs::remove_file(&alias).unwrap();
    symlink(&foreign, &alias).unwrap();
    let report = fixture.checked(&adopt);
    assert_eq!(report["preserved_links"], json!([alias]));
    assert_eq!(fs::read_link(&alias).unwrap(), foreign);
    fs::remove_file(&alias).unwrap();
    fs::write(&alias, "foreign").unwrap();
    let report = fixture.checked(&adopt);
    assert_eq!(report["preserved_links"], json!([alias]));
    assert_eq!(fs::read_to_string(&alias).unwrap(), "foreign");

    // A launcher copied by a release without the alias, as after a rollback,
    // still serves bin/ast: the script calls it by the name asuite.
    let launcher = fixture.store.home().join("bin/.asuite-launcher");
    fs::remove_file(&launcher).unwrap();
    fs::write(
        &launcher,
        "#!/bin/sh\n[ \"${0##*/}\" = asuite ] || { echo unknown suite launcher; exit 1; }\necho old launcher \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
    let output = fixture.command(&stable).arg("--version").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"old launcher --version\n");
}

#[test]
fn the_ast_alias_is_left_alone_when_the_suite_bin_is_the_path_directory() {
    let fixture = Fixture::new(
        r#"version = 1
[[tools]]
id = "asuite"
kind = "release"
source = "example/fixture"
pin = "1.0.0"
binaries = ["asuite"]
"#,
    );
    fixture.set_release_latest("1.0.0");
    fixture.stage("asuite", "1.0.0", "printf 'asuite\\n'", None);
    // The Suite home is ~/.local, so bin/ast is also the PATH entry.
    symlink(fixture.store.home(), fixture.home.join(".local")).unwrap();
    let stable = fixture.store.home().join("bin/ast");
    let install = ["install", "asuite", "--version", "1.0.0", "--json"];
    let names_ast = |report: &serde_json::Value| {
        ["preserved_links", "repointed_links"].iter().any(|key| {
            report[key]
                .as_array()
                .unwrap()
                .iter()
                .any(|path| path.as_str().unwrap().ends_with("/ast"))
        })
    };

    assert!(!names_ast(&fixture.checked(&install)));
    assert!(fs::symlink_metadata(&stable).is_err());

    let dotfiles = fixture.home.join(".local/share/dotfiles/asuite/bin/asuite");
    symlink(&dotfiles, &stable).unwrap();
    assert!(!names_ast(&fixture.checked(&install)));
    assert_eq!(fs::read_link(&stable).unwrap(), dotfiles);
}

#[test]
fn a_catalog_tool_that_lists_ast_takes_and_returns_the_name() {
    let alone = r#"version = 1
[[tools]]
id = "asuite"
kind = "release"
source = "example/fixture"
pin = "1.0.0"
binaries = ["asuite"]
"#;
    let shared = format!(
        r#"{alone}
[[tools]]
id = "ast"
kind = "release"
source = "example/other"
pin = "1.0.0"
binaries = ["ast"]
"#
    );
    let fixture = Fixture::new(&shared);
    fixture.set_release_latest("1.0.0");
    fixture.stage("asuite", "1.0.0", "printf 'asuite\\n'", None);
    fixture.stage("ast", "1.0.0", "printf 'other tool\\n'", None);
    let stable = fixture.store.home().join("bin/ast");
    let asuite = ["install", "asuite", "--version", "1.0.0", "--json"];
    let other = ["install", "ast", "--version", "1.0.0", "--json"];
    let run = |expected: &[u8]| {
        let output = fixture.command(fixture.bin("ast")).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected);
    };

    // asuite first: the alias script, then the catalog owner takes the name.
    fixture.set_catalog(alone);
    fixture.checked(&asuite);
    assert!(fs::symlink_metadata(&stable).unwrap().is_file());
    run(b"asuite\n");
    // A failed takeover keeps the alias working: the owner's second binary
    // meets a foreign Suite entry before the name changes hands.
    let foreign = fixture.store.home().join("bin/ast-extra");
    fs::write(&foreign, "foreign").unwrap();
    fixture.set_catalog(&shared.replace(
        "binaries = [\"ast\"]",
        "binaries = [\"ast\", \"ast-extra\"]",
    ));
    let catalog = Catalog::load(fixture.store.home()).unwrap();
    let version = Version::parse("1.1.0").unwrap();
    fixture
        .store
        .install_staged(catalog.get("ast").unwrap(), &version, |root| {
            for name in ["ast", "ast-extra"] {
                fs::write(root.join(name), "#!/bin/sh\nprintf 'other tool\\n'\n")?;
                fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o755))?;
            }
            Ok(StagedPackage {
                binaries: ["ast", "ast-extra"]
                    .map(|name| (name.into(), PathBuf::from(name)))
                    .into(),
                ..StagedPackage::default()
            })
        })
        .unwrap();
    let failed = fixture.run(&["install", "ast", "--version", "1.1.0", "--json"]);
    assert!(!failed.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&failed.stdout),
        String::from_utf8_lossy(&failed.stderr)
    );
    assert!(
        text.contains("foreign suite launcher") && text.contains("ast-extra"),
        "{text}"
    );
    assert!(fs::symlink_metadata(&stable).unwrap().is_file());
    run(b"asuite\n");
    fs::remove_file(&foreign).unwrap();

    fixture.set_catalog(&shared);
    fixture.checked(&other);
    assert_eq!(
        fs::read_link(&stable).unwrap(),
        Path::new(".asuite-launcher")
    );
    run(b"other tool\n");
    fixture.checked(&asuite);
    assert_eq!(
        fs::read_link(&stable).unwrap(),
        Path::new(".asuite-launcher")
    );
    run(b"other tool\n");

    // The owner leaves the catalog: asuite takes the name back.
    fs::remove_file(fixture.store.package_dir("ast").join("current")).unwrap();
    fixture.set_catalog(alone);
    fixture.checked(&asuite);
    assert!(fs::symlink_metadata(&stable).unwrap().is_file());
    run(b"asuite\n");

    // PATH later reaches the Suite bin through a link: --adopt still hands the
    // managed script to the catalog owner.
    let local = fixture.home.join(".local");
    fs::rename(&local, fixture.home.join(".local.before")).unwrap();
    symlink(fixture.store.home(), &local).unwrap();
    fixture.set_catalog(&shared);
    fixture.checked(&["install", "ast", "--version", "1.0.0", "--adopt", "--json"]);
    assert_eq!(
        fs::read_link(&stable).unwrap(),
        Path::new(".asuite-launcher")
    );
    run(b"other tool\n");
}

#[test]
fn implicit_targets_follow_the_registry_above_the_minimum() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.set_release_latest("1.1.0");
    for version in ["0.9.0", "1.0.0", "1.1.0"] {
        fixture.stage("fixture", version, "exit 0", None);
    }
    let installed = fixture.checked(&["install", "fixture", "--json"]);
    assert_eq!(installed["changes"][0]["current"], "1.1.0");
    let exact = fixture.checked(&["install", "fixture", "--version", "0.9.0", "--json"]);
    assert_eq!(exact["changes"][0]["current"], "0.9.0");
    let updated = fixture.checked(&["update", "fixture", "--json"]);
    assert_eq!(updated["changes"][0]["current"], "1.1.0");
    let list = fixture.checked(&["list", "--json"]);
    assert_eq!(list["tools"][0]["target"], "1.1.0");
    assert_eq!(list["tools"][0]["held"], false);

    fixture.set_release_latest("0.8.0");
    fixture.checked(&["install", "fixture", "--version", "0.9.0", "--json"]);
    let updated = fixture.checked(&["update", "fixture", "--json"]);
    assert_eq!(updated["changes"][0]["current"], "1.0.0");
    let list = fixture.checked(&["list", "--json"]);
    assert_eq!(list["tools"][0]["target"], "1.0.0");
    assert_eq!(list["tools"][0]["registry_fallback"], false);
}

#[test]
fn registry_failure_reports_the_minimum_without_a_false_hold() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.set_release_lookup_failure();
    let cause = "release lookup returned HTTP 429";
    for version in ["0.9.0", "1.0.0", "1.2.0"] {
        fixture.stage("fixture", version, "exit 0", None);
    }
    fixture.checked(&["install", "fixture", "--version", "0.9.0", "--json"]);
    let update = fixture.checked(&["update", "--json"]);
    assert_eq!(update["changes"][0]["current"], "1.0.0");
    assert_eq!(
        update["registry_fallbacks"],
        json!({"fixture": {"minimum":"1.0.0", "cause":cause}})
    );

    fixture.checked(&["install", "fixture", "--version", "1.2.0", "--json"]);
    let plan = fixture.checked(&["update", "--dry-run", "--json"]);
    assert_eq!(
        plan["registry_fallbacks"],
        json!({"fixture": {"minimum":"1.0.0", "cause":cause}})
    );
    assert_eq!(plan["activate"], json!({}));
    assert_eq!(plan["held"], json!([]));
    let update = fixture.checked(&["update", "--json"]);
    assert_eq!(update["changes"], json!([]));
    assert_eq!(update["held"], json!([]));
    let list = fixture.checked(&["list", "--json"]);
    let tool = &list["tools"][0];
    assert_eq!(tool["current"], "1.2.0");
    assert_eq!(tool["latest"], "1.2.0");
    assert_eq!(tool["target"], "1.0.0");
    assert_eq!(tool["registry_fallback"], true);
    assert_eq!(tool["registry_fallback_cause"], cause);
    for report in [&update, &plan, &list] {
        assert!(!report.to_string().contains("secret-fixture"));
    }
    assert_eq!(tool["held"], false);
    for args in [&["update", "--dry-run"][..], &["list"]] {
        let output = fixture.run(args);
        assert!(output.status.success());
        let output = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.contains("registry lookup failed (release lookup returned HTTP 429); using catalog minimum 1.0.0")
            && !output.contains("secret-fixture"),
            "{output}"
        );
        assert!(!output.contains("held"), "{output}");
    }
}

#[test]
fn unpinned_lookup_failure_names_the_tool_without_credentials() {
    let catalog = tool_catalog("1.0.0").replace("pin = \"1.0.0\"\n", "");
    let fixture = Fixture::new(&catalog);
    fixture.set_release_lookup_failure();
    fixture.stage("fixture", "1.0.0", "exit 0", None);
    fixture.checked(&["install", "fixture", "--version", "1.0.0", "--json"]);

    for command in ["install", "update"] {
        let output = fixture.run(&[command, "fixture"]);
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("secret-fixture"));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("fixture: registry lookup failed: release lookup returned HTTP 429")
        );
        assert!(!stderr.contains("secret-fixture"));
    }
}

#[test]
fn adopt_uses_the_version_behind_the_legacy_path_link() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage("fixture", "2.0.0", "exit 0", None);
    let legacy = fixture.home.join("legacy/fixture");
    let target = legacy.join("2.0.0/bin/fixture");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, "legacy executable").unwrap();
    symlink("2.0.0", legacy.join("current")).unwrap();
    let user = fixture.bin("fixture");
    fs::create_dir_all(user.parent().unwrap()).unwrap();
    symlink(legacy.join("current/bin/fixture"), &user).unwrap();

    let result = fixture.checked(&["install", "fixture", "--adopt", "--json"]);
    assert_eq!(result["changes"][0]["current"], "2.0.0");
    assert_eq!(
        fs::read_link(user).unwrap(),
        fixture.store.home().join("bin/fixture")
    );
}

#[test]
fn update_preserves_a_launched_process_and_reports_the_old_version() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        r#"
if [ "${1:-}" = hold ]; then
    printf 'old\n'
    exec sleep 30
fi
printf 'old\n'
"#,
        None,
    );
    fixture.stage("fixture", "2.0.0", "printf 'new\n'", None);
    fixture.checked(&["install", "fixture", "--json"]);
    let stable = fixture.store.home().join("bin/fixture");
    assert_eq!(
        fs::read_link(&stable).unwrap(),
        PathBuf::from(activate::LAUNCHER)
    );
    assert_eq!(fs::read_link(fixture.bin("fixture")).unwrap(), stable);

    let mut child = Running(
        fixture
            .command(fixture.bin("fixture"))
            .arg("hold")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let mut line = String::new();
    BufReader::new(stdout).read_line(&mut line).unwrap();
    assert_eq!(line, "old\n");

    fixture.set_catalog(&tool_catalog("2.0.0"));
    let update = fixture.checked(&["update", "--json"]);
    assert_eq!(update["changes"][0]["current"], "2.0.0");
    assert_eq!(update["changes"][0]["previous"], "1.0.0");
    assert_eq!(
        update["live_older"][0],
        json!({"id":"fixture","version":"1.0.0","pid":child.0.id()})
    );
    assert!(child.0.try_wait().unwrap().is_none());
    assert_eq!(
        fixture
            .command(fixture.bin("fixture"))
            .output()
            .unwrap()
            .stdout,
        b"new\n"
    );

    let list = fixture.checked(&["list", "--json"]);
    assert_eq!(list["tools"][0]["current"], "2.0.0");
    assert_eq!(list["tools"][0]["latest"], "2.0.0");
    assert_eq!(list["tools"][0]["live_processes"][0]["pid"], child.0.id());
    assert_eq!(list["compatibility"][0]["state"], "unknown");

    let dry_run = fixture.checked(&["rollback", "fixture", "--dry-run", "--json"]);
    assert_eq!(dry_run["activate"]["fixture"], "1.0.0");
    assert_eq!(
        pointer(&fixture.store, "fixture", "current")
            .unwrap()
            .unwrap()
            .to_string(),
        "2.0.0"
    );
    fixture.checked(&["rollback", "fixture", "--json"]);
    assert_eq!(
        fixture
            .command(fixture.bin("fixture"))
            .output()
            .unwrap()
            .stdout,
        b"old\n"
    );
}

#[test]
fn incompatible_manifest_refuses_activation_before_current_moves() {
    let fixture = Fixture::new(
        r#"version = 1
[[tools]]
id = "acon"
kind = "release"
source = "example/acon"
pin = "1.0.0"
binaries = ["acon"]
console_api = 1

[[tools]]
id = "plugin"
kind = "release"
source = "example/plugin"
pin = "2.0.0"
binaries = ["plugin"]
console_plugin = {path = "plugin.js", api = 1}
"#,
    );
    fixture.stage("acon", "1.0.0", "exit 0", None);
    fixture.stage("plugin", "1.0.0", "exit 0", None);
    fixture.stage(
        "plugin",
        "2.0.0",
        "exit 0",
        Some(json!({
            "version": "2.0.0", "consolePlugin": { "path": "plugin.js", "api": 2 }
        })),
    );
    fixture.checked(&["install", "acon", "--json"]);
    fixture.checked(&["install", "plugin", "--version", "1.0.0", "--json"]);

    let rejected = fixture.run(&["update", "plugin", "--json"]);
    assert!(!rejected.status.success());
    let error = String::from_utf8_lossy(&rejected.stderr);
    assert!(error.contains("plugin 2.0.0 plugin API 2"), "{error}");
    assert!(error.contains("acon 1.0.0 API 1"), "{error}");
    assert_eq!(
        pointer(&fixture.store, "plugin", "current")
            .unwrap()
            .unwrap()
            .to_string(),
        "1.0.0"
    );
}

#[test]
fn adopt_refuses_a_regular_file_and_installs_other_tools() {
    for all in [false, true] {
        let catalog = format!(
            "{}\n[[tools]]\nid = \"second\"\nkind = \"release\"\nsource = \"example/second\"\npin = \"1.0.0\"\nbinaries = [\"second\"]\n",
            tool_catalog("1.0.0")
        );
        let fixture = Fixture::new(&catalog);
        for tool in ["fixture", "second"] {
            fixture.stage(tool, "1.0.0", "exit 0", None);
        }
        let blocked = fixture.bin("fixture");
        fs::create_dir_all(blocked.parent().unwrap()).unwrap();
        let original = "owner file 한글\0\n".as_bytes();
        fs::write(&blocked, original).unwrap();

        let selection = if all { "--all" } else { "fixture" };
        let preview = fixture.run(&["install", selection, "--adopt", "--dry-run", "--json"]);
        assert!(!preview.status.success());
        let error = String::from_utf8(preview.stderr).unwrap();
        assert!(error.contains(blocked.to_str().unwrap()), "{error}");
        assert!(error.contains("Move or remove it, then rerun"), "{error}");
        let plan: Value = serde_json::from_slice(&preview.stdout).unwrap();
        let expected = if all {
            json!({"second": "1.0.0"})
        } else {
            json!({})
        };
        assert_eq!(plan["activate"], expected);
        assert_eq!(pointer(&fixture.store, "second", "current").unwrap(), None);

        if all {
            let launcher = fixture.store.home().join("bin/.asuite-launcher");
            fs::create_dir_all(&launcher).unwrap();
            let failed = fixture.run(&["install", selection, "--adopt", "--json"]);
            assert!(!failed.status.success());
            let error = String::from_utf8(failed.stderr).unwrap();
            assert!(error.contains(blocked.to_str().unwrap()), "{error}");
            assert!(error.contains("Move or remove it, then rerun"), "{error}");
            assert!(error.contains("unsafe launcher file"), "{error}");
            fs::remove_dir(launcher).unwrap();
        }

        let output = fixture.run(&["install", selection, "--adopt", "--json"]);
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(!output.status.success());
        assert!(error.contains(blocked.to_str().unwrap()), "{error}");
        assert!(error.contains("Move or remove it, then rerun"), "{error}");
        assert!(fs::symlink_metadata(&blocked).unwrap().is_file());
        assert_eq!(fs::read(&blocked).unwrap(), original);
        assert_eq!(pointer(&fixture.store, "fixture", "current").unwrap(), None);
        assert_eq!(
            pointer(&fixture.store, "second", "current").unwrap(),
            all.then(|| Version::new(1, 0, 0))
        );
        if all {
            assert_eq!(
                fs::read_link(fixture.bin("second")).unwrap(),
                fixture.store.home().join("bin/second")
            );
        }
    }
}

#[test]
fn only_adopt_repoints_a_foreign_local_bin_symlink() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage("fixture", "1.0.0", "exit 0", None);
    let link = fixture.bin("fixture");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    fs::write(&link, "owner file").unwrap();

    let first = fixture.checked(&["install", "fixture", "--json"]);
    assert_eq!(first["preserved_links"], json!([link]));
    assert_eq!(fs::read_to_string(&link).unwrap(), "owner file");

    fs::remove_file(&link).unwrap();
    symlink("foreign-target", &link).unwrap();
    fixture.checked(&["install", "fixture", "--json"]);
    assert_eq!(
        fs::read_link(&link).unwrap(),
        PathBuf::from("foreign-target")
    );

    fixture.checked(&["install", "fixture", "--adopt", "--json"]);
    assert_eq!(
        fs::read_link(&link).unwrap(),
        fixture.store.home().join("bin/fixture")
    );
}

#[test]
fn suite_home_defaults_under_the_agenthub_home() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    let hub = fixture._temp.path().join("hub");
    for (hub_home, version) in [(Some(hub.as_path()), "2.0.0"), (None, "3.0.0")] {
        let suite = hub_home
            .map_or_else(|| fixture.home.join(".agenthub"), Path::to_path_buf)
            .join("suite");
        fs::create_dir_all(&suite).unwrap();
        fs::write(suite.join("catalog.toml"), tool_catalog(version)).unwrap();
        let mut command = fixture.command(env!("CARGO_BIN_EXE_asuite"));
        command.env_remove("AGENT_SUITE_HOME");
        if hub_home.is_none() {
            command.env_remove("AGENTHUB_HOME");
        }
        let output = command
            .args(["install", "fixture", "--dry-run", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["activate"]["fixture"], version);
    }
}

#[test]
fn launcher_runs_while_an_install_is_staging() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage("fixture", "1.0.0", "printf 'current version\n'", None);
    fixture.checked(&["install", "fixture", "--json"]);
    let timeout = Duration::from_secs(10);

    thread::scope(|scope| {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fixture = &fixture;
        let install = scope.spawn(move || {
            fixture.stage_with("fixture", "2.0.0", "exit 0", None, |_| {
                ready_tx.send(()).unwrap();
                release_rx.recv_timeout(timeout + timeout).unwrap();
            });
        });

        ready_rx.recv_timeout(timeout).unwrap();
        let (output_tx, output_rx) = mpsc::channel();
        scope.spawn(move || {
            let output = fixture.command(fixture.bin("fixture")).output().unwrap();
            let _ = output_tx.send(output);
        });
        let launched = output_rx.recv_timeout(timeout);
        release_tx.send(()).unwrap();
        install.join().unwrap();
        let output = launched.expect("launcher blocked behind staging");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"current version\n");
    });
}

#[test]
fn launcher_runs_the_compiled_entry_a_receipt_names() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    let catalog = Catalog::load(fixture.store.home()).unwrap();
    let tool = catalog.get("fixture").unwrap();
    fixture
        .store
        .install_staged(tool, &Version::new(1, 0, 0), |root| {
            for (path, body) in [
                ("node_modules/.bin/fixture", "printf 'jit\\n'"),
                ("compiled/fixture-v1.0.0/fixture", "printf 'compiled\\n'"),
            ] {
                let path = root.join(path);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            }
            Ok(StagedPackage {
                binaries: [("fixture".into(), "compiled/fixture-v1.0.0/fixture".into())].into(),
                compiled_sha256: Some("ab".repeat(32)),
                ..StagedPackage::default()
            })
        })
        .unwrap();
    fixture.checked(&["install", "fixture", "--json"]);
    let output = fixture.command(fixture.bin("fixture")).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"compiled\n");
}

#[test]
fn mcp_shim_holds_the_original_version_until_exit() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    let backend = r#"
exec python3 -u -c '
import json
from pathlib import Path
import sys
Path("backend-started").touch()
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {"listChanged": False}},
            "serverInfo": {"name": "fixture", "version": "VERSION"},
        }
        if Path("changed-handshake").exists():
            result["instructions"] = "changed in this working directory"
        if "VERSION" == "3.0.0":
            result["instructions"] = str(Path.cwd())
    elif method == "server/discover":
        result = {
            "supportedVersions": ["2026-07-28"],
            "capabilities": {
                "tools": {"listChanged": False},
                "resources": {},
                "extensions": {"io.modelcontextprotocol/skills": {}},
            },
        }
    elif method == "tools/list":
        result = {"tools": []}
    elif method == "skills/list":
        result = {"skills": [{"uri": "skill://fixture/SKILL.md"}]}
    elif method == "skills/get":
        result = {"skill": {"uri": request["params"]["uri"]}}
    elif method == "resources/list":
        result = {"resources": []}
    elif method == "resources/templates/list":
        result = {"resourceTemplates": []}
    elif method == "tools/call":
        result = {"version": "VERSION"}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                          "error": {"code": -32601, "message": "unknown method"}}))
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
'
"#;
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        fixture.stage(
            "fixture",
            version,
            &backend.replace("VERSION", version),
            Some(json!({"version": version, "mcp": {"server": "fixture"}})),
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    let shim = fixture.store.home().join("bin/asuite");
    let start = || {
        let mut process = Running(
            fixture
                .command(&shim)
                .current_dir(&fixture.home)
                .args(["mcp-shim", "fixture"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let output = BufReader::new(process.0.stdout.take().unwrap());
        (process, output)
    };
    let request = |process: &mut Running, output: &mut BufReader<_>, value: Value| {
        writeln!(process.0.stdin.as_mut().unwrap(), "{value}").unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        serde_json::from_str::<Value>(&line).unwrap()["result"].clone()
    };
    let assert_no_backend = |process: &Running| {
        let children = std::process::Command::new("pgrep")
            .args(["-P", &process.0.id().to_string()])
            .output()
            .unwrap();
        assert_eq!(children.status.code(), Some(1));
        assert!(children.stdout.is_empty());
        assert!(!fixture.home.join("backend-started").exists());
    };
    let (mut stateless, mut stateless_output) = start();
    let request_meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    for (id, method) in [
        (1, "server/discover"),
        (2, "tools/list"),
        (3, "skills/list"),
        (4, "skills/get"),
    ] {
        let mut params = json!({"_meta": request_meta});
        if method == "skills/get" {
            params["uri"] = json!("skill://fixture/SKILL.md");
        }
        let result = request(
            &mut stateless,
            &mut stateless_output,
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
        assert!(result.is_object(), "{method} did not return a result");
        assert_no_backend(&stateless);
    }
    drop(stateless.0.stdin.take());
    assert!(stateless.0.wait().unwrap().success());

    let initialize = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                   "clientInfo": {"name": "fixture-host", "version": "1"}}
    });
    let call = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "fixture", "arguments": {}}
    });

    let (mut old, mut old_output) = start();
    assert_eq!(
        request(&mut old, &mut old_output, initialize.clone())["serverInfo"]["version"],
        "1.0.0"
    );
    assert_eq!(
        request(
            &mut old,
            &mut old_output,
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"})
        ),
        json!({"tools": []})
    );
    assert_no_backend(&old);
    fixture.set_catalog(&tool_catalog("2.0.0"));
    fixture.checked(&["update", "fixture", "--json"]);
    let (mut new, mut new_output) = start();
    assert_eq!(
        request(&mut new, &mut new_output, initialize)["serverInfo"]["version"],
        "2.0.0"
    );
    assert!(!fixture.home.join("backend-started").exists());
    let drift = fixture.home.join("changed-handshake");
    fs::write(&drift, b"").unwrap();
    assert_eq!(
        request(&mut old, &mut old_output, call.clone())["version"],
        "1.0.0"
    );
    let old_marker =
        suite_catalog::snapshot::stale_path(&fixture.store, "fixture", &Version::new(1, 0, 0));
    assert!(
        fs::read_to_string(old_marker)
            .unwrap()
            .contains("handshake result differs")
    );
    let stale_findings = || {
        fixture.checked(&["doctor", "--json"])["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| finding["code"] == "stale-snapshot")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(stale_findings().is_empty());
    let current = Version::new(2, 0, 0);
    suite_catalog::snapshot::mark_stale(&fixture.store, "fixture", &current, "fixture drift")
        .unwrap();
    let stale = stale_findings();
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0]["repair"], "asuite sync --tools fixture --apply");
    assert!(
        stale[0]["detail"]
            .as_str()
            .unwrap()
            .contains("fixture 2.0.0")
    );
    fixture.checked(&[
        "sync", "--hosts", "claude", "--tools", "fixture", "--apply", "--json",
    ]);
    assert!(stale_findings().is_empty());
    fs::remove_file(drift).unwrap();

    assert_eq!(request(&mut new, &mut new_output, call)["version"], "2.0.0");
    drop(old.0.stdin.take());
    assert!(old.0.wait().unwrap().success());
    let stderr = std::io::read_to_string(old.0.stderr.take().unwrap()).unwrap();
    assert!(stderr.contains("restart the session to use current fixture 2.0.0"));
    assert!(!stderr.contains("asuite install"));
    drop(new.0.stdin.take());
    assert!(new.0.wait().unwrap().success());

    fixture.set_catalog(&tool_catalog("3.0.0"));
    fixture.checked(&["update", "fixture", "--json"]);
    let snapshot = suite_catalog::snapshot::load(&fixture.store, "fixture", &Version::new(3, 0, 0))
        .unwrap()
        .unwrap();
    assert!(
        !snapshot.lazy,
        "a working-directory-dependent handshake must relay directly"
    );
}

#[test]
fn snapshot_capture_does_not_hold_the_store_lock() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        r#"
touch "$CAPTURE_READY"
while [ ! -f "$CAPTURE_RELEASE" ]; do sleep 0.01; done
exit 0
"#,
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    let ready = fixture.home.join("ready");
    let release = fixture.home.join("release");
    let mut install = Running(
        fixture
            .command(env!("CARGO_BIN_EXE_asuite"))
            .args(["install", "fixture", "--json"])
            .env("CAPTURE_READY", &ready)
            .env("CAPTURE_RELEASE", &release)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !ready.exists() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let lock = fs::File::open(fixture.store.home().join(".lock")).unwrap();
    let capture_started = ready.exists();
    let store_available = lock.try_lock().is_ok();
    drop(lock);
    fs::write(release, b"").unwrap();
    assert!(install.0.wait().unwrap().success());
    assert!(capture_started, "capture backend never started");
    assert!(
        store_available,
        "the capture backend held the suite store lock"
    );
}

fn bundled_ahub_fixture() -> (Fixture, String) {
    // One executable is sufficient to exercise the bundled integration policy.
    let catalog = include_str!("../../../catalog/v1.toml").replace(
        r#"binaries = ["ahub", "agent-hub"]"#,
        r#"binaries = ["ahub"]"#,
    );
    let fixture = Fixture::new(&catalog);
    let parsed = Catalog::parse(&catalog).unwrap();
    let tool = parsed.get("ahub").unwrap();
    let version = tool.pin.as_ref().unwrap().to_string();
    fixture.stage_with("ahub", &version, "exit 0", None, |root| {
        let package = root.join("node_modules").join(&tool.source);
        for asset in &tool.skills {
            let directory = package.join(asset);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("SKILL.md"), "fixture skill").unwrap();
        }
        let plugin = package.join(&tool.console_plugin.as_ref().unwrap().path);
        fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        fs::write(plugin, "fixture plugin").unwrap();
    });
    fixture.checked(&["install", "ahub", "--json"]);
    (fixture, catalog)
}

#[test]
fn bundled_ahub_sync_leaves_mcp_and_claude_skills_to_the_hub() {
    let (fixture, _) = bundled_ahub_fixture();
    for directory in [".claude", ".codex", ".gemini", ".config/opencode"] {
        fs::create_dir_all(fixture.home.join(directory)).unwrap();
    }
    let claude = fixture.home.join(".claude.json");
    let session_entry = br#"{"mcpServers":{"agent-hub":{"command":"fixture","args":[]}}}"#;
    fs::write(&claude, session_entry).unwrap();
    let before = home_snapshot(&fixture.home);
    let preview = fixture.checked(&["sync", "--json"]);
    assert_eq!(home_snapshot(&fixture.home), before);
    let apply = fixture.checked(&["sync", "--apply", "--json"]);

    for output in [&preview, &apply] {
        for row in output.as_array().unwrap() {
            let target = row["target"].as_str().unwrap();
            let tool = row["tool"].as_str().unwrap();
            assert!(
                tool != "ahub" || target == "console" || target.starts_with("skill:"),
                "{row}"
            );
            assert!(
                target != "skill:claude" || !tool.starts_with("ahub"),
                "{row}"
            );
        }
        for target in ["skill:gemini", "skill:opencode"] {
            for skill in ["ahub", "ahub-manage", "ahub-status", "ahub-use"] {
                assert_eq!(find(output, target, skill)["change"], "add");
            }
        }
    }
    assert_eq!(fs::read(&claude).unwrap(), session_entry);
    assert!(!fixture.home.join(".claude/skills").exists());
    assert!(!fixture.home.join(".codex/config.toml").exists());
    assert!(!fixture.home.join(".gemini/settings.json").exists());
    assert!(!fixture.home.join(".config/opencode/opencode.json").exists());
    assert!(fixture.home.join(".gemini/skills/ahub").is_symlink());
    assert!(
        fixture
            .home
            .join(".config/opencode/skills/ahub")
            .is_symlink()
    );
}

#[test]
fn bundled_ahub_undo_restores_legacy_mcp_config_and_removes_owned_skills() {
    let (fixture, catalog) = bundled_ahub_fixture();
    let old_catalog = catalog.replace(
        "mcp_undo_server = \"ahub\"\nskill_hosts_skip = [\"claude\"]",
        r#"mcp = { server = "ahub" }"#,
    );
    let config = fixture.home.join(".claude.json");
    let original = b"{ \"custom\": true }\r\n";
    fs::write(&config, original).unwrap();
    for scope in ["all", "ahub"] {
        fixture.set_catalog(&old_catalog);
        let apply = fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
        assert_eq!(find(&apply, "claude", "ahub")["change"], "add");
        assert!(fixture.home.join(".claude/skills/ahub").is_symlink());

        fixture.set_catalog(&catalog);
        let undo = fixture.checked(&["sync", "--undo", "--tools", scope, "--json"]);
        assert_eq!(find(&undo, "claude", "ahub")["change"], "removed");
        assert_eq!(fs::read(&config).unwrap(), original);
        assert!(!fixture.home.join(".claude/skills/ahub").exists());
    }
}

#[test]
fn hub_mcp_keeps_its_direct_launcher() {
    let fixture = Fixture::new(
        r#"version = 1
[[tools]]
id = "ahub"
kind = "release"
source = "example/ahub"
pin = "1.0.0"
binaries = ["ahub"]
mcp = { server = "ahub" }
"#,
    );
    fixture.stage("ahub", "1.0.0", "exit 0", None);
    fixture.checked(&["install", "ahub", "--json"]);
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        config["mcpServers"]["ahub"],
        json!({"command": fixture.store.home().join("bin/ahub"), "args": ["mcp"], "type": "stdio"})
    );
    assert!(!fixture.store.home().join("snapshots/ahub").exists());

    // `mcp-shim ahub` is the hub relay (spec #5 T4), not a catalog shim: with
    // no served hub and no plugin root it names the missing legacy bridge.
    let relay = fixture.run(&["mcp-shim", "ahub"]);
    assert!(!relay.status.success());
    assert!(String::from_utf8_lossy(&relay.stderr).contains("legacy bridge unavailable"));
}

#[test]
fn multi_tool_undo_restores_json_and_toml_before_images() {
    let catalog = format!(
        "{}\n[[tools]]\nid = \"second\"\nkind = \"release\"\nsource = \"example/second\"\npin = \"1.0.0\"\nbinaries = [\"second\"]\n",
        tool_catalog("1.0.0")
    );
    let fixture = Fixture::new(&catalog);
    for id in ["fixture", "second"] {
        fixture.stage(
            id,
            "1.0.0",
            "exit 0",
            Some(json!({"version": "1.0.0", "mcp": {"server": id}})),
        );
    }
    fixture.checked(&["install", "--all", "--json"]);
    let files = [
        (
            fixture.home.join(".claude.json"),
            b"{ \"custom\": true }\r\n".as_slice(),
            0o640,
        ),
        (
            fixture.home.join(".codex/config.toml"),
            b"# preserve this\r\ncustom = true\r\n".as_slice(),
            0o644,
        ),
    ];
    let apply = ["sync", "--hosts", "claude,codex", "--apply", "--json"];
    let undo = ["sync", "--hosts", "claude,codex", "--undo", "--json"];

    assert_eq!(fixture.checked(&apply).as_array().unwrap().len(), 4);
    fixture.checked(&undo);
    for (file, bytes, mode) in &files {
        assert!(!file.exists(), "{}", file.display());
        fs::write(file, bytes).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(*mode)).unwrap();
    }
    assert_eq!(fixture.checked(&apply).as_array().unwrap().len(), 4);
    fixture.checked(&undo);
    for (file, bytes, mode) in &files {
        assert_eq!(fs::read(file).unwrap(), *bytes);
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            *mode
        );
    }
}

#[test]
fn agy_sync_writes_canonical_workspace_cwd_and_restores_the_prior_config() {
    let catalog = format!(
        "{}mcp = {{ server = \"amem\" }}\n",
        tool_catalog("1.0.0").replace("fixture", "amem")
    );
    let fixture = Fixture::new(&catalog);
    fixture.stage("amem", "1.0.0", "exit 0", None);
    fixture.checked(&["install", "amem", "--json"]);
    let workspace = fixture._temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let canonical = workspace.canonicalize().unwrap();
    let alias = fixture._temp.path().join("workspace-link");
    symlink(&workspace, &alias).unwrap();
    let config = workspace.join(".agents/mcp_config.json");
    fs::create_dir(config.parent().unwrap()).unwrap();
    let baseline = format!(
        "{{ \"mcpServers\": {{
  \"amem\": {{
    \"command\": \"bun\", \"args\": [\"mcp\"], \"cwd\": {}
  }}
}}, \"custom\": true }}\r\n",
        json!(canonical)
    );

    let args = [
        "sync",
        "--hosts",
        "agy",
        "--tools",
        "amem",
        "--workspace",
        alias.to_str().unwrap(),
    ];
    for before in [None, Some(baseline.as_bytes())] {
        if let Some(before) = before {
            fs::write(&config, before).unwrap();
        }
        fixture.checked(&[args.as_slice(), &["--apply", "--json"]].concat());
        let applied = fs::read(&config).unwrap();
        let entry: Value = serde_json::from_slice(&applied).unwrap();
        assert_eq!(
            entry["mcpServers"]["amem"],
            json!({
                "command": fixture.store.home().join("bin/asuite"),
                "args": ["mcp-shim", "amem"],
                "cwd": canonical
            })
        );
        let status = fixture.checked(&["status", "--json"]);
        assert_eq!(status["tools"][0]["hosts"][0]["target"], "agy");
        assert_eq!(status["tools"][0]["hosts"][0]["state"], "aligned");
        let doctor = fixture.checked(&["doctor", "--json"]);
        assert!(
            doctor["findings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|finding| finding["code"] != "host-entry-drift")
        );

        for cwd in [None, Some(fixture.home.as_path())] {
            let mut drifted = entry.clone();
            let amem = drifted["mcpServers"]["amem"].as_object_mut().unwrap();
            if let Some(cwd) = cwd {
                amem.insert("cwd".into(), json!(cwd));
            } else {
                amem.remove("cwd");
            }
            fs::write(&config, drifted.to_string()).unwrap();
            let status = fixture.checked(&["status", "--json"]);
            assert_eq!(status["tools"][0]["hosts"][0]["state"], "host-entry-drift");
            let doctor = fixture.checked(&["doctor", "--json"]);
            assert!(
                doctor["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|finding| finding["code"] == "host-entry-drift")
            );
        }
        fs::write(&config, applied).unwrap();
        fixture.checked(&[args.as_slice(), &["--undo", "--json"]].concat());
        if let Some(before) = before {
            assert_eq!(fs::read(&config).unwrap(), before);
        } else {
            assert!(!config.exists());
        }
    }
}

#[test]
fn agy_status_repairs_workspace_cwd_in_older_receipts() {
    use suite_hosts::{
        entry::{apply_entry, plan_entry},
        paths::{Environment, HostPaths},
    };

    let catalog = format!(
        "{}mcp = {{ server = \"amem\" }}\n",
        tool_catalog("1.0.0").replace("fixture", "amem")
    );
    let fixture = Fixture::new(&catalog);
    fixture.stage("amem", "1.0.0", "exit 0", None);
    fixture.checked(&["install", "amem", "--json"]);
    for (name, cwd) in [("missing", None), ("foreign", Some(fixture.home.as_path()))] {
        let workspace = fixture.home.join(name);
        let config = workspace.join(".agents/mcp_config.json");
        let receipts = fixture.store.home().join("receipts");
        let paths = HostPaths {
            paths: [("agy".to_owned(), vec![config])].into(),
            suite_receipts: Some(receipts.clone()),
            ..HostPaths::default()
        };
        // Emulate an older sync whose receipt matches the entry on disk.
        let mut entry = json!({
            "command": fixture.store.home().join("bin/asuite"),
            "args": ["mcp-shim", "amem"]
        });
        if let Some(cwd) = cwd {
            entry["cwd"] = json!(cwd);
        }
        let plan = plan_entry(&paths, "agy", "amem", Some(entry), Some("asuite")).unwrap();
        apply_entry(&plan, &receipts, &Environment::default()).unwrap();

        let status = fixture.checked(&["status", "--json"]);
        let file = json!(workspace.join(".agents/mcp_config.json"));
        let hosts = status["tools"][0]["hosts"].as_array().unwrap();
        assert!(
            hosts
                .iter()
                .any(|host| host["file"] == file && host["state"] == "host-entry-drift")
        );
        let doctor = fixture.checked(&["doctor", "--json"]);
        let drift = doctor["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["code"] == "host-entry-drift")
            .unwrap();
        assert!(drift["detail"].as_str().unwrap().contains("workspace cwd"));
        assert_eq!(
            drift["repair"],
            format!(
                "asuite sync --hosts agy --tools amem --workspace '{}' --apply",
                workspace.display()
            )
        );
        fixture.checked(&[
            "sync",
            "--hosts",
            "agy",
            "--tools",
            "amem",
            "--workspace",
            workspace.to_str().unwrap(),
            "--apply",
            "--json",
        ]);
        let repaired = fixture.checked(&["status", "--json"]);
        let hosts = repaired["tools"][0]["hosts"].as_array().unwrap();
        assert!(hosts.iter().any(|host| host["state"] == "aligned"
            && host["file"] == json!(workspace.join(".agents/mcp_config.json"))));
    }
}

#[test]
fn explicit_agy_sync_requires_a_workspace() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    let output = fixture.run(&["sync", "--hosts", "agy", "--apply"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("agy uses a project config; pass --workspace <dir>")
    );
}

#[test]
fn host_sync_previews_and_undoes_only_its_owned_config() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({
            "version": "1.0.0",
            "mcp": { "server": "fixture", "tools": ["unclassified"] }
        })),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let config = fixture.home.join(".claude.json");
    let original = b"{\r\n  \"custom\": true,\r\n  \"mcpServers\": {\"other\": {\"command\": \"unchanged\"}}\r\n}\r\n";
    fs::write(&config, original).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o640)).unwrap();
    let dir = fixture.store.home().join("receipts");

    let toml = fixture.home.join(".codex/config.toml");
    fs::create_dir_all(toml.parent().unwrap()).unwrap();
    let toml_original = b"# preserved\r\n[mcp_servers.other]\r\ncommand = 'keep'\r\n";
    fs::write(&toml, toml_original).unwrap();
    let before = home_snapshot(fixture._temp.path());
    let preview = fixture.checked(&[
        "sync",
        "--hosts",
        "claude,codex",
        "--tools",
        "fixture",
        "--json",
    ]);
    assert_eq!(preview[0]["change"], "add");
    assert_eq!(preview[1]["change"], "add");
    assert_eq!(home_snapshot(fixture._temp.path()), before);
    assert_eq!(preview[0]["file"], json!(config));
    assert_eq!(fs::read(&config).unwrap(), original);
    assert!(!dir.exists());
    assert!(!fixture.home.join(".claude.json.agent-hosts.lock").exists());

    let apply = [
        "sync",
        "--hosts",
        "claude,codex",
        "--tools",
        "fixture",
        "--apply",
        "--json",
    ];
    let undo = [
        "sync",
        "--hosts",
        "claude,codex",
        "--tools",
        "fixture",
        "--undo",
        "--json",
    ];
    fixture.checked(&apply);
    let installed = fs::read_to_string(&config).unwrap();
    let config_value: Value = serde_json::from_str(&installed).unwrap();
    assert_eq!(
        config_value["mcpServers"]["fixture"]["command"],
        json!(
            fixture
                .store
                .home()
                .canonicalize()
                .unwrap()
                .join("bin/asuite")
        )
    );
    assert_eq!(
        config_value["mcpServers"]["fixture"]["args"],
        json!(["mcp-shim", "fixture"])
    );
    let receipt = receipt_path(
        &dir,
        &Target {
            host: "claude".into(),
            file: config.canonicalize().unwrap(),
            name: "fixture".into(),
        },
    )
    .unwrap();
    let value: Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    assert_eq!(value["owner"], "asuite");
    fixture.checked(&undo);
    assert_eq!(fs::read(&config).unwrap(), original);
    assert_eq!(
        fs::metadata(&config).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read(&toml).unwrap(), toml_original);
    assert!(!receipt.exists());

    fixture.checked(&apply);
    let mut foreign: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    foreign["mcpServers"]["fixture"]["command"] = "foreign command".into();
    let bytes = serde_json::to_vec(&foreign).unwrap();
    fs::write(&config, &bytes).unwrap();
    let refused = fixture.run(&undo);
    assert!(!refused.status.success());
    let result: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(result[0]["change"], "refused");
    assert_eq!(result[0]["code"], "managed-entry-changed");
    assert_eq!(result[0]["file"], json!(config.canonicalize().unwrap()));
    assert_eq!(fs::read(&config).unwrap(), bytes);

    fs::write(&config, original).unwrap();
    let refused = fixture.run(&undo);
    assert!(!refused.status.success());
    let result: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(result[0]["code"], "managed-entry-changed");
    let reason = result[0]["reason"].as_str().unwrap();
    assert!(reason.contains(config.to_str().unwrap()));
    assert!(reason.contains(receipt.to_str().unwrap()));
    assert!(reason.contains("retry undo"));
    assert!(receipt.is_file());

    // The untouched Codex placement can use the direct stable tool launcher.
    fixture.checked(&["sync", "--hosts", "codex", "--direct", "--apply", "--json"]);
    let codex: toml::Table = toml::from_str(&fs::read_to_string(toml).unwrap()).unwrap();
    let direct = &codex["mcp_servers"]["fixture"];
    assert_eq!(
        direct["command"].as_str().unwrap(),
        fixture.store.home().join("bin/fixture").to_str().unwrap()
    );
    assert_eq!(direct["args"][0].as_str(), Some("mcp"));
}

#[test]
fn update_refreshes_the_owned_console_manifest_and_leaves_mcp_unchanged() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    for (version, module) in [("1.0.0", "old module"), ("2.0.0", "new module")] {
        fixture.stage_with(
            "fixture",
            version,
            "exit 0",
            Some(json!({
                "version": version, "mcp": {"server": "fixture"},
                "consolePlugin": {"path": "plugin.js", "api": 1}
            })),
            |root| fs::write(root.join("plugin.js"), module).unwrap(),
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    let relative_hub = fixture
        .command(env!("CARGO_BIN_EXE_asuite"))
        .env("AGENTHUB_HOME", "relative")
        .args(["update", "fixture", "--json"])
        .output()
        .unwrap();
    assert!(
        relative_hub.status.success(),
        "{}",
        String::from_utf8_lossy(&relative_hub.stderr)
    );
    let console = fixture
        ._temp
        .path()
        .join("hub/console/plugins/fixture.json");
    let preview = fixture.checked(&["sync", "--hosts", "console", "--json"]);
    assert_eq!(preview[0]["change"], "add");
    assert!(!console.exists());
    fixture.checked(&["sync", "--hosts", "console,claude", "--apply", "--json"]);
    assert_eq!(
        fs::metadata(&console).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mcp = fixture.home.join(".claude.json");
    let before = fs::read(&mcp).unwrap();

    fixture.set_catalog(&tool_catalog("2.0.0"));
    fixture.checked(&["update", "fixture", "--json"]);
    let installed: Value = serde_json::from_slice(&fs::read(&console).unwrap()).unwrap();
    let module = fixture
        .store
        .version_dir("fixture", &Version::new(2, 0, 0))
        .join("plugin.js");
    assert_eq!(installed["module"], json!(module));
    assert_eq!(
        installed["sha256"],
        suite_catalog::store::file_digest(&module).unwrap()
    );
    assert_eq!(fs::read(&mcp).unwrap(), before);

    fixture.checked(&["rollback", "fixture", "--json"]);
    let installed: Value = serde_json::from_slice(&fs::read(&console).unwrap()).unwrap();
    assert!(
        installed["module"]
            .as_str()
            .unwrap()
            .ends_with("/1.0.0/plugin.js")
    );
    assert_eq!(fs::read(mcp).unwrap(), before);
    fixture.checked(&["install", "fixture", "--version", "2.0.0", "--json"]);
    let installed: Value = serde_json::from_slice(&fs::read(&console).unwrap()).unwrap();
    assert_eq!(installed["module"], json!(module));

    let mut foreign = installed;
    foreign["module"] = "/foreign/plugin.js".into();
    fs::write(&console, foreign.to_string()).unwrap();
    let rolled_back = fixture.checked(&["rollback", "fixture", "--json"]);
    assert_eq!(rolled_back["changes"][0]["current"], "1.0.0");
    let warning = rolled_back["console_warnings"][0].as_str().unwrap();
    assert!(warning.contains("fixture.json") && warning.contains("--apply"));
    let updated = fixture.checked(&["update", "fixture", "--json"]);
    assert_eq!(updated["changes"][0]["current"], "2.0.0");
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&console).unwrap()).unwrap(),
        foreign
    );
    fixture.checked(&[
        "sync", "--hosts", "console", "--tools", "fixture", "--apply", "--json",
    ]);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&console).unwrap()).unwrap()["module"],
        json!(module)
    );
}

#[test]
fn supervisor_reports_running_and_console_skew_without_writes() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    for version in ["1.0.0", "2.0.0"] {
        fixture.stage_with(
            "fixture",
            version,
            "exit 0",
            Some(json!({"version": version, "consolePlugin": {"path": "plugin.js", "api": 1}})),
            |root| fs::write(root.join("plugin.js"), version).unwrap(),
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "console", "--apply", "--json"]);
    let console = fixture
        ._temp
        .path()
        .join("hub/console/plugins/fixture.json");
    let old_console = fs::read(&console).unwrap();
    let locked = fixture.store.lock().unwrap();
    let _running =
        suite_catalog::process::lease(&locked, "fixture", &Version::new(1, 0, 0)).unwrap();
    drop(locked);
    fixture.set_catalog(&tool_catalog("2.0.0"));
    fixture.checked(&["update", "fixture", "--json"]);
    fs::write(&console, old_console).unwrap();
    let release = fixture._temp.path().join("hub/releases/1.0.0");
    fs::create_dir_all(&release).unwrap();
    fs::write(release.join("ahub"), b"fixture binary").unwrap();

    let before = home_snapshot(fixture._temp.path());
    for command in ["status", "doctor"] {
        let report = fixture.checked(&[command, "--json"]);
        if command == "doctor" {
            assert_eq!(
                report["hub_release_directory"],
                json!({"count":1,"bytes":14,"prune":["asuite install ahub","ahub releases prune"]})
            );
        } else {
            let tool = &report["tools"][0];
            assert_eq!(tool["installed"], json!(["1.0.0", "2.0.0"]));
            assert_eq!(tool["current"], "2.0.0");
            assert_eq!(tool["previous"], "1.0.0");
            assert_eq!(tool["console"]["state"], "console-version-skew");
        }
        let findings = report["findings"].as_array().unwrap();
        for finding in findings {
            let command = finding["repair"].as_str().unwrap();
            assert!(!command.trim().is_empty());
            assert!(!command.contains(['<', '>']), "placeholder in {command}");
            assert!(!command.contains("..."), "placeholder in {command}");
            assert!(!command.contains("prune"), "hub prune command in {command}");
            assert!(
                !command.starts_with("kill "),
                "unverified PID action in {command}"
            );
        }
        let repair =
            |code: &str| {
                findings.iter().find(|finding| finding["code"] == code).unwrap_or_else(
                || panic!("{command} failed to report {code}: {report}")
            )["repair"].as_str().unwrap()
            };
        assert_eq!(
            repair("running-version-skew"),
            format!("ps -p {} -o pid=,uid=,command=", std::process::id())
        );
        assert_eq!(
            repair("console-version-skew"),
            "asuite sync --hosts console --tools fixture --apply"
        );
    }
    let summary = fixture.checked(&["status", "--summary", "--json"]);
    assert_eq!(
        summary["tools"],
        json!([{"id": "fixture", "state": "drift", "current": "2.0.0", "running": ["1.0.0"]}])
    );
    // A process this user cannot inspect adds its own code on some Linux hosts.
    assert!(
        summary["findings"]
            .as_array()
            .unwrap()
            .contains(&json!("running-version-skew"))
    );
    let text = fixture.run(&["status", "--summary"]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    for part in [
        "fixture  drift  current 2.0.0  running [1.0.0]",
        "running-version-skew",
    ] {
        assert!(text.contains(part), "{text}");
    }
    let ps = fixture.checked(&["ps", "--json"]);
    assert_eq!(ps["layers"].as_array().unwrap().len(), 8);
    assert_eq!(home_snapshot(fixture._temp.path()), before);

    let mut wrong_tool: serde_json::Value =
        serde_json::from_slice(&fs::read(&console).unwrap()).unwrap();
    wrong_tool["tool"] = json!("different-tool");
    fs::write(&console, serde_json::to_vec(&wrong_tool).unwrap()).unwrap();
    let report = fixture.checked(&["status", "--json"]);
    assert_eq!(
        report["tools"][0]["console"]["state"],
        "console-tool-slot-mismatch"
    );
    let finding = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "console-tool-slot-mismatch")
        .unwrap();
    assert_eq!(
        finding["repair"],
        format!("ls -ld -- '{}'", console.canonicalize().unwrap().display())
    );

    fs::write(&console, b"invalid console manifest").unwrap();
    let snapshot = home_snapshot(fixture._temp.path());
    let doctor = fixture.checked(&["doctor", "--json"]);
    let unreadable = doctor["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "console-manifest-unreadable")
        .unwrap();
    let command = unreadable["repair"].as_str().unwrap();
    assert!(command.starts_with("ls -ld -- "));
    assert!(command.contains(console.to_str().unwrap()));
    assert_eq!(home_snapshot(fixture._temp.path()), snapshot);

    let damaged = fixture.store.version_dir("fixture", &Version::new(1, 0, 0));
    fs::write(damaged.join("plugin.js"), b"damaged previous version").unwrap();
    let releases = release.parent().unwrap();
    fs::rename(releases, releases.with_file_name("preserved-releases")).unwrap();
    fs::write(releases, b"unexpected release inventory type").unwrap();
    let before = home_snapshot(fixture._temp.path());
    let report = fixture.checked(&["doctor", "--json"]);
    let findings = report["findings"].as_array().unwrap();
    assert!(findings.iter().all(|finding| {
        !finding["repair"]
            .as_str()
            .unwrap()
            .starts_with("asuite install")
    }));
    let integrity = findings
        .iter()
        .find(|finding| finding["code"] == "store-integrity")
        .unwrap();
    assert_eq!(
        integrity["repair"],
        format!("find '{}' -print", damaged.display())
    );
    assert!(
        integrity["detail"]
            .as_str()
            .unwrap()
            .contains("fixture 1.0.0")
    );
    let inventory = findings
        .iter()
        .find(|finding| finding["code"] == "hub-release-inventory")
        .unwrap();
    assert!(
        inventory["detail"]
            .as_str()
            .unwrap()
            .contains("not a plain directory")
    );
    assert_eq!(
        report["hub_release_directory"],
        json!({"count":null,"bytes":null})
    );
    assert!(!inventory["repair"].as_str().unwrap().contains("prune"));
    let output = fixture.run(&["doctor"]);
    assert!(output.status.success());
    assert!(
        !String::from_utf8(output.stdout)
            .unwrap()
            .contains("ahub releases prune")
    );
    assert_eq!(home_snapshot(fixture._temp.path()), before);
}

#[test]
fn doctor_prints_hub_prune_preview_after_any_required_install() {
    let catalog = tool_catalog("0.51.0").replace("fixture", "ahub");
    for (active, expected) in [
        (None, &["asuite install ahub", "ahub releases prune"][..]),
        (
            Some("0.50.0"),
            &["asuite install ahub", "ahub releases prune"][..],
        ),
        (Some("0.51.0"), &["ahub releases prune"][..]),
        (Some("0.52.0"), &["ahub releases prune"][..]),
    ] {
        let fixture = Fixture::new(&catalog);
        if let Some(version) = active {
            fixture.stage("ahub", version, "exit 0", None);
            fixture.checked(&["install", "ahub", "--version", version, "--json"]);
        }
        let release = fixture._temp.path().join("hub/releases/1.0.0");
        fs::create_dir_all(&release).unwrap();
        fs::write(release.join("ahub"), b"fixture release").unwrap();
        let before = home_snapshot(fixture._temp.path());

        let report = fixture.checked(&["doctor", "--json"]);
        assert_eq!(report["hub_release_directory"]["prune"], json!(expected));
        let output = fixture.run(&["doctor"]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let size_line = text.find("Hub releases").unwrap();
        let prune = text.find("ahub releases prune").unwrap();
        assert!(size_line < prune);
        if expected.len() == 2 {
            let install = text.find("asuite install ahub").unwrap();
            assert!(size_line < install && install < prune);
        } else {
            assert!(!text.contains("asuite install ahub"));
        }
        assert!(!text.contains("--apply"));
        assert_eq!(home_snapshot(fixture._temp.path()), before);
    }
}

#[test]
fn doctor_omits_prune_for_empty_or_missing_hub_releases() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    let releases = fixture._temp.path().join("hub/releases");
    for create in [false, true] {
        if create {
            fs::create_dir_all(&releases).unwrap();
        }
        let report = fixture.checked(&["doctor", "--json"]);
        assert_eq!(
            report["hub_release_directory"],
            json!({"count":0,"bytes":0})
        );
        let output = fixture.run(&["doctor"]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("ahub releases prune"));
        assert!(!text.contains("asuite install ahub"));
    }
}

#[test]
fn supervisor_inspects_drift_once_with_a_symlinked_home() {
    let catalog = format!(
        "{}mcp = {{ server = \"fixture\" }}\n",
        tool_catalog("1.0.0")
    );
    let fixture = Fixture::new(&catalog);
    fixture.stage("fixture", "1.0.0", "exit 0", None);
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let config = fixture.home.join(".claude.json");
    let receipt = receipt_path(
        &fixture.store.home().join("receipts"),
        &Target {
            host: "claude".into(),
            file: config.clone(),
            name: "fixture".into(),
        },
    )
    .unwrap();
    let alias = fixture._temp.path().join("home-link");
    symlink(&fixture.home, &alias).unwrap();
    fs::write(&config, br#"{"mcpServers":{}}"#).unwrap();
    let before = home_snapshot(fixture._temp.path());
    for command in ["status", "doctor"] {
        let output = fixture
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("HOME", &alias)
            .args([command, "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let findings = report["findings"].as_array().unwrap();
        let drift: Vec<_> = findings
            .iter()
            .filter(|finding| finding["code"] == "host-entry-drift")
            .collect();
        assert_eq!(drift.len(), 1);
        assert_eq!(
            drift[0]["repair"],
            format!("ls -ld -- '{}' '{}'", config.display(), receipt.display())
        );
        assert!(
            findings
                .iter()
                .all(|finding| finding["code"] != "host-entry-unreadable")
        );
        if command == "status" {
            assert_eq!(report["tools"][0]["hosts"].as_array().unwrap().len(), 1);
        }
    }
    assert_eq!(home_snapshot(fixture._temp.path()), before);
}

#[test]
fn supervisor_reports_the_install_step_for_a_host_entry_without_active_tool() {
    let catalog = format!(
        "{}mcp = {{ server = \"fixture\" }}\n",
        tool_catalog("1.0.0")
    );
    let fixture = Fixture::new(&catalog);
    fixture.stage("fixture", "1.0.0", "exit 0", None);
    fs::write(
        fixture.home.join(".claude.json"),
        json!({"mcpServers":{"fixture":{"command":"/legacy/bin/fixture","args":["mcp"]}}})
            .to_string(),
    )
    .unwrap();
    let before = home_snapshot(fixture._temp.path());
    for command in ["status", "doctor"] {
        let report = fixture.checked(&[command, "--json"]);
        let findings = report["findings"].as_array().unwrap();
        let missing = findings
            .iter()
            .find(|finding| finding["code"] == "host-tool-no-active-version")
            .unwrap();
        assert_eq!(missing["repair"], "asuite install fixture");
        assert!(
            findings
                .iter()
                .all(|finding| finding["code"] != "host-entry-skew")
        );
    }
    assert_eq!(home_snapshot(fixture._temp.path()), before);
    fixture.checked(&["install", "fixture", "--json"]);
}

#[test]
fn native_codex_grants_only_explicit_read_only_manifest_tools() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({
            "version": "1.0.0",
            "mcp": {"server": "fixture", "tools": [
                {"name": "read_entry", "readOnly": true},
                {"name": "write_entry", "readOnly": false},
                {"name": "missing_flag"},
                "string_tool",
                {"name": "*", "readOnly": true},
                {"name": "ambiguous", "readOnly": true},
                {"name": "ambiguous", "readOnly": false}
            ]}
        })),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "codex", "--apply", "--json"]);
    let config: toml::Table = fs::read_to_string(fixture.home.join(".codex/config.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let grants = config["mcp_servers"]["fixture"]["tools"]
        .as_table()
        .unwrap();
    assert_eq!(grants.keys().collect::<Vec<_>>(), ["read_entry"]);
    assert_eq!(
        grants["read_entry"]["approval_mode"].as_str(),
        Some("approve")
    );
}

#[test]
fn status_reports_pending_and_unknown_manifest_before_stale_grants() {
    let catalog = format!(
        "{}mcp = {{ server = \"fixture\" }}\n",
        tool_catalog("1.0.0")
    );
    let fixture = Fixture::new(&catalog);
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(
            json!({"version": "1.0.0", "mcp": {"server": "fixture", "tools": [
                {"name": "read_entry", "readOnly": true}
            ]}}),
        ),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "codex", "--apply", "--json"]);
    let codex = |status: &Value| {
        status["tools"][0]["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|host| host["target"] == "codex")
            .unwrap()
            .clone()
    };
    let code = |status: &Value, code: &str| {
        status["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["code"] == code)
            .cloned()
    };
    let status = fixture.checked(&["status", "--json"]);
    let target = Target {
        host: "codex".into(),
        file: codex(&status)["file"].as_str().unwrap().into(),
        name: "fixture".into(),
    };
    let path = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    let (image, Some(mut stored)) = suite_hosts::receipt::read_receipt(&path, &target).unwrap()
    else {
        panic!("missing codex receipt");
    };
    let clean = stored.clone();

    // An apply published its result and stopped before clearing the receipt:
    // a new apply is refused, so status names the pending sync instead.
    stored.pending = Some(suite_hosts::receipt::Pending {
        kind: suite_hosts::receipt::Operation::Apply,
        start: suite_hosts::receipt::image_digest(&stored.before).unwrap(),
        result: suite_hosts::receipt::image_digest(&stored.after).unwrap(),
    });
    suite_hosts::receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(codex(&status)["state"], "host-entry-pending");
    let pending = code(&status, "host-entry-pending").unwrap();
    assert!(
        pending["detail"]
            .as_str()
            .unwrap()
            .contains("interrupted asuite sync --apply"),
        "{pending}"
    );
    assert!(
        pending["repair"]
            .as_str()
            .unwrap()
            .starts_with("ls -ld -- ")
    );
    // Edited after the interruption: the rerun is refused, so it is drift.
    let config = fixture.home.join(".codex/config.toml");
    let bytes = fs::read(&config).unwrap();
    // An invalid file still compares against the journal's raw digests.
    fs::write(&config, [&bytes[..], b"\n[[[ not toml\n"].concat()).unwrap();
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(codex(&status)["state"], "host-entry-pending-drift");
    fs::write(&config, &bytes).unwrap();
    let (image, _) = suite_hosts::receipt::read_receipt(&path, &target).unwrap();
    suite_hosts::receipt::write_receipt(&path, &image, Some(&clean)).unwrap();

    // A copy of the pending receipt under another name is not the target's
    // receipt: it is reported invalid and does not hold the entry pending.
    let copy = fixture.store.home().join("receipts/entry-copy.json");
    let (missing, _) = suite_hosts::receipt::read_receipt(&copy, &target).unwrap();
    suite_hosts::receipt::write_receipt(&copy, &missing, Some(&stored)).unwrap();
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(codex(&status)["state"], "aligned");
    assert!(code(&status, "host-receipt-invalid").is_some());
    assert!(code(&status, "host-entry-pending").is_none());
    fs::remove_file(&copy).unwrap();

    // A journal under a name no active manifest uses (renamed by an update)
    // is still reported.
    let old = Target {
        name: "renamed".into(),
        ..target.clone()
    };
    let old_path = receipt_path(&fixture.store.home().join("receipts"), &old).unwrap();
    let (missing, _) = suite_hosts::receipt::read_receipt(&old_path, &old).unwrap();
    let mut orphan = stored.clone();
    orphan.target = old.clone();
    suite_hosts::receipt::write_receipt(&old_path, &missing, Some(&orphan)).unwrap();
    let status = fixture.checked(&["status", "--json"]);
    let orphaned = code(&status, "host-entry-pending").unwrap();
    assert!(
        orphaned["detail"].as_str().unwrap().contains("renamed"),
        "{orphaned}"
    );
    fs::write(&config, [&bytes[..], b"\n[[[ not toml\n"].concat()).unwrap();
    let status = fixture.checked(&["status", "--json"]);
    let orphaned = code(&status, "host-entry-pending-drift").unwrap();
    assert!(
        orphaned["detail"].as_str().unwrap().contains("renamed"),
        "{orphaned}"
    );
    fs::write(&config, &bytes).unwrap();
    fs::remove_file(&old_path).unwrap();

    // Without the install receipt the catalog fallback lacks the grant; the
    // entry is not called stale, and the receipt failure is reported.
    let install = fixture
        .store
        .version_dir("fixture", &Version::new(1, 0, 0))
        .join(".suite.json");
    fs::write(&install, "not json").unwrap();
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(codex(&status)["state"], "aligned");
    assert!(code(&status, "host-entry-stale").is_none());
    let unreadable = code(&status, "install-receipt-unreadable").unwrap();
    assert_eq!(
        unreadable["repair"],
        format!("ls -ld -- '{}'", install.display())
    );

    // A stale entry whose receipt path is not a regular file gets an
    // inspection, since sync refuses past that receipt.
    fixture.stage(
        "fixture",
        "1.1.0",
        "exit 0",
        Some(
            json!({"version": "1.1.0", "mcp": {"server": "fixture", "tools": [
                {"name": "read_entry", "readOnly": true},
                {"name": "list_entries", "readOnly": true}
            ]}}),
        ),
    );
    fixture.checked(&["install", "fixture", "--version", "1.1.0", "--json"]);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(codex(&status)["state"], "host-entry-stale");
    let stale = code(&status, "host-entry-stale").unwrap();
    assert!(stale["repair"].as_str().unwrap().starts_with("ls -ld -- "));
    assert!(
        stale["detail"]
            .as_str()
            .unwrap()
            .contains("sync refuses it"),
        "{stale}"
    );

    // Without a receipt the entry is not asuite's: its settings are left
    // alone rather than reported stale.
    fs::remove_dir(&path).unwrap();
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(codex(&status)["state"], "aligned");
    assert!(code(&status, "host-entry-stale").is_none());

    // A readable receipt with another owner is not asuite's either.
    let mut foreign = clean.clone();
    foreign.owner = Some("other".into());
    let (missing, _) = suite_hosts::receipt::read_receipt(&path, &target).unwrap();
    suite_hosts::receipt::write_receipt(&path, &missing, Some(&foreign)).unwrap();
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(codex(&status)["state"], "aligned");
}

#[test]
fn status_reports_codex_grants_that_lag_the_installed_manifest() {
    for direct in [false, true] {
        let fixture = Fixture::new(&tool_catalog("1.0.0"));
        let manifest = |version: &str, tools: Value| json!({"version": version, "mcp": {"server": "fixture", "tools": tools}});
        let read = json!({"name": "read_entry", "readOnly": true});
        let list = json!({"name": "list_entries", "readOnly": true});
        fixture.stage(
            "fixture",
            "1.0.0",
            "exit 0",
            Some(manifest("1.0.0", json!([read]))),
        );
        fixture.checked(&["install", "fixture", "--json"]);
        let mode = if direct { &["--direct"][..] } else { &[][..] };
        let sync = || {
            let base = ["sync", "--hosts", "codex", "--tools", "fixture"];
            fixture.checked(&[&base[..], mode, &["--apply", "--json"]].concat());
        };
        sync();
        let codex = |status: &Value| {
            status["tools"][0]["hosts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|host| host["target"] == "codex")
                .unwrap()["state"]
                .clone()
        };
        assert_eq!(codex(&fixture.checked(&["status", "--json"])), "aligned");

        fixture.stage(
            "fixture",
            "1.1.0",
            "exit 0",
            Some(manifest("1.1.0", json!([read, list]))),
        );
        fixture.checked(&["install", "fixture", "--version", "1.1.0", "--json"]);
        let repair = format!(
            "asuite sync --hosts codex --tools fixture{} --apply",
            if direct { " --direct" } else { "" }
        );
        let status = fixture.checked(&["status", "--json"]);
        assert_eq!(codex(&status), "host-entry-stale");
        let finding = status["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["code"] == "host-entry-stale")
            .unwrap();
        assert_eq!(finding["repair"], repair.as_str());
        let doctor = fixture.run(&["doctor"]);
        assert!(String::from_utf8(doctor.stdout).unwrap().contains(&repair));

        if !direct {
            let launcher = fixture.store.home().join("bin/.asuite-launcher");
            let before = fs::read(&launcher).unwrap();
            let config = fixture.home.join(".codex/config.toml");
            let config_before = fs::read(&config).unwrap();
            fs::remove_file(&launcher).unwrap();
            fs::create_dir(&launcher).unwrap();
            let status = fixture.checked(&["status", "--json"]);
            let finding = status["findings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|finding| finding["code"] == "host-entry-stale")
                .unwrap();
            assert!(
                finding["detail"]
                    .as_str()
                    .unwrap()
                    .contains("unsafe launcher file"),
                "{finding}"
            );
            let repair = finding["repair"].as_str().unwrap();
            assert!(
                repair.starts_with("ls -ld -- ") && repair.contains(launcher.to_str().unwrap()),
                "{finding}"
            );
            assert!(launcher.is_dir());
            assert_eq!(fs::read(config).unwrap(), config_before);
            fs::remove_dir(&launcher).unwrap();
            fs::write(&launcher, before).unwrap();
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
        }

        sync();
        assert_eq!(codex(&fixture.checked(&["status", "--json"])), "aligned");
        let config: toml::Table = fs::read_to_string(fixture.home.join(".codex/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        let args = config["mcp_servers"]["fixture"]["args"].as_array().unwrap();
        assert_eq!(args.len() == 1, direct, "{args:?}");
    }
}

#[test]
fn status_reads_a_redirected_codex_entry_with_its_legacy_receipt() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    let manifest = |version: &str, tools: Value| json!({"version": version, "mcp": {"server": "fixture", "tools": tools}});
    let read = json!({"name": "read_entry", "readOnly": true});
    let list = json!({"name": "list_entries", "readOnly": true});
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(manifest("1.0.0", json!([read]))),
    );
    fixture.checked(&["install", "fixture", "--json"]);

    let orca = fixture.home.join("orca");
    let profile = orca.join("codex-accounts/test/home");
    let personal = fixture.home.join(".codex/config.toml");
    fs::create_dir_all(&profile).unwrap();
    let run = |args: &[&str], orca_home: &Path| {
        let output = fixture
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("CODEX_HOME", &profile)
            .env("ORCA_USER_DATA_PATH", orca_home)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let sync = [
        "sync", "--hosts", "codex", "--tools", "fixture", "--apply", "--json",
    ];
    run(&sync, &fixture.home.join("unmanaged"));
    let legacy = profile.join("config.toml");
    fs::create_dir_all(personal.parent().unwrap()).unwrap();
    fs::copy(&legacy, &personal).unwrap();
    fs::write(&legacy, "# Profile content is irrelevant after redirect\n").unwrap();

    fixture.stage(
        "fixture",
        "1.1.0",
        "exit 0",
        Some(manifest("1.1.0", json!([read, list]))),
    );
    fixture.checked(&["install", "fixture", "--version", "1.1.0", "--json"]);
    let status = run(&["status", "--json"], &orca);
    let hosts = status["tools"][0]["hosts"].as_array().unwrap();
    let codex: Vec<_> = hosts
        .iter()
        .filter(|row| row["target"] == "codex")
        .collect();
    assert_eq!(codex.len(), 1, "{hosts:?}");
    assert_eq!(codex[0]["file"], personal.to_str().unwrap());
    assert_eq!(codex[0]["state"], "host-entry-stale");
    let stale = status["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "host-entry-stale")
        .unwrap();
    assert_eq!(
        stale["repair"],
        "asuite sync --hosts codex --tools fixture --apply"
    );

    let target = Target {
        host: "codex".into(),
        file: legacy,
        name: "fixture".into(),
    };
    let path = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    use suite_hosts::receipt::{self, Operation, Pending};
    let (image, mut receipt) = receipt::read_receipt(&path, &target).unwrap();
    let stored = receipt.as_mut().unwrap();
    stored.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&stored.after).unwrap(),
        result: receipt::image_digest(&stored.before).unwrap(),
    });
    receipt::write_receipt(&path, &image, receipt.as_ref()).unwrap();
    let status = run(&["status", "--json"], &orca);
    let hosts = status["tools"][0]["hosts"].as_array().unwrap();
    assert!(
        hosts
            .iter()
            .any(|row| row["file"] == personal.to_str().unwrap()
                && row["state"] == "host-entry-pending"),
        "{status}"
    );
}

#[test]
fn status_orphaned_undo_repair_clears_the_old_journal() {
    use suite_hosts::receipt::{self, Operation, Pending};
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    for (version, server) in [("1.0.0", "old"), ("2.0.0", "new")] {
        fixture.stage(
            "fixture",
            version,
            "exit 0",
            Some(json!({"version": version, "mcp": {"server": server}})),
        );
    }
    fixture.checked(&["install", "fixture", "--version", "1.0.0", "--json"]);
    let file = fixture.home.join(".claude.json");
    fs::write(&file, b"{}\n").unwrap();
    fixture.checked(&[
        "sync", "--hosts", "claude", "--tools", "fixture", "--apply", "--json",
    ]);
    let target = Target {
        host: "claude".into(),
        file,
        name: "old".into(),
    };
    let path = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    let (image, mut receipt) = receipt::read_receipt(&path, &target).unwrap();
    let stored = receipt.as_mut().unwrap();
    stored.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&stored.after).unwrap(),
        result: receipt::image_digest(&stored.before).unwrap(),
    });
    receipt::write_receipt(&path, &image, receipt.as_ref()).unwrap();
    fixture.checked(&["install", "fixture", "--version", "2.0.0", "--json"]);

    let before_drift = fs::read(&target.file).unwrap();
    fs::write(&target.file, b"{\"foreign\":true}\n").unwrap();
    let status = fixture.checked(&["status", "--json"]);
    let drift = status["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "host-entry-pending-drift")
        .unwrap();
    let detail = drift["detail"].as_str().unwrap();
    assert!(
        detail.contains("changed after an interrupted asuite sync --undo"),
        "{drift}"
    );
    assert!(
        detail.contains("matches a digest") && detail.contains(path.to_str().unwrap()),
        "{drift}"
    );
    assert!(!detail.contains("Restore the old entry name"), "{drift}");
    assert!(drift["repair"].as_str().unwrap().starts_with("ls -ld -- "));
    fs::write(&target.file, before_drift).unwrap();

    let status = fixture.checked(&["status", "--json"]);
    let pending = status["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "host-entry-pending")
        .unwrap();
    assert!(
        pending["detail"]
            .as_str()
            .unwrap()
            .contains("undoes all suite-owned MCP entries and unlinks suite-owned skill links for every tool on this host. It writes without --apply."),
        "{pending}"
    );
    let repair = pending["repair"].as_str().unwrap();
    assert_eq!(repair, "asuite sync --hosts claude --undo");
    let result = fixture.run(&repair.split_whitespace().skip(1).collect::<Vec<_>>());
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!path.exists());
    assert_eq!(fs::read(target.file).unwrap(), b"{}\n");
}

#[test]
fn packaged_skill_links_follow_current_through_updates_and_gc() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    for version in ["1.0.0", "2.0.0", "3.0.0"] {
        fixture.stage_with(
            "fixture",
            version,
            "exit 0",
            Some(json!({"version": version, "skills": ["skills/owned"]})),
            |root| {
                let skill = root.join("skills/owned");
                fs::create_dir_all(&skill).unwrap();
                fs::write(skill.join("SKILL.md"), version).unwrap();
            },
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "claude,codex", "--apply", "--json"]);
    let links = [".claude/skills/owned", ".codex/skills/owned"].map(|path| fixture.home.join(path));
    let assert_version = |version: &str| {
        let expected = fixture
            .store
            .version_dir("fixture", &version.parse().unwrap())
            .join("skills/owned");
        for link in &links {
            assert_eq!(link.canonicalize().unwrap(), expected);
            assert_eq!(fs::read_to_string(link.join("SKILL.md")).unwrap(), version);
        }
    };
    assert_version("1.0.0");
    for version in ["2.0.0", "3.0.0"] {
        fixture.set_catalog(&tool_catalog(version));
        fixture.checked(&["update", "--json"]);
        assert_version(version);
    }
    let gc = fixture.checked(&["gc", "--json"]);
    assert_eq!(
        gc["removed"],
        json!([{"id": "fixture", "version": "1.0.0"}])
    );
    assert_version("3.0.0");
    fixture.checked(&["sync", "--hosts", "claude,codex", "--undo", "--json"]);
    for link in links {
        assert!(!link.is_symlink());
    }
}

fn vmem_skill_fixture() -> Fixture {
    let catalog = Catalog::parse(include_str!("../../../catalog/v1.toml")).unwrap();
    let tool = catalog.get("vmem").unwrap();
    assert!(tool.skills.is_empty());
    for id in ["ahub", "arev"] {
        assert!(catalog.get(id).unwrap().skill_handover.is_none());
    }
    let template = tool.skill_handover.as_ref().unwrap();
    let fixture = Fixture::new(&format!(
        "{}skill_handover = {template:?}\n",
        tool_catalog("1.1.0").replace("fixture", "vmem")
    ));
    fixture.stage("vmem", "1.0.0", "exit 0", None);
    fixture.stage_with(
        "vmem",
        "1.1.0",
        "exit 0",
        Some(json!({
            "version": "1.1.0",
            "skills": ["skills/vault-sync", "skills/vault-graph"]
        })),
        |root| {
            for skill in ["vault-sync", "vault-graph"] {
                let directory = root.join("skills").join(skill);
                fs::create_dir_all(&directory).unwrap();
                fs::write(directory.join("SKILL.md"), "fixture skill").unwrap();
            }
        },
    );
    fixture
}

#[test]
fn vmem_manifest_skills_are_linked_and_aligned_on_the_nine_skill_hosts() {
    use suite_hosts::{
        hosts::{Scope, TABLE},
        paths::{
            Environment, HostEnvironment, ResolveOptions, resolve_host_paths, resolve_skill_roots,
        },
    };

    let fixture = vmem_skill_fixture();
    let workspace = fixture.home.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let environment = HostEnvironment {
        home: &fixture.home,
        variables: &Environment::default(),
    };
    let options = ResolveOptions {
        workspace: Some(&workspace),
        scopes: &[Scope::User, Scope::Project],
        ..ResolveOptions::default()
    };
    let paths = resolve_host_paths(&environment, &options).unwrap();
    let roots = resolve_skill_roots(&environment, &ResolveOptions::default()).unwrap();
    let hosts = [
        "agy", "claude", "codex", "gemini", "jcode", "kimi", "opencode", "pi", "qwen",
    ];
    assert_eq!(
        TABLE.skills.keys().map(String::as_str).collect::<Vec<_>>(),
        hosts
    );
    for host in hosts {
        fs::create_dir_all(&paths.roots[host].current[0]).unwrap();
    }
    let args = [
        "sync",
        "--tools",
        "vmem",
        "--workspace",
        workspace.to_str().unwrap(),
        "--apply",
        "--json",
    ];

    fixture.checked(&["install", "vmem", "--version", "1.0.0", "--json"]);
    let legacy = fixture.checked(&args);
    assert!(
        legacy
            .as_array()
            .unwrap()
            .iter()
            .all(|row| !row["target"].as_str().unwrap().starts_with("skill:"))
    );

    fixture.checked(&["install", "vmem", "--json"]);
    let applied = fixture.checked(&args);
    let output = fixture.checked(&["status", "--json"]);
    let vmem = output["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["id"] == "vmem")
        .unwrap();
    let aligned = vmem["skills"].as_array().unwrap();
    assert_eq!(aligned.len(), hosts.len() * 2);
    for host in hosts {
        let target = format!("skill:{host}");
        for name in ["vault-sync", "vault-graph"] {
            let file = roots.roots[host][0].join(name);
            assert_eq!(find(&applied, &target, name)["change"], "add");
            assert!(file.is_symlink());
            assert!(aligned.iter().any(|row| row["target"] == target
                && row["file"] == json!(file)
                && row["state"] == "aligned"));
        }
    }
}

#[test]
fn vmem_skill_handover_names_the_owner_command_and_undo_preserves_copies() {
    let fixture = vmem_skill_fixture();
    fixture.checked(&["install", "vmem", "--json"]);
    let owned = fixture.home.join(".codex/skills/vault-sync");
    let foreign = fixture.home.join(".claude/skills/vault-sync");
    for (directory, marker) in [(&owned, ".vmem-skill.json"), (&foreign, ".amem-skill.json")] {
        fs::create_dir_all(directory).unwrap();
        fs::write(directory.join(marker), "{}").unwrap();
        fs::write(directory.join("SKILL.md"), "owner copy").unwrap();
    }
    let sync = [
        "sync",
        "--hosts",
        "claude,codex",
        "--tools",
        "vmem",
        "--json",
    ];
    let before = home_snapshot(&fixture.home);
    let preview = fixture.checked(&sync);
    assert_eq!(home_snapshot(&fixture.home), before);
    let applied = fixture.checked(&[sync.as_slice(), &["--apply"]].concat());
    for output in [&preview, &applied] {
        let vmem = find(output, "skill:codex", "vault-sync");
        assert_eq!(vmem["change"], "skipped");
        assert_eq!(vmem["code"], "skill-tool-marker");
        let reason = vmem["reason"].as_str().unwrap();
        assert!(reason.contains("vmem setup codex --undo"));
        assert!(reason.contains("asuite sync --tools vmem --apply"));
        let amem = find(output, "skill:claude", "vault-sync");
        assert_eq!(amem["change"], "skipped");
        assert_eq!(
            amem["reason"],
            "amem installed this skill; to hand it over, remove it with amem's own undo, then rerun asuite sync"
        );
    }
    for directory in [&owned, &foreign] {
        assert_eq!(
            fs::read_to_string(directory.join("SKILL.md")).unwrap(),
            "owner copy"
        );
        assert!(!directory.is_symlink());
    }
    // Simulate the owning tool's removal inside the fixture.
    fs::remove_file(owned.join(".vmem-skill.json")).unwrap();
    fs::remove_file(owned.join("SKILL.md")).unwrap();
    fs::remove_dir(&owned).unwrap();
    let applied = fixture.checked(&[sync.as_slice(), &["--apply"]].concat());
    assert_eq!(find(&applied, "skill:codex", "vault-sync")["change"], "add");
    assert!(owned.is_symlink());
    fixture.checked(&[sync.as_slice(), &["--undo"]].concat());
    assert!(!owned.exists());
    assert!(!fixture.home.join(".claude/skills/vault-graph").exists());
    assert!(!fixture.home.join(".codex/skills/vault-graph").exists());
    assert_eq!(
        fs::read_to_string(foreign.join("SKILL.md")).unwrap(),
        "owner copy"
    );
    assert!(foreign.join(".amem-skill.json").is_file());
}

#[test]
fn amem_skill_handover_names_the_skills_only_command() {
    let catalog = Catalog::parse(include_str!("../../../catalog/v1.toml")).unwrap();
    let template = catalog
        .get("amem")
        .unwrap()
        .skill_handover
        .as_ref()
        .unwrap();
    let fixture = Fixture::new(&format!(
        "{}skill_handover = {template:?}\n",
        tool_catalog("1.1.0").replace("fixture", "amem")
    ));
    fixture.stage("amem", "1.0.0", "exit 0", None);
    fixture.stage_with(
        "amem",
        "1.1.0",
        "exit 0",
        Some(json!({"version": "1.1.0", "skills": ["skills/amem-ops"]})),
        |root| {
            let directory = root.join("skills/amem-ops");
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("SKILL.md"), "fixture skill").unwrap();
        },
    );
    fixture.checked(&["install", "amem", "--json"]);
    let copy = fixture.home.join(".claude/skills/amem-ops");
    fs::create_dir_all(&copy).unwrap();
    fs::write(copy.join(".amem-skill.json"), "{}").unwrap();
    fs::write(copy.join("SKILL.md"), "0.45.0 copy").unwrap();
    let sync = ["sync", "--hosts", "claude", "--tools", "amem", "--json"];
    for apply in [false, true] {
        let args = if apply {
            [sync.as_slice(), &["--apply"]].concat()
        } else {
            sync.to_vec()
        };
        let output = fixture.checked(&args);
        let row = find(&output, "skill:claude", "amem-ops");
        assert_eq!(row["change"], "skipped");
        assert_eq!(row["code"], "skill-tool-marker");
        let reason = row["reason"].as_str().unwrap();
        assert!(reason.contains("amem skills remove claude --apply"));
        assert!(reason.contains("asuite sync --tools amem --apply"));
    }
    assert!(!copy.is_symlink());
    // Simulate the owner command.
    fs::remove_dir_all(&copy).unwrap();
    let applied = fixture.checked(&[sync.as_slice(), &["--apply"]].concat());
    assert_eq!(find(&applied, "skill:claude", "amem-ops")["change"], "add");
    assert!(copy.is_symlink());
}

#[test]
fn vmem_handover_groups_reasons_and_names_the_canonical_agy_workspace() {
    let fixture = vmem_skill_fixture();
    fixture.checked(&["install", "vmem", "--json"]);
    let workspace = fixture.home.join("project with spaces");
    fs::create_dir(&workspace).unwrap();
    let alias = fixture._temp.path().join("project-link");
    symlink(&workspace, &alias).unwrap();
    for (root, marker) in [
        (".gemini/antigravity-cli/skills", ".vmem-skill.json"),
        (".codex/skills", ".vmem-skill.json"),
        (".claude/skills", ".ahub-skill.json"),
    ] {
        for skill in ["vault-sync", "vault-graph"] {
            let directory = fixture.home.join(root).join(skill);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join(marker), "{}").unwrap();
        }
    }
    let args = [
        "sync",
        "--hosts",
        "agy,claude,codex",
        "--tools",
        "vmem",
        "--workspace",
        alias.to_str().unwrap(),
    ];
    let preview = fixture.checked(&[args.as_slice(), &["--json"]].concat());
    let follow_up = format!(
        "asuite sync --tools vmem --apply --workspace '{}'",
        workspace.canonicalize().unwrap().display(),
    );
    let agy = find(&preview, "skill:agy", "vault-sync");
    assert!(agy["reason"].as_str().unwrap().contains(&follow_up));
    let text = fixture.run(&args);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    for expected in [
        "skipped skill-tool-marker (6)",
        "ahub installed this skill",
        "vmem setup codex --undo",
        "vmem setup agy --undo",
        &follow_up,
    ] {
        assert_eq!(text.matches(expected).count(), 1, "{expected}: {text}");
    }
    for host in ["agy", "claude", "codex"] {
        for name in ["vault-sync", "vault-graph"] {
            assert!(text.contains(&format!("skill:{host} {name}")), "{text}");
        }
    }

    let target = fixture
        .home
        .join(".gemini/antigravity-cli/skills/vault-sync");
    fs::remove_file(target.join(".vmem-skill.json")).unwrap();
    fs::remove_dir(&target).unwrap();
    fs::create_dir(workspace.join(".agents")).unwrap();
    let repaired = fixture.checked(&[
        "sync",
        "--tools",
        "vmem",
        "--apply",
        "--workspace",
        workspace.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(find(&repaired, "skill:agy", "vault-sync")["change"], "add");
    assert!(target.is_symlink());
}

#[test]
fn skill_sync_links_packaged_skills_and_preserves_unmanaged_directories() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage_with(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({
            "version": "1.0.0",
            "skills": ["skills/owned", "skills/foreign"],
            "instructionBlock": "instructions.md"
        })),
        |root| {
            for name in ["owned", "foreign"] {
                let skill = root.join("skills").join(name);
                fs::create_dir_all(&skill).unwrap();
                fs::write(skill.join("SKILL.md"), "packaged skill\n").unwrap();
            }
            fs::write(
                root.join("instructions.md"),
                "Use fixture to inspect local records.\n",
            )
            .unwrap();
        },
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let root = fixture.home.join(".claude/skills");
    let target = root.join("owned");
    let foreign = root.join("foreign");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("SKILL.md"), "owner skill").unwrap();

    let preview = fixture.checked(&["sync", "--hosts", "claude", "--json"]);
    assert_eq!(
        preview
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["tool"] == "foreign")
            .unwrap()["code"],
        "unmanaged-skill-target"
    );
    assert!(!target.exists());
    let apply = fixture.run(&["sync", "--hosts", "claude", "--apply", "--json"]);
    assert!(!apply.status.success());
    let apply: Value = serde_json::from_slice(&apply.stdout).unwrap();
    assert_eq!(
        apply
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["tool"] == "owned")
            .unwrap()["change"],
        "add"
    );
    let link = fs::read_link(&target).unwrap();
    assert!(!link.is_absolute());
    assert_eq!(
        root.join(link).canonicalize().unwrap(),
        fixture
            .store
            .version_dir("fixture", &Version::new(1, 0, 0))
            .join("skills/owned")
    );
    assert_eq!(
        fs::read_to_string(foreign.join("SKILL.md")).unwrap(),
        "owner skill"
    );
    assert_eq!(
        fixture.checked(&["blocks", "--json"]),
        json!([{"tool": "fixture", "text": "Use fixture to inspect local records.\n"}])
    );

    let fresh_root = fixture.home.join(".codex/skills");
    assert!(!fresh_root.exists());
    fixture.checked(&["sync", "--hosts", "codex", "--apply", "--json"]);
    assert!(fresh_root.join("owned").is_symlink());
    fixture.checked(&["sync", "--hosts", "codex", "--undo", "--json"]);
    assert!(!fresh_root.join("owned").exists());

    fixture.checked(&["sync", "--hosts", "claude", "--undo", "--json"]);
    assert!(!target.exists());
    assert_eq!(
        fs::read_to_string(foreign.join("SKILL.md")).unwrap(),
        "owner skill"
    );
}

fn home_snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, (u32, Vec<u8>)> {
    use std::os::unix::ffi::OsStrExt;
    fn visit(
        root: &Path,
        at: &Path,
        entries: &mut std::collections::BTreeMap<PathBuf, (u32, Vec<u8>)>,
    ) {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let info = fs::symlink_metadata(&path).unwrap();
            let bytes = if info.is_dir() {
                visit(root, &path, entries);
                Vec::new()
            } else if info.is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec()
            } else {
                fs::read(&path).unwrap()
            };
            entries.insert(
                path.strip_prefix(root).unwrap().into(),
                (info.permissions().mode(), bytes),
            );
        }
    }
    let mut entries = std::collections::BTreeMap::new();
    visit(root, root, &mut entries);
    entries
}

#[test]
fn default_sync_uses_the_ranked_console_provider() {
    let catalog = r#"version = 1
[[tools]]
id = "vmem"
kind = "release"
source = "example/vmem"
pin = "1.0.0"
binaries = ["vmem"]
console_plugin = { path = "plugin.js", api = 1 }
[[tools]]
id = "vmem-ui"
kind = "release"
source = "example/vmem-ui"
pin = "1.0.0"
binaries = ["vmem-ui"]
console_plugin = { path = "plugin.js", api = 1, tool = "vmem", priority = 1 }
"#;
    let fixture = Fixture::new(catalog);
    fs::create_dir_all(fixture._temp.path().join("hub/console")).unwrap();
    for id in ["vmem", "vmem-ui"] {
        fixture.stage_with(id, "1.0.0", "exit 0", None, |root| {
            fs::write(root.join("plugin.js"), id).unwrap()
        });
    }
    fixture.checked(&["install", "vmem", "--json"]);
    fixture.checked(&["sync", "--apply", "--json"]);
    let path = fixture._temp.path().join("hub/console/plugins/vmem.json");
    let module = || {
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap()["module"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(module().ends_with("/vmem/1.0.0/plugin.js"));
    fixture.checked(&["install", "vmem-ui", "--json"]);
    let preview = fixture.checked(&["sync", "--json"]);
    assert!(preview.as_array().unwrap().iter().any(|action| {
        action["target"] == "console" && action["tool"] == "vmem" && action["change"] == "skipped"
    }));
    fixture.checked(&["sync", "--apply", "--json"]);
    assert!(module().ends_with("/vmem-ui/1.0.0/plugin.js"));
}

#[test]
fn blocks_identifies_missing_and_oversized_assets() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage_with(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({
            "version": "1.0.0", "instructionBlock": "instructions.md"
        })),
        |_| {},
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let missing = fixture.run(&["blocks", "--json"]);
    assert!(!missing.status.success());
    let error = String::from_utf8_lossy(&missing.stderr);
    assert!(error.contains("instructions.md") && error.contains("fixture 1.0.0"));
    let file = fixture
        .store
        .version_dir("fixture", &Version::new(1, 0, 0))
        .join("instructions.md");
    let mut bytes = vec![b'x'; 1024 * 1024];
    bytes.extend("한".as_bytes());
    fs::write(&file, bytes).unwrap();
    let large = fixture.run(&["blocks", "--json"]);
    assert!(!large.status.success());
    assert!(String::from_utf8_lossy(&large.stderr).contains("exceeds 1 MiB"));
}

#[test]
fn supervisor_reports_unreadable_receipt_directory_without_aborting() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    let receipts = fixture.store.home().join("receipts");
    fs::write(&receipts, "not a directory").unwrap();
    let before = home_snapshot(fixture._temp.path());
    for command in ["status", "doctor"] {
        let report = fixture.checked(&[command, "--json"]);
        let finding = report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["code"] == "host-receipts-unreadable")
            .unwrap();
        assert_eq!(
            finding["repair"],
            format!("ls -ld -- '{}'", receipts.display())
        );
    }
    assert_eq!(home_snapshot(fixture._temp.path()), before);
}

#[test]
fn supervisor_user_scope_repair_does_not_add_workspace() {
    let catalog = format!(
        "{}mcp = {{ server = \"fixture\" }}
",
        tool_catalog("1.0.0")
    );
    let fixture = Fixture::new(&catalog);
    fixture.stage("fixture", "1.0.0", "exit 0", None);
    fixture.checked(&["install", "fixture", "--json"]);
    let variables = suite_hosts::paths::Environment::new();
    let paths = suite_hosts::paths::resolve_host_paths(
        &suite_hosts::paths::HostEnvironment {
            home: &fixture.home,
            variables: &variables,
        },
        &suite_hosts::paths::ResolveOptions::default(),
    )
    .unwrap();
    let target = &paths.paths["kimi"][0];
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(
        target,
        br#"{"mcpServers":{"fixture":{"command":"old","args":["mcp"]}}}"#,
    )
    .unwrap();
    let status = fixture.checked(&["status", "--json"]);
    let repair = status["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["code"] == "host-entry-skew")
        .unwrap();
    assert_eq!(
        repair["repair"],
        "asuite sync --hosts kimi --tools fixture --apply"
    );
    fixture.checked(&[
        "sync", "--hosts", "kimi", "--tools", "fixture", "--apply", "--json",
    ]);
    let status = fixture.checked(&["status", "--json"]);
    assert_eq!(status["tools"][0]["hosts"][0]["state"], "aligned");
}

fn find<'a>(actions: &'a Value, target: &str, tool: &str) -> &'a Value {
    actions
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["target"] == target && action["tool"] == tool)
        .unwrap_or_else(|| panic!("no {target} {tool} in {actions}"))
}

#[test]
fn tool_marked_skills_are_skipped_with_the_owner_hand_over() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage_with(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "skills": ["skills/marked"]})),
        |root| {
            let skill = root.join("skills/marked");
            fs::create_dir_all(&skill).unwrap();
            fs::write(skill.join("SKILL.md"), "packaged\n").unwrap();
        },
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let marked = fixture.home.join(".claude/skills/marked");
    fs::create_dir_all(&marked).unwrap();
    fs::write(marked.join(".amem-skill.json"), "{}").unwrap();
    fs::write(marked.join("SKILL.md"), "amem skill").unwrap();
    let before = home_snapshot(&marked);

    let apply = fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let action = find(&apply, "skill:claude", "marked");
    assert_eq!(action["change"], "skipped");
    assert_eq!(action["code"], "skill-tool-marker");
    assert!(
        action["reason"]
            .as_str()
            .unwrap()
            .contains("amem's own undo"),
        "{action}"
    );
    assert_eq!(home_snapshot(&marked), before);
    fixture.checked(&["sync", "--hosts", "claude", "--undo", "--json"]);
    assert_eq!(home_snapshot(&marked), before);
}

#[test]
fn undo_reaches_owned_entries_of_a_deactivated_tool() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "old-name"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let config = fixture.home.join(".claude.json");
    let original = b"{ \"custom\": true }\n";
    fs::write(&config, original).unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let applied = fs::read(&config).unwrap();
    assert!(String::from_utf8_lossy(&applied).contains("old-name"));

    // Deactivate: no current version, so the tool has no placement any more.
    fs::remove_file(fixture.store.package_dir("fixture").join("current")).unwrap();
    let preview = fixture.checked(&["sync", "--hosts", "claude", "--json"]);
    assert_eq!(fs::read(&config).unwrap(), applied);
    assert!(
        preview
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["tool"] != "old-name")
    );

    // A foreign edit of the owned entry still refuses per entry and names the file.
    let edited = String::from_utf8(applied.clone())
        .unwrap()
        .replace("\"stdio\"", "\"edited\"");
    fs::write(&config, &edited).unwrap();
    let refused = fixture.run(&["sync", "--hosts", "claude", "--undo", "--json"]);
    assert!(!refused.status.success());
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    let action = find(&refused, "claude", "old-name");
    assert_eq!(action["change"], "refused");
    assert_eq!(action["code"], "managed-entry-changed");
    assert_eq!(action["file"], config.to_str().unwrap());
    assert_eq!(fs::read_to_string(&config).unwrap(), edited);

    fs::write(&config, &applied).unwrap();
    let undo = fixture.checked(&["sync", "--hosts", "claude", "--undo", "--json"]);
    assert_eq!(find(&undo, "claude", "old-name")["change"], "removed");
    assert_eq!(fs::read(&config).unwrap(), original);
}

#[test]
fn default_sync_skips_hosts_without_a_config_root() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    fs::create_dir(fixture.home.join(".codex")).unwrap();
    let before = home_snapshot(&fixture.home);
    let preview = fixture.checked(&["sync", "--json"]);
    assert_eq!(home_snapshot(&fixture.home), before);
    for args in [
        &["sync", "--apply", "--json"][..],
        &["sync", "--hosts", "all", "--apply", "--json"],
    ] {
        let apply = fixture.checked(args);
        for host in ["claude", "pi", "qwen", "gemini", "console"] {
            let action = find(&apply, host, "*");
            assert_eq!(action["change"], "skipped", "{action}");
            assert_eq!(action["code"], "host-not-installed", "{action}");
        }
        assert_eq!(
            find(&apply, "codex", "fixture")["change"],
            if args.len() == 3 { "add" } else { "unchanged" }
        );
    }
    assert_eq!(find(&preview, "claude", "*")["code"], "host-not-installed");
    for root in [".claude", ".pi", ".qwen", ".gemini"] {
        assert!(!fixture.home.join(root).exists(), "{root}");
    }
    assert!(!fixture._temp.path().join("hub").exists());
    assert!(fixture.home.join(".codex/config.toml").exists());

    fixture.checked(&["sync", "--hosts", "pi", "--apply", "--json"]);
    assert!(fixture.home.join(".pi/agent/mcp.json").exists());

    // Default layout: the suite home sits under the hub home, so the hub
    // home exists; the console is still skipped until its own root exists.
    let hub = fixture.store.home().parent().unwrap();
    let mut command = fixture.command(env!("CARGO_BIN_EXE_asuite"));
    let output = command
        .env("AGENTHUB_HOME", hub)
        .args(["sync", "--apply", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let apply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(find(&apply, "console", "*")["code"], "host-not-installed");
    assert!(!hub.join("console").exists());
}

#[test]
fn undo_of_named_tools_leaves_other_owned_entries_alone() {
    let catalog = format!(
        "{}\n[[tools]]\nid = \"second\"\nkind = \"release\"\nsource = \"example/second\"\npin = \"1.0.0\"\nbinaries = [\"second\"]\n",
        tool_catalog("1.0.0")
    );
    let fixture = Fixture::new(&catalog);
    for id in ["fixture", "second"] {
        fixture.stage(
            id,
            "1.0.0",
            "exit 0",
            Some(json!({"version": "1.0.0", "mcp": {"server": id}})),
        );
    }
    fixture.checked(&["install", "--all", "--json"]);
    let config = fixture.home.join(".claude.json");
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let entry = |name: &str| {
        serde_json::from_slice::<Value>(&fs::read(&config).unwrap()).unwrap()["mcpServers"][name]
            .clone()
    };
    let second = entry("second");
    assert!(second.is_object());
    // Deactivate second: a named --tools undo must still not reach it.
    fs::remove_file(fixture.store.package_dir("second").join("current")).unwrap();
    let undo = fixture.checked(&[
        "sync", "--hosts", "claude", "--tools", "fixture", "--undo", "--json",
    ]);
    assert!(
        undo.as_array()
            .unwrap()
            .iter()
            .all(|a| a["tool"] != "second")
    );
    assert!(entry("fixture").is_null());
    assert_eq!(entry("second"), second);

    // An unreadable owned receipt refuses the unrestricted undo by name.
    let receipts = fixture.store.home().join("receipts");
    let broken = receipts.join(format!("entry-{}.json", "0".repeat(64)));
    fs::write(&broken, "not json").unwrap();
    let output = fixture.run(&["sync", "--hosts", "claude", "--undo", "--json"]);
    assert!(!output.status.success());
    let refused: Value = serde_json::from_slice(&output.stdout).unwrap();
    // A receipt without a readable target is reported once, outside any host.
    let action = find(&refused, "receipts", "*");
    assert_eq!(action["code"], "invalid-receipt");
    assert_eq!(action["file"], broken.to_str().unwrap());
    fs::remove_file(&broken).unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--undo", "--json"]);
    // Suite created the file, so its last undo removes it.
    assert!(!config.exists());
}

#[test]
fn sync_undo_finishes_an_interrupted_console_undo() {
    let catalog = r#"version = 1
[[tools]]
id = "vmem"
kind = "release"
source = "example/vmem"
pin = "1.0.0"
binaries = ["vmem"]
console_plugin = { path = "plugin.js", api = 1 }
"#;
    let fixture = Fixture::new(catalog);
    fs::create_dir_all(fixture._temp.path().join("hub/console")).unwrap();
    fixture.stage_with("vmem", "1.0.0", "exit 0", None, |root| {
        fs::write(root.join("plugin.js"), "vmem").unwrap()
    });
    fixture.checked(&["install", "vmem", "--json"]);
    fixture.checked(&["sync", "--hosts", "console", "--apply", "--json"]);
    let manifest = fixture
        ._temp
        .path()
        .canonicalize()
        .unwrap()
        .join("hub/console/plugins/vmem.json");
    let target = Target {
        host: "console".into(),
        file: manifest.clone(),
        name: "vmem".into(),
    };
    let path = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    let (image, Some(mut stored)) = suite_hosts::receipt::read_receipt(&path, &target).unwrap()
    else {
        panic!("missing console receipt");
    };
    // The undo published its result (no manifest) and stopped before
    // clearing the receipt.
    stored.pending = Some(suite_hosts::receipt::Pending {
        kind: suite_hosts::receipt::Operation::Undo,
        start: suite_hosts::receipt::image_digest(&stored.after).unwrap(),
        result: suite_hosts::receipt::image_digest(&stored.before).unwrap(),
    });
    suite_hosts::receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    fs::remove_file(&manifest).unwrap();

    let refused = fixture.run(&["sync", "--hosts", "console", "--apply", "--json"]);
    assert!(!refused.status.success());
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    let action = find(&refused, "console", "vmem");
    assert_eq!(action["code"], "pending-operation");
    assert!(
        action["reason"]
            .as_str()
            .unwrap()
            .contains("asuite sync --hosts console --tools vmem --undo"),
        "{action}"
    );
    assert!(!manifest.exists());

    let undo = fixture.checked(&[
        "sync", "--hosts", "console", "--tools", "vmem", "--undo", "--json",
    ]);
    assert_eq!(find(&undo, "console", "vmem")["change"], "removed");
    assert!(
        !path.exists()
            || suite_hosts::receipt::read_receipt(&path, &target)
                .unwrap()
                .1
                .is_none()
    );
    assert!(!manifest.exists());

    let apply = fixture.checked(&["sync", "--hosts", "console", "--apply", "--json"]);
    assert_eq!(find(&apply, "console", "vmem")["change"], "add");
    assert!(manifest.exists());
}

fn two_tool_fixture() -> Fixture {
    two_tool_fixture_with([("fixture", "fixture"), ("second", "second")])
}

fn two_tool_fixture_with(servers: [(&str, &str); 2]) -> Fixture {
    let catalog = format!(
        "{}\n[[tools]]\nid = \"second\"\nkind = \"release\"\nsource = \"example/second\"\npin = \"1.0.0\"\nbinaries = [\"second\"]\n",
        tool_catalog("1.0.0")
    );
    let fixture = Fixture::new(&catalog);
    for (id, server) in servers {
        fixture.stage(
            id,
            "1.0.0",
            "exit 0",
            Some(json!({"version": "1.0.0", "mcp": {"server": server}})),
        );
    }
    fixture.checked(&["install", "--all", "--json"]);
    fixture
}

#[test]
fn undo_with_a_deactivated_tool_in_a_shared_file_restores_exact_bytes() {
    // Equal names, then server names that sort against tool IDs and alias
    // the other tool's ID.
    let layouts = [
        [("fixture", "fixture"), ("second", "second")],
        [("fixture", "zeta"), ("second", "fixture")],
    ];
    for (layout, deactivated) in layouts
        .into_iter()
        .flat_map(|layout| ["fixture", "second"].map(|id| (layout, id)))
    {
        let fixture = two_tool_fixture_with(layout);
        let files = [
            (
                fixture.home.join(".claude.json"),
                "claude",
                b"{ \"custom\": true }\r\n".as_slice(),
            ),
            (
                fixture.home.join(".codex/config.toml"),
                "codex",
                b"# keep\r\ncustom = true\r\n".as_slice(),
            ),
        ];
        for (file, _, bytes) in &files {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        fixture.checked(&["sync", "--hosts", "claude,codex", "--apply", "--json"]);
        fs::remove_file(fixture.store.package_dir(deactivated).join("current")).unwrap();
        let undo = fixture.checked(&["sync", "--hosts", "claude,codex", "--undo", "--json"]);
        for (file, host, bytes) in &files {
            assert_eq!(
                fs::read(file).unwrap(),
                *bytes,
                "{layout:?}, {deactivated} deactivated, {host}: {undo}"
            );
        }
    }
}

fn interrupt_console_undo(fixture: &Fixture, slot: &str) -> PathBuf {
    let manifest = fixture
        ._temp
        .path()
        .canonicalize()
        .unwrap()
        .join(format!("hub/console/plugins/{slot}.json"));
    let target = Target {
        host: "console".into(),
        file: manifest.clone(),
        name: slot.into(),
    };
    let path = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    let (image, Some(mut stored)) = suite_hosts::receipt::read_receipt(&path, &target).unwrap()
    else {
        panic!("missing console receipt");
    };
    stored.pending = Some(suite_hosts::receipt::Pending {
        kind: suite_hosts::receipt::Operation::Undo,
        start: suite_hosts::receipt::image_digest(&stored.after).unwrap(),
        result: suite_hosts::receipt::image_digest(&stored.before).unwrap(),
    });
    suite_hosts::receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    fs::remove_file(&manifest).unwrap();
    manifest
}

#[test]
fn a_pending_console_undo_is_reported_by_refresh_status_and_doctor() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fs::create_dir_all(fixture._temp.path().join("hub/console")).unwrap();
    for version in ["1.0.0", "2.0.0"] {
        fixture.stage_with(
            "fixture",
            version,
            "exit 0",
            Some(json!({"version": version, "consolePlugin": {"path": "plugin.js", "api": 1}})),
            |root| fs::write(root.join("plugin.js"), version).unwrap(),
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "console", "--apply", "--json"]);
    let manifest = interrupt_console_undo(&fixture, "fixture");
    let undo = "asuite sync --hosts console --tools fixture --undo";

    fixture.set_catalog(&tool_catalog("2.0.0"));
    let updated = fixture.checked(&["update", "fixture", "--json"]);
    let warning = updated["console_warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("interrupted undo") && warning.contains(undo),
        "{warning}"
    );
    assert!(!manifest.exists());

    for command in ["status", "doctor"] {
        let report = fixture.checked(&[command, "--json"]);
        let findings = report["findings"].as_array().unwrap();
        let finding = findings
            .iter()
            .find(|finding| finding["code"] == "console-undo-pending")
            .unwrap_or_else(|| panic!("{command}: {report}"));
        assert_eq!(finding["repair"], undo);
        assert!(
            findings.iter().all(|finding| !finding["repair"]
                .as_str()
                .unwrap_or("")
                .contains("console --tools fixture --apply")),
            "{command}: {report}"
        );
    }
    fixture.checked(&[
        "sync", "--hosts", "console", "--tools", "fixture", "--undo", "--json",
    ]);
    let status = fixture.checked(&["status", "--json"]);
    assert!(
        status["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|finding| finding["code"] != "console-undo-pending")
    );
}

#[test]
fn default_sync_refuses_an_unreadable_config_root() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let locked = fixture.home.join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&locked).is_ok() {
        // Running as root: permissions do not deny access, nothing to test.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let output = fixture
        .command(env!("CARGO_BIN_EXE_asuite"))
        .env("CODEX_HOME", locked.join("codex"))
        .args(["sync", "--json"])
        .output()
        .unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    let actions: Value = serde_json::from_slice(&output.stdout).unwrap();
    let action = find(&actions, "codex", "*");
    assert_eq!(action["change"], "refused", "{actions}");
    assert!(
        action["reason"].as_str().unwrap().contains("permission"),
        "{action}"
    );
}

#[test]
fn undo_attributes_invalid_receipts_and_visits_hosts_without_a_root() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let config = fixture.home.join(".claude.json");
    fs::write(&config, b"{ \"custom\": true }\n").unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let root = fixture.home.join(".claude");
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    let receipts = fixture.store.home().join("receipts");
    let garbage = receipts.join(format!("entry-{}.json", "0".repeat(64)));
    fs::write(&garbage, "not json").unwrap();
    let kimi_file = fixture.home.join(".kimi-code/mcp.json");
    let invalid = receipts.join(format!("entry-{}.json", "1".repeat(64)));
    fs::write(
        &invalid,
        json!({"version": 1, "host": "kimi", "file": kimi_file, "name": "x", "owner": null})
            .to_string(),
    )
    .unwrap();

    let output = fixture.run(&["sync", "--undo", "--json"]);
    assert!(!output.status.success());
    let actions: Value = serde_json::from_slice(&output.stdout).unwrap();
    let list = actions.as_array().unwrap();
    let garbage_reports: Vec<_> = list
        .iter()
        .filter(|action| action["file"] == garbage.to_str().unwrap())
        .collect();
    assert_eq!(garbage_reports.len(), 1, "{actions}");
    assert_eq!(garbage_reports[0]["target"], "receipts");
    assert_eq!(garbage_reports[0]["code"], "invalid-receipt");
    let kimi = list
        .iter()
        .find(|action| action["file"] == invalid.to_str().unwrap())
        .unwrap_or_else(|| panic!("{actions}"));
    assert_eq!(kimi["target"], "kimi");
    assert_eq!(kimi["code"], "invalid-receipt");
    assert_eq!(find(&actions, "claude", "fixture")["change"], "removed");
    assert_eq!(fs::read(&config).unwrap(), b"{ \"custom\": true }\n");
}

#[test]
fn named_tools_undo_ignores_unrelated_receipts() {
    let fixture = two_tool_fixture();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let receipts = fixture.store.home().join("receipts");
    fs::write(
        receipts.join(format!("entry-{}.json", "0".repeat(64))),
        "not json",
    )
    .unwrap();
    let undo = fixture.checked(&[
        "sync", "--hosts", "claude", "--tools", "fixture", "--undo", "--json",
    ]);
    assert!(
        undo.as_array()
            .unwrap()
            .iter()
            .all(|a| a["target"] != "receipts"),
        "{undo}"
    );
    assert_eq!(find(&undo, "claude", "fixture")["change"], "removed");
}

#[test]
fn status_reports_a_foreign_edit_during_a_pending_console_undo() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fs::create_dir_all(fixture._temp.path().join("hub/console")).unwrap();
    for version in ["1.0.0", "2.0.0"] {
        fixture.stage_with(
            "fixture",
            version,
            "exit 0",
            Some(json!({"version": version, "consolePlugin": {"path": "plugin.js", "api": 1}})),
            |root| fs::write(root.join("plugin.js"), version).unwrap(),
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "console", "--apply", "--json"]);
    let manifest = interrupt_console_undo(&fixture, "fixture");
    let edited = "{\"tool\":\"fixture\",\"edited\":1}\n";
    fs::write(&manifest, edited).unwrap();
    // Activation refresh names the receipt and its before image, not --undo alone.
    fixture.set_catalog(&tool_catalog("2.0.0"));
    let updated = fixture.checked(&["update", "fixture", "--json"]);
    let warning = updated["console_warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("before image") && warning.contains("/receipts/entry-"),
        "{warning}"
    );
    assert_eq!(fs::read_to_string(&manifest).unwrap(), edited);
    for command in ["status", "doctor"] {
        let report = fixture.checked(&[command, "--json"]);
        let findings = report["findings"].as_array().unwrap();
        let finding = findings
            .iter()
            .find(|finding| finding["code"] == "console-undo-conflict")
            .unwrap_or_else(|| panic!("{command}: {report}"));
        let repair = finding["repair"].as_str().unwrap();
        assert!(
            repair.starts_with("ls -ld -- ") && repair.contains("/receipts/entry-"),
            "{repair}"
        );
        assert!(
            finding["detail"].as_str().unwrap().contains("before image"),
            "{report}"
        );
        assert!(
            findings
                .iter()
                .all(|finding| !finding["repair"].as_str().unwrap_or("").contains("--undo")),
            "{report}"
        );
    }
}

#[test]
fn undo_restores_exact_bytes_after_a_server_rename_across_versions() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    for (version, server) in [("1.0.0", "zeta"), ("2.0.0", "alpha")] {
        fixture.stage(
            "fixture",
            version,
            "exit 0",
            Some(json!({"version": version, "mcp": {"server": server}})),
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    let config = fixture.home.join(".claude.json");
    let original = b"{ \"custom\": true }\r\n";
    fs::write(&config, original).unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    fixture.set_catalog(&tool_catalog("2.0.0"));
    fixture.checked(&["update", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.contains("zeta") && text.contains("alpha"), "{text}");
    let undo = fixture.checked(&["sync", "--hosts", "claude", "--undo", "--json"]);
    let order: Vec<_> = undo
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["target"] == "claude")
        .map(|action| action["tool"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(fs::read(&config).unwrap(), original, "{order:?}");
}

#[test]
fn undo_skips_rootless_hosts_without_receipts_for_named_and_all_tools() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    fs::write(fixture.home.join(".claude.json"), b"{}\n").unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let root = fixture.home.join(".claude");
    if root.exists() {
        fs::remove_dir_all(&root).unwrap();
    }
    for tools in ["fixture", "all"] {
        let undo = fixture.checked(&["sync", "--tools", tools, "--undo", "--json"]);
        for host in ["pi", "qwen", "gemini"] {
            assert_eq!(
                find(&undo, host, "*")["code"],
                "host-not-installed",
                "{tools}: {undo}"
            );
        }
        assert!(!fixture.home.join(".pi").exists());
        if tools == "fixture" {
            assert_eq!(
                find(&undo, "claude", "fixture")["change"],
                "removed",
                "{undo}"
            );
        }
    }
}

#[test]
fn mcp_foreign_edit_during_an_interrupted_apply_names_the_receipt_and_restore_step() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let config = fixture.home.join(".claude.json");
    fs::write(&config, b"{}\n").unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let target = Target {
        host: "claude".into(),
        file: config.clone(),
        name: "fixture".into(),
    };
    let path = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    let (image, Some(mut stored)) = suite_hosts::receipt::read_receipt(&path, &target).unwrap()
    else {
        panic!("missing receipt");
    };
    stored.pending = Some(suite_hosts::receipt::Pending {
        kind: suite_hosts::receipt::Operation::Apply,
        start: suite_hosts::receipt::image_digest(&stored.before).unwrap(),
        result: suite_hosts::receipt::image_digest(&stored.after).unwrap(),
    });
    suite_hosts::receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    fs::write(&config, b"{\"foreign\": true}\n").unwrap();
    let output = fixture.run(&[
        "sync", "--hosts", "claude", "--tools", "fixture", "--undo", "--json",
    ]);
    assert!(!output.status.success());
    let actions: Value = serde_json::from_slice(&output.stdout).unwrap();
    let action = find(&actions, "claude", "fixture");
    assert_eq!(action["code"], "pending-operation", "{actions}");
    let reason = action["reason"].as_str().unwrap();
    assert!(
        reason.contains("after image") && reason.contains(path.to_str().unwrap()),
        "{reason}"
    );
    assert_eq!(action["file"], config.to_str().unwrap());
}

#[test]
fn mcp_foreign_edit_during_an_interrupted_undo_keeps_other_entries() {
    let fixture = two_tool_fixture();
    let config = fixture.home.join(".claude.json");
    fs::write(&config, b"{}\n").unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let target = Target {
        host: "claude".into(),
        file: config.clone(),
        name: "fixture".into(),
    };
    let path = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    let (image, Some(mut stored)) = suite_hosts::receipt::read_receipt(&path, &target).unwrap()
    else {
        panic!("missing receipt");
    };
    // The undo journal records the live file holding both entries, which is
    // not the first tool's after image.
    let mode = fs::metadata(&config).unwrap().permissions().mode() & 0o7777;
    let live = suite_hosts::receipt::Image::new(fs::read(&config).unwrap(), mode);
    assert_ne!(live, stored.after);
    stored.pending = Some(suite_hosts::receipt::Pending {
        kind: suite_hosts::receipt::Operation::Undo,
        start: suite_hosts::receipt::image_digest(&live).unwrap(),
        result: suite_hosts::receipt::image_digest(&suite_hosts::receipt::Image::new(b"x", mode))
            .unwrap(),
    });
    suite_hosts::receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    fs::write(&config, b"{\"foreign\": true}\n").unwrap();
    let output = fixture.run(&[
        "sync", "--hosts", "claude", "--tools", "fixture", "--undo", "--json",
    ]);
    assert!(!output.status.success());
    let actions: Value = serde_json::from_slice(&output.stdout).unwrap();
    let action = find(&actions, "claude", "fixture");
    assert_eq!(action["code"], "pending-operation", "{actions}");
    let reason = action["reason"].as_str().unwrap();
    assert!(!reason.contains("after image"), "{reason}");
    assert!(
        reason.contains("keeping every other entry") && reason.contains(path.to_str().unwrap()),
        "{reason}"
    );
}

#[test]
fn default_undo_does_not_recreate_a_removed_config_root() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "codex", "--apply", "--json"]);
    let root = fixture.home.join(".codex");
    assert!(root.join("config.toml").exists());
    fs::remove_dir_all(&root).unwrap();
    let undo = fixture.checked(&["sync", "--undo", "--json"]);
    assert_eq!(
        find(&undo, "codex", "*")["code"],
        "host-not-installed",
        "{undo}"
    );
    assert!(!root.exists());
}

#[test]
fn undo_ignores_receipts_from_another_profile_of_a_rootless_host() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    // R1: ~/.claude.json from a run without CLAUDE_CONFIG_DIR.
    fs::write(fixture.home.join(".claude.json"), b"{}\n").unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    // R2: D/.claude.json with CLAUDE_CONFIG_DIR=D.
    let profile = fixture.home.join("profile");
    fs::create_dir(&profile).unwrap();
    let with_profile = |args: &[&str]| {
        fixture
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("CLAUDE_CONFIG_DIR", &profile)
            .args(args)
            .output()
            .unwrap()
    };
    let applied = with_profile(&["sync", "--hosts", "claude", "--apply", "--json"]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(profile.join(".claude.json").exists());
    fs::remove_dir_all(&profile).unwrap();
    let undo = with_profile(&["sync", "--undo", "--json"]);
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stdout)
    );
    let actions: Value = serde_json::from_slice(&undo.stdout).unwrap();
    assert_eq!(
        find(&actions, "claude", "*")["code"],
        "host-not-installed",
        "{actions}"
    );
    assert!(!profile.exists());
}

#[test]
fn named_tools_undo_refuses_an_invalid_receipt_of_a_selected_tool() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let receipts = fixture.store.home().join("receipts");
    fs::create_dir_all(&receipts).unwrap();
    let invalid = receipts.join(format!("entry-{}.json", "2".repeat(64)));
    fs::write(
        &invalid,
        json!({"version": 1, "host": "pi", "file": fixture.home.join(".pi/agent/mcp.json"), "name": "fixture", "owner": null})
            .to_string(),
    )
    .unwrap();
    let output = fixture.run(&["sync", "--tools", "fixture", "--undo", "--json"]);
    assert!(!output.status.success());
    let actions: Value = serde_json::from_slice(&output.stdout).unwrap();
    let action = find(&actions, "pi", "fixture");
    assert_eq!(action["code"], "invalid-receipt", "{actions}");
    assert_eq!(action["file"], invalid.to_str().unwrap());
}

#[test]
fn agy_skill_undo_reaches_user_scope_skills_without_a_project_root() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage_with(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "skills": ["skills/agy-skill"]})),
        |root| {
            let skill = root.join("skills/agy-skill");
            fs::create_dir_all(&skill).unwrap();
            fs::write(skill.join("SKILL.md"), "skill\n").unwrap();
        },
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let workspace = fixture.home.join("work");
    fs::create_dir(&workspace).unwrap();
    let args = |mode: &'static str| {
        vec![
            "sync".to_owned(),
            "--hosts".into(),
            "agy".into(),
            "--workspace".into(),
            workspace.to_str().unwrap().to_owned(),
            "--tools".into(),
            "fixture".into(),
            mode.into(),
            "--json".into(),
        ]
    };
    let apply: Vec<_> = args("--apply");
    let applied = fixture.checked(&apply.iter().map(String::as_str).collect::<Vec<_>>());
    let link = find(&applied, "skill:agy", "agy-skill")["file"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(Path::new(&link).is_symlink(), "{applied}");
    let agents = workspace.join(".agents");
    if agents.exists() {
        fs::remove_dir_all(&agents).unwrap();
    }
    let undo: Vec<_> = args("--undo");
    let undone = fixture.checked(&undo.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(
        find(&undone, "skill:agy", "agy-skill")["change"],
        "removed",
        "{undone}"
    );
    assert!(!Path::new(&link).exists());
}

#[test]
fn named_undo_ignores_an_invalid_receipt_from_another_profile() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let receipts = fixture.store.home().join("receipts");
    fs::create_dir_all(&receipts).unwrap();
    fs::write(
        receipts.join(format!("entry-{}.json", "3".repeat(64))),
        json!({"version": 1, "host": "pi", "file": "/other-profile/mcp.json", "name": "fixture", "owner": null})
            .to_string(),
    )
    .unwrap();
    let undo = fixture.checked(&["sync", "--tools", "fixture", "--undo", "--json"]);
    assert!(
        undo.as_array()
            .unwrap()
            .iter()
            .all(|a| a["code"] != "invalid-receipt"),
        "{undo}"
    );
}

#[test]
fn undo_reports_an_invalid_receipt_once_and_filters_other_profiles() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
    );
    fixture.checked(&["install", "fixture", "--json"]);
    let config = fixture.home.join(".claude.json");
    fs::write(&config, b"{}\n").unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    let target = Target {
        host: "claude".into(),
        file: config.clone(),
        name: "fixture".into(),
    };
    let receipt = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    let mut broken: Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    broken["owner"] = Value::Null;
    fs::write(&receipt, broken.to_string()).unwrap();
    // Another profile's corrupt receipt (an earlier CODEX_HOME).
    let other = fixture
        .store
        .home()
        .join("receipts")
        .join(format!("entry-{}.json", "4".repeat(64)));
    fs::write(
        &other,
        json!({"version": 1, "host": "codex", "file": "/old-codex-home/config.toml", "name": "fixture", "owner": null})
            .to_string(),
    )
    .unwrap();
    let output = fixture.run(&["sync", "--hosts", "claude,codex", "--undo", "--json"]);
    assert!(!output.status.success());
    let actions: Value = serde_json::from_slice(&output.stdout).unwrap();
    let claude: Vec<_> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter(|action| action["target"] == "claude" && action["tool"] == "fixture")
        .collect();
    assert_eq!(claude.len(), 1, "{actions}");
    assert_eq!(claude[0]["code"], "invalid-receipt");
    assert!(
        actions
            .as_array()
            .unwrap()
            .iter()
            .all(|action| action["file"] != other.to_str().unwrap()),
        "{actions}"
    );
}

#[test]
fn undo_skip_lines_never_offer_to_create_a_root() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage_with(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}, "skills": ["skills/s"]})),
        |root| {
            fs::create_dir_all(root.join("skills/s")).unwrap();
            fs::write(root.join("skills/s/SKILL.md"), "s\n").unwrap();
        },
    );
    fixture.checked(&["install", "fixture", "--json"]);
    fs::write(fixture.home.join(".claude.json"), b"{}\n").unwrap();
    fixture.checked(&["sync", "--hosts", "claude", "--apply", "--json"]);
    fs::remove_dir_all(fixture.home.join(".claude")).unwrap();
    // claude is visited for ~/.claude.json; its skills under ~/.claude get
    // one skipped line.
    let undo = fixture.checked(&["sync", "--undo", "--json"]);
    // pi keeps its skills under its root, so no explicit step is named.
    let pi = find(&undo, "pi", "*");
    assert!(
        !pi["reason"].as_str().unwrap().contains("asuite sync"),
        "{pi}"
    );
    let console = find(&undo, "console", "*");
    assert!(
        console["reason"]
            .as_str()
            .unwrap()
            .ends_with("nothing to undo"),
        "{console}"
    );
    let skill = find(&undo, "skill:claude", "*");
    assert_eq!(skill["change"], "skipped", "{undo}");
    assert_eq!(skill["code"], "host-not-installed");
    assert!(!fixture.home.join(".claude").exists());
    let explicit = fixture.checked(&["sync", "--hosts", "pi", "--undo", "--json"]);
    let pi = find(&explicit, "pi", "fixture");
    assert_eq!(pi["code"], "host-not-installed", "{explicit}");
    assert!(
        !pi["reason"].as_str().unwrap().contains("--hosts to create"),
        "{pi}"
    );
    assert!(!fixture.home.join(".pi").exists());
}

#[test]
fn default_undo_names_the_skill_step_per_host() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fixture.stage("fixture", "1.0.0", "exit 0", None);
    fixture.checked(&["install", "fixture", "--json"]);
    let workspace = fixture.home.join("work");
    let opencode_dir = fixture.home.join("opencode-dir");
    fs::create_dir(&workspace).unwrap();
    let output = fixture
        .command(env!("CARGO_BIN_EXE_asuite"))
        .env("OPENCODE_CONFIG_DIR", &opencode_dir)
        .args(["sync", "--undo", "--json", "--workspace"])
        .arg(&workspace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let undo: Value = serde_json::from_slice(&output.stdout).unwrap();
    let agy = find(&undo, "agy", "*");
    let step = format!(
        "asuite sync --hosts agy --workspace {} --undo",
        workspace.canonicalize().unwrap().display()
    );
    assert!(agy["reason"].as_str().unwrap().ends_with(&step), "{agy}");
    let opencode = find(&undo, "opencode", "*");
    assert!(
        opencode["reason"]
            .as_str()
            .unwrap()
            .ends_with("asuite sync --hosts opencode --undo"),
        "{opencode}"
    );
    let pi = find(&undo, "pi", "*");
    assert!(
        !pi["reason"].as_str().unwrap().contains("asuite sync"),
        "{pi}"
    );
}

#[test]
fn refresh_warning_for_a_pending_console_apply_names_one_apply_step() {
    let fixture = Fixture::new(&tool_catalog("1.0.0"));
    fs::create_dir_all(fixture._temp.path().join("hub/console")).unwrap();
    for version in ["1.0.0", "2.0.0"] {
        fixture.stage_with(
            "fixture",
            version,
            "exit 0",
            Some(json!({"version": version, "consolePlugin": {"path": "plugin.js", "api": 1}})),
            |root| fs::write(root.join("plugin.js"), version).unwrap(),
        );
    }
    fixture.checked(&["install", "fixture", "--json"]);
    fixture.checked(&["sync", "--hosts", "console", "--apply", "--json"]);
    let manifest = fixture
        ._temp
        .path()
        .canonicalize()
        .unwrap()
        .join("hub/console/plugins/fixture.json");
    let target = Target {
        host: "console".into(),
        file: manifest.clone(),
        name: "fixture".into(),
    };
    let path = receipt_path(&fixture.store.home().join("receipts"), &target).unwrap();
    let (image, Some(mut stored)) = suite_hosts::receipt::read_receipt(&path, &target).unwrap()
    else {
        panic!("missing console receipt");
    };
    stored.pending = Some(suite_hosts::receipt::Pending {
        kind: suite_hosts::receipt::Operation::Apply,
        start: suite_hosts::receipt::image_digest(&stored.before).unwrap(),
        result: suite_hosts::receipt::image_digest(&stored.after).unwrap(),
    });
    suite_hosts::receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    fs::write(&manifest, "{\"tool\":\"fixture\",\"edited\":1}\n").unwrap();
    fixture.set_catalog(&tool_catalog("2.0.0"));
    let updated = fixture.checked(&["update", "fixture", "--json"]);
    let warning = updated["console_warnings"][0].as_str().unwrap();
    assert!(
        warning.contains("then run asuite sync --hosts console --tools fixture --apply"),
        "{warning}"
    );
    assert!(!warning.contains("then rerun the command"), "{warning}");
    assert!(
        !warning.contains("rerun the interrupted command"),
        "{warning}"
    );
    assert_eq!(warning.matches("--apply").count(), 1, "{warning}");
}

#[test]
fn arev_setup_entries_move_to_the_shim_and_report_aligned() {
    let catalog = include_str!("../../../catalog/v1.toml");
    let arev = catalog
        .split("[[tools]]")
        .find(|tool| tool.contains("id = \"arev\""))
        .unwrap()
        // A release tool takes no compiled entry.
        .lines()
        .filter(|line| !line.starts_with("compiled = "))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("kind = \"npm\"", "kind = \"release\"")
        .replace(
            "source = \"@staix/agent-review\"",
            "source = \"example/arev\"",
        );
    assert!(arev.contains("mcp = { server = \"arev\" }"));
    let fixture = Fixture::new(&format!("version = 1\n[[tools]]{arev}"));
    let manifest: Value = serde_json::from_str(include_str!(
        "../../../contracts/fixtures/arev.manifest.json"
    ))
    .unwrap();
    let version = manifest["version"].as_str().unwrap().to_owned();
    // Answers what a sync-time MCP snapshot asks for.
    let backend = r#"
exec python3 -u -c '
import json, sys
results = {
    "initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                   "serverInfo": {"name": "arev", "version": "0.14.0"}},
    "server/discover": {"supportedVersions": ["2026-07-28"],
                        "capabilities": {"tools": {"listChanged": False}}},
    "tools/list": {"tools": []},
    "resources/list": {"resources": []},
    "resources/templates/list": {"resourceTemplates": []},
}
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    reply = {"jsonrpc": "2.0", "id": request["id"]}
    if request["method"] in results:
        reply["result"] = results[request["method"]]
    else:
        reply["error"] = {"code": -32601, "message": "unknown method"}
    print(json.dumps(reply))
'
"#;
    fixture.stage_with("arev", &version, backend, Some(manifest), |root| {
        let skill = root.join("skills/arev-review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"), "---\nname: arev-review\n---\n").unwrap();
    });
    fixture.checked(&["install", "arev", "--json"]);

    // Seed every host with what `arev setup` wrote before it deferred to
    // asuite: a foreign entry naming a versioned package path. A direct
    // sync writes each host's own format; dropping its receipts and
    // pointing it at a versioned path makes the MCP entry foreign.
    let workspace = fixture._temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let workspace = workspace.to_str().unwrap();
    let all = [
        "--hosts",
        "agy,claude,codex,copilot,gemini,jcode,kimi,kiro,opencode,pi,qwen",
        "--workspace",
        workspace,
        "--tools",
        "arev",
    ];
    let is_mcp = |row: &&Value| {
        let target = row["target"].as_str().unwrap();
        row["tool"] == "arev" && !target.starts_with("skill:") && target != "console"
    };
    let seeded =
        fixture.checked(&[&["sync", "--direct", "--apply", "--json"][..], &all[..]].concat());
    let mcp_rows: Vec<_> = seeded.as_array().unwrap().iter().filter(is_mcp).collect();
    let mut hosts: Vec<String> = mcp_rows
        .iter()
        .map(|row| row["target"].as_str().unwrap().to_owned())
        .collect();
    hosts.sort();
    hosts.dedup();
    for host in [
        "agy", "claude", "codex", "copilot", "gemini", "jcode", "kimi", "kiro", "opencode", "pi",
        "qwen",
    ] {
        assert!(
            hosts.iter().any(|seen| seen == host),
            "{host} missing: {seeded}"
        );
    }
    let receipt_for = |row: &Value| {
        receipt_path(
            &fixture.store.home().join("receipts"),
            &Target {
                host: row["target"].as_str().unwrap().into(),
                file: PathBuf::from(row["file"].as_str().unwrap())
                    .canonicalize()
                    .unwrap(),
                name: "arev".into(),
            },
        )
        .unwrap()
    };
    for row in &mcp_rows {
        fs::remove_file(receipt_for(row)).unwrap();
    }
    let stable = fixture.store.home().join("bin/arev");
    let stable_real = fixture
        .store
        .home()
        .canonicalize()
        .unwrap()
        .join("bin/arev");
    let versioned = fixture.store.home().join("pkgs/arev/0.12.0/bin/arev.js");
    for row in &mcp_rows {
        let file = PathBuf::from(row["file"].as_str().unwrap());
        let text = fs::read_to_string(&file).unwrap();
        let text = text
            .replace(stable_real.to_str().unwrap(), versioned.to_str().unwrap())
            .replace(stable.to_str().unwrap(), versioned.to_str().unwrap());
        assert!(
            text.contains(versioned.to_str().unwrap()),
            "{}",
            file.display()
        );
        fs::write(&file, text).unwrap();
    }
    let seeded_files: std::collections::BTreeMap<PathBuf, Vec<u8>> = mcp_rows
        .iter()
        .map(|row| {
            let file = PathBuf::from(row["file"].as_str().unwrap());
            let bytes = fs::read(&file).unwrap();
            (file, bytes)
        })
        .collect();

    let before = home_snapshot(fixture._temp.path());
    let preview = fixture.checked(&[&["sync", "--json"][..], &all[..]].concat());
    assert_eq!(home_snapshot(fixture._temp.path()), before);
    let planned: Vec<_> = preview.as_array().unwrap().iter().filter(is_mcp).collect();
    for host in &hosts {
        let rows: Vec<_> = planned
            .iter()
            .filter(|row| row["target"] == host.as_str())
            .collect();
        assert!(!rows.is_empty(), "no arev row for {host}: {preview}");
        for row in rows {
            assert_eq!(row["change"], "replace", "{host}: {row}");
        }
    }

    fixture.checked(&[&["sync", "--apply", "--json"][..], &all[..]].concat());
    let launcher = fixture
        .store
        .home()
        .canonicalize()
        .unwrap()
        .join("bin/asuite");
    for row in &mcp_rows {
        let text = fs::read_to_string(row["file"].as_str().unwrap()).unwrap();
        assert!(!text.contains(versioned.to_str().unwrap()), "{row}");
        assert!(text.contains("mcp-shim"), "{row}");
        assert!(receipt_for(row).is_file(), "no asuite receipt: {row}");
    }
    let config: Value =
        serde_json::from_slice(&fs::read(fixture.home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(config["mcpServers"]["arev"]["command"], json!(launcher));
    assert_eq!(
        config["mcpServers"]["arev"]["args"],
        json!(["mcp-shim", "arev"])
    );

    let output = fixture
        .command(env!("CARGO_BIN_EXE_asuite"))
        .current_dir(workspace)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    // The catalog here holds arev alone.
    let tool = &report["tools"][0];
    let states: Vec<_> = tool["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|host| {
            (
                host["target"].as_str().unwrap(),
                host["state"].as_str().unwrap(),
            )
        })
        .collect();
    for host in &hosts {
        assert!(
            states.contains(&(host.as_str(), "aligned")),
            "{host}: {tool}"
        );
    }
    assert!(
        states.iter().all(|(_, state)| *state == "aligned"),
        "{tool}"
    );

    // Undo restores the entry `arev setup` wrote, not an empty config.
    fixture.checked(&[&["sync", "--undo", "--json"][..], &all[..]].concat());
    for (file, bytes) in &seeded_files {
        assert_eq!(&fs::read(file).unwrap(), bytes, "{}", file.display());
    }
}

fn sync_output_fixture() -> Fixture {
    let fixture = Fixture::new(&format!(
        "{}mcp = {{ server = \"fixture\" }}\nskills = [\"skills/fixture-review\"]\n",
        tool_catalog("1.0.0")
    ));
    fixture.stage_with(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
        |root| {
            let skill = root.join("skills/fixture-review");
            fs::create_dir_all(&skill).unwrap();
            fs::write(skill.join("SKILL.md"), "---\nname: fixture-review\n---\n").unwrap();
        },
    );
    fixture.checked(&["install", "fixture", "--json"]);
    // codex: everything already in place.
    fixture.checked(&["sync", "--hosts", "codex", "--apply", "--json"]);
    // claude and gemini: a hand-made skill directory where the link goes.
    for host in [".claude", ".gemini"] {
        let unmanaged = fixture.home.join(host).join("skills/fixture-review");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("SKILL.md"), "mine\n").unwrap();
    }
    // qwen: the skill root links to another manager's tree.
    let elsewhere = fixture.home.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::create_dir_all(fixture.home.join(".qwen")).unwrap();
    symlink(&elsewhere, fixture.home.join(".qwen/skills")).unwrap();
    fixture
}

#[test]
fn sync_human_output_groups_hosts_and_states_reasons_once() {
    let fixture = sync_output_fixture();
    let hosts = ["--hosts", "claude,codex,gemini,qwen"];
    let run = |extra: &[&str]| {
        let output = fixture.run(&[&["sync"][..], &hosts[..], extra].concat());
        (
            output.status.success(),
            String::from_utf8(output.stdout).unwrap(),
        )
    };
    let (_, json) = run(&["--json"]);
    let (_, verbose_json) = run(&["--json", "--verbose"]);
    assert_eq!(json, verbose_json);
    let actions: Vec<Value> = serde_json::from_str(&json).unwrap();

    let rows: Vec<_> = actions
        .iter()
        .map(|action| {
            format!(
                "{} {} {} {}",
                action["target"].as_str().unwrap(),
                action["tool"].as_str().unwrap(),
                action["change"].as_str().unwrap(),
                action["code"].as_str().unwrap_or("-")
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            "claude fixture add -",
            "skill:claude fixture-review refused unmanaged-skill-target",
            "codex fixture unchanged -",
            "skill:codex fixture-review unchanged -",
            "gemini fixture add -",
            "skill:gemini fixture-review refused unmanaged-skill-target",
            "qwen fixture add -",
            "skill:qwen fixture-review skipped skill-root-linked",
        ]
        .map(String::from)
        .to_vec(),
        "{json}"
    );
    let reasons: Vec<&str> = actions
        .iter()
        .filter_map(|action| action["reason"].as_str())
        .collect();
    let headers = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|line| line.starts_with("> ") || line.starts_with("# "))
            .map(|line| line[2..].split(' ').next().unwrap().to_owned())
            .collect()
    };

    let (ok, preview) = run(&[]);
    assert!(ok, "{preview}");
    assert_eq!(
        headers(&preview),
        ["claude", "gemini", "qwen", "refused", "skipped", "Summary"]
    );
    // A host with nothing to change is one line, not a section.
    assert!(
        preview.contains("\ncodex  ~/.codex/config.toml  2 unchanged\n"),
        "{preview}"
    );
    assert!(preview.contains("claude (~/.claude.json)"), "{preview}");
    assert!(preview.contains("  mcp fixture will add"), "{preview}");
    assert!(!preview.contains("fixture unchanged"), "{preview}");
    // One section per code; its shared text once, each target with its path.
    assert_eq!(
        preview
            .matches("> refused unmanaged-skill-target (2)")
            .count(),
        1,
        "{preview}"
    );
    let shared = reasons[0].split_once(": ").unwrap().1;
    assert_eq!(preview.matches(shared).count(), 1, "{preview}");
    assert!(
        preview.contains("  skill:claude fixture-review  ~/.claude/skills/fixture-review\n"),
        "{preview}"
    );
    assert!(
        preview.contains("  skill:gemini fixture-review  ~/.gemini/skills/fixture-review\n"),
        "{preview}"
    );
    assert!(
        !preview.contains(fixture.home.to_str().unwrap()),
        "{preview}"
    );
    assert!(
        preview
            .ends_with("  Preview: 3 to add; 2 refused, 1 skipped. Rerun with --apply to write.\n"),
        "{preview}"
    );

    let (_, verbose) = run(&["--verbose"]);
    assert!(verbose.contains("  mcp fixture unchanged\n"), "{verbose}");
    assert!(
        verbose.contains("  skill fixture-review unchanged ~/.codex/skills/fixture-review\n"),
        "{verbose}"
    );

    let output = fixture.run(&[&["sync"][..], &hosts[..], &["--apply"]].concat());
    assert!(!output.status.success());
    let applied = String::from_utf8(output.stdout).unwrap();
    assert!(applied.contains("  mcp fixture added\n"), "{applied}");
    assert!(!applied.contains("will "), "{applied}");
    assert!(
        applied.ends_with("  Applied: 3 added; 2 refused, 1 skipped.\n"),
        "{applied}"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(
            "2 sync targets refused the requested action; the other changes were written. Resolve each refusal listed above, then rerun the same asuite sync command"
        ),
        "{stderr}"
    );

    // A repeated apply changes nothing and only meets the refusals again.
    let output = fixture.run(&[&["sync"][..], &hosts[..], &["--apply"]].concat());
    assert!(!output.status.success());
    let again = String::from_utf8(output.stdout).unwrap();
    assert!(
        again.ends_with("  Applied: no changes; 2 refused, 1 skipped.\n"),
        "{again}"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(
            "2 sync targets refused the requested action; no other changes were written."
        ),
        "{stderr}"
    );

    let output = fixture.run(&[&["sync"][..], &hosts[..], &["--undo"]].concat());
    assert!(output.status.success());
    let undone = String::from_utf8(output.stdout).unwrap();
    assert!(undone.contains("  mcp fixture removed\n"), "{undone}");
    assert!(
        undone.ends_with("  Undone: 5 removed; 1 skipped.\n"),
        "{undone}"
    );

    // Undo of a replaced foreign entry restores its before image.
    fs::remove_dir_all(fixture.home.join(".gemini/skills/fixture-review")).unwrap();
    let gemini = fixture.home.join(".gemini/settings.json");
    fs::create_dir_all(gemini.parent().unwrap()).unwrap();
    fs::write(
        &gemini,
        json!({"mcpServers": {"fixture": {"command": "/legacy/fixture"}}}).to_string(),
    )
    .unwrap();
    let gemini_hosts = ["sync", "--hosts", "gemini", "--tools", "fixture"];
    fixture.checked(&[&gemini_hosts[..], &["--apply", "--json"]].concat());
    let output = fixture.run(&[&gemini_hosts[..], &["--undo"]].concat());
    assert!(output.status.success());
    let restored = String::from_utf8(output.stdout).unwrap();
    assert!(restored.contains("  mcp fixture restored\n"), "{restored}");
    assert!(
        restored.contains("Undone: ") && restored.contains("1 restored"),
        "{restored}"
    );
    assert!(!restored.contains("will "), "{restored}");
}

fn linked_skill_fixture() -> Fixture {
    let fixture = Fixture::new(&format!(
        "{}mcp = {{ server = \"fixture\" }}\nskills = [\"skills/fixture-review\"]\n",
        tool_catalog("1.0.0")
    ));
    fixture.stage_with(
        "fixture",
        "1.0.0",
        "exit 0",
        Some(json!({"version": "1.0.0", "mcp": {"server": "fixture"}})),
        |root| {
            let skill = root.join("skills/fixture-review");
            fs::create_dir_all(&skill).unwrap();
            fs::write(skill.join("SKILL.md"), "---\nname: fixture-review\n---\n").unwrap();
        },
    );
    fixture.checked(&["install", "fixture", "--json"]);
    fixture
}

#[test]
fn linked_skill_root_is_skipped_and_never_written_through() {
    let fixture = linked_skill_fixture();
    // Another manager owns the tree the Qwen skill root links to.
    let managed = fixture._temp.path().join("other-manager/skills");
    fs::create_dir_all(managed.join("theirs")).unwrap();
    fs::write(managed.join("theirs/SKILL.md"), "theirs\n").unwrap();
    fs::create_dir_all(fixture.home.join(".qwen")).unwrap();
    let link = fixture.home.join(".qwen/skills");
    symlink(&managed, &link).unwrap();
    let before = home_snapshot(&managed);

    let check = |rows: &Value| {
        let skill = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == "skill:qwen")
            .unwrap_or_else(|| panic!("{rows}"));
        assert_eq!(skill["change"], "skipped", "{skill}");
        assert_eq!(skill["code"], "skill-root-linked", "{skill}");
        assert_eq!(skill["file"], json!(link), "{skill}");
        let reason = skill["reason"].as_str().unwrap();
        assert!(reason.contains(managed.to_str().unwrap()), "{reason}");
        assert!(reason.contains("does not write through"), "{reason}");
        assert!(
            rows.as_array()
                .unwrap()
                .iter()
                .all(|row| row["change"] != "refused"),
            "{rows}"
        );
    };
    let qwen = ["sync", "--hosts", "qwen", "--json"];
    check(&fixture.checked(&qwen));
    let applied = fixture.checked(&[&qwen[..], &["--apply"]].concat());
    check(&applied);
    let mcp = applied
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["target"] == "qwen")
        .unwrap();
    assert_eq!(mcp["change"], "add", "{applied}");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), managed);
    assert_eq!(home_snapshot(&managed), before);

    check(&fixture.checked(&[&qwen[..], &["--undo"]].concat()));
    assert_eq!(fs::read_link(&link).unwrap(), managed);
    assert_eq!(home_snapshot(&managed), before);
}

#[test]
fn symlinked_host_config_file_is_still_refused() {
    let fixture = linked_skill_fixture();
    let real = fixture._temp.path().join("real-claude.json");
    fs::write(&real, "{}\n").unwrap();
    symlink(&real, fixture.home.join(".claude.json")).unwrap();
    let output = fixture.run(&["sync", "--hosts", "claude", "--apply", "--json"]);
    assert!(!output.status.success());
    let rows: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mcp = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["target"] == "claude")
        .unwrap();
    assert_eq!(mcp["change"], "refused", "{rows}");
    assert_eq!(mcp["code"], "unsafe-path", "{rows}");
    assert_eq!(fs::read(&real).unwrap(), b"{}\n");
}
