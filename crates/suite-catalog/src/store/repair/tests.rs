use super::*;
use crate::store::tests::fixture_catalog;
use serde_json::{Value, json};

fn loose(store: &Store, version: &str) -> PathBuf {
    let root = store.package_dir("fixture").join(version);
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("fixture"), "installed").unwrap();
    symlink("bin/fixture", root.join("link")).unwrap();
    fs::write(root.join(RECEIPT), "").unwrap();
    symlink(RECEIPT, root.join("receipt-link")).unwrap();
    for path in [&bin, &bin.join("fixture")] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o775)).unwrap();
    }
    let receipt = json!({
        "version": version, "source": "example/fixture", "installed_at": 123,
        "resolved_versions": {}, "binaries": {"fixture": "link"},
        "tree_sha256": tree_digest(&root).unwrap(), "future_field": [1,2]
    });
    fs::write(root.join(RECEIPT), receipt.to_string()).unwrap();
    root
}

fn idle(_: &Store, _: &[VersionRoot]) -> Result<Inspection> {
    Ok(Inspection {
        live: vec![],
        denied_pids: vec![],
    })
}

#[test]
fn repair_exchanges_only_the_loose_tree_and_preserves_receipt_fields_and_links() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path().join("suite"));
    let catalog = fixture_catalog();
    let tool = catalog.get("fixture").unwrap();
    let lock = store.lock().unwrap();
    let root = loose(&store, "1.0.0");
    let read =
        || -> Value { serde_json::from_slice(&fs::read(root.join(RECEIPT)).unwrap()).unwrap() };
    let mut before = read();
    let old = root.metadata().unwrap().ino();
    let results = lock.repair_with(tool, idle, exchange).unwrap().versions;
    assert_eq!(results[0].state, "repaired", "{results:?}");
    let new = root.metadata().unwrap().ino();
    assert_ne!(new, old);
    assert_eq!(
        fs::read_link(root.join("link")).unwrap(),
        Path::new("bin/fixture")
    );
    assert_eq!(fs::read(root.join("link")).unwrap(), b"installed");
    assert_eq!(
        fs::read_link(root.join("receipt-link")).unwrap(),
        Path::new(RECEIPT)
    );
    assert_eq!(first_loose_path(&root).unwrap(), None);
    for path in [root.join("bin"), root.join("bin/fixture")] {
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o755);
    }
    let digest = tree_digest(&root).unwrap();
    assert_ne!(before["tree_sha256"], digest);
    before["tree_sha256"] = json!(digest);
    assert_eq!(read(), before);
    let results = lock
        .repair_with(tool, |_, _| panic!("nothing to inspect"), exchange)
        .unwrap()
        .versions;
    assert_eq!(results[0].state, "unchanged");
    assert_eq!(root.metadata().unwrap().ino(), new);
    assert_eq!(read(), before);
}

#[test]
fn repair_refuses_the_batch_on_inspection_failure_and_never_falls_back() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path().join("suite"));
    let catalog = fixture_catalog();
    let tool = catalog.get("fixture").unwrap();
    let lock = store.lock().unwrap();
    let package = store.package_dir("fixture");
    for (pointer, version) in [("current", "2.0.0"), ("previous", "1.0.0")] {
        loose(&store, version);
        symlink(version, package.join(pointer)).unwrap();
    }
    // Includes receipts, both links and modes of both version directories.
    let snapshot = || tree_digest(&package).unwrap();
    let original = snapshot();
    for expected in ["listing failed", "exchange failed"] {
        let results = lock
            .repair_with(
                tool,
                |_, roots| {
                    assert_eq!(roots.len(), 2);
                    if expected == "listing failed" {
                        Err("listing failed".into())
                    } else {
                        idle(&store, roots)
                    }
                },
                |_, _| {
                    assert_eq!(expected, "exchange failed");
                    Err(io::Error::other("exchange failed"))
                },
            )
            .unwrap();
        assert_eq!(results.versions.len(), 2);
        for row in results.versions {
            assert_eq!(row.state, "refused");
            assert!(row.reason.unwrap().contains(expected));
        }
        assert_eq!(snapshot(), original);
    }
}

#[test]
fn repair_reports_denied_pids_without_blocking_the_exchange() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path().join("suite"));
    let catalog = fixture_catalog();
    let lock = store.lock().unwrap();
    let root = loose(&store, "1.0.0");
    let result = lock
        .repair_with(
            catalog.get("fixture").unwrap(),
            |_, _| {
                Ok(Inspection {
                    live: vec![],
                    denied_pids: vec![12345, 12346],
                })
            },
            exchange,
        )
        .unwrap();
    assert_eq!(first_loose_path(&root).unwrap(), None);
    assert!(result.versions[0].reason.is_none());
    assert_eq!(
        json!(result),
        json!({
            "permission_denied_pids": [12345, 12346],
            "versions": [{"version": "1.0.0", "state": "repaired"}]
        })
    );
}

#[test]
fn repair_skips_a_live_and_a_corrupt_version_but_repairs_the_other() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path().join("suite"));
    let catalog = fixture_catalog();
    let tool = catalog.get("fixture").unwrap();
    let lock = store.lock().unwrap();
    let first = loose(&store, "1.0.0");
    let second = loose(&store, "2.0.0");
    fs::write(second.join("bin/fixture"), "changed").unwrap();
    let third = loose(&store, "3.0.0");
    let before = [&first, &second].map(|path| {
        (
            tree_digest(path).unwrap(),
            fs::read(path.join(RECEIPT)).unwrap(),
        )
    });
    let _lease = process::lease(&lock, "fixture", &Version::new(1, 0, 0)).unwrap();
    let results = lock
        .repair_with(
            tool,
            |store, roots| {
                assert_eq!(roots.len(), 2);
                Ok(Inspection {
                    live: process::leases(store)?,
                    denied_pids: vec![12345],
                })
            },
            exchange,
        )
        .unwrap();
    assert_eq!(results.permission_denied_pids, [12345]);
    let results = results.versions;
    assert_eq!(
        results.iter().map(|r| r.state).collect::<Vec<_>>(),
        ["refused", "refused", "repaired"]
    );
    assert!(
        results[0]
            .reason
            .as_ref()
            .unwrap()
            .contains(&std::process::id().to_string())
    );
    assert!(
        results[1]
            .reason
            .as_ref()
            .unwrap()
            .contains("SHA-256 mismatch")
    );
    assert_eq!(
        [&first, &second].map(|path| (
            tree_digest(path).unwrap(),
            fs::read(path.join(RECEIPT)).unwrap()
        )),
        before
    );
    assert_eq!(first_loose_path(&third).unwrap(), None);
}
