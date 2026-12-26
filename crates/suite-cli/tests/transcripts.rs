use semver::Version;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use suite_catalog::{
    catalog::Catalog,
    manifest::Manifest,
    store::{StagedPackage, Store},
};
use tempfile::TempDir;

const VERSION: &str = "1.0.0";
const SOCKET_SENTINEL: &[u8] = b"occupied by a non-socket";
const FALLBACK_MESSAGE: &str = "serving this session with a stdio backend";
const FIXTURES: &str = "../../tests/transcripts/v1";
/// No snapshot answers this method, so its reply shows that the backend runs.
const READY: &[u8] =
    b"{\"jsonrpc\":\"2.0\",\"id\":\"backend-ready\",\"method\":\"fixture/ready\"}\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transport {
    Stdio,
    BlockedSocket,
    Shared,
}

struct InstalledFixture {
    _temp: TempDir,
    home: PathBuf,
    suite: PathBuf,
    id: String,
    version: Version,
    blocked_socket: Option<PathBuf>,
    transport: Transport,
}

impl InstalledFixture {
    fn new(
        id: &str,
        server_name: &str,
        initialize: Value,
        tools: Value,
        server_discover: Value,
        stateless_tools: Value,
        transport: Transport,
    ) -> Self {
        let metadata = if transport == Transport::Shared {
            serde_json::from_str(family_release_manifest(id)).unwrap()
        } else {
            json!({
                "version": VERSION,
                "mcp": {
                    "server": id,
                    "tools": [],
                    "shared": transport == Transport::BlockedSocket
                }
            })
        };
        let manifest = Manifest::parse(&serde_json::to_vec(&metadata).unwrap()).unwrap();
        let version = manifest.version.clone();
        // Keep the versioned path within the macOS Unix-socket limit.
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let home = temp.path().join("home");
        let suite = temp.path().join("suite");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&suite).unwrap();
        fs::set_permissions(&suite, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            suite.join("catalog.toml"),
            format!(
                "version = 1\n\n[[tools]]\nid = \"{id}\"\nkind = \"release\"\nsource = \"fixture/{id}\"\npin = \"{version}\"\nbinaries = [\"{id}\"]\nmcp = {{ server = \"{id}\" }}\n"
            ),
        )
        .unwrap();

        let store = Store::new(&suite);
        let catalog = Catalog::load(&suite).unwrap();
        let tool = catalog.get(id).unwrap();
        let backend = include_str!("../../../tests/transcripts/replay-backend.py");
        let default_config = json!({
            "tool": id,
            "version": version,
            "env": metadata["mcp"]["env"],
            "initialize": initialize,
            "tools": tools,
            "serverDiscover": server_discover,
            "statelessTools": stateless_tools,
            "serverInfo": { "name": server_name, "version": "fixture" },
            "expected": []
        });
        store
            .install_staged(tool, &version, |root| {
                let program = root.join("server.py");
                fs::write(&program, backend)?;
                fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
                fs::write(
                    root.join("server.json"),
                    serde_json::to_vec(&default_config)?,
                )?;
                Ok(StagedPackage {
                    binaries: [(id.to_owned(), PathBuf::from("server.py"))].into(),
                    manifest: Some(manifest),
                    ..StagedPackage::default()
                })
            })
            .unwrap();

