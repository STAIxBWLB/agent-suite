use crate::{Backend, InitializeSnapshot, Result, Snapshot, backend};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::{self, BufReader, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const STATELESS_VERSION: &str = "2026-07-28";
const INITIALIZE_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

/// Opens one shared session whose hello names the given working directory.
pub type Connector<'a> = dyn Fn(&Path) -> io::Result<UnixStream> + 'a;

/// Capture over stdio, which hosts are answered from. With `shared`, also
/// record the socket handshake that verifies shared sessions; a socket
/// failure leaves it out with a warning.
pub fn capture(backend_spec: &Backend, shared: Option<&Connector<'_>>) -> Result<Snapshot> {
    let mut snapshot = capture_twice(backend_spec, None)?;
    if let Some(connect) = shared {
        match capture_twice(backend_spec, Some(connect)) {
            Ok(socket) => {
                snapshot.lazy &= socket.lazy;
                snapshot.socket = Some(Box::new(socket));
            }
            Err(error) => eprintln!(
                "{} shared MCP capture failed: {error}; shared sessions skip snapshot verification until `asuite sync --tools {} --apply` recaptures it",
                backend_spec.tool, backend_spec.tool
            ),
        }
    }
    Ok(snapshot)
}

fn capture_twice(backend_spec: &Backend, shared: Option<&Connector<'_>>) -> Result<Snapshot> {
    let first_dir = TempDir::new()?;
    let second_dir = TempDir::new()?;
    let first = capture_once(backend_spec, first_dir.path(), shared)?;
    let second = capture_once(backend_spec, second_dir.path(), shared)?;
    let mut snapshot = first;
    let deterministic = snapshot.lazy && second.lazy && snapshot == second;
    snapshot.lazy = deterministic;
    Ok(snapshot)
}

fn capture_once(
    spec: &Backend,
    working_directory: &Path,
    shared: Option<&Connector<'_>>,
) -> Result<Snapshot> {
    let mut initialize = BTreeMap::new();
    for (index, version) in INITIALIZE_VERSIONS.iter().enumerate() {
        let mut session = Session::start(spec, working_directory, shared)?;
        let response = session.request(
            index as u64 + 1,
            "initialize",
            json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {"name":"asuite-capture", "version":"0.1.0"}
            }),
        );
        let response = match response {
            Ok(response) => response,
            Err(_) => {
                session.stop();
                continue;
            }
        };
        if response.get("error").is_some() {
            session.stop();
            continue;
        }
        let Some(initialize_result) = response.get("result").cloned() else {
            session.stop();
            continue;
        };
        session.notify("notifications/initialized", json!({}))?;
        let response = session.request(index as u64 + 100, "tools/list", json!({}))?;
        if let Some(tools_list) = response.get("result").cloned() {
            initialize.insert(
                (*version).to_owned(),
                InitializeSnapshot {
                    initialize: initialize_result,
                    tools_list,
                },
            );
        }
        session.stop();
    }

    let mut stateless = Session::start(spec, working_directory, shared)?;
    let metadata = json!({"_meta":{"io.modelcontextprotocol/protocolVersion": STATELESS_VERSION, "io.modelcontextprotocol/clientCapabilities": {}}});
    let discover = stateless.request(201, "server/discover", metadata.clone())?;
    let server_discover = discover.get("result").cloned();
    let stateless_list = stateless.request(202, "tools/list", metadata.clone())?;
    let stateless_tools_list = stateless_list.get("result").cloned();
    let mut skills_list = None;
    let mut skills_get = BTreeMap::new();
    let mut resources_list = None;
    let mut resources_templates_list = None;
    if server_discover.as_ref().is_some_and(has_skills_extension) {
        let listed = stateless.request(203, "skills/list", metadata.clone())?;
        skills_list = listed.get("result").cloned();
        if let Some(skills) = skills_list
            .as_ref()
            .and_then(|result| result.get("skills"))
            .and_then(Value::as_array)
        {
            for (index, skill) in skills.iter().enumerate() {
                let Some(key) = skill.get("uri").and_then(Value::as_str) else {
                    continue;
                };
                let key = key.to_owned();
                let response = stateless.request(
                    300 + index as u64,
                    "skills/get",
                    json!({"_meta":{"io.modelcontextprotocol/protocolVersion":STATELESS_VERSION, "io.modelcontextprotocol/clientCapabilities": {}}, "uri":key}),
                )?;
                if let Some(result) = response.get("result").cloned() {
                    skills_get.insert(key, result);
                }
            }
        }
        resources_list = stateless
            .request(204, "resources/list", metadata.clone())?
            .get("result")
            .cloned();
        resources_templates_list = stateless
            .request(205, "resources/templates/list", metadata)?
            .get("result")
            .cloned();
    }
    stateless.stop();

    let legacy_stable = initialize
        .values()
        .all(|snapshot| list_changed_is_false(&snapshot.initialize, "tools"));
    let stateless_stable = server_discover.as_ref().is_none_or(|result| {
        list_changed_is_false(result, "tools")
            && skills_list_is_stable(result)
            && stateless_tools_list.is_some()
    });
    let lazy =
        (!initialize.is_empty() || server_discover.is_some()) && legacy_stable && stateless_stable;
    Ok(Snapshot {
        lazy,
        socket: None,
        initialize,
        server_discover,
        stateless_tools_list,
        skills_list,
        skills_get,
        resources_list,
        resources_templates_list,
    })
}

