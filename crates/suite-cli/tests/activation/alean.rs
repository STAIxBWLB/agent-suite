use super::*;
use suite_catalog::store::file_digest;

const CATALOG: &str = r#"version = 1
[[tools]]
id = "included"
kind = "npm"
source = "included"
binaries = ["included"]

[[tools]]
id = "alean"
kind = "release"
source = "STAIxBWLB/agent-lean"
pin = "0.5.0"
binaries = ["alean"]
include_in_all = false
"#;

const MANIFEST: &str = include_str!("../../../../contracts/agent-lean-v0.5.0/manifest.json");
const BLOCK: &str = include_str!("../../../../contracts/agent-lean-v0.5.0/alean-block.md");
const PLUGIN: &str = include_str!("../../../../contracts/agent-lean-v0.5.0/plugin/bin/alean");

fn fixture() -> Fixture {
    let f = Fixture::new(CATALOG);
    let stubs = f.home.parent().unwrap().join("registry-bin");
    fs::write(stubs.join("bun"), "#!/bin/sh\necho 1.0.0\n").unwrap();
    fs::write(
        stubs.join("curl"),
        r#"#!/bin/sh
set -eu
while [ "$1" != --output ]; do shift; done
dest=$2
for url do :; done
echo "$url" >> "$HOME/requests"
case "$url" in
  https://github.com/*/releases/latest)
    printf '200\n%s/tag/v0.5.0\n' "${url%/latest}" ;;
  https://github.com/STAIxBWLB/agent-lean/releases/download/v*/alean-v*.tar.gz)
    [ -f "$HOME/archive" ] || { printf 404; exit 22; }
    cp "$HOME/archive" "$dest" ;;
  https://github.com/STAIxBWLB/agent-lean/releases/download/v*/alean-v*.sha256)
    digest=$(cat "$HOME/digest") || exit 22
    name=${url##*/}
    printf '%s  %s.tar.gz\n' "$digest" "${name%.sha256}" > "$dest" ;;
  *) exit 22 ;;
esac
"#,
    )
    .unwrap();
    f
}

fn check_preview(f: &Fixture, expected: &[&str]) {
    let host = f.home.join(".claude.json");
    fs::write(&host, "{}").unwrap();
    let all = f.checked(&["install", "--all", "--dry-run", "--json"]);
    let selected = all["activate"].as_object().unwrap();
    assert_eq!(selected.len(), expected.len());
    for id in expected {
        assert!(selected.contains_key(*id), "missing {id}");
    }
    assert!(all.get("registry_fallbacks").is_none());
    let explicit = f.checked(&[
        "install",
        "alean",
        "--version",
        "0.5.0",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(explicit["activate"], json!({"alean":"0.5.0"}));
    assert!(
        !fs::read_to_string(f.home.join("requests"))
            .unwrap_or_default()
            .contains("agent-lean")
    );
    assert!(!f.store.home().join("pkgs").exists());
    assert!(!f.store.home().join("bin").exists());
    assert!(!f.bin("alean").exists());
    assert_eq!(fs::read_to_string(host).unwrap(), "{}");
}

#[test]
fn alean_bundled_preview_preserves_the_prior_bulk_selection() {
    let f = fixture();
    fs::remove_file(f.store.home().join("catalog.toml")).unwrap();
    check_preview(
        &f,
        &[
            "ahub", "amem", "vmem", "vmem-ui", "acon", "ares", "arev", "adec", "atex", "ahwp",
            "asrv", "asuite", "askill",
        ],
    );
}

#[test]
fn alean_bulk_preview() {
    let f = fixture();
    check_preview(&f, &["included"]);
    let override_catalog = CATALOG.replace("include_in_all = false", "include_in_all = true");
    f.set_catalog(&override_catalog);
    assert_eq!(
        f.checked(&["install", "--all", "--dry-run", "--json"])["activate"],
        json!({"included":"1.0.0", "alean":"0.5.0"})
    );
    f.set_catalog(&CATALOG.replace(
        "id = \"included\"",
        "id = \"included\"\ninclude_in_all = false",
    ));
    assert_eq!(
        f.checked(&["install", "--all", "--dry-run", "--json"])["activate"],
        json!({})
    );
}

// 0.4.9 is synthetic and has no manifest. The 0.5.0 fixture uses the
// released manifest and block, with a local stand-in for the executable.
fn archive(f: &Fixture, version: &str, manifest: Option<&str>, block: bool, duplicate: bool) {
    let output = manifest.map_or_else(|| "exit 1".into(), |text| format!("echo '{}'", text.trim()));
    let binary = f.home.join("alean");
    fs::write(
        &binary,
        format!(
            r#"#!/bin/sh
case "$*" in
  "manifest --json") {output} ;;
  version) echo 'alean {version}' ;;
  hold) echo 'alean {version}'; read -r line; echo 'alean {version}' ;;
  *) exit 1 ;;
esac
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(f.home.join("LICENSE"), "fixture").unwrap();
    let mut files = vec!["LICENSE", "alean"];
    if block {
        fs::write(f.home.join("alean-block.md"), BLOCK).unwrap();
        files.push("alean-block.md");
    }
    if duplicate {
        fs::create_dir(f.home.join("extra")).unwrap();
        fs::copy(binary, f.home.join("extra/alean")).unwrap();
        files.push("extra/alean");
    }
    assert!(
        f.command("tar")
            .current_dir(&f.home)
            .env("COPYFILE_DISABLE", "1")
            .args(["-czf", "archive"])
            .args(files)
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        f.home.join("digest"),
        file_digest(&f.home.join("archive")).unwrap(),
    )
    .unwrap();
}