        let install = Command::new(env!("CARGO_BIN_EXE_asuite"))
            .args(["install", id, "--version", &version.to_string()])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &home)
            .env("AGENT_SUITE_HOME", &suite)
            .env("AGENTHUB_HOME", temp.path().join("hub"))
            .output()
            .unwrap();
        assert!(
            install.status.success(),
            "install fixture {id}: {}",
            String::from_utf8_lossy(&install.stderr)
        );
        let snapshot = suite
            .join("snapshots")
            .join(id)
            .join(format!("{version}.json"));
        let captured: Value = serde_json::from_slice(&fs::read(snapshot).unwrap()).unwrap();
        assert_eq!(captured["lazy"], true, "{id} fixture snapshot");

        let blocked_socket = (transport == Transport::BlockedSocket).then(|| {
            let path = suite_mux::prepare_socket_path(&suite, id, VERSION).unwrap();
            fs::write(&path, SOCKET_SENTINEL).unwrap();
            path
        });

        Self {
            _temp: temp,
            home,
            suite,
            id: id.into(),
            version,
            blocked_socket,
            transport,
        }
    }

    fn run_shim(&self, input: &[u8], expected_count: usize, case_file: &Path) -> Output {
        self.run_process(
            env!("CARGO_BIN_EXE_asuite"),
            &["mcp-shim", &self.id],
            input,
            expected_count,
            Some(case_file),
        )
    }

    fn run_direct(&self, input: &[u8], expected_count: usize, case_file: &Path) -> Output {
        let backend = self
            .suite
            .join("pkgs")
            .join(&self.id)
            .join(self.version.to_string())
            .join("server.py");
        self.run_process(
            backend.to_str().unwrap(),
            &["mcp"],
            input,
            expected_count,
            Some(case_file),
        )
    }

    fn run_process(
        &self,
        program: &str,
        args: &[&str],
        input: &[u8],
        expected_count: usize,
        case_file: Option<&Path>,
    ) -> Output {
        let mut command = Command::new(program);
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.home)
            .env("AGENT_SUITE_HOME", &self.suite)
            .env("AGENTHUB_HOME", self._temp.path().join("hub"));
        if let Some(case_file) = case_file {
            command
                .current_dir(case_file.parent().unwrap())
                .env("ASUITE_TRANSCRIPT_CASE_CONFIG", case_file);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (sender, receiver) = mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).split(b'\n') {
                let Ok(bytes) = line else { break };
                if bytes.is_empty() {
                    continue;
                }
                let mut line = String::from_utf8_lossy(&bytes).into_owned();
                line.push('\n');
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let next = || receiver.recv_timeout(Duration::from_secs(10)).ok();
        let mut stdin = child.stdin.take().unwrap();
        // The end of the input starts the shim's shutdown grace period. Input
        // that only ends there must not also have to start the backend in it.
        let terminated = input.ends_with(b"\n");
        if !terminated {
            stdin.write_all(READY).unwrap();
            let ready: Value = serde_json::from_str(&next().unwrap()).unwrap();
            // The shim answers for a backend that is gone with another code.
            assert_eq!(
                (&ready["id"], &ready["error"]["code"]),
                (&json!("backend-ready"), &json!(-32601)),
                "{ready}"
            );
        }
        stdin.write_all(input).unwrap();
        stdin.flush().unwrap();
        let mut lines = Vec::new();
        if terminated {
            // A missing response ends the input here, so that the caller can
            // report it with the backend's stderr.
            lines.extend((0..expected_count).map_while(|_| next()));
        }
        drop(stdin);
        let status = wait(&mut child);
        reader.join().unwrap();
        lines.extend(receiver.try_iter());
        let mut stderr = Vec::new();
        if let Some(mut stream) = child.stderr.take() {
            stream.read_to_end(&mut stderr).unwrap();
        }
        Output {
            status,
            stdout: lines.concat().into_bytes(),
            stderr,
        }
    }
}

