use super::*;
use crate::{
    catalog::Catalog,
    store::{Store, verify_tree},
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

mod store_layout;

const MAIN: &str = "asuite-fixture";
const DEP: &str = "asuite-fixture-dependency";
const VERSION: &str = "1.0.0";
const MARKER: &str = "install-script-ran";
const SCRIPT: &str = "require('node:fs').writeFileSync('install-script-ran', 'ran');";

struct Registry {
    url: String,
    stop: Arc<AtomicBool>,
    server: Option<JoinHandle<()>>,
}

impl Registry {
    fn new() -> Self {
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = server.local_addr().unwrap();
        let url = format!("http://{address}");
        let main = json!({
            "name": MAIN, "version": VERSION, "bin": {"fixture": "bin.js", "fixture-jit": "bin.js"},
            "dependencies": {DEP: "^1.0.0"},
        });
        let dep = json!({
            "name": DEP, "version": VERSION, "scripts": {"install": "bun install.js"},
        });
        let mut routes = BTreeMap::new();
        for (name, mut manifest, files) in [
            (
                MAIN,
                main,
                vec![("bin.js", "#!/usr/bin/env bun\nprocess.exit(0);\n", 0o755)],
            ),
            (DEP, dep, vec![("install.js", SCRIPT, 0o644)]),
        ] {
            let tarball = package_archive(&manifest, &files);
            let tar_route = format!("/{name}/-/{name}-{VERSION}.tgz");
            manifest["dist"] = json!({
                "tarball": format!("{url}{tar_route}"),
                "shasum": sha1_for_bun(&tarball),
            });
            let packument = json!({
                "name": name, "dist-tags": {"latest": VERSION}, "versions": {VERSION: manifest},
            });
            routes.insert(tar_route, tarball);
            routes.insert(format!("/{name}"), serde_json::to_vec(&packument).unwrap());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let cancellation = Arc::clone(&stop);
        let server = thread::spawn(move || {
            for stream in server.incoming() {
                let stream = stream.unwrap();
                if cancellation.load(Ordering::Relaxed) {
                    break;
                }
                serve(stream, &routes);
            }
        });
        Self {
            url,
            stop,
            server: Some(server),
        }
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.url.strip_prefix("http://").unwrap());
        self.server.take().unwrap().join().unwrap();
    }
}

fn serve(mut stream: TcpStream, routes: &BTreeMap<String, Vec<u8>>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request = String::new();
    let mut reader = BufReader::new(&stream);
    reader.read_line(&mut request).unwrap();
    let mut words = request.split_whitespace();
    let method = words.next().unwrap_or("");
    let path = words.next().unwrap_or("");
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap() == 0 || header.trim().is_empty() {
            break;
        }
    }
    let (status, body) = routes.get(path).map_or(("404 Not Found", &[][..]), |body| {
        ("200 OK", body.as_slice())
    });
    let content_type = if path.ends_with(".tgz") {
        "application/octet-stream"
    } else {
        "application/json"
    };
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
    if method != "HEAD" {
        stream.write_all(body).unwrap();
    }
}

