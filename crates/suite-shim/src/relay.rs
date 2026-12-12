use crate::{
    Backend, Raw, Result, Snapshot,
    backend::{self, PipedBackend, RunningBackend},
    shared::{Connector, SharedBackend},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, BufRead, BufReader, Read, Write},
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

enum Event {
    Host(io::Result<Option<Vec<u8>>>),
    Backend(u64, io::Result<Option<Vec<u8>>>),
}

#[derive(Clone)]
struct RecordedRequest {
    frame: Vec<u8>,
    /// The cached result this request was answered with, shared with the snapshot.
    expected: Option<Raw>,
}

#[derive(Clone, PartialEq, Eq)]
enum Era {
    Initialize(String),
    Stateless,
}

pub fn run(
    spec: &Backend,
    snapshot: Option<Snapshot>,
    idle_timeout: Option<Duration>,
    on_stale: &impl Fn(&str),
    connect: Option<&Connector<'_>>,
    host_input: impl Read + Send + 'static,
    host_output: impl Write,
) -> Result<()> {
    run_inner(
        spec,
        snapshot,
        on_stale,
        host_input,
        host_output,
        RelayOptions {
            idle_timeout,
            verification_timeout: Duration::from_secs(5),
            connect,
        },
    )
}

struct RelayOptions<'a> {
    idle_timeout: Option<Duration>,
    verification_timeout: Duration,
    connect: Option<&'a Connector<'a>>,
}

fn run_inner(
    spec: &Backend,
    snapshot: Option<Snapshot>,
    on_stale: &impl Fn(&str),
    host_input: impl Read + Send + 'static,
    host_output: impl Write,
    options: RelayOptions<'_>,
) -> Result<()> {
    let RelayOptions {
        idle_timeout,
        verification_timeout,
        connect,
    } = options;
    let lazy = snapshot.as_ref().is_some_and(|snapshot| snapshot.lazy);
    let snapshot = snapshot.filter(|snapshot| snapshot.lazy);
    let mut host_reader = BufReader::new(host_input);
    let mut stdout = io::BufWriter::new(host_output);
    let mut recorded = Vec::<RecordedRequest>::new();
    let mut era = None;
    let mut prefetched = None;
    if let Some(snapshot) = snapshot.as_ref() {
        loop {
            let Some(frame) = backend::read_frame(&mut host_reader)? else {
                return Ok(());
            };
            let request = serde_json::from_slice::<Value>(trim_newline(&frame)).ok();
            let cached = request
                .as_ref()
                .and_then(|request| snapshot_response(snapshot, request, &mut era));
            if let (Some(request), Some((result, _))) = (request, cached) {
                let expected = if let Some(id) = request.get("id").cloned() {
                    write_response(&mut stdout, &id, &result)?;
                    Some(result)
                } else {
                    None
                };
                if request
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|method| records(method, recorded.len()))
                {
                    recorded.push(RecordedRequest { frame, expected });
                }
            } else {
                prefetched = Some(frame);
                break;
            }
        }
    }
    let (events_tx, events_rx) = mpsc::sync_channel(16);
    if let Some(frame) = prefetched {
        events_tx.send(Event::Host(Ok(Some(frame))))?;
    }
    spawn_reader(host_reader, events_tx.clone(), Event::Host);
    let mut child: Option<RunningBackend> = None;
    let mut generation = 0_u64;
    let mut replay = VecDeque::<(Value, Option<Raw>)>::new();
    let mut pending = BTreeMap::<String, Value>::new();
    let mut started = Instant::now();
    let mut shutdown_deadline: Option<Instant> = None;
    let mut verification_deadline = None;
    let mut deferred = VecDeque::new();
    let mut send_failure = None;
    let mut draining = None;
    let mut waiting_host = VecDeque::new();
    if !lazy {
        start_backend(spec, connect, &events_tx, &mut generation, &mut child)?;
    }

    loop {
        if let Some(error) = send_failure.take()
            && let Some(running) = child.as_mut()
        {
            running.close_input();
            let stopped = running.stop_child_after_write_failure();
            let grace = Instant::now() + Duration::from_millis(500);
            let deadline = shutdown_deadline.map_or(grace, |shutdown| shutdown.min(grace));
            draining = Some((deadline, error, stopped));
            verification_deadline = None;
        }

        let idle_deadline = idle_timeout
            .filter(|_| child.is_some() && pending.is_empty() && verification_deadline.is_none())
            .map(|duration| started + duration);
        let deadline = if let Some((deadline, _, _)) = &draining {
            Some(*deadline)
        } else {
            [shutdown_deadline, verification_deadline, idle_deadline]
                .into_iter()
                .flatten()
                .min()
        };
        let timeout = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let event = if draining.is_some() && timeout == Some(Duration::ZERO) {
            Event::Backend(generation, Ok(None))
        } else if draining.is_none()
            && let Some(event) = waiting_host.pop_front()
        {
            event
        } else {
            match timeout {
                Some(timeout) if draining.is_some() => match events_rx.recv_timeout(timeout) {
                    Ok(event) => event,
                    Err(_) => Event::Backend(generation, Ok(None)),
                },
                Some(timeout) => match events_rx.recv_timeout(timeout) {
                    Ok(event) => event,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if shutdown_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            break;
                        }
                        if verification_deadline.take().is_some() {
                            eprintln!(
                                "{} MCP handshake verification timed out; continuing without marking the snapshot stale; no action is needed",
                                spec.tool
                            );
                            if let Some(running) = child.as_mut() {
                                send_failure = flush_deferred(
                                    running,
                                    &mut deferred,
                                    shutdown_deadline.is_some(),
                                )
                                .err();
                            }
                        } else if let Some(mut running) = child.take() {
                            running.stop();
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                },
                None => match events_rx.recv() {
                    Ok(event) => event,
                    Err(_) => break,
                },
            }
        };
        match event {
            Event::Host(_) if draining.is_some() => waiting_host.push_back(event),
            Event::Host(Ok(Some(frame))) => {
                started = Instant::now();
                let request = serde_json::from_slice::<Value>(trim_newline(&frame)).ok();
                let method = request
                    .as_ref()
                    .and_then(|request| request.get("method"))
                    .and_then(Value::as_str);
                let id = request
                    .as_ref()
                    .and_then(|request| request.get("id"))
                    .cloned();

                if child.is_none()
                    && let Some(snapshot) = snapshot.as_ref()
                    && let Some(request) = request.as_ref()
                    && let Some((result, _)) = snapshot_response(snapshot, request, &mut era)
                {
                    let expected = if let Some(id) = id {
                        write_response(&mut stdout, &id, &result)?;
                        Some(result)
                    } else {
                        None
                    };
                    if method.is_some_and(|method| records(method, recorded.len())) {
                        recorded.push(RecordedRequest { frame, expected });
                    }
                    continue;
                }

                if method.is_some()
                    && let Some(id) = id.filter(valid_request_id)
                {
                    pending.insert(id.to_string(), id);
                }
                if child.is_none() {
                    let metadata = request
                        .as_ref()
                        .filter(|request| valid_stateless_metadata(request))
                        .and_then(|request| request.pointer("/params/_meta"));
                    if metadata.is_some() && !matches!(era, Some(Era::Initialize(_))) {
                        era = Some(Era::Stateless);
                    }
                    start_backend(spec, connect, &events_tx, &mut generation, &mut child)?;
                    let verifiable = match replay_handshake(
                        child.as_mut().expect("backend just started"),
                        &recorded,
                        &mut replay,
                        snapshot.as_ref(),
                        era.as_ref(),
                        metadata,
                    ) {
                        Ok(verifiable) => verifiable,
                        Err(error) => {
                            send_failure = Some(error);
                            continue;
                        }
                    };
                    // Without a socket record there is nothing to wait for;
                    // replayed responses are still swallowed by id.
                    if verifiable && !replay.is_empty() {
                        verification_deadline = Some(Instant::now() + verification_timeout);
                    }
                }
                if method.is_some_and(|method| records(method, recorded.len())) {
                    recorded.push(RecordedRequest {
                        frame: frame.clone(),
                        expected: None,
                    });
                }
                if verification_deadline.is_some() {
                    deferred.push_back(frame);
                } else if let Some(running) = child.as_mut() {
                    send_failure = running.send(&frame).err();
                }
            }
            Event::Host(Ok(None)) => {
                let Some(running) = child.as_mut() else {
                    break;
                };
                if verification_deadline.is_none() {
                    running.close_input();
                }
                shutdown_deadline = Some(Instant::now() + Duration::from_millis(500));
            }
            Event::Host(Err(error)) => return Err(error.into()),
            Event::Backend(event_generation, Ok(Some(frame)))
                if event_generation == generation && child.is_some() =>
            {
                started = Instant::now();
                let response: Envelope<'_> = match serde_json::from_slice(trim_newline(&frame)) {
                    Ok(envelope) => envelope,
                    Err(_) => {
                        stdout.write_all(&frame)?;
                        stdout.flush()?;
                        continue;
                    }
                };
                let response_id = response.id;
                // Only a response envelope answers a replayed request; a
                // backend request with a colliding id goes to the host.
                if !response.method
                    && let Some(index) = replay
                        .iter()
                        .position(|(id, _)| response_id.as_ref() == Some(id))
                {
                    let (_, expected_result) = replay.remove(index).unwrap();
                    if let Some(expected) = expected_result
                        && !same_result(response.result, &expected)
                    {
                        on_stale("handshake result differs");
                    }
                    if replay.is_empty()
                        && verification_deadline.take().is_some()
                        && let Some(running) = child.as_mut()
                    {
                        send_failure =
                            flush_deferred(running, &mut deferred, shutdown_deadline.is_some())
                                .err();
                    }
                    continue;
                }
                // A backend request can reuse a pending host id; only a
                // response settles the host call.
                if !response.method
                    && let Some(id) = response_id
                {
                    pending.remove(&id.to_string());
                }
                stdout.write_all(&frame)?;
                stdout.flush()?;
            }
            Event::Backend(event_generation, result @ (Ok(None) | Err(_)))
                if event_generation == generation && child.is_some() =>
            {
                let read_error = result.err();
                let write_failure = draining.take();
                let status = child.as_mut().and_then(RunningBackend::finish_child);
                let is_shared = matches!(child, Some(RunningBackend::Shared(_)));
                if !pending.is_empty() {
                    let status =
                        status.map_or_else(|| "unknown".to_owned(), |status| status.to_string());
                    let reason = match (read_error, write_failure) {
                        (Some(error), _) if error.kind() == io::ErrorKind::InvalidData => format!(
                            "backend response failed: {error}; request a smaller result and retry"
                        ),
                        (Some(error), _) => {
                            format!("backend response failed: {error}; retry the request")
                        }
                        (_, Some((_, error, _))) if is_shared => format!(
                            "shared backend connection closed during request: {error}; retry the request"
                        ),
                        (_, None) if is_shared => {
                            "shared backend disconnected during request; retry the request".into()
                        }
                        (_, Some((_, error, true))) => format!(
                            "shim stopped the backend after it stopped reading its stdin ({status}): {error}; retry the request"
                        ),
                        (_, Some((_, error, false))) => format!(
                            "backend exited during request ({status}); could not write to its stdin: {error}; retry the request"
                        ),
                        _ => format!("backend exited during request ({status}); retry the request"),
                    };
                    for (_, id) in std::mem::take(&mut pending) {
                        write_error(&mut stdout, id, -32000, &format!("{} {reason}", spec.tool))?;
                    }
                }
                child = None;
                replay.clear();
                deferred.clear();
                verification_deadline = None;
                if shutdown_deadline.is_some() {
                    break;
                }
            }
            Event::Backend(_, _) => {}
        }
    }
    Ok(())
}

