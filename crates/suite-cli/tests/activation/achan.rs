use super::*;
use suite_catalog::store::file_digest;

fn fixture() -> Fixture {
    let f = Fixture::new("");
    fs::remove_file(f.store.home().join("catalog.toml")).unwrap();
    let stubs = f.home.parent().unwrap().join("registry-bin");
    fs::write(stubs.join("bun"), "#!/bin/sh\necho 1.0.0\n").unwrap();
    fs::write(
        stubs.join("curl"),
        r#"#!/bin/sh
set -eu
while [ "$1" != --output ]; do shift; done
dest=$2
for url do :; done
assets="$HOME/../assets"
case "$url" in
  https://github.com/STAIxBWLB/agent-channels/releases/latest)
    version=$(cat "$assets/latest") || exit 22
    printf '200\n%s/tag/v%s\n' "${url%/latest}" "$version" ;;
  https://github.com/*/releases/latest)
    printf '200\n%s/tag/v1.0.0\n' "${url%/latest}" ;;
  https://github.com/STAIxBWLB/agent-channels/releases/download/v*/achan-v*)
    version=$(cat "$assets/latest") || exit 22
    case "$url" in
      */v"$version"/achan-v"$version"-*.tar.gz) cp "$assets/archive" "$dest" ;;
      */v"$version"/achan-v"$version"-*.sha256)
        digest=$(cat "$assets/digest") || exit 22
        name=${url##*/}
        printf '%s  %s.tar.gz\n' "$digest" "${name%.sha256}" > "$dest" ;;
      *) exit 22 ;;
    esac ;;
  *) exit 22 ;;
esac
"#,
    )
    .unwrap();
    fs::write(
        f.home.join(".claude.json"),
        r#"{"mcpServers":{"foreign":{"command":"keep"}}}"#,
    )
    .unwrap();
    fs::create_dir(f.home.join(".codex")).unwrap();
    fs::write(f.home.join(".codex/config.toml"), "# keep\n").unwrap();
    fs::write(
        f.store.home().join("config.toml"),
        "# existing service config\n",
    )
    .unwrap();
    f
}

// 0.1.1 is synthetic. Both stand-ins reject the manifest probe like v0.1.0.
fn archive(f: &Fixture, version: &str, files: &[&str]) {
    let dir = f.home.parent().unwrap().join("assets");
    fs::create_dir_all(dir.join("extra")).unwrap();
    fs::write(dir.join("latest"), version).unwrap();
    fs::write(dir.join("LICENSE"), "fixture").unwrap();
    let binary = dir.join("achan");
    fs::write(
        &binary,
        format!(
            r#"#!/bin/sh
case "$*" in
  --version) echo 'achan {version}' ;;
  --help) echo 'achan Help' ;;
  hold) echo '{version}'; read -r line || exit 1; echo '{version}' ;;
  *) exit 2 ;;
esac
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    fs::copy(&binary, dir.join("extra/achan")).unwrap();
    assert!(
        f.command("tar")
            .current_dir(&dir)
            .env("COPYFILE_DISABLE", "1")
            .args(["-czf", "archive", "LICENSE"])
            .args(files)
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        dir.join("digest"),
        file_digest(&dir.join("archive")).unwrap(),
    )
    .unwrap();
}

