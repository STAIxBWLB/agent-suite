use super::*;

const HOSTS: &str = "claude,codex,console";
const FOREIGN_PLUGIN: &str = r#"{"tool":"foreign","api":1,"module":"keep.js","custom":true}"#;

// Only synthetic tool-manifest-v1 capabilities. The packaged backend reports its
// own version and PID so a restart cannot pass as a surviving session.
pub(crate) const SERVER: &str = r#"
import json, os, sys
manifest = json.loads(sys.argv[1])
tools = manifest["mcp"]["tools"]
capabilities = {"tools": {"listChanged": False}}
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    reply = {"jsonrpc": "2.0", "id": request["id"]}
    if method == "initialize":
        reply["result"] = {"protocolVersion": request["params"]["protocolVersion"],
                           "capabilities": capabilities,
                           "serverInfo": {"name": manifest["name"], "version": manifest["version"]}}
    elif method == "server/discover":
        reply["result"] = {"supportedVersions": ["2026-07-28"], "capabilities": capabilities}
    elif method == "tools/list":
        reply["result"] = {"tools": [{"name": t["name"], "inputSchema": {"type": "object"}}
                                     for t in tools]}
    elif method == "tools/call" and request["params"]["name"] == tools[0]["name"]:
        reply["result"] = {"content": [{"type": "text", "text": manifest["version"]}],
                           "structuredContent": {"version": manifest["version"], "pid": os.getpid()}}
    else:
        reply["error"] = {"code": -32601, "message": "unknown method"}
    print(json.dumps(reply))
"#;

fn package(f: &Fixture, id: &str, version: &str) {
    let skill = format!("skills/{id}-guide");
    let mut manifest = json!({
        "name":id, "version":version,
        "mcp":{"server":id, "tools":[
            {"name":format!("{id}_inspect"), "readOnly":true},
            {"name":"unclassified"}
        ]},
        "skills":[skill]
    });
    // Even atask packages panel.js. Only a declaration should register it.
    if id != "atask" {
        manifest["consolePlugin"] = json!({"path":"panel.js", "api":1});
    }
    for dir in [skill.as_str(), "skills/undeclared"] {
        let path = f.home.join(dir);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("SKILL.md"), version).unwrap();
    }
    fs::write(f.home.join("panel.js"), format!("// {id} {version}\n")).unwrap();
    fs::write(f.home.join("server.py"), SERVER).unwrap();
    fs::write(f.home.join("latest"), version).unwrap();
    archive_with_assets(f, id, manifest, &["server.py", "skills", "panel.js"]);
}

fn plugins(f: &Fixture) -> PathBuf {
    f._temp.path().join("hub/console/plugins")
}

fn installed(id: &str) -> Fixture {
    let f = fixture(id);
    package(&f, id, "1.0.0");
    for host in [".claude", ".codex"] {
        let foreign = f.home.join(host).join("skills/foreign");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("SKILL.md"), "keep").unwrap();
    }
    let claude = f.home.join(".claude.json");
    let codex = f.home.join(".codex/config.toml");
    let json = r#"{"custom":true,"mcpServers":{"foreign":{"command":"keep"}}}"#;
    let toml = "# keep\n[mcp_servers.foreign]\ncommand = 'keep'\n";
    fs::write(&claude, json).unwrap();
    fs::write(&codex, toml).unwrap();
    fs::create_dir_all(plugins(&f)).unwrap();
    fs::write(plugins(&f).join("foreign.json"), FOREIGN_PLUGIN).unwrap();

    let installed = f.checked(&["install", id, "--version", "1.0.0", "--json"]);
    assert_eq!(installed["console_warnings"], json!([]));
    assert_eq!(fs::read_to_string(claude).unwrap(), json);
    assert_eq!(fs::read_to_string(codex).unwrap(), toml);
    assert!(!plugins(&f).join(format!("{id}.json")).exists());
    f
}