fn flush_deferred(
    backend: &mut RunningBackend,
    deferred: &mut VecDeque<Vec<u8>>,
    closing: bool,
) -> Result<()> {
    for frame in deferred.drain(..) {
        backend.send(&frame)?;
    }
    if closing {
        backend.close_input();
    }
    Ok(())
}

/// What the relay reads from a backend frame. The result stays text, so a
/// large answer is not built into a tree (#162).
#[derive(serde::Deserialize)]
struct Envelope<'a> {
    #[serde(default, deserialize_with = "nullable")]
    id: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    method: bool,
    #[serde(default, borrow)]
    result: Option<&'a serde_json::value::RawValue>,
}

/// Keeps an explicit `null` id, which the relay never sent.
fn nullable<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    serde::Deserialize::deserialize(deserializer).map(Some)
}

/// Whether the field is present, whatever its value.
fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    <serde::de::IgnoredAny as serde::Deserialize>::deserialize(deserializer).map(|_| true)
}

/// Three steps, stopping at the first match (#162): equal text; the answer
/// rewritten while it streams into the compact form the snapshot holds; both
/// parsed, so key order and spacing do not count.
fn same_result(actual: Option<&serde_json::value::RawValue>, expected: &Raw) -> bool {
    actual.is_some_and(|actual| {
        actual.get() == expected.get()
            || crate::raw::compact(actual.get()).is_some_and(|actual| actual == expected.get())
            || serde_json::from_str::<Value>(actual.get())
                .is_ok_and(|actual| actual == expected.to_value())
    })
}

fn snapshot_response(
    snapshot: &Snapshot,
    request: &Value,
    era: &mut Option<Era>,
) -> Option<(Raw, Option<Raw>)> {
    let method = request.get("method")?.as_str()?;
    let id = request.get("id");
    let params = request.get("params");
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || id.is_some_and(|id| !valid_request_id(id))
        || params.and_then(|params| params.get("cursor")).is_some()
    {
        return None;
    }
    let result = match method {
        "initialize" if !matches!(era, Some(Era::Stateless)) && !has_stateless_version(request) => {
            let params = params?;
            let protocol = params.get("protocolVersion")?.as_str()?;
            params.get("capabilities")?.as_object()?;
            params.get("clientInfo")?.as_object()?;
            let result = snapshot.initialize.get(protocol)?.initialize.clone();
            *era = Some(Era::Initialize(protocol.to_owned()));
            result
        }
        "notifications/initialized" if id.is_none() && matches!(era, Some(Era::Initialize(_))) => {
            return Some((Value::Null.into(), None));
        }
        "ping" if !matches!(era, Some(Era::Stateless)) && !has_stateless_version(request) => {
            json!({}).into()
        }
        "tools/list"
            if valid_stateless_metadata(request) && !matches!(era, Some(Era::Initialize(_))) =>
        {
            *era = Some(Era::Stateless);
            snapshot.stateless_tools_list.clone()?
        }
        "tools/list"
            if matches!(era, Some(Era::Initialize(_))) && !has_stateless_version(request) =>
        {
            let Some(Era::Initialize(protocol)) = era.as_ref() else {
                return None;
            };
            snapshot.initialize.get(protocol)?.tools_list.clone()
        }
        "server/discover"
            if valid_stateless_metadata(request)
                && params
                    .and_then(Value::as_object)
                    .is_some_and(|params| params.len() == 1)
                && !matches!(era, Some(Era::Initialize(_))) =>
        {
            snapshot.server_discover.clone()?
        }
        "skills/list"
            if !matches!(era, Some(Era::Initialize(_))) && valid_stateless_metadata(request) =>
        {
            snapshot.skills_list.clone()?
        }
        "skills/get"
            if !matches!(era, Some(Era::Initialize(_))) && valid_stateless_metadata(request) =>
        {
            let key = params?.get("uri")?.as_str()?;
            snapshot.skills_get.get(key)?.clone()
        }
        "resources/list"
            if !matches!(era, Some(Era::Initialize(_))) && valid_stateless_metadata(request) =>
        {
            snapshot.resources_list.clone()?
        }
        "resources/templates/list"
            if !matches!(era, Some(Era::Initialize(_))) && valid_stateless_metadata(request) =>
        {
            snapshot.resources_templates_list.clone()?
        }
        _ => return None,
    };
    if matches!(
        method,
        "skills/list" | "skills/get" | "resources/list" | "resources/templates/list"
    ) {
        *era = Some(Era::Stateless);
    }
    id.is_some().then_some((result.clone(), Some(result)))
}

