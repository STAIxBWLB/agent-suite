use super::*;
use suite_catalog::store::file_digest;

#[path = "offline_release/lifecycle.rs"]
pub(super) mod lifecycle;
mod private_installs;

const TOOLS: [&str; 4] = ["ajob", "achan", "atask", "abot"];

fn fixture(id: &str) -> Fixture {
    let f = Fixture::new(&format!(
        r#"version = 1
[[tools]]
id = "{id}"
kind = "release"
source = "example/{id}"
pin = "1.0.0"
binaries = ["{id}"]
"#
    ));
    // Serve only local fixture files. Target selection is tested in suite-catalog.
    fs::write(
        f.home.parent().unwrap().join("registry-bin/curl"),
        r#"#!/bin/sh
set -eu
while [ "$1" != --output ]; do shift; done
for url do :; done
name=${url##*/}
case "$name" in
  latest)
    version=$(cat "$HOME/latest") || exit 22
    printf '200\n%s/tag/v%s\n' "${url%/latest}" "$version"
    ;;
  *.tar.gz) cp "$HOME/archive" "$2" ;;
  *.sha256)
    digest=$(cat "$HOME/digest") || exit 22
    printf '%s  %s.tar.gz\n' "$digest" "${name%.sha256}" > "$2"
    ;;
  *) exit 22 ;;
esac
"#,
    )
    .unwrap();
    f
}

fn archive(f: &Fixture, binary: &str, manifest: Value) -> String {
    archive_with_assets(f, binary, manifest, &[])
}

fn archive_with_assets(f: &Fixture, binary: &str, manifest: Value, assets: &[&str]) -> String {
    let path = f.home.join(binary);
    fs::write(
        &path,
        format!(
            r#"#!/bin/sh
case "$*" in
  "manifest --json") echo '{manifest}' ;;
  --version) echo '{}' ;;
  mcp)
    server="${{0%/*}}/server.py"
    [ -f "$server" ] || exit 1
    exec python3 -I -u "$server" '{manifest}' ;;
  *) exit 1 ;;
esac
"#,
            manifest["version"].as_str().unwrap()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        f.command("tar")
            .current_dir(&f.home)
            .env("COPYFILE_DISABLE", "1")
            .args(["-czf", "archive", binary])
            .args(assets)
            .status()
            .unwrap()
            .success()
    );
    let digest = file_digest(&f.home.join("archive")).unwrap();
    fs::write(f.home.join("digest"), &digest).unwrap();
    digest
}

fn assert_active(f: &Fixture, id: &str) {
    assert_eq!(
        pointer(&f.store, id, "current").unwrap(),
        Some(Version::new(1, 0, 0))
    );
    let out = f
        .command(f.store.home().join("bin").join(id))
        .arg("--version")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{id}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"1.0.0\n");
}

#[test]
fn offline_release_install() {
    for id in TOOLS {
        let f = fixture(id);
        let digest = archive(
            &f,
            id,
            json!({"version":"1.0.0","name":id,"mcp":{"server":id}}),
        );
        f.checked(&["install", id, "--version", "1.0.0", "--json"]);
        let receipt = f.store.read_receipt(id, &Version::new(1, 0, 0)).unwrap();
        assert_eq!(receipt.archive_sha256, Some(digest));
        assert_eq!(receipt.manifest.unwrap().mcp.unwrap().server, id);
        assert_active(&f, id);
    }
}

#[test]
fn offline_release_refusals() {
    for id in TOOLS {
        let f = fixture(id);
        archive(&f, id, json!({"version":"1.0.0"}));
        f.checked(&["install", id, "--version", "1.0.0", "--json"]);
        let host = f.home.join(".claude.json");
        let before = json!({"mcpServers": {
            (id): {"command":f.store.home().join("bin").join(id),"args":["mcp"]},
            "foreign":{"command":"other"}
        }})
        .to_string();
        fs::write(&host, &before).unwrap();
        let refuse = |reason: &str| {
            let out = f.run(&["install", id, "--version", "2.0.0", "--json"]);
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && error.contains(reason),
                "{id}: expected {reason}, got {error}"
            );
            assert!(!f.store.version_dir(id, &Version::new(2, 0, 0)).exists());
            assert_active(&f, id);
            assert_eq!(fs::read_to_string(&host).unwrap(), before);
        };
        fs::remove_file(f.home.join("archive")).unwrap();
        refuse("download ");
        archive(&f, id, json!({"version":"2.0.0"}));
        fs::remove_file(f.home.join("digest")).unwrap();
        refuse("download ");
        archive(&f, "other", json!({"version":"2.0.0"}));
        refuse(&format!("archive has no binary {id}"));
        archive(&f, id, json!({"version":"2.0.0"}));
        fs::write(f.home.join("digest"), "0".repeat(64)).unwrap();
        refuse("archive SHA-256 mismatch");
        archive(&f, id, json!({"version":"2.0.0","mcp":{"server":[id]}}));
        refuse("contracts/tool-manifest-v1.schema.json");
    }
}