fn version(f: &Fixture, binary: &Path) -> String {
    let out = f.command(binary).arg("version").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().into()
}

#[test]
fn alean_release_lifecycle() {
    let f = fixture();
    let service = f.store.home().join("config.toml");
    fs::write(&service, "# existing service config\n").unwrap();
    archive(&f, "0.4.9", None, false, false);
    f.checked(&["install", "alean", "--version", "0.4.9", "--json"]);
    assert_eq!(f.checked(&["blocks", "--json"]), json!([]));
    let stable = f.store.home().join("bin/alean");
    let link = f.bin("alean");
    assert_eq!(fs::read_link(&link).unwrap(), stable);
    assert_eq!(
        fs::read_link(&stable).unwrap(),
        Path::new(activate::LAUNCHER)
    );
    let mut child = Running(
        f.command(&link)
            .arg("hold")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut reader = BufReader::new(child.0.stdout.take().unwrap()).lines();
    assert_eq!(reader.next().unwrap().unwrap(), "alean 0.4.9");

    archive(&f, "0.5.0", Some(MANIFEST), true, false);
    let updated = f.checked(&["update", "--json"]);
    assert_eq!(
        updated["changes"],
        json!([{"id":"alean","current":"0.5.0","previous":"0.4.9"}])
    );
    assert_eq!(
        updated["live_older"][0],
        json!({"id":"alean","version":"0.4.9","pid":child.0.id()})
    );
    assert_eq!(version(&f, &link), "alean 0.5.0");
    let inventory = f.checked(&["list", "--local", "--json"]);
    let tool = inventory["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == "alean")
        .unwrap();
    assert_eq!(tool["current"], "0.5.0");
    assert_eq!(tool["installed"], json!(["0.4.9", "0.5.0"]));
    assert_eq!(tool["live_processes"][0]["pid"], child.0.id());
    assert_eq!(
        f.checked(&["blocks", "--json"]),
        json!([{"tool":"alean","text":BLOCK}])
    );
    let rollback = f.checked(&["rollback", "alean", "--json"]);
    assert_eq!(rollback["changes"][0]["current"], "0.4.9");
    assert_eq!(version(&f, &link), "alean 0.4.9");
    assert_eq!(fs::read_link(&link).unwrap(), stable);
    assert_eq!(f.checked(&["blocks", "--json"]), json!([]));
    writeln!(child.0.stdin.take().unwrap(), "done").unwrap();
    assert_eq!(reader.next().unwrap().unwrap(), "alean 0.4.9");
    assert!(child.0.wait().unwrap().success());
    assert_eq!(
        fs::read_to_string(service).unwrap(),
        "# existing service config\n"
    );
}

fn standalone(f: &Fixture) -> PathBuf {
    let binary = f.home.join(".local/share/alean/bin/alean");
    fs::create_dir_all(binary.parent().unwrap()).unwrap();
    fs::write(&binary, "#!/bin/sh\necho 'alean 0.4.8'\n").unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(f.bin("alean").parent().unwrap()).unwrap();
    symlink(&binary, f.bin("alean")).unwrap();
    binary
}

#[test]
fn alean_block_skip_requires_an_installed_claude_host() {
    let f = fixture();
    archive(&f, "0.5.0", Some(MANIFEST), true, false);
    f.checked(&["install", "alean", "--version", "0.5.0", "--json"]);
    let preview = f.checked(&["sync", "--tools", "alean", "--json"]);
    assert_eq!(find(&preview, "claude", "*")["code"], "host-not-installed");
    for actions in [
        preview,
        f.checked(&["sync", "--hosts", "claude", "--tools", "alean", "--json"]),
    ] {
        assert!(
            actions.as_array().unwrap().iter().all(|row| {
                row["target"] != "block:claude" && row["code"] != "plugin-block-unverified"
            }),
            "{actions}"
        );
    }
    let text = f.run(&["sync", "--tools", "alean"]);
    assert!(text.status.success());
    assert!(!String::from_utf8_lossy(&text.stdout).contains("plugin-block-unverified"));
    assert!(!f.home.join(".claude").exists());
    assert!(!f.home.join(".claude.json").exists());
}

#[test]
fn alean_foreign_link_and_released_plugin_launcher() {
    let f = fixture();
    let original = standalone(&f);
    let before = file_digest(&original).unwrap();
    let engine = original.with_file_name("ripwire");
    fs::write(&engine, "optional engine").unwrap();
    fs::create_dir(f.home.join(".claude")).unwrap();
    let host = f.home.join(".claude.json");
    fs::write(&host, "{}").unwrap();
    let plugin = f.home.join("plugin/bin/alean");
    fs::create_dir_all(plugin.parent().unwrap()).unwrap();
    fs::write(&plugin, PLUGIN).unwrap();
    fs::set_permissions(&plugin, fs::Permissions::from_mode(0o755)).unwrap();
    let project = f.home.join("project");
    fs::create_dir_all(project.join(".git")).unwrap();
    let plugin_version = |data_home: &Path| {
        let output = f
            .command(&plugin)
            .current_dir(&project)
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin",
                    f.bin("alean").parent().unwrap().display()
                ),
            )
            .env("XDG_DATA_HOME", data_home)
            .arg("version")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };

    archive(&f, "0.5.0", Some(MANIFEST), true, false);
    let install = f.run(&["install", "alean"]);
    assert!(install.status.success(), "{install:?}");
    let message = String::from_utf8(install.stdout).unwrap();
    let command = "asuite install alean --version 0.5.0 --adopt";
    assert!(
        message.contains("kept existing") && message.contains(command),
        "{message}"
    );
    let report = f.checked(&["install", "alean", "--version", "0.5.0", "--json"]);
    assert_eq!(report["preserved_links"], json!([f.bin("alean")]));
    assert_eq!(report["alean_takeover"], command);
    assert_eq!(fs::read_link(f.bin("alean")).unwrap(), original);
    assert_eq!(version(&f, &f.bin("alean")), "alean 0.4.8");
    assert_eq!(
        version(&f, &f.store.home().join("bin/alean")),
        "alean 0.5.0"
    );
    f.checked(&[
        "install",
        "alean",
        "--version",
        "0.5.0",
        "--adopt",
        "--json",
    ]);
    assert_eq!(version(&f, &f.bin("alean")), "alean 0.5.0");
    assert_eq!(
        plugin_version(&f.home.join(".local/share")),
        "alean 0.4.8\n"
    );
    assert_eq!(plugin_version(&f.home.join("empty")), "alean 0.5.0\n");

    for mode in [vec!["--json"], vec!["--apply", "--json"]] {
        let mut args = vec!["sync", "--hosts", "claude", "--tools", "alean"];
        args.extend(mode);
        let actions = f.checked(&args);
        assert_eq!(actions.as_array().unwrap().len(), 1, "{actions}");
        assert_eq!(actions[0]["target"], "block:claude");
        assert_eq!(actions[0]["change"], "skipped");
        assert_eq!(actions[0]["code"], "plugin-block-unverified");
    }
    let preview = f.run(&["sync", "--tools", "alean"]);
    assert!(preview.status.success());
    let preview = String::from_utf8_lossy(&preview.stdout);
    assert!(preview.contains("Skipping the alean instruction block"));
    assert!(
        !preview.lines().any(|line| line.trim() == "block:claude"),
        "{preview}"
    );
    assert_eq!(
        preview
            .lines()
            .filter(|line| line.trim() == "claude")
            .count(),
        1,
        "{preview}"
    );
    assert_eq!(fs::read_to_string(&host).unwrap(), "{}");
    assert!(!f.home.join(".claude/settings.json").exists());
    assert_eq!(file_digest(&original).unwrap(), before);
    assert_eq!(fs::read_to_string(engine).unwrap(), "optional engine");
}