fn valid_request_id(id: &Value) -> bool {
    id.is_string() || id.as_i64().is_some() || id.as_u64().is_some()
}

fn has_stateless_version(request: &Value) -> bool {
    request
        .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
        .is_some()
}

fn valid_stateless_metadata(request: &Value) -> bool {
    let Some(metadata) = request
        .get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    metadata
        .get("io.modelcontextprotocol/protocolVersion")
        .and_then(Value::as_str)
        == Some("2026-07-28")
        && metadata
            .get("io.modelcontextprotocol/clientCapabilities")
            .is_some_and(Value::is_object)
}

fn replay_handshake(
    child: &mut RunningBackend,
    recorded: &[RecordedRequest],
    replay: &mut VecDeque<(Value, Option<Raw>)>,
    snapshot: Option<&Snapshot>,
    era: Option<&Era>,
    request_metadata: Option<&Value>,
) -> Result<bool> {
    replay.clear();
    // Hosts were answered from the stdio handshake. A shared backend is
    // verified against the socket handshake instead, or not at all without one.
    let socket = match child {
        RunningBackend::Shared(_) => Some(snapshot.and_then(|snapshot| snapshot.socket.as_deref())),
        RunningBackend::Child(_) => None,
    };
    // Synthetic probes only verify; skip them when nothing can be verified.
    let probe = !matches!(socket, Some(None));

    let mut frames = recorded
        .iter()
        // Without verification, a cached stateless request needs no replay
        // (#80): each one carries its own metadata, and a host may still
        // choose the legacy era after discovering. The initialize sequence is
        // always replayed, whatever metadata its frames carry. A later call
        // missing its metadata then gets the backend's own not-initialized
        // error, not a replayed era.
        .filter(|request| {
            probe
                // A live-forwarded request (no cached answer) is replayed.
                || request.expected.is_none()
                || matches!(
                    request_method(&request.frame).as_deref(),
                    Some("initialize" | "notifications/initialized")
                )
                || !serde_json::from_slice::<Value>(trim_newline(&request.frame))
                    .is_ok_and(|request| valid_stateless_metadata(&request))
        })
        .map(|request| (request.frame.clone(), request.expected.clone()))
        .collect::<Vec<_>>();
    if let Some(snapshot) = snapshot {
        match era {
            Some(Era::Initialize(protocol)) => {
                let initialized = recorded.iter().any(|request| {
                    request_method(&request.frame).as_deref() == Some("notifications/initialized")
                });
                if !initialized
                    && let Some(index) = frames.iter().position(|(frame, _)| {
                        request_method(frame).as_deref() == Some("initialize")
                    })
                {
                    frames.insert(
                        index + 1,
                        (
                            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n"
                                .to_vec(),
                            None,
                        ),
                    );
                }
                let listed = recorded
                    .iter()
                    .any(|request| request_method(&request.frame).as_deref() == Some("tools/list"));
                if probe
                    && !listed
                    && let Some(handshake) = snapshot.initialize.get(protocol)
                {
                    frames.push((
                        request_frame("_asuite_initialize_tools", "tools/list", json!({}))?,
                        Some(handshake.tools_list.clone()),
                    ));
                }
            }
            Some(Era::Stateless) => {
                let metadata = request_metadata.cloned().or_else(|| {
                    recorded.iter().find_map(|record| {
                        let request: Value = serde_json::from_slice(&record.frame).ok()?;
                        valid_stateless_metadata(&request)
                            .then(|| request.pointer("/params/_meta").cloned())
                            .flatten()
                    })
                });
                let params =
                    metadata.map_or_else(stateless_metadata, |metadata| json!({"_meta": metadata}));
                let discovered = recorded.iter().any(|request| {
                    request_method(&request.frame).as_deref() == Some("server/discover")
                });
                if probe
                    && !discovered
                    && let Some(result) = &snapshot.server_discover
                {
                    let id = json!("_asuite_discover");
                    frames.insert(
                        0,
                        (
                            request_frame(id.as_str().unwrap(), "server/discover", params.clone())?,
                            Some(result.clone()),
                        ),
                    );
                }
                let listed = recorded
                    .iter()
                    .any(|request| request_method(&request.frame).as_deref() == Some("tools/list"));
                if probe
                    && !listed
                    && let Some(result) = &snapshot.stateless_tools_list
                {
                    let id = json!("_asuite_stateless_tools");
                    frames.push((
                        request_frame(id.as_str().unwrap(), "tools/list", params)?,
                        Some(result.clone()),
                    ));
                }
            }
            None => {}
        }
    }

    let mut socket_era = None;
    for (frame, expected) in frames {
        let request = serde_json::from_slice::<Value>(trim_newline(&frame)).ok();
        let id = request
            .as_ref()
            .and_then(|request| request.get("id").cloned());
        if let Some(id) = id {
            let result = match socket {
                None => expected,
                // Like stdio, verify only what was served from cache or probed;
                // a live answer already came from the backend.
                Some(socket) => expected
                    .and(socket.zip(request.as_ref()))
                    .and_then(|(socket, request)| {
                        snapshot_response(socket, request, &mut socket_era)
                    })
                    .map(|(result, _)| result),
            };
            replay.push_back((id, result));
        }
        child.send(&frame)?;
    }
    Ok(probe)
}

/// Whether a handshake request is kept for replay. Other handshake calls
/// stop at 16, so repeated cached discovery cannot crowd out the legacy
/// initialize sequence, which is kept up to a hard bound of 32.
fn records(method: &str, recorded: usize) -> bool {
    is_handshake_method(method)
        && (recorded < 16
            || (recorded < 32 && matches!(method, "initialize" | "notifications/initialized")))
}

fn is_handshake_method(method: &str) -> bool {
    matches!(
        method,
        "initialize"
            | "notifications/initialized"
            | "tools/list"
            | "server/discover"
            | "skills/list"
            | "skills/get"
            | "resources/list"
            | "resources/templates/list"
    )
}

fn request_method(frame: &[u8]) -> Option<String> {
    serde_json::from_slice::<Value>(trim_newline(frame))
        .ok()?
        .get("method")?
        .as_str()
        .map(str::to_owned)
}

fn request_frame(id: &str, method: &str, params: Value) -> Result<Vec<u8>> {
    let mut bytes =
        serde_json::to_vec(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn stateless_metadata() -> Value {
    json!({"_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {}
    }})
}

fn start_backend(
    spec: &Backend,
    connect: Option<&Connector<'_>>,
    sender: &SyncSender<Event>,
    generation: &mut u64,
    child: &mut Option<RunningBackend>,
) -> Result<()> {
    *generation += 1;
    let current = *generation;
    if let Some(connect) = connect {
        match connect().and_then(SharedBackend::start) {
            Ok((running, reader)) => {
                spawn_backend_reader(reader, sender.clone(), current, true);
                *child = Some(RunningBackend::Shared(running));
                return Ok(());
            }
            Err(error) => {
                eprintln!(
                    "{} shared MCP connection failed: {error}; serving this session with a stdio backend",
                    spec.tool
                );
            }
        }
    }
    let (running, reader) = PipedBackend::start(spec)?;
    spawn_backend_reader(reader, sender.clone(), current, false);
    *child = Some(RunningBackend::Child(running));
    Ok(())
}

fn spawn_reader<R: BufRead + Send + 'static>(
    mut reader: R,
    sender: SyncSender<Event>,
    wrap: fn(io::Result<Option<Vec<u8>>>) -> Event,
) {
    thread::spawn(move || {
        loop {
            let frame = backend::read_frame(&mut reader);
            let ended = matches!(frame, Ok(None) | Err(_));
            if sender.send(wrap(frame)).is_err() || ended {
                break;
            }
        }
    });
}

