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
/// record the socket handshake that verifies shared sessions. A socket
/// failure leaves it out and is returned beside the snapshot for the caller
/// to report.
pub fn capture(
    backend_spec: &Backend,
    shared: Option<&Connector<'_>>,
) -> Result<(Snapshot, Option<String>)> {
    let mut snapshot = capture_twice(backend_spec, None, None)?;
    let Some(connect) = shared else {
        return Ok((snapshot, None));
    };
    match capture_twice(backend_spec, Some(connect), Some(&snapshot))
        .and_then(|socket| verifiable(&snapshot, socket))
    {
        Ok(socket) => {
            snapshot.socket = Some(Box::new(socket));
            Ok((snapshot, None))
        }
        Err(error) => Ok((snapshot, Some(error.to_string()))),
    }
}

/// Hosts keep the stdio handshake either way; only a stable socket handshake
/// that covers every handshake stdio answers can verify shared sessions.
fn verifiable(stdio: &Snapshot, socket: Snapshot) -> Result<Snapshot> {
    if !socket.lazy {
        return Err("the socket handshake is not stable across sessions".into());
    }
    // Matching passes do not make a list the socket says can change stable.
    let resources_change = socket.server_discover.as_ref().and_then(|discover| {
        discover
            .to_value()
            .pointer("/capabilities/resources/listChanged")
            .cloned()
    }) == Some(Value::Bool(true));
    if resources_change
        && (socket.resources_list.is_some() || socket.resources_templates_list.is_some())
    {
        return Err(
            "the socket advertises changing resource lists, which a cached answer cannot verify"
                .into(),
        );
    }
    let coverage = |snapshot: &Snapshot| {
        (
            snapshot.initialize.keys().cloned().collect::<Vec<_>>(),
            [
                snapshot.server_discover.is_some(),
                snapshot.stateless_tools_list.is_some(),
                snapshot.skills_list.is_some(),
                snapshot.resources_list.is_some(),
                snapshot.resources_templates_list.is_some(),
            ],
            snapshot.skills_get.keys().cloned().collect::<Vec<_>>(),
        )
    };
    let (expected, actual) = (coverage(stdio), coverage(&socket));
    if expected != actual {
        // Skill URIs come from the backend, so they stay on the private lines.
        return Err(format!(
            "the socket handshake covers initialize {:?}, stateless {:?} and {} skills/get results, but stdio covers initialize {:?}, stateless {:?} and {} skills/get results\nsocket skills/get {:?}\nstdio skills/get {:?}",
            actual.0, actual.1, actual.2.len(), expected.0, expected.1, expected.2.len(), actual.2, expected.2
        )
        .into());
    }
    // The host sees stdio's negotiated version, so the socket must run the same one.
    for (requested, stdio) in &stdio.initialize {
        let negotiated = |result: &InitializeSnapshot| {
            result.initialize.to_value().get("protocolVersion").cloned()
        };
        let (expected, actual) = (negotiated(stdio), negotiated(&socket.initialize[requested]));
        if expected != actual {
            return Err(format!(
                "the socket negotiates a different protocol version than stdio for initialize {requested}\nsocket {actual:?}\nstdio {expected:?}"
            )
            .into());
        }
    }
    Ok(socket)
}

/// `stdio`, when given, is the stdio capture a socket capture must match.
fn capture_twice(
    backend_spec: &Backend,
    shared: Option<&Connector<'_>>,
    stdio: Option<&Snapshot>,
) -> Result<Snapshot> {
    let first_dir = TempDir::new()?;
    let second_dir = TempDir::new()?;
    let first = capture_once(backend_spec, first_dir.path(), shared, stdio)?;
    let second = capture_once(backend_spec, second_dir.path(), shared, stdio)?;
    let mut snapshot = first;
    let deterministic = snapshot.lazy && second.lazy && snapshot == second;
    snapshot.lazy = deterministic;
    Ok(snapshot)
}

