//! `asuite mcp-shim ahub` replays the relay fixtures vendored from agent-hub
//! (contracts/agent-hub-relay-v1) and delivers a hub push to one session only
//! (spec #5 AC6). Everything runs against a fixture endpoint in a temporary
//! directory; no real hub or host config is touched.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const CONTRACT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../contracts/agent-hub-relay-v1"
);
const PEER_SESSION: &str = "feedface-0000-4000-8000-000000000001";

type Lines = Arc<Mutex<Vec<String>>>;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    project: PathBuf,
    state: PathBuf,
    socket: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // Short base: Unix socket paths are limited to about 100 bytes.
        let dir = tempfile::Builder::new()
            .prefix("ahr-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let project = root.join("project");
        let state = project.join(".agenthub/state");
        fs::create_dir_all(&state).unwrap();
        fs::write(project.join(".agenthub/config.json"), "{}").unwrap();
        fs::write(state.join("control-token"), "synthetic\n").unwrap();
        let run = root.join("hub/run/p1");
        fs::create_dir_all(&run).unwrap();
        fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = run.join("mcp.sock");
        Self {
            _dir: dir,
            root,
            project,
            state,
            socket,
        }
    }

    fn status(&self, instance: &str, serving: bool) {
        let status = serde_json::json!({
            "projectId": "p1", "instanceId": instance, "cwd": self.project,
            "mcpServing": serving, "mcpSocket": self.socket,
        });
        fs::write(self.state.join("status.json"), status.to_string()).unwrap();
    }

    /// Serve the endpoint: each accepted connection is recorded, and its lines
    /// are appended to `lines`.
    fn endpoint(&self, lines: Lines) -> Arc<Mutex<Vec<UnixStream>>> {
        let listener = UnixListener::bind(&self.socket).unwrap();
        fs::set_permissions(&self.socket, fs::Permissions::from_mode(0o600)).unwrap();
        let connections = Arc::new(Mutex::new(Vec::new()));
        let accepted = connections.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                accepted.lock().unwrap().push(stream.try_clone().unwrap());
                let lines = lines.clone();
                thread::spawn(move || {
                    for line in BufReader::new(stream).lines() {
                        let Ok(line) = line else { return };
                        lines.lock().unwrap().push(line);
                    }
                });
            }
        });
        connections
    }

    /// A stand-in `bun` for the legacy fallback: it checks it was started as
    /// `bun run <CLAUDE_PLUGIN_ROOT>/server.js` and answers as the bridge does.
    fn legacy_bridge(&self) -> PathBuf {
        let plugin = self.root.join("plugin");
        let bin = self.root.join("bin");
        fs::create_dir_all(&plugin).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::write(plugin.join("server.js"), "// fixture\n").unwrap();
        let bun = bin.join("bun");
        fs::write(
            &bun,
            format!(
                "#!/bin/sh\n[ \"$1\" = run ] && [ \"$2\" = '{}' ] || exit 9\nwhile read -r line; do\n  id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n  printf '{{\"result\":{{}},\"jsonrpc\":\"2.0\",\"id\":%s}}\\n' \"$id\"\ndone\n",
                plugin.join("server.js").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&bun, fs::Permissions::from_mode(0o755)).unwrap();
        plugin
    }

    fn spawn(&self, peer: &str, plugin: Option<&Path>) -> (Child, ChildStdin, Lines, Lines) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_asuite"));
        command
            .args(["mcp-shim", "ahub"])
            .current_dir(&self.project)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.root.join("bin").display()),
            )
            .env("HOME", self.root.join("home"))
            .env("AGENTHUB_HOME", self.root.join("hub"))
            .env("AGENT_SUITE_HOME", self.root.join("suite"))
            .env("AGENTHUB_PROJECT_DIR", &self.project)
            .env("AGENTHUB_STATE_DIR", &self.state)
            .env("AGENTHUB_PEER_ID", peer)
            .env("AGENTHUB_MODE", "tools")
            .env("CLAUDE_CONFIG_DIR", self.native_home())
            .env("CLAUDE_CODE_SESSION_ID", PEER_SESSION)
            .env("AGENTHUB_LAUNCH_ID", "fixture-launch")
            .env("AGENTHUB_PERMISSION_TOOL", "1")
            .env("AGENTHUB_DELIVERY_ONLY", "true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(plugin) = plugin {
            command.env("CLAUDE_PLUGIN_ROOT", plugin);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = collect(child.stdout.take().unwrap());
        let stderr = collect(child.stderr.take().unwrap());
        (child, stdin, stdout, stderr)
    }

    fn native_home(&self) -> PathBuf {
        self.root.join("home/fixture-native-home")
    }
}

