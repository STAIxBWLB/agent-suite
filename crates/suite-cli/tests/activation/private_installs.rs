//! The installed tree must be safe for the console even under a shared umask.
use super::{Fixture, Value, Version, archive_with_assets, fixture, home_snapshot, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::Output,
};
use suite_catalog::store::{RECEIPT, verify_tree};

fn install(f: &Fixture, tool: &str, mask: &str) -> Output {
    // Only the child changes its mask. Cargo runs these tests concurrently.
    f.command("/bin/sh")
        .args(["-c", "umask \"$1\"; shift; exec \"$@\"", "install", mask])
        .args([
            env!("CARGO_BIN_EXE_asuite"),
            "install",
            tool,
            "--version",
            "1.0.0",
            "--json",
        ])
        .output()
        .unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

fn assert_install(f: &Fixture, tool: &str, panel: &str, mask: &str) {
    let hub = f._temp.path().canonicalize().unwrap().join("hub/console");
    fs::create_dir_all(&hub).unwrap();
    let out = install(f, tool, mask);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let version = Version::new(1, 0, 0);
    let root = f.store.version_dir(tool, &version);
    let tree = home_snapshot(&root);
    let loose: Vec<_> = tree
        .iter()
        .filter(|(file, (bits, _))| bits & 0o022 != 0 && !root.join(file).is_symlink())
        .map(|(file, (bits, _))| format!("{} {:o}", file.display(), bits & 0o777))
        .collect();
    assert!(loose.is_empty(), "{loose:?}");
    assert_eq!(mode(&root.join(RECEIPT)), 0o644);
    for dir in root.ancestors().take(3) {
        assert_eq!(mode(dir), 0o700, "{}", dir.display());
    }
    let receipt = f.store.read_receipt(tool, &version).unwrap();
    verify_tree(&root, &receipt).unwrap();
    let binary = root.join(&receipt.binaries[tool]);
    assert_ne!(fs::metadata(binary).unwrap().mode() & 0o111, 0);
    assert!(install(f, tool, mask).status.success());
    assert_eq!(home_snapshot(&root), tree);

    f.checked(&[
        "sync", "--hosts", "console", "--tools", tool, "--apply", "--json",
    ]);
    let bytes = fs::read(hub.join("plugins").join(format!("{tool}.json"))).unwrap();
    let registered: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(registered["module"], json!(root.join(panel)));
}

fn npm() -> Fixture {
    let f = fixture("addon");
    f.set_catalog(
        r#"version = 1
[[tools]]
id = "addon"
kind = "npm"
source = "@example/addon"
binaries = ["addon"]
console_plugin = {path = "panel.js", api = 1}
"#,
    );
    fs::write(
        f.home.parent().unwrap().join("registry-bin/bun"),
        r#"#!/bin/sh
set -eu
touch "$HOME/bun-called"
if [ "$1" = --version ]; then echo 1.5.0; exit 0; fi
[ "$1" = install ]
pkg=node_modules/@example/addon
mkdir -p "$pkg" node_modules/.bin
echo '{"version":"1.0.0"}' > "$pkg/package.json"
echo '// fixture' > "$pkg/panel.js"
printf '#!/bin/sh\nexit 0\n' > "$pkg/addon"
chmod 775 "$pkg/addon"
ln -s ../@example/addon/addon node_modules/.bin/addon
echo fixture > bun.lock
"#,
    )
    .unwrap();
    f
}

#[test]
fn npm_tree_and_bin_link_under_a_shared_umask() {
    let f = npm();
    assert_install(&f, "addon", "node_modules/@example/addon/panel.js", "0002");
    let root = f.store.package_dir("addon").join("1.0.0");
    assert!(root.join("node_modules/.bin/addon").is_symlink());
    assert_eq!(mode(&root.join("node_modules/@example/addon/addon")), 0o755);
}

#[test]
fn compiled_tree_and_receipt_under_a_private_umask() {
    let f = npm();
    let catalog = fs::read_to_string(f.store.home().join("catalog.toml")).unwrap();
    f.set_catalog(&format!(
        "{catalog}\n[tools.compiled]\nsource = \"example/addon\"\nbinaries = [\"addon\"]\n"
    ));
    fs::write(f.home.join("helper"), "fixture").unwrap();
    fs::set_permissions(f.home.join("helper"), fs::Permissions::from_mode(0o775)).unwrap();
    archive_with_assets(&f, "addon", json!({"version":"1.0.0"}), &["helper"]);
    assert_install(&f, "addon", "node_modules/@example/addon/panel.js", "0077");
    let root = f.store.package_dir("addon").join("1.0.0");
    assert_eq!(mode(&root.join("compiled/helper")), 0o755);
}

#[test]
fn release_archive_modes_and_panel_under_a_shared_umask() {
    let f = fixture("ajob");
    f.set_catalog(
        r#"version = 1
[[tools]]
id = "ajob"
kind = "release"
source = "STAIxBWLB/agent-jobs"
binaries = ["ajob"]
"#,
    );
    fs::create_dir(f.home.join("console")).unwrap();
    for (name, bits) in [("console/plugin.ts", 0o664), ("helper", 0o775)] {
        let path = f.home.join(name);
        fs::write(&path, "// fixture\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
    }
    let manifest = json!({"version":"1.0.0","consolePlugin":{"path":"console/plugin.ts","api":1}});
    archive_with_assets(&f, "ajob", manifest, &["console", "helper"]);
    assert_install(&f, "ajob", "console/plugin.ts", "0002");
    let root = f.store.package_dir("ajob").join("1.0.0");
    assert_eq!(mode(&root.join("console/plugin.ts")), 0o644);
    assert_eq!(mode(&root.join("helper")), 0o755);
}

#[test]
fn linked_packages_are_refused_before_download() {
    linked_directory("pkgs");
}

#[test]
fn a_linked_tool_is_refused_before_download() {
    linked_directory("pkgs/addon");
}

fn linked_directory(level: &str) {
    let f = npm();
    let target = f.home.join("outside");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o777)).unwrap();
    let link = f.store.home().join(level);
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(&target, &link).unwrap();
    let out = install(&f, "addon", "0002");
    assert!(!out.status.success(), "installed through {level}");
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(message.contains(link.to_str().unwrap()), "{message}");
    assert!(
        message.contains("real directory") && message.contains("AGENT_SUITE_HOME"),
        "{message}"
    );
    assert!(
        !f.home.join("bun-called").exists(),
        "fetched through {level}"
    );
    assert_eq!(mode(&target), 0o777);
    assert!(home_snapshot(&target).is_empty());
    assert_eq!(fs::read_link(link).unwrap(), target);
}
