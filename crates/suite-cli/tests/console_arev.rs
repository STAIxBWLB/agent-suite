use semver::Version;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use suite_catalog::{
    activate,
    catalog::{Catalog, DEFAULT_CATALOG},
    manifest::Manifest,
    store::{StagedPackage, Store, file_digest},
};

const OLD: Version = Version::new(0, 16, 0);
const NEW: Version = Version::new(0, 20, 1);
const MODULE: &str = "src/ui/plugin.ts";

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
    hub: PathBuf,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let physical = root.path().canonicalize().unwrap();
        let home = physical.join("home");
        let hub = physical.join("hub");
        fs::create_dir(&home).unwrap();
        let store = Store::new(physical.join("suite"));
        drop(store.lock().unwrap());
        let catalog = Catalog::load(store.home()).unwrap();
        let arev = catalog.get("arev").unwrap();
        for version in [OLD, NEW] {
            store
                .install_staged(arev, &version, |root| {
                    let module = root.join("node_modules").join(&arev.source).join(MODULE);
                    fs::create_dir_all(module.parent().unwrap())?;
                    fs::write(module, version.to_string())?;
                    let executable = root.join("arev");
                    fs::write(&executable, "#!/bin/sh\nexit 0\n")?;
                    fs::set_permissions(executable, fs::Permissions::from_mode(0o755))?;
                    Ok(StagedPackage {
                        binaries: [("arev".to_owned(), PathBuf::from("arev"))].into(),
                        manifest: Some(Manifest::parse(&serde_json::to_vec(&json!({
                            "version": version, "mcp": {"server": "arev"}
                        }))?)?),
                        ..StagedPackage::default()
                    })
                })
                .unwrap();
        }
        let fixture = Self {
            _root: root,
            home,
            hub,
            store,
        };
        fixture.activate(OLD);
        fixture
    }

    fn activate(&self, version: Version) {
        activate::activate(
            &self.store.lock().unwrap(),
            &Catalog::load(self.store.home()).unwrap(),
            &[("arev".into(), version)].into(),
            Path::new(env!("CARGO_BIN_EXE_asuite")),
            &self.home.join(".local/bin"),
            false,
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_asuite"))
            .env_clear()
            .env("HOME", &self.home)
            .env("AGENT_SUITE_HOME", self.store.home())
            .env("AGENTHUB_HOME", &self.hub)
            .args(args)
            .output()
            .unwrap()
    }

    fn sync(&self, flags: &[&str]) -> Output {
        let mut args = vec!["sync", "--hosts", "console", "--tools", "arev"];
        args.extend_from_slice(flags);
        self.run(&args)
    }

    fn manifest(&self) -> PathBuf {
        self.hub.join("console/plugins/arev.json")
    }

    fn module(&self, version: Version) -> PathBuf {
        self.store
            .version_dir("arev", &version)
            .join("node_modules/@staix/agent-review")
            .join(MODULE)
    }
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn rows(output: Output) -> Value {
    serde_json::from_str(&success(output)).unwrap()
}

#[test]
fn arev_update_refreshes_owned_manifest_and_status_detects_version_skew() {
    let fixture = Fixture::new();
    success(fixture.sync(&["--apply"]));
    fixture.activate(NEW);
    let report = rows(fixture.run(&["status", "--json"]));
    let arev = report["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "arev")
        .unwrap();
    assert_eq!(arev["console"]["state"], "console-version-skew");
    assert!(success(fixture.run(&["status"])).contains("console-version-skew"));

    fixture.activate(OLD);
    let catalog = DEFAULT_CATALOG.replace(
        "source = \"@staix/agent-review\"\npin = \"0.16.0\"",
        "source = \"@staix/agent-review\"\npin = \"0.20.1\"",
    );
    assert_ne!(catalog, DEFAULT_CATALOG);
    fs::write(fixture.store.home().join("catalog.toml"), catalog).unwrap();
    success(fixture.run(&["update", "arev", "--json"]));
    let module = fixture.module(NEW);
    let manifest: Value = serde_json::from_slice(&fs::read(fixture.manifest()).unwrap()).unwrap();
    assert_eq!(manifest["module"], json!(module));
    assert_eq!(manifest["sha256"], file_digest(&module).unwrap());
    let report = rows(fixture.run(&["status", "--json"]));
    let arev = report["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "arev")
        .unwrap();
    assert_eq!(arev["console"]["state"], "aligned");
    let status = success(fixture.run(&["status"]));
    assert!(
        status
            .lines()
            .any(|line| line.contains("aligned") && line.contains("arev.json"))
    );
}

#[test]
fn arev_takeover_restores_existing_bytes_and_respects_its_setup_receipt() {
    let fixture = Fixture::new();
    fixture.activate(NEW);
    let manifest = fixture.manifest();
    fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    let module = fixture.module(OLD);
    let before = format!(
        "{}\n",
        json!({
            "tool":"arev", "api":1, "module":module, "sha256":file_digest(&module).unwrap()
        })
    );
    fs::write(&manifest, &before).unwrap();
    let key = fixture.hub.join("hash-input");
    fs::write(&key, manifest.as_os_str().as_encoded_bytes()).unwrap();
    let digest = file_digest(&key).unwrap();
    let setup = fixture.hub.join("setup");
    fs::create_dir(&setup).unwrap();
    let receipt = setup.join(format!("console-{}.json", &digest[..16]));
    fs::write(
        &receipt,
        json!({"v":2,"host":"console","config":{
        "path":manifest,"before":null,"after":before
    },"created":[]})
        .to_string(),
    )
    .unwrap();

    let refusal = rows(fixture.sync(&["--json"]));
    assert_eq!(refusal[0]["code"], "arev-setup-receipt");
    assert!(
        refusal[0]["reason"]
            .as_str()
            .unwrap()
            .contains("arev setup console --undo")
    );
    assert!(success(fixture.sync(&[])).contains("arev setup console --undo"));
    assert!(!fixture.sync(&["--apply"]).status.success());
    assert_eq!(fs::read_to_string(&manifest).unwrap(), before);
    assert!(receipt.is_file());

    fs::remove_file(receipt).unwrap();
    assert_eq!(rows(fixture.sync(&["--json"]))[0]["change"], "replace");
    assert_eq!(fs::read_to_string(&manifest).unwrap(), before);
    success(fixture.sync(&["--apply"]));
    assert_ne!(fs::read_to_string(&manifest).unwrap(), before);
    success(fixture.sync(&["--undo"]));
    assert_eq!(fs::read_to_string(manifest).unwrap(), before);
}