fn spawn_backend_reader(
    reader: impl BufRead + Send + 'static,
    sender: SyncSender<Event>,
    generation: u64,
    require_newline: bool,
) {
    thread::spawn(move || {
        let mut reader = reader;
        loop {
            let frame = backend::read_frame(&mut reader).and_then(|frame| {
                if require_newline && frame.as_ref().is_some_and(|frame| !frame.ends_with(b"\n")) {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "shared backend response ended before its newline",
                    ));
                }
                Ok(frame)
            });
            let ended = matches!(frame, Ok(None) | Err(_));
            if sender.send(Event::Backend(generation, frame)).is_err() || ended {
                break;
            }
        }
    });
}

fn trim_newline(frame: &[u8]) -> &[u8] {
    frame.strip_suffix(b"\n").unwrap_or(frame)
}

/// The cached result is written as its text, which holds no line break.
fn write_response(output: &mut impl Write, id: &Value, result: &Raw) -> io::Result<()> {
    output.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":")?;
    serde_json::to_writer(&mut *output, id)?;
    output.write_all(b",\"result\":")?;
    output.write_all(result.get().as_bytes())?;
    output.write_all(b"}\n")?;
    output.flush()
}

fn write_error(output: &mut impl Write, id: Value, code: i64, message: &str) -> io::Result<()> {
    serde_json::to_writer(
        &mut *output,
        &json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message}}),
    )?;
    output.write_all(b"\n")?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Snapshot;
    use std::{
        collections::BTreeMap,
        fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
        sync::{Arc, Mutex, mpsc::Receiver},
    };

    struct ChannelReader {
        receiver: Receiver<Vec<u8>>,
        current: Vec<u8>,
        offset: usize,
    }

    impl Read for ChannelReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.offset == self.current.len() {
                match self.receiver.recv() {
                    Ok(mut next) => {
                        next.push(b'\n');
                        self.current = next;
                        self.offset = 0;
                    }
                    Err(_) => return Ok(0),
                }
            }
            let count = buffer.len().min(self.current.len() - self.offset);
            buffer[..count].copy_from_slice(&self.current[self.offset..self.offset + count]);
            self.offset += count;
            Ok(count)
        }
    }

    #[derive(Clone)]
    struct SharedOutput(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn directory(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "suite-shim-{label}-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    fn backend(directory: &std::path::Path, body: &str) -> Backend {
        let script = directory.join("backend.sh");
        fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        Backend {
            tool: "fixture".into(),
            // Run the script through sh: executing a file this process just wrote
            // races a concurrent fork that still holds the write descriptor (ETXTBSY, #106).
            program: "/bin/sh".into(),
            args: vec![script.into()],
        }
    }

    fn write_value(output: &mut impl Write, id: Value, result: Value) -> io::Result<()> {
        write_response(output, &id, &result.into())
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            lazy: true,
            socket: None,
            initialize: BTreeMap::from([(
                "2025-03-26".into(),
                crate::InitializeSnapshot {
                    initialize: json!({"protocolVersion":"2025-03-26"}).into(),
                    tools_list: json!({"tools":[]}).into(),
                },
            )]),
            server_discover: Some(
                json!({"capabilities":{"extensions":{"io.modelcontextprotocol/skills":{}}}}).into(),
            ),
            stateless_tools_list: Some(json!({"tools":[]}).into()),
            skills_list: Some(json!({"skills":[{"uri":"fixture://skill"}]}).into()),
            skills_get: BTreeMap::from([(
                "fixture://skill".into(),
                json!({"content":"skill"}).into(),
            )]),
            resources_list: Some(json!({"resources":[]}).into()),
            resources_templates_list: Some(json!({"resourceTemplates":[]}).into()),
        }
    }

    fn run_input(spec: Backend, snapshot: Snapshot, frames: Vec<Vec<u8>>) -> Vec<u8> {
        let (sender, receiver) = mpsc::channel();
        for frame in frames {
            sender.send(frame).unwrap();
        }
        drop(sender);
        let output = Arc::new(Mutex::new(Vec::new()));
        run(
            &spec,
            Some(snapshot),
            None,
            &|_| {},
            None,
            ChannelReader {
                receiver,
                current: Vec::new(),
                offset: 0,
            },
            SharedOutput(output.clone()),
        )
        .unwrap();
        output.lock().unwrap().clone()
    }

    #[test]
    fn initialize_stateless_and_skill_handshakes_do_not_start_backend() {
        for (label, frames) in [
            ("initialize", vec![
                br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{}}}"#.to_vec(),
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec(),
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#.to_vec(),
            ]),
            ("stateless", vec![
                br#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#.to_vec(),
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#.to_vec(),
                br#"{"jsonrpc":"2.0","id":3,"method":"skills/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#.to_vec(),
                br#"{"jsonrpc":"2.0","id":4,"method":"skills/get","params":{"uri":"fixture://skill","_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#.to_vec(),
            ]),
            ("stateless-standalone", vec![
                br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#.to_vec(),
            ]),
            ("discover-then-initialize", vec![
                br#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#.to_vec(),
                br#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{}}}"#.to_vec(),
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec(),
                br#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#.to_vec(),
            ]),
        ] {
            let directory = directory(label);
            let marker = directory.join("started");
            let spec = backend(&directory, &format!("touch '{}'", marker.display()));
            let output = run_input(spec, snapshot(), frames);
            assert!(!marker.exists(), "backend started during {label} handshake");
            assert!(!output.is_empty());
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn backend_exit_returns_error_then_next_call_starts_a_new_backend() {
        let directory = directory("retry");
        let first = directory.join("first");
        let release = directory.join("release");
        let body = format!(
            r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"tools/call"'*)
      if [ ! -f '{first}' ]; then
        touch '{first}'
        while [ ! -f '{release}' ]; do :; done
        exit 17
      fi
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"ok":true}}}}\n' "$id"
      ;;
    *'"method":"initialize"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-03-26"}}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[]}}}}\n' "$id" ;;
  esac
