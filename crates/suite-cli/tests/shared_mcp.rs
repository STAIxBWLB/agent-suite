use semver::Version;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use suite_catalog::{
    catalog::Catalog,
    manifest::Manifest,
    store::{StagedPackage, Store},
};

const VERSION: &str = "1.0.0";
/// 70 bytes: the socket path the capture once derived from it exceeded sockaddr_un.
const LONG_ID: &str = "long-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
const FIXTURE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

fn checked(output: Output) -> Output {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stage(suite: &Path, id: &str, version: &str, shared: bool) {
    let store = Store::new(suite);
    let catalog = Catalog::load(suite).unwrap();
    let tool = catalog.get(id).unwrap();
    let mut metadata = json!({ "version": version, "mcp": { "server": id } });
    let version = Version::parse(version).unwrap();
    if shared {
        metadata["mcp"]["shared"] = json!(true);
        metadata["mcp"]["env"] = json!(["FIXTURE", "UNSET"]);
    }
    let manifest = Manifest::parse(&serde_json::to_vec(&metadata).unwrap()).unwrap();
    store
        .install_staged(tool, &version, |root| {
            let program = root.join("server.py");
            let source = include_str!("fixtures/shared-backend.py")
                .replace("FIXTURE_PACKAGE_VERSION", &version.to_string())
                .replace("FIXTURE_TOOL_ID", id);
            fs::write(&program, source)?;
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
            Ok(StagedPackage {
                binaries: [(id.to_owned(), PathBuf::from("server.py"))].into(),
                manifest: Some(manifest),
                ..StagedPackage::default()
            })
        })
        .unwrap();
}

fn shared_fixture(lifetime: bool) {
    // Use a short path so the full versioned socket fits Darwin's sockaddr_un.
    let cross_platform_temp = tempfile::Builder::new()
        .prefix("stai-")
        .tempdir_in("/tmp")
        .unwrap();
    let temp = cross_platform_temp.path();
    let suite = temp.join("s");
    let home = temp.join("h");
    let hub = temp.join("a");
    for path in [&suite, &home, &hub] {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(
        suite.join("catalog.toml"),
        r#"version = 1
[[tools]]
id = "shared-fixture"
kind = "release"
source = "fixture/shared-fixture"
pin = "1.0.0"
binaries = ["shared-fixture"]
mcp = { server = "shared-fixture" }

[[tools]]
id = "plain-fixture"
kind = "release"
source = "fixture/plain-fixture"
pin = "1.0.0"
binaries = ["plain-fixture"]
mcp = { server = "plain-fixture" }

[[tools]]
id = "long-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
kind = "release"
source = "fixture/long-fixture"
pin = "1.0.0"
binaries = ["long-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"]
mcp = { server = "long-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx" }
"#,
    )
    .unwrap();
    stage(&suite, "shared-fixture", VERSION, true);
    if lifetime {
        stage(&suite, "shared-fixture", "2.0.0", true);
    } else {
        stage(&suite, "plain-fixture", VERSION, false);
        stage(&suite, LONG_ID, VERSION, true);
    }
    let lookup = temp.join("lookup");
    fs::create_dir(&lookup).unwrap();
    let curl = lookup.join("curl");
    fs::write(&curl, "#!/bin/sh\nexit 22\n").unwrap();
    fs::set_permissions(curl, fs::Permissions::from_mode(0o755)).unwrap();
    let fixture_path = std::env::join_paths(
        std::iter::once(lookup).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let command = |program: &str| {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", &fixture_path)
            .env("HOME", &home)
            .env("AGENT_SUITE_HOME", &suite)
            .env("AGENTHUB_HOME", &hub);
        command
    };
    let binary = env!("CARGO_BIN_EXE_asuite");
    let tools = if lifetime {
        &["shared-fixture"][..]
    } else {
        &["shared-fixture", "plain-fixture"][..]
    };
    checked(command(binary).arg("install").args(tools).output().unwrap());
    let script = Path::new(FIXTURE_ROOT).join("scripts/bench-shared-mcp.py");
    let mut test = command("python3");
    test.arg(script).arg(binary);
    if lifetime {
        test.arg("--lifetime");
    } else {
        test.args(["--clients", "50", "--fallback"]);
    }
    let measured = checked(test.output().unwrap());
    print!("{}", String::from_utf8_lossy(&measured.stdout));
    let snapshots = suite.join("snapshots/shared-fixture");
    let versions: &[&str] = if lifetime {
        &[VERSION, "2.0.0"]
    } else {
        &[VERSION]
    };
    for version in versions {
        let snapshot: serde_json::Value =
            serde_json::from_slice(&fs::read(snapshots.join(format!("{version}.json"))).unwrap())
                .unwrap();
        let description = |snapshot: &serde_json::Value| {
            snapshot["initialize"]["2025-06-18"]["tools_list"]["tools"][0]["description"].clone()
        };
        // Hosts get the stdio schema; the socket handshake only verifies shared sessions.
        assert_eq!(description(&snapshot), "stdio", "{version}");
        assert_eq!(description(&snapshot["socket"]), "socket", "{version}");
        assert!(
            !snapshots.join(format!("{version}.stale")).exists(),
            "shared sessions must not mark a socket snapshot stale: {version}"
        );
    }
    let status = checked(command(binary).args(["status", "--json"]).output().unwrap());
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert!(
        status["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|finding| finding["code"] != "stale-snapshot"),
        "{status}"
    );
    if !lifetime {
        // A failed socket capture leaves `socket` out, and the next sync recaptures it.
        let path = snapshots.join(format!("{VERSION}.json"));
        let sync = |failure: Option<&str>| {
            // A group-writable umask must not make the private capture home unusable.
            let mut sync = command("/bin/sh");
            sync.args(["-c", "umask 002; exec \"$0\" \"$@\"", binary])
                .args(["sync", "--tools", "shared-fixture", "--apply"]);
            if let Some(failure) = failure {
                sync.env(failure, "1");
            }
            // A failed socket capture still writes the stdio snapshot, so sync succeeds.
            let output = checked(sync.output().unwrap());
            let snapshot: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            (
                snapshot,
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        };
        let kept = snapshots.join(format!("{VERSION}.capture.log"));
        for (failure, reason) in [
            ("ASUITE_FIXTURE_NO_LISTEN", "socket listener disabled"),
            (
                "ASUITE_FIXTURE_SOCKET_TOOLS_ERROR",
                "socket tools/list after initialize 2024-11-05 failed with JSON-RPC code -32603",
            ),
            // Each capture pass starts its own backend process.
            ("ASUITE_FIXTURE_PER_PROCESS", "not stable across sessions"),
        ] {
            fs::remove_file(&path).unwrap();
            let (failed, stderr) = sync(Some(failure));
            assert!(failed.get("socket").is_none(), "{failed}");
            assert!(stderr.contains("shared MCP capture failed"), "{stderr}");
            // A backend's own output is kept privately, never printed.
            let log = fs::read_to_string(&kept).unwrap_or_default();
            assert!(
                stderr.contains(reason)
                    || log.contains(reason) && stderr.contains(&*kept.to_string_lossy()),
                "{stderr}\n{log}"
            );
            assert!(!stderr.contains("socket listener disabled"), "{stderr}");
            // Backend-supplied error details stay in the private file.
            assert!(!stderr.contains(r#""message":"fixture""#), "{stderr}");
            if failure == "ASUITE_FIXTURE_SOCKET_TOOLS_ERROR" {
                assert!(log.contains(r#""message":"fixture""#), "{log}");
            }
            let (recaptured, _) = sync(None);
            assert!(recaptured["socket"].is_object(), "{recaptured}");
            assert!(!kept.exists());
        }
        // Capture uses a short private socket, so a long tool ID still records `socket`.
        checked(command(binary).args(["install", LONG_ID]).output().unwrap());
        let mut long = command(binary);
        long.args(["sync", "--tools", LONG_ID, "--apply"]);
        let long = checked(long.output().unwrap());
        let snapshot: serde_json::Value = serde_json::from_slice(
            &fs::read(suite.join(format!("snapshots/{LONG_ID}/{VERSION}.json"))).unwrap(),
        )
        .unwrap();
        assert!(
            snapshot["socket"].is_object(),
            "{snapshot}\n{}\n{}",
            String::from_utf8_lossy(&long.stderr),
            fs::read_to_string(suite.join(format!("snapshots/{LONG_ID}/{VERSION}.capture.log")))
                .unwrap_or_default()
        );
        // A claimed stale marker survives a capture whose launcher cannot be resolved.
        let marker = snapshots.join(format!("{VERSION}.stale"));
        fs::write(&marker, "handshake result differs").unwrap();
        let launcher = suite.join(format!("pkgs/shared-fixture/{VERSION}/server.py"));
        let moved = launcher.with_extension("moved");
        fs::rename(&launcher, &moved).unwrap();
        let mut sync = command(binary);
        sync.args(["sync", "--tools", "shared-fixture", "--apply"]);
        sync.output().unwrap();
        fs::rename(&moved, &launcher).unwrap();
        assert_eq!(
            fs::read_to_string(&marker).unwrap(),
            "handshake result differs"
        );
    }
}

#[test]
fn shared_sessions_and_u3_fallback() {
    shared_fixture(false);
}

#[test]
fn shared_sessions_keep_their_version_across_update_and_exit_when_idle() {
    shared_fixture(true);
}
