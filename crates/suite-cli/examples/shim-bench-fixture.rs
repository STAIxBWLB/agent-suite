use semver::Version;
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use suite_catalog::{
    catalog::Catalog,
    manifest::{Manifest, Mcp},
    store::{StagedPackage, Store},
};

const TOOL: &str = "bench";
const VERSION: &str = "1.0.0";

fn main() {
    if let Err(error) = run() {
        eprintln!("prepare shim benchmark fixture: {error}");
        std::process::exit(1);
    }
}

fn run() -> suite_catalog::Result<()> {
    let mut args = env::args_os().skip(1);
    let suite_home = PathBuf::from(
        args.next()
            .ok_or("usage: shim-bench-fixture <suite-home>")?,
    );
    if args.next().is_some() {
        return Err("usage: shim-bench-fixture <suite-home>".into());
    }
    if suite_home.exists() {
        return Err(format!("suite home already exists: {}", suite_home.display()).into());
    }
    fs::create_dir_all(&suite_home)?;
    fs::set_permissions(&suite_home, fs::Permissions::from_mode(0o700))?;
    fs::write(
        suite_home.join("catalog.toml"),
        r#"version = 1

[[tools]]
id = "bench"
kind = "release"
source = "fixture/bench"
pin = "1.0.0"
binaries = ["bench"]
mcp = { server = "bench" }
"#,
    )?;

    let store = Store::new(&suite_home);
    let catalog = Catalog::load(&suite_home)?;
    let tool = catalog.get(TOOL).ok_or("fixture catalog lost bench tool")?;
    let version = Version::parse(VERSION)?;
    let backend = include_str!("../../../tests/transcripts/benchmark-backend.py");
    let manifest = Manifest {
        version: version.clone(),
        name: Some("shim-benchmark-fixture".into()),
        mcp: Some(Mcp {
            server: TOOL.into(),
            shared: false,
            env: Vec::new(),
            tools: Vec::new(),
            skills: None,
        }),
        console_plugin: None,
        console_api: None,
        skills: None,
        instruction_block: None,
        requires: None,
    };
    let receipt = store.install_staged(tool, &version, |root| {
        let program = root.join(TOOL);
        fs::write(&program, backend)?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
        Ok(StagedPackage {
            binaries: [(TOOL.to_owned(), Path::new(TOOL).to_path_buf())].into(),
            manifest: Some(manifest),
            ..StagedPackage::default()
        })
    })?;
    println!(
        "Prepared {} {} in {}",
        TOOL,
        VERSION,
        store.version_dir(TOOL, &receipt.version).display()
    );
    println!("Run asuite install {TOOL} to activate it and capture its snapshot.");
    Ok(())
}