fn capture_once(
    spec: &Backend,
    working_directory: &Path,
    shared: Option<&Connector<'_>>,
    stdio: Option<&Snapshot>,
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
            // A socket I/O error must not read as an unsupported protocol.
            Err(error) if shared.is_some() => return Err(error),
            Err(_) => {
                session.stop();
                continue;
            }
        };
        if let Some(error) = response.get("error") {
            // Name the backend's cause for a protocol stdio supports.
            if stdio.is_some_and(|stdio| stdio.initialize.contains_key(*version)) {
                return Err(rpc_failure(&format!("socket initialize {version}"), error));
            }
            session.stop();
            continue;
        }
        let Some(initialize_result) = response.get("result").cloned() else {
            session.stop();
            continue;
        };
        socket_shape(
            shared,
            &format!("initialize {version}"),
            "initialize",
            &initialize_result,
        )?;
        session.notify("notifications/initialized", json!({}))?;
        let response = session.request(index as u64 + 100, "tools/list", json!({}))?;
        let tools_list = response.get("result").cloned();
        if tools_list.is_none() && shared.is_some() {
            // A partial socket handshake would silently skip verification.
            let error = response.get("error").cloned().unwrap_or_default();
            return Err(rpc_failure(
                &format!("socket tools/list after initialize {version}"),
                &error,
            ));
        }
        if let Some(tools_list) = tools_list {
            socket_shape(
                shared,
                &format!("tools/list after initialize {version}"),
                "tools/list",
                &tools_list,
            )?;
            initialize.insert((*version).to_owned(), (initialize_result, tools_list));
        }
        session.stop();
    }

    let mut stateless = Session::start(spec, working_directory, shared)?;
    let metadata = json!({"_meta":{"io.modelcontextprotocol/protocolVersion": STATELESS_VERSION, "io.modelcontextprotocol/clientCapabilities": {}}});
    // A socket error on a call stdio answered names the backend's cause.
    let result =
        |method: &str, captured: fn(&Snapshot) -> bool, response: Value| -> Result<Option<Value>> {
            match response.get("error") {
                Some(error) if stdio.is_some_and(captured) => {
                    Err(rpc_failure(&format!("socket {method}"), error))
                }
                _ => {
                    let result = response.get("result").cloned();
                    if let Some(result) = &result {
                        socket_shape(shared, method, method, result)?;
                    }
                    Ok(result)
                }
            }
        };
    let server_discover = result(
        "server/discover",
        |stdio| stdio.server_discover.is_some(),
        stateless.request(201, "server/discover", metadata.clone())?,
    )?;
    let stateless_tools_list = result(
        "tools/list",
        |stdio| stdio.stateless_tools_list.is_some(),
        stateless.request(202, "tools/list", metadata.clone())?,
    )?;
    let mut skills_list = None;
    let mut skills_get = BTreeMap::new();
    let mut resources_list = None;
    let mut resources_templates_list = None;
    if server_discover.as_ref().is_some_and(has_skills_extension) {
        skills_list = result(
            "skills/list",
            |stdio| stdio.skills_list.is_some(),
            stateless.request(203, "skills/list", metadata.clone())?,
        )?;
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
                if let Some(error) = response.get("error")
                    && stdio.is_some_and(|stdio| stdio.skills_get.contains_key(&key))
                {
                    return Err(rpc_failure_for(
                        "socket skills/get",
                        &format!("uri {key}: "),
                        error,
                    ));
                }
                if let Some(result) = response.get("result").cloned() {
                    socket_shape(shared, "skills/get", "skills/get", &result)?;
                    skills_get.insert(key, result);
                }
            }
        }
        resources_list = result(
            "resources/list",
            |stdio| stdio.resources_list.is_some(),
            stateless.request(204, "resources/list", metadata.clone())?,
        )?;
        resources_templates_list = result(
            "resources/templates/list",
            |stdio| stdio.resources_templates_list.is_some(),
            stateless.request(205, "resources/templates/list", metadata)?,
        )?;
    }
    stateless.stop();

    let legacy_stable = initialize
        .values()
        .all(|(initialize, _)| list_changed_is_false(initialize, "tools"));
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
        initialize: initialize
            .into_iter()
            .map(|(version, (initialize, tools_list))| {
                (
                    version,
                    InitializeSnapshot {
                        initialize: initialize.into(),
                        tools_list: tools_list.into(),
                    },
                )
            })
            .collect(),
        server_discover: server_discover.map(Into::into),
        stateless_tools_list: stateless_tools_list.map(Into::into),
        skills_list: skills_list.map(Into::into),
        skills_get: skills_get
            .into_iter()
            .map(|(key, result)| (key, result.into()))
            .collect(),
        resources_list: resources_list.map(Into::into),
        resources_templates_list: resources_templates_list.map(Into::into),
    })
}