#[test]
fn alean_download_errors_distinguish_missing_assets_from_other_failures() {
    let f = fixture();
    fs::write(
        f.home.parent().unwrap().join("registry-bin/curl"),
        r#"#!/bin/sh
set -eu
case "$*" in *'--write-out %{http_code}'*) printf '%s' "$HTTP_STATUS" ;; esac
case "$CURL_EXIT" in
  56) echo 'connection reset by peer' >&2 ;;
  *) echo 'sensitive-fixture-stderr' >&2 ;;
esac
exit "$CURL_EXIT"
"#,
    )
    .unwrap();
    for (exit, status, cause) in [
        (22, "404", "HTTP 404"),
        (22, "401", "HTTP 401"),
        (22, "403", "HTTP 403"),
        (22, "429", "HTTP 429"),
        (22, "500", "HTTP 500"),
        (22, "", "HTTP error"),
        (5, "000", "proxy"),
        (6, "000", "resolve the release host"),
        (60, "000", "TLS"),
        (56, "000", "connection reset by peer"),
        (23, "200", "write"),
    ] {
        let out = f
            .command(env!("CARGO_BIN_EXE_asuite"))
            .env("CURL_EXIT", exit.to_string())
            .env("HTTP_STATUS", status)
            .args(["install", "alean", "--version", "0.5.0"])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains(cause), "{error}");
        assert!(error.contains(std::env::consts::ARCH), "{error}");
        assert!(!error.contains("sensitive-fixture-stderr"));
        if status == "404" {
            assert!(
                error.contains("alean 0.5.0 release asset unavailable for "),
                "{error}"
            );
            assert!(error.contains("Check the release"), "{error}");
        } else {
            assert!(!error.contains("asset unavailable"), "{error}");
            assert!(
                error.contains("alean 0.5.0 download failed for "),
                "{error}"
            );
            assert!(error.contains("retry"), "{error}");
            if exit == 23 {
                assert!(error.contains("disk space and permissions"), "{error}");
            } else if matches!(status, "401" | "403" | "429") {
                assert!(
                    error.contains("The release host refused or rate-limited the request. Wait and retry later."),
                    "{error}"
                );
                assert!(!error.contains("token"), "{error}");
                assert!(!error.contains("connectivity"), "{error}");
            } else {
                assert!(error.contains("connectivity"), "{error}");
            }
        }
        assert!(!f.store.package_dir("alean").join("0.5.0").exists());
    }
}

