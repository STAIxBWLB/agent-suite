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
            "name": MAIN, "version": VERSION, "bin": {"fixture": "bin.js"},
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