#[test]
fn achan_bundled_preview() {
    let f = fixture();
    let before = home_snapshot(f._temp.path());
    let all = f.checked(&["install", "--all", "--dry-run", "--json"]);
    let selected = all["activate"].as_object().unwrap();
    assert!(selected.contains_key("asuite") && !selected.contains_key("achan"));
    assert_eq!(home_snapshot(f._temp.path()), before);
    let explicit = f.checked(&[
        "install",
        "achan",
        "--version",
        "0.1.0",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(explicit["activate"], json!({"achan":"0.1.0"}));
    assert_eq!(home_snapshot(f._temp.path()), before);
}

fn assert_version(f: &Fixture, bin: &Path, version: &str) {
    let out = f.command(bin).arg("--version").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, format!("achan {version}\n").as_bytes());
}

fn assert_binary_only(f: &Fixture, version: &str, previous: Option<&str>) {
    let receipt = f
        .store
        .read_receipt("achan", &version.parse().unwrap())
        .unwrap();
    assert_eq!(receipt.source, "STAIxBWLB/agent-channels");
    assert_eq!(receipt.binaries.len(), 1);
    assert_eq!(receipt.binaries["achan"], Path::new("achan"));
    assert!(receipt.manifest.is_none());
    let inventory = f.checked(&["list", "--local", "--json"]);
    let tool = inventory["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["id"] == "achan")
        .unwrap();
    assert_eq!(tool["current"], version);
    assert_eq!(tool["previous"], json!(previous));
    assert_eq!(
        fs::read_link(f.bin("achan")).unwrap(),
        f.store.home().join("bin/achan")
    );
    assert_version(f, &f.bin("achan"), version);
    assert_eq!(f.checked(&["blocks", "--json"]), json!([]));
    assert_eq!(
        f.checked(&[
            "sync",
            "--tools",
            "achan",
            "--hosts",
            "claude,codex,console",
            "--json"
        ]),
        json!([])
    );
    assert!(!f._temp.path().join("hub/console").exists());
    assert!(!f.store.home().join("receipts").exists());
    assert_eq!(
        fs::read_to_string(f.store.home().join("config.toml")).unwrap(),
        "# existing service config\n"
    );
}

#[test]
fn achan_binary_only_lifecycle() {
    let f = fixture();
    archive(&f, "0.1.0", &["achan"]);
    fs::create_dir_all(f.home.join(".local/bin")).unwrap();
    let before = home_snapshot(&f.home);
    let installed = f.checked(&["install", "achan", "--json"]);
    assert!(installed.get("registry_fallbacks").is_none());
    assert_binary_only(&f, "0.1.0", None);
    let hosts = home_snapshot(&f.home);
    let mut without_launcher = hosts.clone();
    without_launcher.remove(Path::new(".local/bin/achan"));
    assert_eq!(without_launcher, before);

    let mut old = Running(
        f.command(f.bin("achan"))
            .arg("hold")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(old.0.stdout.take().unwrap()).lines();
    assert_eq!(output.next().unwrap().unwrap(), "0.1.0");
    archive(&f, "0.1.1", &["achan"]);
    let updated = f.checked(&["update", "achan", "--json"]);
    assert!(
        updated["live_older"]
            .as_array()
            .unwrap()
            .contains(&json!({"id":"achan","version":"0.1.0","pid":old.0.id()})),
        "{updated}"
    );
    assert_binary_only(&f, "0.1.1", Some("0.1.0"));
    assert_eq!(home_snapshot(&f.home), hosts);
    writeln!(old.0.stdin.take().unwrap(), "done").unwrap();
    assert_eq!(output.next().unwrap().unwrap(), "0.1.0");
    assert!(old.0.wait().unwrap().success());

    f.checked(&["rollback", "achan", "--json"]);
    assert_binary_only(&f, "0.1.0", Some("0.1.1"));
    assert_eq!(home_snapshot(&f.home), hosts);
}

#[test]
fn achan_archive_refusals() {
    let f = fixture();
    archive(&f, "0.1.0", &["achan"]);
    f.checked(&["install", "achan", "--version", "0.1.0", "--json"]);
    let home = home_snapshot(&f.home);
    let active = home_snapshot(&f.store.package_dir("achan"));
    let links = home_snapshot(&f.store.home().join("bin"));
    let refuse = |reason: &str| {
        let out = f.run(&["install", "achan", "--version", "0.1.1", "--json"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains(reason), "{error}");
        assert_eq!(home_snapshot(&f.store.package_dir("achan")), active);
        assert!(home_snapshot(&f.store.home().join("bin")) == links);
        assert_eq!(home_snapshot(&f.home), home);
        assert_version(&f, &f.bin("achan"), "0.1.0");
    };
    archive(&f, "0.1.1", &["achan"]);
    fs::write(
        f.home.parent().unwrap().join("assets/digest"),
        "0".repeat(64),
    )
    .unwrap();
    refuse("archive SHA-256 mismatch");
    archive(&f, "0.1.1", &[]);
    refuse("archive has no binary achan");
    archive(&f, "0.1.1", &["achan", "extra/achan"]);
    refuse("archive contains duplicate binary achan");
}

#[test]
fn achan_foreign_link() {
    let f = fixture();
    archive(&f, "0.1.0", &["achan"]);
    let standalone = f.home.join("standalone");
    fs::write(&standalone, "#!/bin/sh\necho 'achan 0.0.9'\n").unwrap();
    fs::set_permissions(&standalone, fs::Permissions::from_mode(0o755)).unwrap();
    let link = f.bin("achan");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(&standalone, &link).unwrap();
    let home = home_snapshot(&f.home);
    let out = f.run(&["install", "achan"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let command = "asuite install achan --version 0.1.0 --adopt";
    assert!(
        text.contains("kept existing") && text.contains(command),
        "{text}"
    );
    let report = f.checked(&["install", "achan", "--json"]);
    assert_eq!(report["preserved_links"], json!([link]));
    assert_eq!(report["achan_takeover"], command);
    assert!(report.get("alean_takeover").is_none());
    assert_eq!(home_snapshot(&f.home), home);
    assert_version(&f, &link, "0.0.9");
    assert_version(&f, &f.store.home().join("bin/achan"), "0.1.0");
    f.checked(&[
        "install",
        "achan",
        "--version",
        "0.1.0",
        "--adopt",
        "--json",
    ]);
    assert_version(&f, &link, "0.1.0");
    assert_version(&f, &standalone, "0.0.9");
}

#[test]
fn achan_regular_file_is_not_adoptable() {
    let f = fixture();
    archive(&f, "0.1.0", &["achan"]);
    let bin = f.bin("achan");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::write(&bin, "foreign").unwrap();
    let report = f.checked(&["install", "achan", "--json"]);
    assert_eq!(report["preserved_links"], json!([bin]));
    assert!(report.get("achan_takeover").is_none());
    assert!(!f.run(&["install", "achan", "--adopt"]).status.success());
    assert_eq!(fs::read_to_string(bin).unwrap(), "foreign");
}
