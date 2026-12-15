use semver::Version;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};
use suite_catalog::{
    catalog::Catalog,
    store::{RECEIPT, StagedPackage, Store, file_digest},
};

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Value> {
    let mut entries = BTreeMap::new();
    let mut paths = vec![root.to_owned()];
    while let Some(path) = paths.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            paths.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
        let content = meta.is_file().then(|| file_digest(&path).unwrap());
        let target = meta.is_symlink().then(|| fs::read_link(&path).unwrap());
        entries.insert(
            path,
            json!([meta.ino(), meta.mode(), meta.nlink(), content, target]),
        );
    }
    entries
}

fn gc(root: &Path, args: &[&str]) -> Output {
    let before = snapshot(root);
    let output = Command::new(env!("CARGO_BIN_EXE_asuite"))
        .env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("AGENTHUB_HOME", root.join("hub"))
        .env("AGENT_SUITE_HOME", root.join("suite"))
        .env("TMPDIR", root.join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .arg("gc")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(snapshot(root), before, "gc {args:?} changed the fixture");
    output
}

fn preview(root: &Path, args: &[&str]) -> String {
    let output = gc(root, args);
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn install(store: &Store) {
    let catalog = Catalog::parse(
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
    for major in 1..=5 {
        store
            .install_staged(tool, &Version::new(major, 0, 0), |dir| {
                let bin = dir.join("fixture");
                fs::write(&bin, "#!/bin/sh\nexit 0\n")?;
                fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;
                Ok(StagedPackage {
                    binaries: [("fixture".into(), "fixture".into())].into(),
                    ..StagedPackage::default()
                })
            })
            .unwrap();
    }
}

fn installed_bytes(dir: &Path) -> u64 {
    fs::metadata(dir.join(RECEIPT)).unwrap().len()
        + fs::metadata(dir.join("fixture")).unwrap().len()
}

#[test]
fn empty_preview_and_hub_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().canonicalize().unwrap();
    fs::create_dir(root.join("hub")).unwrap();
    fs::create_dir(root.join("tmp")).unwrap();
    let args = ["--dry-run", "--estimate-size", "--json"];
    let report: Value = serde_json::from_str(&preview(root, &args)).unwrap();
    assert_eq!(
        report["size_estimate"],
        json!({"logical_bytes":0,"candidates":[]})
    );
    assert!(!root.join("suite").exists());

    fs::create_dir_all(root.join("suite/pkgs")).unwrap();
    symlink(root.join("suite/pkgs"), root.join("hub/releases")).unwrap();
    let failed = gc(root, &args);
    assert!(!failed.status.success() && failed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("overlaps the hub release directory"));
}

#[test]
fn gc_size_estimate() {
    let temp = tempfile::tempdir().unwrap();
    let root = &temp.path().canonicalize().unwrap();
    fs::create_dir(root.join("hub")).unwrap();
    fs::create_dir(root.join("tmp")).unwrap();
    let store = Store::new(root.join("suite"));
    install(&store);
    let pkg = store.package_dir("fixture");
    symlink("5.0.0", pkg.join("current")).unwrap();
    symlink("4.0.0", pkg.join("previous")).unwrap();
    let leases = store.home().join("leases/fixture/3.0.0");
    fs::create_dir_all(&leases).unwrap();
    let pid = std::process::id();
    let lease = File::create(leases.join(pid.to_string())).unwrap();
    lease.lock().unwrap();

    let one = pkg.join("1.0.0");
    let two = pkg.join("2.0.0");
    fs::create_dir(one.join("nested")).unwrap();
    let sparse = one.join("nested/sparse");
    File::create(&sparse).unwrap().set_len(65536).unwrap();
    fs::hard_link(&sparse, one.join("alias")).unwrap();
    fs::hard_link(&sparse, two.join("shared")).unwrap();
    fs::write(pkg.join("5.0.0/kept"), "kept").unwrap();
    fs::hard_link(pkg.join("5.0.0/kept"), two.join("linked-to-kept")).unwrap();
    fs::write(root.join("outside"), "outside").unwrap();
    symlink(root.join("outside"), one.join("file-link")).unwrap();
    symlink(pkg.join("4.0.0"), two.join("dir-link")).unwrap();
    symlink("..", one.join("nested/loop")).unwrap();
    symlink("missing", two.join("dangling")).unwrap();

    let refused = gc(root, &["--estimate-size"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--dry-run"));

    let mut plain: Value = serde_json::from_str(&preview(root, &["--dry-run", "--json"])).unwrap();
    assert_eq!(plain.as_object().unwrap().len(), 6);
    assert_eq!(plain["dry_run"], true);
    assert_eq!(
        plain["inspected_uid"],
        suite_catalog::process::invoking_uid()
    );
    assert_eq!(plain["removed"], json!([]));
    assert_eq!(
        plain["would_remove"],
        json!([
            {"id":"fixture","version":"1.0.0"}, {"id":"fixture","version":"2.0.0"}
        ])
    );
    assert_eq!(
        plain["kept"],
        json!([
            {"id":"fixture","version":"3.0.0","current":false,"previous":false,"pids":[pid]},
            {"id":"fixture","version":"4.0.0","current":false,"previous":true,"pids":[]},
            {"id":"fixture","version":"5.0.0","current":true,"previous":false,"pids":[]}
        ])
    );
    let mut measured: Value =
        serde_json::from_str(&preview(root, &["--dry-run", "--estimate-size", "--json"])).unwrap();
    let estimate = measured
        .as_object_mut()
        .unwrap()
        .remove("size_estimate")
        .unwrap();
    // Unrelated processes may start or exit between the two inspections.
    for report in [&mut plain, &mut measured] {
        assert!(report["permission_denied_pids"].take().is_array());
    }
    assert_eq!(measured, plain);
    let bytes_one = installed_bytes(&one) + 65536;
    let bytes_two = installed_bytes(&two) + 65536 + 4;
    let total = bytes_one + bytes_two - 65536;
    assert_eq!(
        estimate,
        json!({
            "logical_bytes":total,
            "candidates":[
                {"id":"fixture","version":"1.0.0","logical_bytes":bytes_one},
                {"id":"fixture","version":"2.0.0","logical_bytes":bytes_two}
            ]
        })
    );

    let plain = preview(root, &["--dry-run"]);
    assert!(plain.contains("Would remove") && plain.contains("Kept"));
    assert!(!plain.contains("logical") && !plain.contains("bytes"));
    let text = preview(root, &["--dry-run", "--estimate-size"]);
    assert!(text.contains(&plain[plain.find("Would remove").unwrap()..]));
    assert!(text.contains("Estimated logical size"));
    assert!(text.contains(&format!("{total} bytes")));
    assert!(text.contains("Reclaimable disk space is unknown"));

    fs::write(leases.join("invalid"), "").unwrap();
    let failed = gc(root, &["--dry-run", "--estimate-size", "--json"]);
    assert!(!failed.status.success() && failed.stdout.is_empty());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("process inspection failed"));
}