fn package_archive(manifest: &serde_json::Value, files: &[(&str, &str, u32)]) -> Vec<u8> {
    let manifest = serde_json::to_string(manifest).unwrap();
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for (path, contents, mode) in [("package.json", manifest.as_str(), 0o644)]
        .iter()
        .chain(files)
    {
        let mut header = tar::Header::new_gnu();
        header.set_mode(*mode);
        header.set_size(contents.len() as u64);
        archive
            .append_data(&mut header, format!("package/{path}"), contents.as_bytes())
            .unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap()
}

fn sha1_for_bun(bytes: &[u8]) -> String {
    use std::process::Stdio;
    let mut child = Command::new("shasum")
        .arg("-a")
        .arg("1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn local_registry_install_skips_scripts_and_commits_verified_tree() {
    let registry = Registry::new();
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path().join("store"));
    let catalog = Catalog::parse(
        r#"version = 1
[[tools]]
id = "fixture"
kind = "npm"
source = "asuite-fixture"
binaries = ["fixture"]
"#,
    )
    .unwrap();
    let tool = catalog.get("fixture").unwrap();
    let version = Version::parse(VERSION).unwrap();
    assert_eq!(latest(&registry.url, MAIN).unwrap(), version);

    let invalid = store.install_staged(tool, &version, |root| {
        assert!(
            root.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".staging-")
        );
        assert!(!store.version_dir(&tool.id, &version).exists());
        let mut staged = stage(root, tool, &version, &registry.url)?;
        staged.lockfile_sha256 = Some(format!("{:x}", Sha256::digest(b"bad lockfile")));
        Ok(staged)
    });
    let error = invalid
        .err()
        .expect("bad lock digest must fail")
        .to_string();
    assert!(error.contains("bun.lock SHA-256 mismatch"), "{error}");
    assert_eq!(
        fs::read_dir(store.package_dir(&tool.id)).unwrap().count(),
        0
    );

    let prepared = prepare(&store, tool, &version, &registry.url).unwrap();
    let receipt = store.lock().unwrap().promote(prepared).unwrap();
    let root = store.version_dir(&tool.id, &version);
    verify_tree(&root, &receipt).unwrap();
    assert_eq!(receipt.registry.as_deref(), Some(registry.url.as_str()));
    assert_eq!(
        receipt.resolved_versions[&format!("node_modules/{DEP}")],
        version
    );
    assert!(!root.join("node_modules").join(DEP).join(MARKER).exists());

    // A trusted dependency would run its install script without the flag.
    let trusted = temp.path().join("trusted");
    fs::create_dir(&trusted).unwrap();
    let manifest = json!({
        "name": "asuite-fixture-root", "version": "0.0.0",
        "dependencies": {DEP: VERSION}, "trustedDependencies": [DEP]
    });
    fs::write(
        trusted.join("package.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let cache = tempfile::tempdir().unwrap();
    run_install(&trusted, cache.path(), &registry.url).unwrap();
    assert!(!trusted.join("node_modules").join(DEP).join(MARKER).exists());
}

const TARGET: &str = "aarch64-apple-darwin";
const COMPILED_CATALOG: &str = r#"version = 1
[[tools]]
id = "fixture"
kind = "npm"
source = "asuite-fixture"
binaries = ["fixture", "fixture-jit"]
compiled = { source = "example/fixture", binaries = ["fixture"] }
"#;

/// A release archive and its checksum file, keyed by asset name.
fn compiled_assets(
    entries: &[(&str, &[u8], u32)],
    checksum: Option<&str>,
) -> BTreeMap<String, Vec<u8>> {
    let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    for (path, contents, mode) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mode(*mode);
        header.set_size(contents.len() as u64);
        header.set_entry_type(tar::EntryType::Regular);
        // Written raw so that a test can carry a path append_data refuses.
        let name = &mut header.as_gnu_mut().unwrap().name;
        name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_cksum();
        archive.append(&header, *contents).unwrap();
    }
    let archive = archive.into_inner().unwrap().finish().unwrap();
    let stem = format!("fixture-v{VERSION}-{TARGET}");
    let digest = checksum.map_or_else(|| format!("{:x}", Sha256::digest(&archive)), str::to_owned);
    BTreeMap::from([
        (
            format!("{stem}.sha256"),
            format!("{digest}  {stem}.tar.gz\n").into_bytes(),
        ),
        (format!("{stem}.tar.gz"), archive),
    ])
}

fn serve_assets(
    assets: &BTreeMap<String, Vec<u8>>,
) -> impl Fn(&str, &Path) -> std::result::Result<(), DownloadError> + '_ {
    |url, path| {
        let prefix = format!("https://github.com/example/fixture/releases/download/v{VERSION}/");
        let name = url
            .strip_prefix(&prefix)
            .expect("asset URL from compiled.source");
        let bytes = assets.get(name).ok_or(DownloadError::NotFound)?;
        fs::write(path, bytes).map_err(|_| DownloadError::Write)
    }
}

const RUNS: &[u8] = b"#!/bin/sh\nexit 0\n";

#[test]
fn compiled_assets_replace_listed_binaries_and_404_keeps_jit() {
    let registry = Registry::new();
    let catalog = Catalog::parse(COMPILED_CATALOG).unwrap();
    let tool = catalog.get("fixture").unwrap();
    let version = Version::parse(VERSION).unwrap();
    let assets = compiled_assets(&[("fixture-v1/fixture", RUNS, 0o755)], None);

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
    let root = store.version_dir(&tool.id, &version);
    verify_tree(&root, &receipt).unwrap();
    assert_eq!(
        receipt.binaries["fixture"],
        Path::new("compiled/fixture-v1/fixture")
    );
    assert_eq!(
        receipt.binaries["fixture-jit"],
        Path::new("node_modules/.bin/fixture-jit")
    );
    let archive = &assets[&format!("fixture-v{VERSION}-{TARGET}.tar.gz")];
    assert_eq!(
        receipt.compiled_sha256,
        Some(format!("{:x}", Sha256::digest(archive)))
    );
    assert!(
        root.join("node_modules")
            .join(MAIN)
            .join("package.json")
            .is_file()
    );

    for missing in [".tar.gz", ".sha256"] {
        let mut partial = assets.clone();
        partial.retain(|name, _| !name.ends_with(missing));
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
                    serve_assets(&partial),
                )
            })
            .unwrap();
        assert_eq!(
            receipt.binaries["fixture"],
            Path::new("node_modules/.bin/fixture")
        );
        assert_eq!(receipt.compiled_sha256, None);
        assert!(
            !store
                .version_dir(&tool.id, &version)
                .join("compiled")
                .exists()
        );
    }
}