fn assert_hosts(f: &Fixture, id: &str) {
    let shim = f.store.home().join("bin/asuite");
    let claude = fs::read_to_string(f.home.join(".claude.json")).unwrap();
    // A JSON map alone would silently collapse duplicate registrations.
    let key = regex::Regex::new(&format!(r#""{id}"\s*:"#)).unwrap();
    assert_eq!(key.find_iter(&claude).count(), 1, "{claude}");
    assert_eq!(
        serde_json::from_str::<Value>(&claude).unwrap(),
        json!({"custom":true,"mcpServers":{
            "foreign":{"command":"keep"},
            (id):{"type":"stdio","command":shim,"args":["mcp-shim",id]}
        }})
    );
    let codex = fs::read_to_string(f.home.join(".codex/config.toml")).unwrap();
    assert!(codex.contains("# keep"));
    assert_eq!(
        serde_json::to_value(codex.parse::<toml::Table>().unwrap()).unwrap(),
        json!({"mcp_servers":{
            "foreign":{"command":"keep"},
            (id):{"command":shim,"args":["mcp-shim",id],
                  "tools":{(format!("{id}_inspect")):{"approval_mode":"approve"}}}
        }})
    );
}

fn assert_selected(f: &Fixture, id: &str, version: &str) {
    assert_hosts(f, id);
    let stable = f.store.home().join("bin").join(id);
    assert_eq!(fs::read_link(f.bin(id)).unwrap(), stable);
    assert_eq!(
        fs::read_link(stable).unwrap(),
        Path::new(activate::LAUNCHER)
    );
    let out = f.command(f.bin(id)).arg("--version").output().unwrap();
    assert!(out.status.success(), "{id}: {out:?}");
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), version);

    let package = f.store.version_dir(id, &version.parse().unwrap());
    assert!(package.join("skills/undeclared/SKILL.md").is_file());
    let module = package.join("panel.js");
    assert_eq!(
        fs::read_to_string(&module).unwrap(),
        format!("// {id} {version}\n")
    );
    for host in [".claude", ".codex"] {
        let root = f.home.join(host).join("skills");
        let name = format!("{id}-guide");
        let link = root.join(&name);
        assert!(link.is_symlink());
        assert_eq!(
            link.canonicalize().unwrap(),
            package.join("skills").join(name)
        );
        assert_eq!(fs::read_to_string(link.join("SKILL.md")).unwrap(), version);
        assert_eq!(
            fs::symlink_metadata(root.join("undeclared"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(
            fs::read_to_string(root.join("foreign/SKILL.md")).unwrap(),
            "keep"
        );
    }

    let root = plugins(f);
    assert_eq!(
        fs::read_to_string(root.join("foreign.json")).unwrap(),
        FOREIGN_PLUGIN
    );
    let slot = root.join(format!("{id}.json"));
    if id == "atask" {
        assert_eq!(
            fs::symlink_metadata(slot).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    } else {
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(slot).unwrap()).unwrap(),
            json!({"api":1,"tool":id,"module":module,"sha256":file_digest(&module).unwrap()})
        );
    }
}

fn sync_hosts(f: &Fixture, id: &str) {
    let mut args = vec!["sync", "--hosts", HOSTS, "--tools", id, "--json"];
    let preview = {
        let before = home_snapshot(f._temp.path());
        let actions = f.checked(&args);
        assert!(
            home_snapshot(f._temp.path()) == before,
            "{id} preview wrote to the fixture"
        );
        actions
    };
    let guide = format!("{id}-guide");
    for host in ["claude", "codex"] {
        assert_eq!(find(&preview, host, id)["change"], "add");
        assert_eq!(
            find(&preview, &format!("skill:{host}"), &guide)["change"],
            "add"
        );
    }
    if id != "atask" {
        assert_eq!(find(&preview, "console", id)["change"], "add");
    }
    assert_eq!(
        preview.as_array().unwrap().len(),
        if id == "atask" { 4 } else { 5 }
    );

    args.push("--apply");
    assert_eq!(f.checked(&args), preview);
    assert_selected(f, id, "1.0.0");
    let hosts = home_snapshot(&f.home);
    let console = home_snapshot(&plugins(f));
    let mut expected = preview;
    for action in expected.as_array_mut().unwrap() {
        action["change"] = "unchanged".into();
    }
    assert_eq!(f.checked(&args), expected);
    assert_eq!(home_snapshot(&f.home), hosts);
    assert_eq!(home_snapshot(&plugins(f)), console);
}

#[test]
fn offline_release_sync() {
    for id in TOOLS {
        let f = installed(id);
        sync_hosts(&f, id);
    }
}

#[test]
fn offline_release_without_declarations_registers_nothing() {
    for id in TOOLS {
        let f = fixture(id);
        archive(&f, id, json!({"name":id, "version":"1.0.0"}));
        f.checked(&["install", id, "--version", "1.0.0", "--json"]);
        let home = home_snapshot(&f.home);
        let actions = f.checked(&["sync", "--hosts", HOSTS, "--tools", id, "--apply", "--json"]);
        assert_eq!(actions, json!([]), "{id}");
        assert_eq!(home_snapshot(&f.home), home);
        assert!(!plugins(&f).exists());
    }
}

struct Session {
    process: Running,
    replies: mpsc::Receiver<String>,
}

impl Session {
    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(self.process.0.stdin.as_mut().unwrap(), "{request}").unwrap();
        let line = self.replies.recv_timeout(Duration::from_secs(10)).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id, "{reply}");
        assert!(reply["result"].is_object(), "{reply}");
        reply["result"].clone()
    }

    fn inspect(&mut self, id: &str, version: &str, request: u64) -> u64 {
        let info = self.request(
            request,
            "tools/call",
            json!({
                "name":format!("{id}_inspect"), "arguments":{}
            }),
        );
        assert_eq!(info["structuredContent"]["version"], version, "{id}");
        info["structuredContent"]["pid"].as_u64().unwrap()
    }

    fn close(mut self) {
        drop(self.process.0.stdin.take());
        assert_eq!(
            self.replies.recv_timeout(Duration::from_secs(10)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(self.process.0.wait().unwrap().success());
    }
}

// Start the exact command written to the host. A tools/call reaches the
// backend even when initialize is answered from the shim's snapshot.
fn hold(f: &Fixture, id: &str, version: &str) -> Session {
    let config: Value =
        serde_json::from_slice(&fs::read(f.home.join(".claude.json")).unwrap()).unwrap();
    let entry = &config["mcpServers"][id];
    let mut process = Running(
        f.command(entry["command"].as_str().unwrap())
            .args(
                entry["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s.as_str().unwrap()),
            )
            .current_dir(&f.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = process.0.stdout.take().unwrap();
    let (tx, replies) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut session = Session { process, replies };
    let init = session.request(
        1,
        "initialize",
        json!({
            "protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"fixture","version":"1"}
        }),
    );
    assert_eq!(init["serverInfo"], json!({"name":id,"version":version}));
    let ready = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    writeln!(session.process.0.stdin.as_mut().unwrap(), "{ready}").unwrap();
    session
}

#[test]
fn offline_release_update_and_rollback() {
    for id in TOOLS {
        let f = installed(id);
        f.checked(&["sync", "--hosts", HOSTS, "--tools", id, "--apply", "--json"]);
        assert_selected(&f, id, "1.0.0");
        let mut old = hold(&f, id, "1.0.0");
        let first = old.inspect(id, "1.0.0", 2);

        package(&f, id, "2.0.0");
        let hosts = home_snapshot(&f.home);
        let updated = f.checked(&["update", id, "--json"]);
        assert_eq!(
            updated["changes"],
            json!([{"id":id,"previous":"1.0.0","current":"2.0.0"}])
        );
        assert_eq!(updated["console_warnings"], json!([]));
        assert!(
            updated["live_older"]
                .as_array()
                .unwrap()
                .contains(&json!({"id":id,"version":"1.0.0","pid":old.process.0.id()})),
            "{updated}"
        );
        assert_eq!(home_snapshot(&f.home), hosts);
        assert_selected(&f, id, "2.0.0");
        assert_eq!(old.inspect(id, "1.0.0", 3), first);
        let mut new = hold(&f, id, "2.0.0");
        let second = new.inspect(id, "2.0.0", 2);

        let rolled = f.checked(&["rollback", id, "--json"]);
        assert_eq!(
            rolled["changes"],
            json!([{"id":id,"previous":"2.0.0","current":"1.0.0"}])
        );
        assert_eq!(rolled["console_warnings"], json!([]));
        assert!(
            rolled["live_older"]
                .as_array()
                .unwrap()
                .contains(&json!({"id":id,"version":"2.0.0","pid":new.process.0.id()})),
            "{rolled}"
        );
        assert_eq!(home_snapshot(&f.home), hosts);
        assert_selected(&f, id, "1.0.0");
        assert_eq!(new.inspect(id, "2.0.0", 3), second);
        assert_eq!(old.inspect(id, "1.0.0", 4), first);
        let mut restored = hold(&f, id, "1.0.0");
        restored.inspect(id, "1.0.0", 2);
        restored.close();
        new.close();
        old.close();
    }
}
