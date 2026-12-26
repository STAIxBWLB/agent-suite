use semver::Version;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Output},
};
use suite_catalog::{
    catalog::Catalog,
    manifest::Manifest,
    store::{StagedPackage, Store},
};
use tempfile::TempDir;

#[path = "transcripts/cases.rs"]
mod cases;
#[path = "transcripts/process.rs"]
mod process;

use cases::{expected_stream, messages, rows, transcript_bytes};

const VERSION: &str = "1.0.0";
const SOCKET_SENTINEL: &[u8] = b"occupied by a non-socket";
const FALLBACK_MESSAGE: &str = "serving this session with a stdio backend";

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
        let captured = suite_shim::parse_snapshot(&fs::read(snapshot).unwrap()).unwrap();
        assert!(captured.lazy, "{id} fixture snapshot");
        if transport == Transport::Shared {
            assert!(
                captured
                    .socket
                    .is_some_and(|socket| socket.lazy && !socket.initialize.is_empty()),
                "{id} fixture missing socket handshake: {}",
                String::from_utf8_lossy(&install.stderr)
            );
        }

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
        process::run(&mut command, input, expected_count)
            .unwrap_or_else(|problem| panic!("{args:?} over {:?}: {problem}", self.transport))
    }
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
    assert_recorded(case, "direct backend", Transport::Stdio, &direct);
    let output = fixture.run_shim(&input, expected_count, &config_path);
    assert_recorded(case, "shim", fixture.transport, &output);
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

fn assert_recorded(case: &Value, source: &str, transport: Transport, output: &Output) {
    let id = case["id"].as_str().unwrap();
    let actual = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{id} {source} over {transport:?} failed with {}\n{source} stdout: {actual}\n{source} stderr: {stderr}",
        output.status
    );
    let parsed: Result<Vec<Value>, _> = actual.lines().map(serde_json::from_str).collect();
    assert!(
        (actual.is_empty() || actual.ends_with('\n'))
            && parsed.is_ok_and(|parsed| parsed == messages(expected_stream(case))),
        "{id} {source} output over {transport:?} differs from the recorded responses: {actual}\n{source} stderr: {stderr}"
    );
}

#[test]
fn a_mismatch_names_the_transport_and_the_shim_stderr() {
    let case = json!({"id": "case-1", "output": "{\"id\":1}\n"});
    for stdout in ["{\"id\":2}\n", "{\"id\":1}", "{\"id\":", ""] {
        let output = Output {
            status: ExitStatus::default(),
            stdout: stdout.into(),
            stderr: b"backend log".to_vec(),
        };
        let failure =
            std::panic::catch_unwind(|| assert_recorded(&case, "shim", Transport::Shared, &output))
                .unwrap_err();
        assert_eq!(
            failure.downcast_ref::<String>().unwrap(),
            &format!(
                "case-1 shim output over Shared differs from the recorded responses: {stdout}\nshim stderr: backend log"
            )
        );
    }
}

#[test]
fn a_reply_requires_its_final_newline() {
    let case = json!({"id": "case-1", "output": "{\"id\":1}\n"});
    let script = r#"read -r line
        case "$line" in
            *backend-ready*) echo '{"id":"backend-ready","error":{"code":-32601}}'; read -r line ;;
        esac
        printf '%s' '{"id":1}'"#;
    for input in ["{}\n", "{}"] {
        let output =
            process::run(Command::new("sh").args(["-c", script]), input.as_bytes(), 1).unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, br#"{"id":1}"#);
        assert!(
            std::panic::catch_unwind(|| assert_recorded(&case, "shim", Transport::Shared, &output))
                .is_err()
        );
    }
}

#[test]
fn a_failed_exit_names_the_transport_status_and_both_streams() {
    let case = json!({"id": "case-1", "output": "{\"id\":1}\n"});
    let script = r#"read -r line; echo '{"id":2}'; printf 'backend log' >&2; exit 17"#;
    let output = process::run(Command::new("sh").args(["-c", script]), b"{}\n", 1).unwrap();
    assert_eq!(output.stderr, b"backend log");
    let failure =
        std::panic::catch_unwind(|| assert_recorded(&case, "shim", Transport::Shared, &output))
            .unwrap_err();
    assert_eq!(
        failure.downcast_ref::<String>().unwrap(),
        "case-1 shim over Shared failed with exit status: 17\nshim stdout: {\"id\":2}\n\nshim stderr: backend log"
    );
}

#[test]
fn a_failed_exchange_names_the_transport_and_the_stderr() {
    let fixture = family_fixture("amem", "agent-mem.jsonl", None, Transport::Stdio);
    for (script, input, problem) in [
        (
            // The right answer, but only after the end of the input.
            "input=$(cat); echo backend log >&2; echo \"$input\"",
            &b"{\"id\":1}\n"[..],
            "no answer 1 of 1 before the end of the input",
        ),
        (
            "read line; echo backend log >&2; echo '{\"id\":\"backend-ready\"}'; cat",
            &b"recorded"[..],
            "the backend is not ready",
        ),
        (
            "read line; echo backend log >&2",
            &b"recorded"[..],
            "no answer to the readiness request",
        ),
        (
            "read line; printf 'backend log' >&2; exit 17",
            &b"{}\n"[..],
            "exit status: 17",
        ),
    ] {
        let failure = std::panic::catch_unwind(|| {
            fixture.run_process("sh", &["-c", script], input, 1, None);
        })
        .unwrap_err();
        let failure = failure.downcast_ref::<String>().unwrap();
        for part in ["over Stdio", problem, "stderr: backend log"] {
            assert!(failure.contains(part), "{part}: {failure}");
        }
        assert!(!failure.contains("recorded"), "{failure}");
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
        assert!(
            process::appears(&temp.path().join("case.stalled")),
            "{transport:?}: the backend did not stall: {stderr}"
        );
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