/// A socket result must have the shape its method defines before it counts as
/// covered; a stdio result is kept as the backend sent it.
fn socket_shape(
    shared: Option<&Connector<'_>>,
    call: &str,
    method: &str,
    result: &Value,
) -> Result<()> {
    let list = match method {
        "tools/list" => Some("tools"),
        "skills/list" => Some("skills"),
        "resources/list" => Some("resources"),
        "resources/templates/list" => Some("resourceTemplates"),
        _ => None,
    };
    let valid = match list {
        Some(field) => result.get(field).is_some_and(Value::is_array),
        None => result.is_object(),
    };
    if shared.is_none() || valid {
        return Ok(());
    }
    Err(format!("socket {call} returned a malformed result\n{result}").into())
}

/// A failure whose first line names only the call and JSON-RPC code; the
/// backend-supplied error follows on later lines for a private diagnostic.
fn rpc_failure(call: &str, error: &Value) -> Box<dyn std::error::Error + Send + Sync> {
    rpc_failure_for(call, "", error)
}

/// `subject` (such as a backend-supplied URI) stays on the private lines.
fn rpc_failure_for(
    call: &str,
    subject: &str,
    error: &Value,
) -> Box<dyn std::error::Error + Send + Sync> {
    let code = error.get("code").and_then(Value::as_i64);
    let code = code.map_or_else(|| "unknown".to_owned(), |code| code.to_string());
    format!("{call} failed with JSON-RPC code {code}\n{subject}{error}").into()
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
            // The connector's error can carry backend text; keep it off the summary line.
            let stream = connect(working_directory)
                .map_err(|error| format!("socket connection failed\n{error}"))?;
            // Bound writes as well as reads so a stalled backend cannot hold sync.
            stream.set_write_timeout(Some(Duration::from_secs(5)))?;
            return Ok(Self {
                input: Box::new(stream.try_clone()?),
                output: spawn_reader(stream.try_clone()?, true),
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
            output: spawn_reader(output, false),
            child: Some(child),
            stream: None,
        })
    }
    fn request(&mut self, id: u64, method: &str, params: Value) -> Result<Value> {
        // The first line names the call; transport detail goes below it.
        self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
            .map_err(|error| format!("sending {method} failed\n{error}"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| format!("timed out capturing {method}"))?;
            let frame = self
                .output
                .recv_timeout(remaining)
                .map_err(|error| {
                    format!("timed out or lost backend while capturing {method}: {error}")
                })?
                .map_err(|error| format!("reading the {method} response failed\n{error}"))?;
            let Some(frame) = frame else {
                return Err(format!("backend exited while capturing {method}").into());
            };
            let response: Value = serde_json::from_slice(&frame)
                .map_err(|error| format!("the {method} response is not JSON\n{error}"))?;
            if response.get("id") == Some(&json!(id)) {
                // A malformed socket envelope must not be recorded.
                if self.stream.is_some()
                    && (response.get("jsonrpc") != Some(&json!("2.0"))
                        || response.get("method").is_some())
                {
                    return Err(format!(
                        "the socket {method} response is not a JSON-RPC 2.0 response envelope\n{response}"
                    )
                    .into());
                }
                if self.stream.is_some()
                    && response.get("result").is_some()
                    && response.get("error").is_some()
                {
                    // Backend text goes below the summary line.
                    // Only an integer code reaches the summary line; any other
                    // value is backend text and stays below it.
                    let code = response
                        .pointer("/error/code")
                        .and_then(Value::as_i64)
                        .map_or_else(|| "not an integer".to_owned(), |code| code.to_string());
                    return Err(format!(
                        "the socket {method} response carries both result and error (code {code})\n{response}"
                    )
                    .into());
                }
                if self.stream.is_some()
                    && response.get("result").is_none()
                    && response.get("error").is_none()
                {
                    return Err(format!(
                        "the socket {method} response carries neither result nor error\n{response}"
                    )
                    .into());
                }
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

/// `require_newline` applies the shared relay's rule: a socket response that
/// ends before its newline is an error, not a frame.
fn spawn_reader(
    output: impl Read + Send + 'static,
    require_newline: bool,
) -> Receiver<std::io::Result<Option<Vec<u8>>>> {
    let (sender, receiver) = mpsc::sync_channel(8);
    thread::spawn(move || {
        let mut reader = BufReader::new(output);
        loop {
            let frame = backend::read_frame(&mut reader).and_then(|frame| {
                if require_newline && frame.as_ref().is_some_and(|frame| !frame.ends_with(b"\n")) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "shared backend response ended before its newline",
                    ));
                }
                Ok(frame)
            });
            let ended = matches!(frame, Ok(None) | Err(_));
            if sender.send(frame).is_err() || ended {
                break;
            }
        }
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::BufRead, os::unix::fs::PermissionsExt};

    fn stdio_backend(directory: &Path) -> Backend {
        let script = directory.join("backend.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"capabilities":{"tools":{"listChanged":false}}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id" ;;
    *) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"unknown"}}\n' "$id" ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        Backend {
            tool: "fixture".into(),
            // Run the script through sh: executing a file this process just wrote
            // races a concurrent fork that still holds the write descriptor (ETXTBSY, #106).
            program: "/bin/sh".into(),
            args: vec![script.into()],
        }
    }

    /// Serve one socket session; `respond` returns the response's `result` or
    /// `error` member, or None to drop the connection.
    fn socket_session(respond: fn(&Value) -> Option<Value>) -> io::Result<UnixStream> {
        let (client, server) = UnixStream::pair()?;
        thread::spawn(move || {
            let mut writer = server.try_clone().unwrap();
            for line in BufReader::new(server).lines() {
                let Ok(line) = line else { return };
                let request: Value = serde_json::from_str(&line).unwrap();
                let Some(id) = request.get("id").cloned() else {
                    continue;
                };
                let Some(mut response) = respond(&request) else {
                    return;
                };
                // `_unterminated` sends the response without its newline, then closes.
                let unterminated = response
                    .as_object_mut()
                    .and_then(|response| response.remove("_unterminated"))
                    .is_some();
                // `_jsonrpc` overrides the version; null removes it.
                let version = response
                    .as_object_mut()
                    .and_then(|response| response.remove("_jsonrpc"));
                response["jsonrpc"] = json!("2.0");
                match version {
                    Some(Value::Null) => {
                        response.as_object_mut().unwrap().remove("jsonrpc");
                    }
                    Some(version) => response["jsonrpc"] = version,
                    None => {}
                }
                response["id"] = id;
                if unterminated {
                    let _ = write!(writer, "{response}");
                    return;
                }
                if writeln!(writer, "{response}").is_err() {
                    return;
                }
            }
        });
        Ok(client)
    }

    /// Answers the same methods as the stdio backend, with a different tool list.
    fn socket_answer(request: &Value, list_changed: bool) -> Option<Value> {
        Some(match request["method"].as_str() {
            Some("initialize") => {
                json!({"result":{"capabilities":{"tools":{"listChanged":list_changed}}}})
            }
            Some("tools/list") => json!({"result":{"tools":[{"name":"socket-only"}]}}),
            _ => json!({"error":{"code":-32601,"message":"unknown"}}),
        })
    }

    fn capture_with(respond: fn(&Value) -> Option<Value>) -> (Snapshot, Option<String>) {
        let directory = TempDir::new().unwrap();
        let backend = stdio_backend(directory.path());
        let connect = |_: &Path| socket_session(respond);
        capture(&backend, Some(&connect)).unwrap()
    }

    #[test]
    fn socket_handshake_is_stored_beside_the_stdio_handshake() {
        let (snapshot, _) = capture_with(|request| socket_answer(request, false));
        assert!(snapshot.lazy);
        assert_eq!(
            snapshot.initialize["2025-06-18"].tools_list,
            json!({"tools":[]}).into()
        );
        let socket = snapshot.socket.expect("socket handshake");
        assert_eq!(
            socket.initialize["2025-06-18"].tools_list,
            json!({"tools":[{"name":"socket-only"}]}).into()
        );
    }

    #[test]
    fn unstable_socket_handshake_keeps_the_stdio_snapshot_cacheable() {
        let (snapshot, _) = capture_with(|request| socket_answer(request, true));
        assert!(snapshot.lazy);
        assert!(snapshot.socket.is_none());
    }

    #[test]
    fn socket_tools_list_error_after_initialize_fails_socket_capture() {
        let (snapshot, _) = capture_with(|request| {
            if request["method"] == "tools/list" && request["id"] == 103 {
                return Some(json!({"error":{"code":-32603,"message":"broken"}}));
            }
            socket_answer(request, false)
        });
        assert!(snapshot.lazy);
        assert!(snapshot.socket.is_none());
    }

    #[test]
    fn socket_negotiating_another_protocol_fails_socket_capture() {
        let (snapshot, error) = capture_with(|request| {
            let mut response = socket_answer(request, false)?;
            if request["method"] == "initialize" {
                response["result"]["protocolVersion"] = json!("socket-only");
            }
            Some(response)
        });
        assert!(snapshot.socket.is_none());
        let error = error.unwrap();
        let (summary, detail) = error.split_once('\n').unwrap();
        assert!(
            summary.starts_with("the socket negotiates a different protocol version"),
            "{error}"
        );
        assert!(
            !summary.contains("socket-only") && detail.contains("socket-only"),
            "{error}"
        );
    }

    #[test]
    fn socket_response_without_result_or_error_fails_socket_capture() {
        for method in ["initialize", "tools/list"] {
            let (snapshot, error) = if method == "initialize" {
                capture_with(|request| {
                    let mut response = socket_answer(request, false)?;
                    if request["method"] == "initialize" {
                        response.as_object_mut().unwrap().remove("result");
                    }
                    Some(response)
                })
            } else {
                capture_with(|request| {
                    let mut response = socket_answer(request, false)?;
                    if request["method"] == "tools/list" {
                        response.as_object_mut().unwrap().remove("result");
                    }
                    Some(response)
                })
            };
            assert!(snapshot.socket.is_none(), "{method}");
            let error = error.unwrap();
            assert!(
                error.contains(&format!(
                    "{method} response carries neither result nor error\n"
                )),
                "{error}"
            );
        }
    }

    #[test]
    fn socket_response_with_result_and_error_fails_socket_capture() {
        let (snapshot, error) = capture_with(|request| {
            let mut response = socket_answer(request, false)?;
            if request["method"] == "tools/list" {
                response["error"] = json!({"code":-32603,"message":"broken"});
            }
            Some(response)
        });
        assert!(snapshot.socket.is_none());
        let error = error.unwrap();
        assert!(
            error.contains("tools/list response carries both result and error (code -32603)\n"),
            "{error}"
        );
    }

    #[test]
    fn malformed_socket_error_code_stays_off_the_summary_line() {
        let (_, error) = capture_with(|request| {
            let mut response = socket_answer(request, false)?;
            if request["method"] == "tools/list" {
                response["error"] = json!({"code":"secret-token","message":"x"});
            }
            Some(response)
        });
        let error = error.unwrap();
        let (summary, detail) = error.split_once('\n').unwrap();
        assert!(summary.contains("(code not an integer)"), "{error}");
        assert!(!summary.contains("secret-token"), "{error}");
        assert!(detail.contains("secret-token"), "{error}");
    }

    #[test]
    fn socket_response_without_jsonrpc_2_fails_socket_capture() {
        let missing = capture_with(|request| {
            let mut response = socket_answer(request, false)?;
            if request["method"] == "tools/list" {
                response["_jsonrpc"] = Value::Null;
            }
            Some(response)
        });
        let wrong = capture_with(|request| {
            let mut response = socket_answer(request, false)?;
            if request["method"] == "tools/list" {
                response["_jsonrpc"] = json!("1.0");
            }
            Some(response)
        });
        let request_shaped = capture_with(|request| {
            let mut response = socket_answer(request, false)?;
            if request["method"] == "tools/list" {
                response["method"] = json!("tools/list");
            }
            Some(response)
        });
        for (snapshot, error) in [missing, wrong, request_shaped] {
            assert!(snapshot.socket.is_none());
            let error = error.unwrap();
            assert!(
                error.contains("tools/list response is not a JSON-RPC 2.0 response envelope\n"),
                "{error}"
            );
        }
    }

    #[test]
    fn null_socket_tools_list_fails_socket_capture() {
        let (snapshot, error) = capture_with(|request| {
            if request["method"] == "tools/list" {
                return Some(json!({"result": null}));
            }
            socket_answer(request, false)
        });
        assert!(snapshot.lazy);
        assert!(snapshot.socket.is_none());
        let error = error.unwrap();
        assert!(
            error.starts_with("socket tools/list after initialize ")
                && error.contains("returned a malformed result\nnull"),
            "{error}"
        );
    }

    #[test]
    fn socket_with_changing_resource_lists_cannot_verify() {
        let snapshot = |list_changed: bool| -> Snapshot {
            serde_json::from_value(json!({
                "lazy": true,
                "server_discover": {"capabilities": {"resources": {"listChanged": list_changed}}},
                "resources_list": {"resources": []},
            }))
            .unwrap()
        };
        verifiable(&snapshot(false), snapshot(false)).unwrap();
        let error = verifiable(&snapshot(false), snapshot(true)).unwrap_err();
        assert!(
            error.to_string().contains("changing resource lists"),
            "{error}"
        );
    }

    #[test]
    fn unterminated_socket_frame_fails_socket_capture() {
        // The shared relay rejects a response that ends before its newline.
        let (snapshot, error) = capture_with(|request| {
            let mut response = socket_answer(request, false)?;
            if request["method"] == "tools/list" && request["id"].as_u64() < Some(200) {
                response["_unterminated"] = json!(true);
            }
            Some(response)
        });
        assert!(snapshot.socket.is_none());
        let error = error.unwrap();
        let (summary, detail) = error.split_once('\n').unwrap();
        assert_eq!(summary, "reading the tools/list response failed", "{error}");
        assert!(detail.contains("ended before its newline"), "{error}");
    }

    #[test]
    fn socket_internal_initialize_error_fails_socket_capture() {
        let (snapshot, error) = capture_with(|request| {
            if request["method"] == "initialize"
                && request["params"]["protocolVersion"] == "2025-06-18"
            {
                return Some(json!({"error":{"code":-32603,"message":"broken"}}));
            }
            socket_answer(request, false)
        });
        assert!(snapshot.lazy);
        assert!(snapshot.socket.is_none());
        let error = error.unwrap();
        assert!(
            error.starts_with("socket initialize 2025-06-18 failed with JSON-RPC code -32603\n")
                && error.contains("broken"),
            "{error}"
        );
    }

    #[test]
    fn socket_stateless_error_names_the_backend_cause() {
        let (snapshot, error) = capture_with(|request| {
            if request["id"] == 202 {
                return Some(json!({"error":{"code":-32603,"message":"stateless"}}));
            }
            socket_answer(request, false)
        });
        assert!(snapshot.socket.is_none());
        let error = error.unwrap();
        assert!(
            error.starts_with("socket tools/list failed with JSON-RPC code -32603\n")
                && error.contains("stateless"),
            "{error}"
        );
    }

    #[test]
    fn backend_supplied_skill_uris_stay_off_the_summary_line() {
        let error = rpc_failure_for(
            "socket skills/get",
            "uri secret://skill: ",
            &json!({"code":-32603}),
        )
        .to_string();
        let (summary, detail) = error.split_once('\n').unwrap();
        assert_eq!(
            summary,
            "socket skills/get failed with JSON-RPC code -32603"
        );
        assert!(detail.contains("secret://skill"), "{detail}");

        let directory = TempDir::new().unwrap();
        let (mut stdio, _) = capture(&stdio_backend(directory.path()), None).unwrap();
        stdio
            .skills_get
            .insert("secret://skill".into(), json!({"content":"skill"}).into());
        let mut socket = stdio.clone();
        socket.skills_get.clear();
        let error = verifiable(&stdio, socket).unwrap_err().to_string();
        let (summary, detail) = error.split_once('\n').unwrap();
        assert!(
            summary.contains("0 skills/get results") && summary.contains("1 skills/get results"),
            "{summary}"
        );
        assert!(!summary.contains("secret://skill"), "{summary}");
        assert!(detail.contains("secret://skill"), "{detail}");
    }

    #[test]
    fn connector_error_text_stays_off_the_summary_line() {
        let directory = TempDir::new().unwrap();
        let backend = stdio_backend(directory.path());
        let connect = |_: &Path| -> io::Result<UnixStream> {
            Err(io::Error::other("backend secret in hello rejection"))
        };
        let (snapshot, error) = capture(&backend, Some(&connect)).unwrap();
        assert!(snapshot.socket.is_none());
        let error = error.unwrap();
        let (summary, detail) = error.split_once('\n').unwrap();
        assert_eq!(summary, "socket connection failed");
        assert!(detail.contains("backend secret"), "{detail}");
    }

    #[test]
    fn socket_io_error_is_not_read_as_an_unsupported_protocol() {
        let (snapshot, _) = capture_with(|request| {
            if request["params"]["protocolVersion"] == "2025-06-18" {
                return None;
            }
            socket_answer(request, false)
        });
        assert!(snapshot.lazy);
        assert!(snapshot.socket.is_none());
    }
}
