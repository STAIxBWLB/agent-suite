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

fn stage(suite: &Path, id: &str, shared: bool) {
    let store = Store::new(suite);
    let catalog = Catalog::load(suite).unwrap();
    let tool = catalog.get(id).unwrap();
    let version = Version::parse(VERSION).unwrap();
    let mut metadata = json!({ "version": VERSION, "mcp": { "server": id } });
    if shared {
        metadata["mcp"]["shared"] = json!(true);
        metadata["mcp"]["env"] = json!(["FIXTURE", "UNSET"]);
    }
    let manifest = Manifest::parse(&serde_json::to_vec(&metadata).unwrap()).unwrap();
    store
        .install_staged(tool, &version, |root| {
            let program = root.join("server.py");
            fs::write(&program, include_bytes!("fixtures/shared-backend.py"))?;
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
            Ok(StagedPackage {
                binaries: [(id.to_owned(), PathBuf::from("server.py"))].into(),
                manifest: Some(manifest),
                ..StagedPackage::default()
            })
        })
        .unwrap();
}

#[test]
fn shared_sessions_and_u3_fallback() {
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
"#,
    )
    .unwrap();
    stage(&suite, "shared-fixture", true);
    stage(&suite, "plain-fixture", false);
    let command = |program: &str| {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &home)
            .env("AGENT_SUITE_HOME", &suite)
            .env("AGENTHUB_HOME", &hub);
        command
    };
    let binary = env!("CARGO_BIN_EXE_asuite");
    checked(
        command(binary)
            .args(["install", "shared-fixture", "plain-fixture"])
            .output()
            .unwrap(),
    );
    let script = Path::new(FIXTURE_ROOT).join("scripts/bench-shared-mcp.py");
    let clients = std::env::var("ASUITE_SHARED_BENCH_CLIENTS").unwrap_or_else(|_| "2".into());
    let measured = checked(
        command("python3")
            .arg(script)
            .arg(binary)
            .arg("--clients")
            .arg(clients)
            .arg("--fallback")
            .output()
            .unwrap(),
    );
    print!("{}", String::from_utf8_lossy(&measured.stdout));
}