/// Stages a fake JIT entry, then the compiled assets, through the store.
fn install_compiled(
    store: &Store,
    tool: &Tool,
    target: Option<&str>,
    entry: &[u8],
    fetch: impl Fn(&str, &Path) -> std::result::Result<(), DownloadError>,
) -> Result<crate::store::InstallReceipt> {
    use std::os::unix::fs::PermissionsExt;
    let version = Version::parse(VERSION).unwrap();
    store.install_staged(tool, &version, |root| {
        let bin = root.join("node_modules/.bin");
        fs::create_dir_all(&bin)?;
        let mut staged = StagedPackage::default();
        for name in &tool.binaries {
            fs::write(bin.join(name), entry)?;
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755))?;
            staged
                .binaries
                .insert(name.clone(), PathBuf::from("node_modules/.bin").join(name));
        }
        stage_compiled(root, tool, &version, target, fetch, &mut staged)?;
        Ok(staged)
    })
}

#[test]
fn unusable_compiled_assets_fail_the_install_and_leave_no_version() {
    let catalog = Catalog::parse(COMPILED_CATALOG).unwrap();
    let tool = catalog.get("fixture").unwrap();
    let version = Version::parse(VERSION).unwrap();
    let wrong = "0".repeat(64);
    let broken = "The release asset is broken or changed after publishing.";
    let unrunnable = "It does not run on this host.";
    let cases = [
        (
            "archive SHA-256 mismatch",
            broken,
            compiled_assets(&[("fixture", RUNS, 0o755)], Some(&wrong)),
        ),
        (
            "invalid SHA-256 file",
            broken,
            compiled_assets(&[("fixture", RUNS, 0o755)], Some("not-a-digest")),
        ),
        (
            "archive has no binary fixture",
            broken,
            compiled_assets(&[("other", RUNS, 0o755)], None),
        ),
        (
            "unsafe archive path: ../fixture",
            broken,
            compiled_assets(&[("../fixture", RUNS, 0o755)], None),
        ),
        (
            "fixture --version failed",
            unrunnable,
            compiled_assets(&[("fixture", b"#!/bin/sh\nexit 3\n", 0o755)], None),
        ),
    ];
    for (expected, cause, assets) in &cases {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store"));
        let error = install_compiled(&store, tool, Some(TARGET), RUNS, serve_assets(assets))
            .err()
            .unwrap_or_else(|| panic!("accepted assets with {expected}"))
            .to_string();
        for fragment in [
            *expected,
            *cause,
            &format!("fixture {VERSION}"),
            &format!("for {TARGET} (fixture-v{VERSION}-{TARGET}."),
            "Report it at https://github.com/example/fixture/issues.",
            "The version in use stays active; install the other tools by naming them.",
        ] {
            assert!(error.contains(fragment), "{fragment}: {error}");
        }
        assert!(!store.version_dir(&tool.id, &version).exists());
        assert_eq!(
            fs::read_dir(store.package_dir(&tool.id)).unwrap().count(),
            0
        );
    }

    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path().join("store"));
    let error = install_compiled(&store, tool, Some(TARGET), RUNS, |_, _| {
        Err(DownloadError::Access("403".into()))
    })
    .err()
    .expect("a refused download must fail")
    .to_string();
    assert!(error.contains("HTTP 403"), "{error}");
    assert!(!store.version_dir(&tool.id, &version).exists());
}

#[test]
fn unsupported_target_keeps_jit_without_fetching() {
    let catalog = Catalog::parse(COMPILED_CATALOG).unwrap();
    let tool = catalog.get("fixture").unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path().join("store"));
    let receipt =
        install_compiled(&store, tool, None, RUNS, |url, _| panic!("fetched {url}")).unwrap();
    assert_eq!(
        receipt.binaries["fixture"],
        Path::new("node_modules/.bin/fixture")
    );
    assert_eq!(receipt.compiled_sha256, None);
}

#[test]
fn manifest_comes_from_the_npm_entry_when_compiled_replaces_it() {
    let catalog = Catalog::parse(COMPILED_CATALOG).unwrap();
    let tool = catalog.get("fixture").unwrap();
    let assets = compiled_assets(&[("fixture-v1/fixture", RUNS, 0o755)], None);
    let entry = format!(
        "#!/bin/sh\n[ \"$1\" = manifest ] && printf '{{\"version\":\"{VERSION}\"}}'\nexit 0\n"
    );
    let temp = tempfile::tempdir().unwrap();
    let store = Store::new(temp.path().join("store"));
    let receipt = install_compiled(
        &store,
        tool,
        Some(TARGET),
        entry.as_bytes(),
        serve_assets(&assets),
    )
    .unwrap();
    assert!(receipt.binaries["fixture"].starts_with("compiled"));
    let manifest = receipt.manifest.expect("manifest from the npm entry");
    assert_eq!(manifest.version, Version::parse(VERSION).unwrap());
}