fn has_skills_extension(discover: &Value) -> bool {
    discover
        .get("capabilities")
        .and_then(|capabilities| capabilities.get("extensions"))
        .and_then(|extensions| extensions.get("io.modelcontextprotocol/skills"))
        .is_some_and(Value::is_object)
}

fn skills_list_is_stable(discover: &Value) -> bool {
    let Some(extension) = discover
        .get("capabilities")
        .and_then(|capabilities| capabilities.get("extensions"))
        .and_then(|extensions| extensions.get("io.modelcontextprotocol/skills"))
    else {
        return true;
    };
    extension
        .get("listChanged")
        .is_none_or(|value| value == &Value::Bool(false))
}

fn list_changed_is_false(value: &Value, capability: &str) -> bool {
    match value {
        Value::Object(object) => {
            object
                .get(capability)
                .and_then(|capability| capability.get("listChanged"))
                == Some(&Value::Bool(false))
                || object
                    .values()
                    .any(|value| list_changed_is_false(value, capability))
        }
        Value::Array(values) => values
            .iter()
            .any(|value| list_changed_is_false(value, capability)),
        _ => false,
    }
}

struct Session {
    child: Option<Child>,
    stream: Option<UnixStream>,
    input: Box<dyn Write + Send>,
    output: Receiver<std::io::Result<Option<Vec<u8>>>>,
}

impl Session {
    fn start(
        spec: &Backend,
        working_directory: &Path,
        shared: Option<&Connector<'_>>,
    ) -> Result<Self> {
        if let Some(connect) = shared {
            let stream = connect(working_directory)?;
            return Ok(Self {
                input: Box::new(stream.try_clone()?),
                output: spawn_reader(stream.try_clone()?),
                child: None,
                stream: Some(stream),
            });
        }
        let mut child = Command::new(&spec.program)
            .args(&spec.args)
            .current_dir(working_directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let output = child.stdout.take().ok_or("backend stdout was not piped")?;
        Ok(Self {
            input: Box::new(child.stdin.take().ok_or("backend stdin was not piped")?),
            output: spawn_reader(output),
            child: Some(child),
            stream: None,
        })
    }
    fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| format!("timed out capturing {method}"))?;
            let frame = self.output.recv_timeout(remaining).map_err(|error| {
                format!("timed out or lost backend while capturing {method}: {error}")
            })??;
            let Some(frame) = frame else {
                return Err(format!("backend exited while capturing {method}").into());
            };
            let response: Value = serde_json::from_slice(&frame)?;
            if response.get("id") == Some(&json!(id)) {
                return Ok(response);
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({"jsonrpc":"2.0", "method":method, "params":params}))
    }

    fn send(&mut self, value: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.input, value)?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(stream) = &self.stream {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_reader(output: impl Read + Send + 'static) -> Receiver<std::io::Result<Option<Vec<u8>>>> {
    let (sender, receiver) = mpsc::sync_channel(8);
    thread::spawn(move || {
        let mut reader = BufReader::new(output);
        loop {
            let frame = backend::read_frame(&mut reader);
            let ended = matches!(frame, Ok(None) | Err(_));
            if sender.send(frame).is_err() || ended {
                break;
            }
        }
    });
    receiver
}
