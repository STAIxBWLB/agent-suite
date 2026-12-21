use super::*;

#[test]
fn staged_store_matches_layout_v1() {
    use std::os::unix::fs::MetadataExt;

    let contract = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contracts/store-layout-v1");
    let schema = serde_json::from_slice(&fs::read(contract.join("schema.json")).unwrap()).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    let registry = Registry::new();
    let compiled = Catalog::parse(COMPILED_CATALOG).unwrap();
    let mut npm = Catalog::parse(COMPILED_CATALOG).unwrap();
    npm.tools[0].compiled = None;
    let version = Version::parse(VERSION).unwrap();
    let assets = compiled_assets(&[("fixture-v1/fixture", RUNS, 0o755)], None);

    for (variant, catalog) in [("npm", npm), ("compiled", compiled)] {
        let fixture = contract.join("fixtures").join(variant);
        let tool = catalog.get("fixture").unwrap();
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store"));
        let receipt = store
            .install_staged(tool, &version, |root| {
                stage_with(
                    root,
                    tool,
                    &version,
                    &registry.url,
                    Some(TARGET),
                    serve_assets(&assets),
                )
            })
            .unwrap();
        let metadata = fs::symlink_metadata(store.home()).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.uid(), crate::process::invoking_uid());
        assert_eq!(metadata.mode() & 0o777, 0o700);
        crate::activate::provision_launcher(
            &store.home().join("bin"),
            &fixture.join("bin/.asuite-launcher"),
        )
        .unwrap();
        assert_eq!(
            fs::read_link(store.home().join("bin/asuite")).unwrap(),
            Path::new(".asuite-launcher")
        );
        assert_eq!(
            fs::metadata(store.home().join("bin/.asuite-launcher"))
                .unwrap()
                .mode()
                & 0o777,
            0o755
        );

        let relative = Path::new("pkgs/fixture/1.0.0");
        let root = store.home().join(relative);
        let fixture_root = fixture.join(relative);
        assert_eq!(store.version_dir(&tool.id, &version), root);
        verify_tree(&root, &receipt).unwrap();
        assert_eq!(receipt.registry.as_deref(), Some(registry.url.as_str()));
        assert!(receipt.installed_at > 0);
        assert_eq!(
            receipt.lockfile_sha256.as_deref(),
            Some(file_digest(&root.join("bun.lock")).unwrap().as_str())
        );
        if variant == "compiled" {
            let archive = &assets[&format!("fixture-v{VERSION}-{TARGET}.tar.gz")];
            assert_eq!(
                receipt.compiled_sha256,
                Some(format!("{:x}", Sha256::digest(archive)))
            );
        }

        let mut actual: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join(".suite.json")).unwrap()).unwrap();
        let expected: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture_root.join(".suite.json")).unwrap()).unwrap();
        validator.validate(&actual).expect("staged receipt schema");
        validator
            .validate(&expected)
            .expect("fixture receipt schema");
        // The ephemeral endpoint, time and digests were checked above. Substitute
        // the fixture values so field presence and every stable value still match.
        let dynamic = [
            "registry",
            "installed_at",
            "lockfile_sha256",
            "tree_sha256",
            "compiled_sha256",
        ];
        for key in dynamic {
            if let Some(value) = actual.get_mut(key) {
                *value = expected[key].clone();
            }
        }
        assert_eq!(actual, expected, "{variant} receipt");
        assert_layout_tree(&root, &fixture_root);
    }
}

fn assert_layout_tree(actual: &Path, fixture: &Path) {
    let entries = |dir: &Path| {
        let mut names = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != ".suite.json" && name != "bun.lock")
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let names = entries(fixture);
    assert_eq!(entries(actual), names, "layout at {}", fixture.display());
    for name in names {
        let actual = actual.join(&name);
        let fixture = fixture.join(&name);
        let kind = fs::symlink_metadata(&fixture).unwrap().file_type();
        assert_eq!(fs::symlink_metadata(&actual).unwrap().file_type(), kind);
        if kind.is_dir() {
            assert_layout_tree(&actual, &fixture);
        } else if kind.is_symlink() {
            assert_eq!(
                fs::read_link(&actual).unwrap(),
                fs::read_link(&fixture).unwrap()
            );
        } else if name == "package.json" {
            let json = |path| {
                serde_json::from_slice::<serde_json::Value>(&fs::read(path).unwrap()).unwrap()
            };
            assert_eq!(json(&actual), json(&fixture), "{}", fixture.display());
        } else {
            assert_eq!(
                fs::read(&actual).unwrap(),
                fs::read(&fixture).unwrap(),
                "{}",
                fixture.display()
            );
        }
    }
}