done
"#,
            first = first.display(),
            release = release.display()
        );
        let spec = backend(&directory, &body);
        let (input_tx, input_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_for_thread = output.clone();
        let thread = std::thread::spawn(move || {
            run(
                &spec,
                Some(snapshot()),
                None,
                &|_| {},
                None,
                ChannelReader {
                    receiver: input_rx,
                    current: Vec::new(),
                    offset: 0,
                },
                SharedOutput(output_for_thread),
            )
        });
        input_tx.send(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{}}}"#.to_vec()).unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec())
            .unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#.to_vec())
            .unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{}}"#.to_vec())
            .unwrap();
        wait_for(&first);
        fs::write(&release, "go").unwrap();
        wait_for_output(&output, "backend exited during request");
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{}}"#.to_vec())
            .unwrap();
        drop(input_tx);
        thread.join().unwrap().unwrap();
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(output.contains("fixture backend exited during request (exit status: 17)"));
        assert!(output.contains(r#""id":11,"result":{"ok":true}"#));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn closed_backend_stdin_fails_pending_calls_and_restarts() {
        let directory = directory("broken-pipe");
        let closed = directory.join("stdin-closed");
        let spec = backend(
            &directory,
            &format!(
                r#"
if [ ! -f '{closed}' ]; then
  IFS= read -r line
  exec 0<&-
  touch '{closed}'
  exec sleep 10
fi
IFS= read -r line
printf '{{"jsonrpc":"2.0","id":12,"result":{{"ok":true}}}}\n'
"#,
                closed = closed.display(),
            ),
        );
        let (input_tx, input_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let relay_output = output.clone();
        let worker = thread::spawn(move || {
            run(
                &spec,
                None,
                None,
                &|_| {},
                None,
                ChannelReader {
                    receiver: input_rx,
                    current: Vec::new(),
                    offset: 0,
                },
                SharedOutput(relay_output),
            )
        });
        let call = |id| {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call"})
                .to_string()
                .into_bytes()
        };
        input_tx.send(call(10)).unwrap();
        wait_for(&closed);
        input_tx.send(call(11)).unwrap();
        wait_for_output(&output, r#""id":11,"error""#);
        input_tx.send(call(12)).unwrap();
        wait_for_output(&output, r#""id":12,"result""#);
        drop(input_tx);
        worker.join().unwrap().unwrap();
        let bytes = output.lock().unwrap();
        let messages: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(messages.len(), 3);
        for (index, id) in [10, 11].into_iter().enumerate() {
            assert_eq!(messages[index]["id"], id);
            assert_eq!(messages[index]["error"]["code"], -32000);
            let message = messages[index]["error"]["message"].as_str().unwrap();
            assert!(message.contains("fixture shim stopped the backend"));
            assert!(message.contains("stopped reading its stdin"));
        }
        assert_eq!(messages[2]["result"]["ok"], true);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn shared_disconnect_reports_pending_error_and_reconnects() {
        use std::os::unix::net::UnixStream;

        let directory = tempfile::tempdir().unwrap();
        let spec = backend(directory.path(), "exit 1");
        let (input_tx, input_rx) = mpsc::channel();
        let (connect_tx, connect_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let relay_output = output.clone();
        let worker = thread::spawn(move || {
            let connect = || {
                connect_rx
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(io::Error::other)
            };
            run(
                &spec,
                None,
                None,
                &|_| {},
                Some(&connect),
                ChannelReader {
                    receiver: input_rx,
                    current: Vec::new(),
                    offset: 0,
                },
                SharedOutput(relay_output),
            )
        });
        for id in [1, 2] {
            let (client, mut server) = UnixStream::pair().unwrap();
            server
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            connect_tx.send(client).unwrap();
            let frame = request_frame(&format!("call{id}"), "tools/call", json!({})).unwrap();
            // ChannelReader appends the delimiter; leave no unread byte at disconnect.
            input_tx
                .send(frame.strip_suffix(b"\n").unwrap().to_vec())
                .unwrap();
            let mut request = vec![0; frame.len()];
            server.read_exact(&mut request).unwrap();
            assert_eq!(request, frame);
            if id == 1 {
                drop(server);
                wait_for_output(&output, "shared backend disconnected during request");
            } else {
                write_value(&mut server, json!("call2"), json!({"ok":true})).unwrap();
                wait_for_output(&output, r#""ok":true"#);
                let bytes = output.lock().unwrap();
                let response: Value = serde_json::from_slice(
                    bytes
                        .rsplit(|&byte| byte == b'\n')
                        .find(|line| !line.is_empty())
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(response["id"], "call2");
                assert_eq!(response["result"], json!({"ok":true}));
                drop(bytes);
                drop(input_tx);
                assert_eq!(server.read(&mut [0]).unwrap(), 0);
                break;
            }
        }
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn backend_request_with_host_id_keeps_the_host_call_pending() {
        use std::os::unix::net::UnixStream;

        let directory = tempfile::tempdir().unwrap();
        let spec = backend(directory.path(), "exit 1");
        let (input_tx, input_rx) = mpsc::channel();
        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let client = Mutex::new(Some(client));
        let output = Arc::new(Mutex::new(Vec::new()));
        let relay_output = output.clone();
        let worker = thread::spawn(move || {
            let connect = || {
                client
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| io::Error::other("one shared session"))
            };
            run(
                &spec,
                None,
                None,
                &|_| {},
                Some(&connect),
                ChannelReader {
                    receiver: input_rx,
                    current: Vec::new(),
                    offset: 0,
                },
                SharedOutput(relay_output),
            )
        });
        let frame = request_frame("7", "tools/call", json!({})).unwrap();
        input_tx
            .send(frame.strip_suffix(b"\n").unwrap().to_vec())
            .unwrap();
        let mut request = vec![0; frame.len()];
        server.read_exact(&mut request).unwrap();
        // The backend's own request reuses the host's id, then it goes away.
        writeln!(
            server,
            "{}",
            json!({"jsonrpc":"2.0","id":"7","method":"sampling/createMessage","params":{}})
        )
        .unwrap();
        wait_for_output(&output, "sampling/createMessage");
        drop(server);
        // The host call is still pending, so it gets the retry error.
        wait_for_output(&output, "shared backend disconnected during request");
        drop(input_tx);
        worker.join().unwrap().unwrap();
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let failed = output
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|frame| frame.get("error").is_some())
            .unwrap();
        assert_eq!(failed["id"], "7", "{output}");
    }

    #[test]
    fn write_failure_drains_queued_success_before_failing_other_calls() {
        struct ObservedInput(ChannelReader, mpsc::Sender<()>);
        impl Read for ObservedInput {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                let _ = self.1.send(());
                self.0.read(bytes)
            }
        }

        struct PausedOutput {
            output: SharedOutput,
            waiting: mpsc::Sender<()>,
            resume: Option<Receiver<()>>,
        }
        impl Write for PausedOutput {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if let Some(resume) = self.resume.take() {
                    self.waiting.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                self.output.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.output.flush()
            }
        }

        let directory = directory("queued-response");
        let release = directory.join("write-result");
        let closed = directory.join("stdin-closed");
        let spec = backend(
            &directory,
            &format!(
                r#"
IFS= read -r line
if [ ! -f '{closed}' ]; then
  printf '{{"jsonrpc":"2.0","method":"notifications/message"}}\n'
  while [ ! -f '{release}' ]; do sleep 0.01; done
  printf '{{"jsonrpc":"2.0","id":10,"result":{{"applied":true}}}}\n'
  exec 0<&-
  touch '{closed}'
  exec sleep 10
fi
printf '{{"jsonrpc":"2.0","id":12,"result":{{"ok":true}}}}\n'
"#,
                closed = closed.display(),
                release = release.display(),
            ),
        );
        let (input_tx, input_rx) = mpsc::channel();
        let (read_tx, read_rx) = mpsc::channel();
        let (waiting_tx, waiting_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let relay_output = output.clone();
        let worker = thread::spawn(move || {
            run(
                &spec,
                None,
                None,
                &|_| {},
                None,
                ObservedInput(
                    ChannelReader {
                        receiver: input_rx,
                        current: Vec::new(),
                        offset: 0,
                    },
                    read_tx,
                ),
                PausedOutput {
                    output: SharedOutput(relay_output),
                    waiting: waiting_tx,
                    resume: Some(resume_rx),
                },
            )
        });
        let call = |id| {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call"})
                .to_string()
                .into_bytes()
        };
        let deadline = Duration::from_secs(5);
        read_rx.recv_timeout(deadline).unwrap();
        input_tx.send(call(10)).unwrap();
        read_rx.recv_timeout(deadline).unwrap();
        waiting_rx.recv_timeout(deadline).unwrap();
        input_tx.send(call(11)).unwrap();
        read_rx.recv_timeout(deadline).unwrap();
        fs::write(release, b"").unwrap();
        wait_for(&closed);
        resume_tx.send(()).unwrap();
        wait_for_output(&output, r#""id":11,"error""#);
        input_tx.send(call(12)).unwrap();
        wait_for_output(&output, r#""id":12,"result""#);
        drop(input_tx);
        worker.join().unwrap().unwrap();

        let bytes = output.lock().unwrap();
        let messages: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let calls: Vec<_> = messages
            .iter()
            .filter(|message| message.get("id").is_some())
            .collect();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0]["id"], 10);
        assert_eq!(calls[0]["result"]["applied"], true);
        assert_eq!(calls[1]["id"], 11);
        assert_eq!(calls[1]["error"]["code"], -32000);
        assert_eq!(calls[2]["id"], 12);
        assert_eq!(calls[2]["result"]["ok"], true);
        fs::remove_dir_all(directory).unwrap();
    }

    /// Returns stale marks, host output and the synthetic probe ids the backend saw.
    fn shared_replay(socket: Option<Snapshot>, host_lists: bool) -> (usize, String, Vec<Value>) {
        use std::{io::BufRead, os::unix::net::UnixStream};

        let directory = tempfile::tempdir().unwrap();
        let spec = backend(directory.path(), "exit 1");
        let mut captured = snapshot();
        captured.socket = socket.map(Box::new);
        let (client, server) = UnixStream::pair().unwrap();
        let server_thread = thread::spawn(move || {
            let mut writer = server.try_clone().unwrap();
            let mut probes = Vec::new();
            for line in io::BufReader::new(server).lines() {
                let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                let Some(id) = request.get("id").cloned() else {
                    continue;
                };
                if id.as_str().is_some_and(|id| id.starts_with("_asuite")) {
                    probes.push(id.clone());
                }
                // The socket transport answers tools/list differently from the snapshot.
                let result = match request["method"].as_str() {
                    Some("initialize") => json!({"protocolVersion":"2025-03-26"}),
                    Some("tools/list") => json!({"tools":[{"name":"socket-only"}]}),
                    _ => json!({"ok":true}),
                };
                write_value(&mut writer, id, result).unwrap();
            }
            probes
        });
        let client = Mutex::new(Some(client));
        let connect = || {
            client
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| io::Error::other("one shared session"))
        };
        let (input_tx, input_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let stale_calls = AtomicUsize::new(0);
        for frame in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{}}"#,
        ]
        .into_iter()
        .filter(|frame| host_lists || !frame.contains("tools/list"))
        {
            input_tx.send(frame.as_bytes().to_vec()).unwrap();
        }
        thread::scope(|scope| {
            let relay = scope.spawn(|| {
                run_inner(
                    &spec,
                    Some(captured),
                    &|_| {
                        stale_calls.fetch_add(1, Ordering::SeqCst);
                    },
                    ChannelReader {
                        receiver: input_rx,
                        current: Vec::new(),
                        offset: 0,
                    },
                    SharedOutput(output.clone()),
                    RelayOptions {
                        idle_timeout: None,
                        verification_timeout: Duration::from_secs(3),
                        connect: Some(&connect),
                    },
                )
            });
            wait_for_output(&output, r#""ok":true"#);
            drop(input_tx);
            relay.join().unwrap().unwrap();
        });
        let probes = server_thread.join().unwrap();
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        (stale_calls.load(Ordering::SeqCst), output, probes)
    }

    #[test]
    fn shared_replay_verifies_against_the_socket_handshake() {
        let mut matching = snapshot();
        matching
            .initialize
            .get_mut("2025-03-26")
            .unwrap()
            .tools_list = json!({"tools":[{"name":"socket-only"}]}).into();
        let (stale, output, _) = shared_replay(Some(matching), true);
        assert_eq!(stale, 0);
        // Hosts still see the stdio handshake, which a stdio fallback would serve.
        let listed = output
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|response| response["id"] == 2)
            .unwrap();
        assert_eq!(listed["result"], json!({"tools":[]}), "{output}");
        assert!(!output.contains("socket-only"), "{output}");
        assert_eq!(shared_replay(None, true).0, 0);
        assert_eq!(shared_replay(Some(snapshot()), true).0, 1);
    }

    #[test]
    fn shared_replay_leaves_live_answers_unverified() {
        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let (shared, _reader) = crate::shared::SharedBackend::start(client).unwrap();
        let mut child = RunningBackend::Shared(shared);
        let mut captured = snapshot();
        captured.socket = Some(Box::new(snapshot()));
        let frame = |id: u64| {
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"initialize","params":{{"protocolVersion":"2025-03-26","capabilities":{{}},"clientInfo":{{}}}}}}"#)
                .into_bytes()
        };
        let recorded = [
            RecordedRequest {
                frame: frame(1),
                expected: None,
            },
            RecordedRequest {
                frame: frame(2),
                expected: Some(json!({}).into()),
            },
        ];
        let mut replay = VecDeque::new();
        replay_handshake(
            &mut child,
            &recorded,
            &mut replay,
            Some(&captured),
            Some(&Era::Initialize("2025-03-26".into())),
            None,
        )
        .unwrap();
        let expected = |id: u64| {
            replay
                .iter()
                .find(|(key, _)| *key == json!(id))
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(expected(1), None);
        assert!(expected(2).is_some());
    }

    #[test]
    fn unverifiable_shared_session_skips_cached_stateless_replay() {
        use std::os::unix::net::UnixStream;

        let (client, server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let (shared, _reader) = crate::shared::SharedBackend::start(client).unwrap();
        let mut child = RunningBackend::Shared(shared);
        // A shared session with no socket record cannot be verified.
        let captured = snapshot();
        let discover = request_frame("1", "server/discover", stateless_metadata()).unwrap();
        assert!(valid_stateless_metadata(
            &serde_json::from_slice::<Value>(trim_newline(&discover)).unwrap()
        ));
        let recorded = [RecordedRequest {
            frame: discover,
            expected: Some(json!({}).into()),
        }];
        let mut replay = VecDeque::new();
        let verifiable = replay_handshake(
            &mut child,
            &recorded,
            &mut replay,
            Some(&captured),
            Some(&Era::Stateless),
            None,
        )
        .unwrap();
        assert!(!verifiable);
        assert!(replay.is_empty(), "{replay:?}");
        let mut byte = [0];
        let read = (&server).read(&mut byte);
        assert!(
            read.is_err_and(|error| matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )),
            "the cached stateless request was replayed"
        );

        // A host that discovered statelessly and then chose the legacy era:
        // the cached discover is not replayed before initialize.
        let discover = request_frame("d", "server/discover", stateless_metadata()).unwrap();
        let initialize = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{}}}\n";
        let recorded = [
            RecordedRequest {
                frame: discover,
                expected: Some(json!({}).into()),
            },
            RecordedRequest {
                frame: initialize.to_vec(),
                expected: Some(json!({}).into()),
            },
        ];
        replay_handshake(
            &mut child,
            &recorded,
            &mut replay,
            Some(&captured),
            Some(&Era::Initialize("2025-03-26".into())),
            None,
        )
        .unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut lines = io::BufReader::new(&server).lines();
        for method in ["initialize", "notifications/initialized"] {
            let sent: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
            assert_eq!(sent["method"], method);
        }

        // A legacy notifications/initialized is replayed even when it
        // carries the stateless metadata keys.
        let listed = request_frame("2", "tools/list", stateless_metadata()).unwrap();
        let initialized = br#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#;
        let recorded = [
            RecordedRequest {
                frame: [&initialized[..], b"\n"].concat(),
                expected: None,
            },
            RecordedRequest {
                frame: listed,
                expected: Some(json!({}).into()),
            },
        ];
        replay_handshake(
            &mut child,
            &recorded,
            &mut replay,
            Some(&captured),
            Some(&Era::Initialize("2025-03-26".into())),
            None,
        )
        .unwrap();
        // The cached stateless tools/list is not replayed.
        assert!(replay.is_empty(), "{replay:?}");
        let sent: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(sent["method"], "notifications/initialized");

        // A stateless request the backend answered live is still replayed.
        let live = request_frame("3", "tools/list", stateless_metadata()).unwrap();
        let recorded = [RecordedRequest {
            frame: live,
            expected: None,
        }];
        replay_handshake(
            &mut child,
            &recorded,
            &mut replay,
            Some(&captured),
            Some(&Era::Stateless),
            None,
        )
        .unwrap();
        assert_eq!(replay.len(), 1);
        let sent: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(sent["id"], "3");

        // The legacy initialize sequence is still replayed, unarmed.
        let initialize = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{}}}\n";
        let recorded = [RecordedRequest {
            frame: initialize.to_vec(),
            expected: Some(json!({}).into()),
        }];
        let verifiable = replay_handshake(
            &mut child,
            &recorded,
            &mut replay,
            Some(&captured),
            Some(&Era::Initialize("2025-03-26".into())),
            None,
        )
        .unwrap();
        assert!(!verifiable);
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].1, None);
        let sent: Vec<Value> = (0..2)
            .map(|_| serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap())
            .collect();
        assert_eq!(sent[0]["method"], "initialize");
        assert_eq!(sent[0]["id"], 1);
        assert_eq!(sent[1]["method"], "notifications/initialized");
    }

    #[test]
    fn unverifiable_shared_replay_does_not_hold_the_first_call() {
        use std::{io::BufRead, os::unix::net::UnixStream};

        let directory = tempfile::tempdir().unwrap();
        let spec = backend(directory.path(), "exit 1");
        // No socket record: the shared session cannot be verified.
        let captured = snapshot();
        let (client, server) = UnixStream::pair().unwrap();
        // The backend answers the replayed initialize only after it has
        // seen the first live call, so an armed deadline would hold that
        // call back until the verification timeout.
        let server_thread = thread::spawn(move || {
            let mut writer = server.try_clone().unwrap();
            let mut withheld = None;
            for line in io::BufReader::new(server).lines() {
                let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                let Some(id) = request.get("id").cloned() else {
                    continue;
                };
                match request["method"].as_str() {
                    Some("initialize") => withheld = Some(id),
                    _ => {
                        // A server request whose id collides with the
                        // replayed initialize must still reach the host.
                        let collide = withheld.clone().unwrap();
                        writeln!(
                            writer,
                            "{}",
                            json!({"jsonrpc":"2.0","id":collide,"method":"sampling/createMessage","params":{}})
                        )
                        .unwrap();
                        write_value(&mut writer, id, json!({"ok":true})).unwrap();
                        if let Some(id) = withheld.take() {
                            write_value(&mut writer, id, json!({"protocolVersion":"2025-03-26"}))
                                .unwrap();
                        }
                    }
                }
            }
        });
        let client = Mutex::new(Some(client));
        let connect = || {
            client
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| io::Error::other("one shared session"))
        };
        let (input_tx, input_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        for frame in [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{}}"#,
        ] {
            input_tx.send(frame.as_bytes().to_vec()).unwrap();
        }
        thread::scope(|scope| {
            let relay = scope.spawn(|| {
                run_inner(
                    &spec,
                    Some(captured),
                    &|_| {},
                    ChannelReader {
                        receiver: input_rx,
                        current: Vec::new(),
                        offset: 0,
                    },
                    SharedOutput(output.clone()),
                    RelayOptions {
                        idle_timeout: None,
                        verification_timeout: Duration::from_secs(30),
                        connect: Some(&connect),
                    },
                )
            });
            // Poll without panicking inside the scope, so a regression
            // fails the test instead of hanging the join.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut seen = false;
            while !seen && Instant::now() < deadline {
                seen = String::from_utf8_lossy(&output.lock().unwrap()).contains(r#""ok":true"#);
                thread::sleep(Duration::from_millis(10));
            }
            drop(input_tx);
            relay.join().unwrap().unwrap();
            assert!(seen, "the first call was held back");
        });
        server_thread.join().unwrap();
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let responses: Vec<Value> = output
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            responses
                .iter()
                .any(|frame| frame["method"] == "sampling/createMessage"),
            "{output}"
        );
        // The host saw its cached initialize once and the call result; the
        // replayed initialize reply was swallowed.
        assert_eq!(
            responses
                .iter()
                .filter(|response| response["id"] == 1 && response.get("method").is_none())
                .count(),
            1,
            "{output}"
        );
        assert!(
            responses
                .iter()
                .any(|response| response["id"] == 10 && response["result"] == json!({"ok":true})),
            "{output}"
        );
    }

    #[test]
    fn cached_discovery_cannot_crowd_out_the_initialize_sequence() {
        assert!(records("server/discover", 15));
        assert!(!records("server/discover", 16));
        assert!(records("initialize", 16));
        assert!(records("notifications/initialized", 31));
        assert!(!records("initialize", 32));
        assert!(!records("tools/call", 0));
    }

    #[test]
    fn unverifiable_shared_session_sends_no_synthetic_probes() {
        let (stale, _, probes) = shared_replay(None, false);
        assert_eq!(stale, 0);
        assert!(probes.is_empty(), "{probes:?}");
        // With a socket handshake, the missing host tools/list is probed.
        let (_, _, probes) = shared_replay(Some(snapshot()), false);
        assert_eq!(probes, [json!("_asuite_initialize_tools")]);
    }

    #[test]
    fn verification_timeout_forwards_call_without_marking_snapshot_stale() {
        let directory = directory("verification-timeout");
        let body = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      sleep 0.2
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-03-26"}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
      ;;
  esac
done
"#;
        let spec = backend(&directory, body);
        let (input_tx, input_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_for_thread = output.clone();
        let stale_calls = Arc::new(AtomicUsize::new(0));
        let stale_calls_for_thread = stale_calls.clone();
        let thread = std::thread::spawn(move || {
            run_inner(
                &spec,
                Some(snapshot()),
                &move |_| {
                    stale_calls_for_thread.fetch_add(1, Ordering::SeqCst);
                },
                ChannelReader {
                    receiver: input_rx,
                    current: Vec::new(),
                    offset: 0,
                },
                SharedOutput(output_for_thread),
                RelayOptions {
                    idle_timeout: None,
                    verification_timeout: Duration::from_millis(25),
                    connect: None,
                },
            )
        });
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{}}}"#.to_vec())
            .unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec())
            .unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#.to_vec())
            .unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{}}"#.to_vec())
            .unwrap();
        wait_for_output(&output, r#""id":10,"result":{"ok":true}"#);
        drop(input_tx);
        thread.join().unwrap().unwrap();
        assert_eq!(stale_calls.load(Ordering::SeqCst), 0);
        assert!(
            String::from_utf8(output.lock().unwrap().clone())
                .unwrap()
                .contains(r#""id":10,"result":{"ok":true}"#)
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn idle_timeout_stops_backend_and_next_call_restarts_it() {
        let directory = directory("idle");
        let starts = directory.join("starts");
        let body = format!(
            r#"
echo $$ >> '{starts}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-03-26"}}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[]}}}}\n' "$id" ;;
    *'"method":"tools/call"'*) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"ok":true}}}}\n' "$id" ;;
  esac
