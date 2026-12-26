use super::*;
#[test]
fn staged_manifest_errors_name_tool_version_binary_and_field() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let catalog = crate::catalog::Catalog::parse(
        r#"version = 1
[[tools]]
id = "fixture"
kind = "release"
source = "example/fixture"
binaries = ["fixture"]
"#,
    )
    .unwrap();
    let tool = catalog.get("fixture").unwrap();
    let version = Version::new(2, 4, 1);

    for (skills, cause) in [
        (
            r#"[{"name":"x","version":"1.0.0"}]"#,
            "skills: expected a path string or {name, path}",
        ),
        (
            r#"["../outside"]"#,
            "skills: expected a relative package path",
        ),
    ] {
        let error = store.install_staged(tool, &version, |root| {
            let binary = root.join("fixture");
            fs::write(
                &binary,
                format!("#!/bin/sh\nprintf '%s' '{{\"version\":\"2.4.1\",\"skills\":{skills}}}'\n"),
            )?;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
            Ok(StagedPackage {
                binaries: BTreeMap::from([("fixture".into(), PathBuf::from("fixture"))]),
                ..StagedPackage::default()
            })
        });
        let Err(error) = error else {
            panic!("invalid manifest installed");
        };
        let error = error.to_string();
        for expected in [
            "fixture 2.4.1: manifest --json",
            "/fixture",
            cause,
            "contracts/tool-manifest-v1.schema.json",
            "Report this to the tool maintainers",
            "install the other tools by naming them",
        ] {
            assert!(error.contains(expected), "{expected}: {error}");
        }
        assert!(!store.version_dir(&tool.id, &version).exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn manifest_probe_waits_for_a_busy_binary() {
    use std::{io::Write, time::Duration};
    let root = tempfile::tempdir().unwrap();
    let binary = root.path().join("tool");
    let mut writer = File::create(&binary).unwrap();
    writer
        .write_all(b"#!/bin/sh\necho '{\"version\":\"1.0.0\"}'\n")
        .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    // Linux refuses to exec a file open for writing (ETXTBSY) until it closes.
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(writer);
    });
    let manifest = read_manifest(
        root.path(),
        Some(Path::new("tool")),
        "tool",
        &Version::new(1, 0, 0),
    )
    .unwrap();
    release.join().unwrap();
    assert_eq!(manifest.unwrap().version, Version::new(1, 0, 0));
}

/// A receipt written before `compiled_sha256` existed has no such key,
/// and still reads and verifies; a compiled receipt round-trips the key.
#[test]
fn receipts_read_with_and_without_compiled_sha256() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let catalog = crate::catalog::Catalog::parse(
        "version = 1\n[[tools]]\nid = \"fixture\"\nkind = \"release\"\nsource = \"example/fixture\"\nbinaries = [\"fixture\"]\n",
    )
    .unwrap();
    let tool = catalog.get("fixture").unwrap();
    for (version, binary, compiled) in [
        (Version::new(1, 0, 0), "fixture", None),
        (
            Version::new(2, 0, 0),
            "compiled/fixture-v2/fixture",
            Some("ab".repeat(32)),
        ),
    ] {
        store
            .install_staged(tool, &version, |root| {
                let path = root.join(binary);
                fs::create_dir_all(path.parent().unwrap())?;
                fs::write(&path, "#!/bin/sh\nexit 0\n")?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
                Ok(StagedPackage {
                    binaries: BTreeMap::from([("fixture".into(), PathBuf::from(binary))]),
                    compiled_sha256: compiled.clone(),
                    ..StagedPackage::default()
                })
            })
            .unwrap();
        let root = store.version_dir(&tool.id, &version);
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join(RECEIPT)).unwrap()).unwrap();
        assert_eq!(json.get("compiled_sha256").is_some(), compiled.is_some());
        let receipt = store.read_receipt(&tool.id, &version).unwrap();
        assert_eq!(receipt.compiled_sha256, compiled);
        assert_eq!(receipt.binaries["fixture"], PathBuf::from(binary));
        verify_tree(&root, &receipt).unwrap();
    }
}

/// As under umask 0002, or from an archive that was made under it.
#[test]
fn an_installed_package_is_not_writable_by_others() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().join("store"));
    let catalog = crate::catalog::Catalog::parse(
        r#"version = 1
[[tools]]
id = "fixture"
kind = "release"
source = "example/fixture"
binaries = ["fixture"]
"#,
    )
    .unwrap();
    let tool = catalog.get("fixture").unwrap();
    let version = Version::new(1, 0, 0);
    let loose = |path: &Path| fs::set_permissions(path, fs::Permissions::from_mode(0o775));
    drop(store.lock().unwrap());
    let package = store.package_dir(&tool.id);
    fs::create_dir_all(&package).unwrap();
    loose(package.parent().unwrap()).unwrap();
    loose(&package).unwrap();
    store
        .install_staged(tool, &version, |root| {
            fs::create_dir(root.join("console"))?;
            let module = root.join("console/plugin.ts");
            fs::write(&module, "")?;
            loose(&module)?;
            loose(&root.join("console"))?;
            let mut staged = StagedPackage::default();
            for name in &tool.binaries {
                fs::write(root.join(name), "#!/bin/sh\n")?;
                loose(&root.join(name))?;
                staged.binaries.insert(name.clone(), name.into());
            }
            Ok(staged)
        })
        .unwrap();
    let module = store
        .version_dir(&tool.id, &version)
        .join("console/plugin.ts");
    for path in module.ancestors().take(5) {
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o022, 0, "{}", path.display());
    }
}