fn collect(stream: impl std::io::Read + Send + 'static) -> Lines {
    let lines: Lines = Arc::default();
    let sink = lines.clone();
    thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { return };
            sink.lock().unwrap().push(line);
        }
    });
    lines
}

fn nth(lines: &Lines, index: usize, context: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(line) = lines.lock().unwrap().get(index) {
            return line.clone();
        }
        assert!(Instant::now() < deadline, "timed out waiting for {context}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Let the relay read a readiness reply before the host writes again; the
/// socket and stdin readers are separate threads with no mutual order.
fn settle() {
    thread::sleep(Duration::from_millis(200));
}

fn json_body(path: &Path) -> String {
    let quoted = serde_json::to_string(&path.to_string_lossy()).unwrap();
    quoted[1..quoted.len() - 1].to_owned()
}

fn replay(scenario: &str) {
    let fixture = Fixture::new();
    let endpoint_lines: Lines = Arc::default();
    let absent = scenario == "absent-endpoint";
    let connections = if absent {
        fixture.status("first", false);
        None
    } else {
        fixture.status("first", true);
        Some(fixture.endpoint(endpoint_lines.clone()))
    };
    let plugin = fixture.legacy_bridge();
    let (mut child, mut stdin, stdout, stderr) = fixture.spawn("codex", Some(&plugin));
    let mut values = vec![
        ("PID", child.id().to_string()),
        ("PPID", std::process::id().to_string()),
        ("PROJECT", json_body(&fixture.project)),
        ("HOME", json_body(&fixture.native_home())),
        ("TOKEN", "synthetic".to_owned()),
    ];
    let expand = |line: &str, values: &[(&str, String)]| {
        values.iter().fold(line.to_owned(), |line, (key, value)| {
            line.replace(&format!("{{{{{key}}}}}"), value)
        })
    };
    let mut checked = [0usize; 3];
    let transcript =
        fs::read_to_string(format!("{CONTRACT}/test/fixtures/relay/{scenario}.txt")).unwrap();
    for (index, row) in transcript.trim_end().lines().enumerate() {
        let context = format!("{scenario}:{} {row}", index + 1);
        let (direction, line) = row.split_once(' ').unwrap();
        let active = || {
            connections
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .try_clone()
                .unwrap()
        };
        match direction {
            "host>" => writeln!(stdin, "{}", expand(line, &values)).unwrap(),
            "endpoint>" => {
                writeln!(active(), "{}", expand(line, &values)).unwrap();
                // The transcript means the relay is ready before the next
                // host line.
                if line.contains("{{READY_ID}}") {
                    settle();
                }
            }
            "control" => {
                if line == "replace" {
                    fixture.status("replacement", true);
                } else {
                    assert_eq!(line, "drop", "{context}");
                }
                active().shutdown(std::net::Shutdown::Both).unwrap();
            }
            "endpoint<" | "host<" | "stderr<" => {
                let (slot, lines) = match direction {
                    "endpoint<" => (0, &endpoint_lines),
                    "host<" => (1, &stdout),
                    _ => (2, &stderr),
                };
                let actual = nth(lines, checked[slot], &context);
                checked[slot] += 1;
                if line.contains("{{READY_ID}}")
                    && !values.iter().any(|(key, _)| *key == "READY_ID")
                {
                    let id: serde_json::Value = serde_json::from_str(&actual).unwrap();
                    let id = id["id"].as_str().unwrap().to_owned();
                    let uuid = id.strip_prefix("ahub-relay-").unwrap();
                    assert_eq!(uuid.len(), 36, "{context}");
                    values.push(("READY_ID", id));
                }
                assert_eq!(actual, expand(line, &values), "{context}");
            }
            other => panic!("unknown transcript direction {other}"),
        }
    }
    drop(stdin);
    assert!(child.wait().unwrap().success(), "{scenario}: relay exit");
    for (slot, lines) in [(0, &endpoint_lines), (1, &stdout)] {
        assert_eq!(
            lines.lock().unwrap().len(),
            checked[slot],
            "{scenario}: unexpected extra lines"
        );
    }
}

#[test]
fn contract_probe_prints_the_version_only() {
    let output = Command::new(env!("CARGO_BIN_EXE_asuite"))
        .args(["mcp-shim", "ahub", "--contract"])
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"1\n");
}

#[test]
fn vendored_contract_matches_its_manifest() {
    let status = Command::new("shasum")
        .args(["-a", "256", "-c", "--quiet", "SHA256SUMS"])
        .current_dir(CONTRACT)
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn replays_normal() {
    replay("normal");
}

#[test]
fn replays_reconnect() {
    replay("reconnect");
}

#[test]
fn replays_daemon_replacement() {
    replay("daemon-replacement");
}

#[test]
fn replays_refusal() {
    replay("refusal");
}

#[test]
fn replays_terminal_close() {
    replay("terminal-close");
}

#[test]
fn replays_absent_endpoint() {
    replay("absent-endpoint");
}

#[test]
fn missing_plugin_root_is_named_without_reading_stdin() {
    let fixture = Fixture::new();
    fixture.status("first", false);
    let (mut child, _stdin, _stdout, stderr) = fixture.spawn("codex", None);
    assert!(!child.wait().unwrap().success());
    assert_eq!(
        nth(&stderr, 0, "bridge unavailable"),
        "[agent-hub] legacy bridge unavailable: CLAUDE_PLUGIN_ROOT is not set or server.js is unreadable"
    );
}

/// AC6: a hub push sent to one session arrives on that session's stdout and
/// on no other.
#[test]
fn hub_push_reaches_only_its_session() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let endpoint_lines: Lines = Arc::default();
    let connections = fixture.endpoint(endpoint_lines.clone());
    let mut sessions = Vec::new();
    for (index, peer) in ["codex", "kimi"].into_iter().enumerate() {
        let session = fixture.spawn(peer, None);
        // Hello then readiness ping, per connection.
        let ping = nth(&endpoint_lines, index * 2 + 1, "readiness ping");
        let id: serde_json::Value = serde_json::from_str(&ping).unwrap();
        let stream = connections.lock().unwrap()[index].try_clone().unwrap();
        writeln!(
            &stream,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":id["id"],"result":{}})
        )
        .unwrap();
        settle();
        sessions.push((session, stream));
    }
    // Both sessions are serving once they answer a ping.
    for (index, ((_, stdin, stdout, _), stream)) in sessions.iter_mut().enumerate() {
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":7,"method":"ping"}}"#).unwrap();
        let forwarded = nth(&endpoint_lines, 4 + index, "forwarded ping");
        assert_eq!(forwarded, r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#);
        writeln!(stream, r#"{{"jsonrpc":"2.0","id":7,"result":{{}}}}"#).unwrap();
        assert_eq!(
            nth(stdout, 0, "ping reply"),
            r#"{"jsonrpc":"2.0","id":7,"result":{}}"#
        );
    }
    let push = r#"{"jsonrpc":"2.0","method":"notifications/claude/channel","params":{"content":"fixture push","meta":{"to":"codex"}}}"#;
    writeln!(&sessions[0].1, "{push}").unwrap();
    assert_eq!(
        nth(&sessions[0].0.2, 1, "push on the addressed session"),
        push
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        sessions[1].0.2.lock().unwrap().len(),
        1,
        "push leaked to another session"
    );
    for ((mut child, stdin, _, _), _) in sessions {
        drop(stdin);
        assert!(child.wait().unwrap().success());
    }
}

/// A silent endpoint (accepts, never answers) selects the legacy bridge
/// within the startup bound instead of hanging.
#[test]
fn silent_endpoint_falls_back_within_the_startup_bound() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let _connections = fixture.endpoint(Arc::default());
    let plugin = fixture.legacy_bridge();
    let started = Instant::now();
    let (mut child, mut stdin, stdout, _) = fixture.spawn("codex", Some(&plugin));
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":3,"method":"ping"}}"#).unwrap();
    assert_eq!(
        nth(&stdout, 0, "bridge reply"),
        r#"{"result":{},"jsonrpc":"2.0","id":3}"#
    );
    assert!(started.elapsed() < Duration::from_secs(6));
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// A channel-mode relay for a non-default peer with a declared project may be
/// a managed extra instance; the bundled relay resolves it, so the native
/// relay hands over without connecting.
#[test]
fn declared_extra_instance_uses_the_bundled_relay() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let endpoint_lines: Lines = Arc::default();
    let connections = fixture.endpoint(endpoint_lines.clone());
    let plugin = fixture.legacy_bridge();
    let mut command = Command::new(env!("CARGO_BIN_EXE_asuite"));
    let mut child = command
        .args(["mcp-shim", "ahub"])
        .current_dir(&fixture.project)
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", fixture.root.join("bin").display()),
        )
        .env("HOME", fixture.root.join("home"))
        .env("AGENTHUB_PROJECT_DIR", &fixture.project)
        .env("AGENTHUB_STATE_DIR", &fixture.state)
        .env("AGENTHUB_PEER_ID", "reviewer-2")
        .env("CLAUDE_PLUGIN_ROOT", &plugin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = collect(child.stdout.take().unwrap());
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":3,"method":"ping"}}"#).unwrap();
    assert_eq!(
        nth(&stdout, 0, "bridge reply"),
        r#"{"result":{},"jsonrpc":"2.0","id":3}"#
    );
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(connections.lock().unwrap().is_empty());
}

/// A call sent after the relay handled a terminal refusal is unsent: it gets the
/// rendered tool content with the detach marker. (A call that reaches the
/// relay before the refusal was already sent and gets -32000, as the contract
/// says; the test therefore synchronizes on the stderr terminal line.)
#[test]
fn call_right_after_terminal_refusal_gets_tool_content() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let endpoint_lines: Lines = Arc::default();
    let connections = fixture.endpoint(endpoint_lines.clone());
    let (mut child, mut stdin, stdout, stderr) = fixture.spawn("codex", None);
    let ping = nth(&endpoint_lines, 1, "readiness ping");
    let id: serde_json::Value = serde_json::from_str(&ping).unwrap();
    let stream = connections.lock().unwrap()[0].try_clone().unwrap();
    writeln!(
        &stream,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":id["id"],"result":{}})
    )
    .unwrap();
    settle();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"ping"}}"#).unwrap();
    nth(&endpoint_lines, 2, "forwarded ping");
    writeln!(&stream, r#"{{"jsonrpc":"2.0","id":1,"result":{{}}}}"#).unwrap();
    nth(&stdout, 0, "ping reply");
    writeln!(
        &stream,
        r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32000,"message":"x","data":{{"closeCode":4405}}}}}}"#
    )
    .unwrap();
    assert_eq!(
        nth(&stderr, 0, "terminal reason"),
        "[agent-hub] stopped reconnecting: detached by the person"
    );
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"t","arguments":{{}}}}}}"#).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&nth(&stdout, 1, "call reply")).unwrap();
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// An endpoint request that reuses a host id does not settle the host call:
/// a lost socket still answers it with the outcome-unknown error.
#[test]
fn endpoint_request_with_a_host_id_leaves_the_call_pending() {
    let fixture = Fixture::new();
    fixture.status("first", true);
    let endpoint_lines: Lines = Arc::default();
    let connections = fixture.endpoint(endpoint_lines.clone());
    let (mut child, mut stdin, stdout, _) = fixture.spawn("codex", None);
    let ping = nth(&endpoint_lines, 1, "readiness ping");
    let id: serde_json::Value = serde_json::from_str(&ping).unwrap();
    let stream = connections.lock().unwrap()[0].try_clone().unwrap();
    writeln!(
        &stream,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":id["id"],"result":{}})
    )
    .unwrap();
    settle();
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"t","arguments":{{}}}}}}"#).unwrap();
    nth(&endpoint_lines, 2, "forwarded call");
    let request = r#"{"jsonrpc":"2.0","id":5,"method":"roots/list"}"#;
    writeln!(&stream, "{request}").unwrap();
    assert_eq!(nth(&stdout, 0, "endpoint request"), request);
    stream.shutdown(std::net::Shutdown::Both).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&nth(&stdout, 1, "lost call")).unwrap();
    assert_eq!(reply["id"], 5);
    assert_eq!(reply["error"]["code"], -32000, "{reply}");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[path = "hub_relay/pending.rs"]
mod pending;

#[path = "hub_relay/backlog.rs"]
mod backlog;
