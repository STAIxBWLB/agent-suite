use super::*;

pub(super) fn fixture_catalog() -> crate::catalog::Catalog {
    crate::catalog::Catalog::parse(
        r#"version = 1
[[tools]]
id = "fixture"
kind = "release"
source = "example/fixture"
binaries = ["fixture"]
"#,
    )
    .unwrap()
}

#[test]
fn staged_manifest_errors_name_tool_version_binary_and_field() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let catalog = fixture_catalog();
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
    let catalog = fixture_catalog();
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

#[test]
fn existing_directories_lose_only_other_write_bits_before_staging() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let catalog = fixture_catalog();
    let tool = catalog.get("fixture").unwrap();
    let packages = store.home().join("pkgs");
    let package = store.package_dir(&tool.id);
    drop(store.lock().unwrap());
    fs::create_dir_all(&package).unwrap();
    fs::set_permissions(&packages, fs::Permissions::from_mode(0o1777)).unwrap();
    fs::set_permissions(&package, fs::Permissions::from_mode(0o772)).unwrap();
    let error = store.install_staged(tool, &Version::new(1, 0, 0), |_| {
        assert_eq!(fs::symlink_metadata(&packages)?.mode() & 0o7777, 0o1755);
        assert_eq!(fs::symlink_metadata(&package)?.mode() & 0o7777, 0o750);
        Err("download failed".into())
    });
    assert_eq!(error.err().unwrap().to_string(), "download failed");
    assert_eq!(fs::read_dir(package).unwrap().count(), 0);
}

#[test]
fn a_staged_link_never_changes_an_outside_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let catalog = fixture_catalog();
    let tool = catalog.get("fixture").unwrap();
    let version = Version::new(1, 0, 0);
    let outside = dir.path().join("outside");
    fs::write(&outside, "keep").unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o666)).unwrap();
    for hard in [false, true] {
        let result = store.install_staged(tool, &version, |root| {
            let link = root.join("link");
            if hard {
                fs::hard_link(&outside, link)?;
            } else {
                std::os::unix::fs::symlink(&outside, link)?;
            }
            let binary = root.join("fixture");
            fs::write(&binary, "#!/bin/sh\nexit 0\n")?;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
            Ok(StagedPackage {
                binaries: BTreeMap::from([("fixture".into(), PathBuf::from("fixture"))]),
                ..StagedPackage::default()
            })
        });
        assert_eq!(
            fs::symlink_metadata(&outside).unwrap().mode() & 0o777,
            0o666
        );
        let error = result
            .err()
            .expect("installed a link to an outside file")
            .to_string();
        if hard {
            assert!(
                error.contains("/link") && error.contains("independent copy"),
                "{error}"
            );
        }
        assert!(!store.version_dir(&tool.id, &version).exists());
    }
}

#[test]
fn reuse_preserves_the_modes_recorded_by_an_older_install() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let catalog = fixture_catalog();
    let tool = catalog.get("fixture").unwrap();
    let version = Version::new(1, 0, 0);
    let root = store.version_dir(&tool.id, &version);
    let bin = root.join("bin");
    let executable = bin.join("fixture");
    drop(store.lock().unwrap());
    fs::create_dir_all(&bin).unwrap();
    fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
    for path in [&bin, &executable] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o775)).unwrap();
    }
    let receipt = serde_json::to_vec(&serde_json::json!({
        "version": version, "source": tool.source, "installed_at": 1,
        "resolved_versions": {}, "binaries": {"fixture":"bin/fixture"},
        "tree_sha256": tree_digest(&root).unwrap()
    }))
    .unwrap();
    fs::write(root.join(RECEIPT), &receipt).unwrap();
    let reused = store
        .install_staged(tool, &version, |_| panic!("download on reuse"))
        .unwrap();
    verify_tree(&root, &reused).unwrap();
    assert_eq!(fs::read(root.join(RECEIPT)).unwrap(), receipt);
    for path in [&bin, &executable] {
        assert_eq!(fs::symlink_metadata(path).unwrap().mode() & 0o777, 0o775);
    }
}