done
"#,
            starts = starts.display()
        );
        let spec = backend(&directory, &body);
        let (input_tx, input_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_for_thread = output.clone();
        let thread = std::thread::spawn(move || {
            run(
                &spec,
                Some(snapshot()),
                Some(Duration::from_millis(80)),
                &|_| {},
                None,
                ChannelReader {
                    receiver: input_rx,
                    current: Vec::new(),
                    offset: 0,
                },
                SharedOutput(output_for_thread),
            )
        });
        input_tx.send(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{}}}"#.to_vec()).unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_vec())
            .unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#.to_vec())
            .unwrap();
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{}}"#.to_vec())
            .unwrap();
        wait_for_output(&output, r#""id":10,"result":{"ok":true}"#);
        let first_pid: u32 = fs::read_to_string(&starts)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        wait_for_process_exit(first_pid);
        input_tx
            .send(br#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{}}"#.to_vec())
            .unwrap();
        drop(input_tx);
        thread.join().unwrap().unwrap();
        let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        assert!(output.contains(r#""id":10,"result":{"ok":true}"#));
        assert!(output.contains(r#""id":11,"result":{"ok":true}"#));
        assert_eq!(fs::read_to_string(&starts).unwrap().lines().count(), 2);
        fs::remove_dir_all(directory).unwrap();
    }

    fn wait_for(path: &std::path::Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            thread::yield_now();
        }
    }

    fn wait_for_output(output: &Arc<Mutex<Vec<u8>>>, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if String::from_utf8_lossy(&output.lock().unwrap()).contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for output {needle}"
            );
            thread::yield_now();
        }
    }

    fn wait_for_process_exit(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let active = std::process::Command::new("/bin/kill")
                .args(["-0", &pid.to_string()])
                .status()
                .is_ok_and(|status| status.success());
            if !active {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "idle backend process {pid} did not stop"
            );
            thread::yield_now();
        }
    }

    /// A snapshot as a 0.1.24 capture or a hand edit may hold it: pretty
    /// printed, so results carry line breaks, with every protocol (#162).
    fn loaded_snapshot() -> Snapshot {
        let mut fixture = snapshot();
        for protocol in ["2024-11-05", "2025-06-18", "2025-11-25"] {
            fixture.initialize.insert(
                protocol.into(),
                crate::InitializeSnapshot {
                    initialize: json!({"protocolVersion": protocol}).into(),
                    tools_list: json!({"tools":[{"name":"t","inputSchema":{"type":"object"}}]})
                        .into(),
                },
            );
        }
        let text = serde_json::to_string_pretty(&fixture).unwrap();
        assert!(text.contains('\n'));
        let loaded = crate::parse_snapshot(text.as_bytes()).unwrap();
        assert_eq!(loaded, fixture);
        let lists = &loaded.initialize;
        assert!(
            lists["2024-11-05"]
                .tools_list
                .shares(&lists["2025-11-25"].tools_list)
        );
        assert!(
            lists["2025-03-26"]
                .tools_list
                .shares(loaded.stateless_tools_list.as_ref().unwrap())
        );
        loaded
    }

    #[test]
    fn cached_answers_are_single_lines_equal_to_the_snapshot_results() {
        let snapshot = loaded_snapshot();
        let stateless = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;
        let mut cases = Vec::new();
        for (protocol, handshake) in &snapshot.initialize {
            cases.push((
                vec![
                    format!(r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{protocol}","capabilities":{{}},"clientInfo":{{}}}}}}"#),
                    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
                    r#"{"jsonrpc":"2.0","id":"two","method":"tools/list","params":{}}"#.to_owned(),
                    r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#.to_owned(),
                ],
                vec![
                    json!({"jsonrpc":"2.0","id":1,"result":handshake.initialize.to_value()}),
                    json!({"jsonrpc":"2.0","id":"two","result":handshake.tools_list.to_value()}),
                    json!({"jsonrpc":"2.0","id":3,"result":{}}),
                ],
            ));
        }
        let result = |raw: &Option<Raw>| raw.as_ref().unwrap().to_value();
        cases.push((
            vec![
                format!(r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{{stateless}}}}}"#),
                format!(r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{{stateless}}}}}"#),
                format!(r#"{{"jsonrpc":"2.0","id":3,"method":"skills/list","params":{{{stateless}}}}}"#),
                format!(r#"{{"jsonrpc":"2.0","id":4,"method":"skills/get","params":{{"uri":"fixture://skill",{stateless}}}}}"#),
                format!(r#"{{"jsonrpc":"2.0","id":5,"method":"resources/list","params":{{{stateless}}}}}"#),
                format!(r#"{{"jsonrpc":"2.0","id":6,"method":"resources/templates/list","params":{{{stateless}}}}}"#),
            ],
            vec![
                json!({"jsonrpc":"2.0","id":1,"result":result(&snapshot.server_discover)}),
                json!({"jsonrpc":"2.0","id":2,"result":result(&snapshot.stateless_tools_list)}),
                json!({"jsonrpc":"2.0","id":3,"result":result(&snapshot.skills_list)}),
                json!({"jsonrpc":"2.0","id":4,"result":snapshot.skills_get["fixture://skill"].to_value()}),
                json!({"jsonrpc":"2.0","id":5,"result":result(&snapshot.resources_list)}),
                json!({"jsonrpc":"2.0","id":6,"result":result(&snapshot.resources_templates_list)}),
            ],
        ));
        for (frames, expected) in cases {
            let directory = directory("raw-answers");
            let marker = directory.join("started");
            let spec = backend(&directory, &format!("touch '{}'", marker.display()));
            let frames = frames.into_iter().map(String::into_bytes).collect();
            let output = String::from_utf8(run_input(spec, snapshot.clone(), frames)).unwrap();
            assert!(!marker.exists());
            assert!(output.ends_with('\n'));
            let answers: Vec<Value> = output
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(answers, expected);
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn stdio_backend_with_a_different_tool_list_is_reported_stale() {
        for (list, stale) in [
            (r#"{ "tools" : [ ] }"#, 0),
            (r#"{"tools":[{"name":"other"}]}"#, 1),
        ] {
            let directory = directory("raw-stale");
            let spec = backend(
                &directory,
                &format!(
                    r#"IFS= read -r line
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-03-26"}}}}'
IFS= read -r line
IFS= read -r line
printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{list}}}'
IFS= read -r line
printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"ok":true}}}}'"#
                ),
            );
            let (sender, receiver) = mpsc::channel();
            for frame in [
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{}}}"#,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"t"}}"#,
            ] {
                sender.send(frame.as_bytes().to_vec()).unwrap();
            }
            drop(sender);
            let output = Arc::new(Mutex::new(Vec::new()));
            let stale_calls = AtomicUsize::new(0);
            run(
                &spec,
                Some(loaded_snapshot()),
                None,
                &|_| {
                    stale_calls.fetch_add(1, Ordering::SeqCst);
                },
                None,
                ChannelReader {
                    receiver,
                    current: Vec::new(),
                    offset: 0,
                },
                SharedOutput(output.clone()),
            )
            .unwrap();
            let output = String::from_utf8(output.lock().unwrap().clone()).unwrap();
            assert!(output.contains(r#""id":3"#), "{output}");
            assert_eq!(stale_calls.load(Ordering::SeqCst), stale, "{list}");
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn backend_answers_compare_by_text_then_compact_form_then_json() {
        let snapshot: Raw =
            serde_json::from_str(r#"{"tools":[{"name":"t","minimum":1e-6,"maximum":1000000}]}"#)
                .unwrap();
        let same = |text: &str| {
            let raw = serde_json::value::RawValue::from_string(text.to_owned()).unwrap();
            same_result(Some(&raw), &snapshot)
        };
        assert!(same(
            r#"{"tools":[{"name":"t","minimum":1e-6,"maximum":1000000}]}"#
        ));
        // An ares-like answer: another number form, the same JSON.
        assert!(same(
            r#"{"tools":[{"name":"t","minimum":0.000001,"maximum":1000000}]}"#
        ));
        // Another key order needs the parsed comparison.
        assert!(same(
            r#"{"tools":[{"maximum":1000000,"name":"t","minimum":0.000001}]}"#
        ));
        assert!(!same(
            r#"{"tools":[{"name":"t","minimum":0.00001,"maximum":1000000}]}"#
        ));
        assert!(!same_result(None, &snapshot));
    }
}