fn wait(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the process did not end after the end of its input");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn rows(file: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURES)
        .join(file);
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn transcript_bytes(input: &Value) -> Vec<u8> {
    match input {
        Value::String(input) => input.as_bytes().to_vec(),
        Value::Array(bytes) => bytes
            .iter()
            .map(|byte| byte.as_u64().expect("fixture input byte") as u8)
            .collect(),
        Value::Object(repetition) => {
            let repeated = repetition["repeat"].as_str().unwrap();
            let count = repetition["count"].as_u64().unwrap() as usize;
            let suffix = repetition["suffix"].as_str().unwrap();
            (repeated.repeat(count) + suffix).into_bytes()
        }
        _ => panic!("unsupported transcript input: {input}"),
    }
}

fn messages(stream: &str) -> Vec<Value> {
    stream
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn expected_stream(case: &Value) -> &str {
    case.get("packageOutput")
        .and_then(Value::as_str)
        .or_else(|| case.get("output").and_then(Value::as_str))
        .unwrap()
}

fn case_config(case: &Value) -> Value {
    let expected = messages(expected_stream(case));
    json!({ "expected": expected, "startDelay": case["startDelay"].as_f64().unwrap_or(0.0) })
}

fn run_case(fixture: &InstalledFixture, temp: &TempDir, index: usize, case: &Value) -> bool {
    let case_dir = temp.path().join(format!("case-{index}"));
    fs::create_dir(&case_dir).unwrap();
    let config_path = case_dir.join("case.json");
    fs::write(
        &config_path,
        serde_json::to_vec(&case_config(case)).unwrap(),
    )
    .unwrap();
    let input = transcript_bytes(&case["input"]);
    let expected_count = messages(expected_stream(case)).len();
    let direct = fixture.run_direct(&input, expected_count, &config_path);
    assert!(
        direct.status.success(),
        "{} direct backend: {}",
        case["id"].as_str().unwrap(),
        String::from_utf8_lossy(&direct.stderr)
    );
    assert_eq!(
        messages(String::from_utf8_lossy(&direct.stdout).as_ref()),
        messages(expected_stream(case)),
        "{} direct backend",
        case["id"].as_str().unwrap()
    );
    let output = fixture.run_shim(&input, expected_count, &config_path);
    assert!(
        output.status.success(),
        "{}: {}",
        case["id"].as_str().unwrap(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_recorded(case, fixture.transport, &output);
    let fell_back = String::from_utf8_lossy(&output.stderr).contains(FALLBACK_MESSAGE);
    if let Some(path) = &fixture.blocked_socket {
        assert_eq!(fs::read(path).unwrap(), SOCKET_SENTINEL);
    } else {
        assert!(
            !fell_back,
            "{} fell back to stdio: {}",
            case["id"],
            String::from_utf8_lossy(&output.stderr)
        );
        if fixture.transport == Transport::Stdio {
            assert!(!fixture.suite.join("run/mcp").exists());
        }
    }
    fell_back
}

fn assert_recorded(case: &Value, transport: Transport, output: &Output) {
    let actual = String::from_utf8_lossy(&output.stdout);
    let parsed: Result<Vec<Value>, _> = actual.lines().map(serde_json::from_str).collect();
    assert!(
        parsed.is_ok_and(|parsed| parsed == messages(expected_stream(case))),
        "{} shim output over {transport:?} differs from the recorded responses: {actual}\nshim stderr: {}",
        case["id"].as_str().unwrap(),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_mismatch_names_the_transport_and_the_shim_stderr() {
    let case = json!({"id": "case-1", "output": "{\"id\":1}\n"});
    for stdout in ["{\"id\":2}\n", "{\"id\":", ""] {
        let output = Output {
            status: ExitStatus::default(),
            stdout: stdout.into(),
            stderr: b"backend log".to_vec(),
        };
        let failure =
            std::panic::catch_unwind(|| assert_recorded(&case, Transport::Shared, &output))
                .unwrap_err();
        assert_eq!(
            failure.downcast_ref::<String>().unwrap(),
            &format!(
                "case-1 shim output over Shared differs from the recorded responses: {stdout}\nshim stderr: backend log"
            )
        );
    }
}

fn family_release_manifest(tool: &str) -> &'static str {
    match tool {
        "amem" => include_str!("../../../contracts/fixtures/amem.manifest.json"),
        "vmem" => include_str!("../../../contracts/fixtures/vmem.manifest.json"),
        "ares" => include_str!("../../../contracts/fixtures/ares.manifest.json"),
        "adec" => include_str!("../../../contracts/fixtures/adec.manifest.json"),
        "arev" => include_str!("../../../contracts/fixtures/arev.manifest.json"),
        _ => unreachable!(),
    }
}

fn default_family_case<'a>(tool: &str, cases: &'a [Value]) -> &'a Value {
    let suffix = if tool == "adec" {
        "list-meta"
    } else {
        "invalid-arguments"
    };
    cases
        .iter()
        .find(|case| case["id"].as_str().unwrap().ends_with(suffix))
        .unwrap()
}

fn family_fixture(
    tool: &str,
    package_file: &str,
    tools_override: Option<&Value>,
    transport: Transport,
) -> InstalledFixture {
    let package_cases = rows(package_file);
    let default = default_family_case(tool, &package_cases);
    let initialize = messages(expected_stream(default))
        .into_iter()
        .find_map(|message| message.get("result").cloned())
        .unwrap();
    let tools = if let Some(tools) = tools_override {
        tools.clone()
    } else if tool == "adec" {
        // The recorded list includes schema fields absent from the fixture input.
        messages(expected_stream(default))
            .into_iter()
            .find_map(|message| message["result"].get("tools").cloned())
            .unwrap()
    } else {
        default["tools"].clone()
    };
    let server_name = match tool {
        "amem" => "amem",
        "vmem" => "vault-mem",
        "ares" => "agent-research",
        "arev" => "arev",
        "adec" => "adec",
        _ => unreachable!(),
    };
    let stateless = stateless_defaults();
    InstalledFixture::new(
        tool,
        server_name,
        initialize,
        tools,
        stateless.0,
        stateless.1,
        transport,
    )
}

fn stateless_defaults() -> (Value, Value) {
    let discovery = rows("2026-07-28.jsonl")
        .into_iter()
        .find(|case| case["id"] == "2026-07-28-discover-then-initialize")
        .unwrap();
    let discovery = messages(expected_stream(&discovery))
        .into_iter()
        .find_map(|message| {
            message
                .get("result")
                .filter(|result| result.get("supportedVersions").is_some())
                .cloned()
        })
        .unwrap();
    let list = rows("2026-07-28.jsonl")
        .into_iter()
        .find(|case| case["id"] == "2026-07-28-list-cache")
        .unwrap();
    let list = messages(expected_stream(&list))
        .into_iter()
        .find_map(|message| message.get("result").cloned())
        .unwrap();
    (discovery, list)
}

fn exercise_files(fixture: &InstalledFixture, files: &[&str]) -> bool {
    let temp = tempfile::tempdir().unwrap();
    let mut index = 0;
    let mut fell_back = false;
    for file in files {
        for case in rows(file) {
            fell_back |= run_case(fixture, &temp, index, &case);
            index += 1;
        }
    }
    fell_back
}

#[test]
fn family_mcp_transcripts_match_through_the_shim() {
    for transport in [
        Transport::Stdio,
        Transport::BlockedSocket,
        Transport::Shared,
    ] {
        exercise_family_transcripts(transport);
    }
}

fn exercise_family_transcripts(transport: Transport) {
    let mut verified_shared = false;
    for (tool, protocol_file, package_file) in [
        ("amem", "agent-mem-protocol.jsonl", "agent-mem.jsonl"),
        ("vmem", "vault-mem-protocol.jsonl", "vault-mem.jsonl"),
        (
            "ares",
            "agent-research-protocol.jsonl",
            "agent-research.jsonl",
        ),
        ("arev", "agent-review-protocol.jsonl", "agent-review.jsonl"),
        ("adec", "agent-decide-protocol.jsonl", "agent-decide.jsonl"),
    ] {
        if transport == Transport::Shared {
            let manifest = Manifest::parse(family_release_manifest(tool).as_bytes()).unwrap();
            if !manifest.mcp.is_some_and(|mcp| mcp.shared) {
                continue;
            }
        }
        let fixture = family_fixture(tool, package_file, None, transport);
        let mut fell_back = exercise_files(&fixture, &[protocol_file]);
        let temp = tempfile::tempdir().unwrap();
        let cases = rows(package_file);
        let default_tools = &default_family_case(tool, &cases)["tools"];
        for (index, case) in cases.iter().enumerate() {
            let custom = case
                .get("tools")
                .filter(|tools| *tools != default_tools)
                .map(|tools| family_fixture(tool, package_file, Some(tools), transport));
            fell_back |= run_case(custom.as_ref().unwrap_or(&fixture), &temp, index, case);
        }
        assert_eq!(
            fell_back,
            transport == Transport::BlockedSocket,
            "{tool} transcript fallback"
        );
        if transport == Transport::Shared {
            assert!(
                (0..cases.len()).any(|index| temp
                    .path()
                    .join(format!("case-{index}/case.shared"))
                    .exists()),
                "{tool} transcripts never reached the shared listener"
            );
            verified_shared = true;
        }
    }
    assert!(transport != Transport::Shared || verified_shared);
}

#[test]
fn a_slow_backend_answers_input_without_a_final_newline() {
    for transport in [
        Transport::Stdio,
        Transport::BlockedSocket,
        Transport::Shared,
    ] {
        let fixture = family_fixture("amem", "agent-mem.jsonl", None, transport);
        let temp = tempfile::tempdir().unwrap();
        let mut cases = rows("agent-mem-protocol.jsonl");
        cases.retain(|case| !transcript_bytes(&case["input"]).ends_with(b"\n"));
        assert!(!cases.is_empty());
        for (index, case) in cases.iter_mut().enumerate() {
            // Longer than the grace period of the shim.
            case["startDelay"] = json!(0.6);
            run_case(&fixture, &temp, index, case);
        }
    }
}

#[test]
fn the_shim_ends_after_eof_when_the_backend_does_not_answer() {
    for transport in [Transport::Stdio, Transport::Shared] {
        let fixture = family_fixture("amem", "agent-mem.jsonl", None, transport);
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("case.json");
        // The backend is ready, then stops reading at the input below. The
        // harness fails if the shim waits for it.
        fs::write(&config, br#"{"expected": [], "stall": 60}"#).unwrap();
        let output = fixture.run_shim(b"\xff", 0, &config);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{transport:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{transport:?}: {stderr}");
        assert!(!stderr.contains(FALLBACK_MESSAGE), "{stderr}");
        assert_eq!(
            temp.path().join("case.shared").exists(),
            transport == Transport::Shared
        );
    }
}

#[test]
fn stateless_mcp_transcripts_match_through_the_shim() {
    for transport in [Transport::Stdio, Transport::BlockedSocket] {
        exercise_stateless_transcripts(transport);
    }
}

fn exercise_stateless_transcripts(transport: Transport) {
    let (discovery, stateless_tools) = stateless_defaults();
    let fixture = InstalledFixture::new(
        "fixture",
        "fixture",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "fixture", "version": "1"}
        }),
        stateless_tools["tools"].clone(),
        discovery,
        stateless_tools,
        transport,
    );
    assert_eq!(
        exercise_files(&fixture, &["2026-07-28.jsonl"]),
        transport == Transport::BlockedSocket
    );
}