#[test]
fn alean_archive_failures_preserve_current_and_foreign_link() {
    let f = fixture();
    let original = standalone(&f);
    archive(&f, "0.4.9", None, false, false);
    f.checked(&["install", "alean", "--version", "0.4.9", "--json"]);
    let refuse = |reason: &str| {
        let out = f.run(&["install", "alean", "--version", "0.5.0", "--adopt"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains(reason), "{error}");
        assert!(!f.store.package_dir("alean").join("0.5.0").exists());
        assert_eq!(
            version(&f, &f.store.home().join("bin/alean")),
            "alean 0.4.9"
        );
        assert_eq!(fs::read_link(f.bin("alean")).unwrap(), original);
        assert_eq!(version(&f, &f.bin("alean")), "alean 0.4.8");
    };
    fs::remove_file(f.home.join("archive")).unwrap();
    refuse("alean 0.5.0 release asset unavailable for");
    archive(&f, "0.5.0", Some(MANIFEST), true, false);
    fs::write(f.home.join("digest"), "0".repeat(64)).unwrap();
    refuse("archive SHA-256 mismatch");
    archive(&f, "0.5.0", Some(MANIFEST), true, true);
    refuse("archive contains duplicate binary alean");
    archive(
        &f,
        "0.5.0",
        Some(r#"{"version":"0.5.0","instructionBlock":"../bad"}"#),
        true,
        false,
    );
    refuse("contracts/tool-manifest-v1.schema.json");
    archive(&f, "0.5.0", Some(MANIFEST), false, false);
    refuse("missing instructionBlock alean-block.md");
}
