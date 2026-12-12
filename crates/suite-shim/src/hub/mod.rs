//! Native agent-hub channel relay (`asuite mcp-shim ahub`).
//!
//! Implements relay contract version 1 as vendored under
//! `contracts/agent-hub-relay-v1` from agent-hub v0.59.0. It relays host stdio
//! to the per-project hub MCP socket and keeps no hub logic. Threads and std
//! sockets only: the shim links no async runtime.

use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    env,
    ffi::OsString,
    fs,
    io::{self, BufReader, Write},
    os::unix::{net::UnixStream, process::CommandExt},
    path::PathBuf,
    process::Command,
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread,
    time::{Duration, Instant},
};

/// The relay contract version this shim advertises to the plugin launcher.
pub const CONTRACT_VERSION: u32 = 1;

const POLICY: &str = include_str!(
    "../../../../contracts/agent-hub-relay-v1/test/fixtures/relay/connection-policy.json"
);
const HOST_LINE_LIMIT: usize = 1024 * 1024;
const ENDPOINT_LINE_LIMIT: usize = 8 * HOST_LINE_LIMIT;
const READY_TIMEOUT: Duration = Duration::from_secs(3);
const GAP_HOLD: Duration = Duration::from_secs(30);
const MAX_PENDING: usize = 128;
const MAX_DELAY: Duration = Duration::from_secs(30);
const HELD_CLOSE: i64 = 4000;
const WIRE_MISMATCH_CLOSE: i64 = 4426;
const WIRE_MISMATCH_RETRY: Duration = Duration::from_secs(300);
const DETACH_CODE: &str = "4405";
const LOST: &str = "Hub connection closed; the outcome may be unknown. Inspect the hub before repeating the request.";
const NOT_RUNNING: &str = "hub is not running for this project (start it with: ahub up).";
const WIRE_MISMATCH_REASON: &str = "wire version mismatch with the running hub; this session retries every 5 minutes. Check the project hub with ahub status. If the hub upgrade does not restore compatibility, run ahub setup and restart this session.";
const BRIDGE_UNAVAILABLE: &str = "[agent-hub] legacy bridge unavailable: CLAUDE_PLUGIN_ROOT is not set or server.js is unreadable";

/// Run the relay on the process's stdio. Returns the exit code; on a legacy
/// fallback the process is replaced and this returns only on failure.
pub fn run() -> i32 {
    let inputs = Inputs::from_env();
    match inputs.and_then(|inputs| Relay::start(inputs).map(|relay| (relay,))) {
        Some((relay,)) => relay.serve(),
        None => legacy_bridge(),
    }
}

/// Replace this process with `bun run <CLAUDE_PLUGIN_ROOT>/server.js`.
fn legacy_bridge() -> i32 {
    let entry = env::var_os("CLAUDE_PLUGIN_ROOT")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .map(|root| root.join("server.js"))
        .filter(|entry| {
            fs::File::open(entry).is_ok_and(|file| file.metadata().is_ok_and(|m| m.is_file()))
        });
    let Some(entry) = entry else {
        eprintln!("{BRIDGE_UNAVAILABLE}");
        return 1;
    };
    let error = Command::new("bun").arg("run").arg(entry).exec();
    eprintln!("[agent-hub] cannot start the legacy bridge with bun: {error}");
    1
}

mod inputs;
mod wire;
mod writer;

use inputs::{Descriptor, Inputs, random_uuid, read_descriptor, read_token};
use wire::{Event, connect_within, read_line, terminal_close};
use writer::Writer;

/// How long a host EOF waits for queued frames to reach the hub.
const DRAIN_BOUND: Duration = Duration::from_secs(1);

struct Link {
    generation: u64,
    stream: UnixStream,
    writer: Writer,
    instance_id: String,
    served: bool,
    deadline: Option<Instant>,
    early: Vec<Vec<u8>>,
    close_code: Option<i64>,
    refused: bool,
    refusal: Option<String>,
}

struct Relay {
    inputs: Inputs,
    ready_id: String,
    events: Receiver<Event>,
    sender: SyncSender<Event>,
    link: Option<Link>,
    generation: u64,
    initialized: bool,
    standby: bool,
    previous_instance: Option<String>,
    pending: BTreeMap<String, (Value, String)>,
    held: VecDeque<(Instant, Vec<u8>, Value)>,
    reconnecting: bool,
    terminal: Option<(String, String)>,
    delayed_reason: Option<String>,
    stdout: io::Stdout,
}

fn frame(line: &[u8]) -> Value {
    serde_json::from_slice(line).unwrap_or(Value::Null)
}

fn request_id(value: &Value) -> Option<&Value> {
    value
        .get("id")
        .filter(|id| id.is_string() || id.is_number())
}

impl Relay {
    fn start(inputs: Inputs) -> Option<Self> {
        // Bounded, so the stdin and endpoint readers get backpressure.
        let (sender, events) = mpsc::sync_channel(16);
        let mut relay = Self {
            inputs,
            ready_id: format!("ahub-relay-{}", random_uuid()),
            events,
            sender,
            link: None,
            generation: 0,
            initialized: false,
            standby: false,
            previous_instance: None,
            pending: BTreeMap::new(),
            held: VecDeque::new(),
            reconnecting: false,
            terminal: None,
            delayed_reason: None,
            stdout: io::stdout(),
        };
        let initial = relay.inputs.initial.clone();
        relay.connect(&initial)?;
        // Wait for readiness before touching stdin.
        loop {
            let deadline = relay.link.as_ref()?.deadline?;
            let wait = deadline.saturating_duration_since(Instant::now());
            match relay.events.recv_timeout(wait) {
                Ok(Event::Line(generation, line)) => {
                    if !relay.endpoint_line(generation, line) {
                        return None;
                    }
                    if relay.link.as_ref().is_some_and(|link| link.served) {
                        return Some(relay);
                    }
                }
                Ok(Event::Closed(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }

    fn connect(&mut self, status: &Descriptor) -> Option<()> {
        // The readiness bound starts before connect and covers the first write.
        let deadline = Instant::now() + READY_TIMEOUT;
        let path = status.socket.clone()?;
        let token = read_token(&self.inputs.project.state_dir)?;
        let hello = self
            .inputs
            .hello(&status.instance_id, &token, self.standby, self.initialized);
        let ping = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":\"{}\",\"method\":\"ping\"}}",
            self.ready_id
        );
        let stream = connect_within(path, format!("{hello}\n{ping}\n").into_bytes(), deadline)?;
        self.generation += 1;
        let generation = self.generation;
        let reader = stream.try_clone().ok()?;
        let writer = Writer::start(stream.try_clone().ok()?);
        let sender = self.sender.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(Some(line))) = read_line(&mut reader, ENDPOINT_LINE_LIMIT) {
                if sender.send(Event::Line(generation, line)).is_err() {
                    return;
                }
            }
            let _ = sender.send(Event::Closed(generation));
        });
        self.link = Some(Link {
            generation,
            stream,
            writer,
            instance_id: status.instance_id.clone(),
            served: false,
            deadline: Some(deadline),
            early: Vec::new(),
            close_code: None,
            refused: false,
            refusal: None,
        });
        Some(())
    }

    fn output(&mut self, line: &[u8]) {
        let mut out = self.stdout.lock();
        let _ = out
            .write_all(line)
            .and_then(|()| out.write_all(b"\n"))
            .and_then(|()| out.flush());
    }

    fn destroy(&mut self) {
        if let Some(link) = &self.link {
            let _ = link.stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Handle one endpoint line. Returns false when the line ended startup.
    fn endpoint_line(&mut self, generation: u64, line: Vec<u8>) -> bool {
        let Some(link) = self
            .link
            .as_mut()
            .filter(|link| link.generation == generation && !link.refused)
        else {
            return true;
        };
        let response = frame(&line);
        let error = response.get("error");
        if response.get("id") == Some(&Value::Null)
            && error.and_then(|e| e.get("code")).and_then(Value::as_i64) == Some(-32000)
        {
            link.close_code = error
                .and_then(|e| e.get("data"))
                .and_then(|d| d.get("closeCode"))
                .and_then(Value::as_i64);
            link.refusal = error
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            link.refused = true;
            self.destroy();
            return false;
        }
        if response.get("id").and_then(Value::as_str) == Some(self.ready_id.as_str()) {
            if error.is_some() || response.get("result").is_none() {
                self.destroy();
                return false;
            }
            if link.served {
                return true;
            }
            link.served = true;
            link.deadline = None;
            let instance = link.instance_id.clone();
            let early = std::mem::take(&mut link.early);
            self.delayed_reason = None;
            self.reconnecting = false;
            if self.initialized
                && self
                    .previous_instance
                    .as_ref()
                    .is_some_and(|p| *p != instance)
            {
                self.output(br#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#);
            }
            self.previous_instance = Some(instance);
            for early in early {
                self.output(&early);
            }
            let held: Vec<_> = self.held.drain(..).collect();
            for (_, line, request) in held {
                self.forward(line, &request);
            }
            return true;
        }
        if !link.served {
            let bytes: usize = link.early.iter().map(Vec::len).sum();
            if bytes + line.len() > ENDPOINT_LINE_LIMIT {
                self.destroy();
                return false;
            }
            link.early.push(line);
            return true;
        }
        // Only a response (no method) settles a host request; an endpoint
        // request may reuse a host id.
        if response.get("method").is_none()
            && let Some(id) = request_id(&response)
            && let Some((_, method)) = self.pending.remove(&id.to_string())
            && method == "initialize"
            && error.is_none()
        {
            self.initialized = true;
        }
        self.output(&line);
        true
    }

    fn ready(&self) -> bool {
        self.link.as_ref().is_some_and(|link| link.served)
    }

    fn offline(&self) -> String {
        if let Some((_, rendered)) = &self.terminal {
            return rendered.clone();
        }
        self.delayed_reason
            .clone()
            .unwrap_or_else(|| NOT_RUNNING.to_owned())
    }

    fn fail(&mut self, id: &Value, method: &str, message: &str, sent: bool) {
        let line = if method == "tools/call" && !sent {
            let detach = self.terminal.as_ref().is_some_and(|(reason, _)| {
                terminal_close(DETACH_CODE.parse().ok(), &self.inputs.peer)
                    .is_some_and(|(r, _)| r == *reason)
            });
            let content = serde_json::json!([{ "type": "text", "text": message }]);
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":{content}{}}}}}",
                if detach { ",\"isError\":true" } else { "" }
            )
        } else {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":{}}}}}",
                Value::String(message.to_owned())
            )
        };
        self.output(line.as_bytes());
    }

    fn forward(&mut self, line: Vec<u8>, request: &Value) {
        let id = request_id(request).cloned();
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // A request has a method and an id, a response an id and no method,
        // a notification a method and no id. Only a new request counts
        // against the cap or gets a reply; a response never does.
        let request_id = id.filter(|_| request.get("method").is_some());
        let backlog = self.link.as_ref().is_some_and(|link| link.writer.full());
        if self.ready() && backlog && request_id.is_none() {
            // A response or notification is never dropped silently: close
            // the link, so the normal reconnect path runs.
            self.destroy();
            return;
        }
        if !self.ready() || (request_id.is_some() && (backlog || self.pending.len() >= MAX_PENDING))
        {
            if let Some(id) = request_id {
                if self.reconnecting
                    && self.terminal.is_none()
                    && method == "tools/call"
                    && self.held.len() < MAX_PENDING - self.pending.len()
                {
                    self.held.push_back((Instant::now(), line, request.clone()));
                    return;
                }
                let message = self.offline();
                self.fail(&id, &method, &message, false);
            }
            return;
        }
        // A queued request counts as sent: a close before it is written
        // fails it with the lost-outcome error, and it is never replayed.
        if let Some(id) = request_id {
            self.pending.insert(id.to_string(), (id, method));
        }
        let mut bytes = line;
        bytes.push(b'\n');
        let queued = self
            .link
            .as_ref()
            .is_some_and(|link| link.writer.send(bytes));
        if !queued {
            self.destroy();
        }
    }

    fn expire_held(&mut self) {
        let text = format!(
            "the hub for this project is being replaced (upgrade or restart); this call was not run for {}. Retry it; if it keeps failing, check ahub status.",
            self.inputs.peer
        );
        while self
            .held
            .front()
            .is_some_and(|(at, _, _)| at.elapsed() >= GAP_HOLD)
        {
            if let Some((_, _, request)) = self.held.pop_front()
                && let Some(id) = request_id(&request).cloned()
            {
                self.fail(&id, "tools/call", &text, false);
            }
        }
    }

    fn release_held_as_offline(&mut self) {
        let message = self.offline();
        let held: Vec<_> = self.held.drain(..).collect();
        for (_, _, request) in held {
            if let Some(id) = request_id(&request).cloned() {
                self.fail(&id, "tools/call", &message, false);
            }
        }
    }

    /// The connection of the current generation closed.
    fn closed(&mut self, attempt: &mut u32) -> Option<Duration> {
        let link = self.link.take()?;
        if link.served {
            *attempt = 0;
        }
        self.terminal = terminal_close(link.close_code, &self.inputs.peer);
        if link.close_code == Some(HELD_CLOSE) {
            self.standby = true;
            let peer = &self.inputs.peer;
            let off_roster = link
                .refusal
                .as_deref()
                .is_some_and(|m| m.contains("off roster"));
            self.delayed_reason = Some(if off_roster {
                format!("{peer} is off roster; a person can add it with ahub roster add {peer}")
            } else {
                format!(
                    "another session is attached to the hub as \"{}\"; this one is standing by and takes the peer back when that session leaves",
                    self.inputs.peer
                )
            });
        } else if link.close_code == Some(WIRE_MISMATCH_CLOSE) {
            self.delayed_reason = Some(WIRE_MISMATCH_REASON.to_owned());
        }
        let message = self
            .terminal
            .as_ref()
            .map_or(LOST.to_owned(), |(_, rendered)| rendered.clone());
        for (_, (id, method)) in std::mem::take(&mut self.pending) {
            self.fail(&id, &method, &message, true);
        }
        self.reconnecting = self.terminal.is_none()
            && !matches!(link.close_code, Some(HELD_CLOSE | WIRE_MISMATCH_CLOSE))
            && (self.reconnecting || link.served);
        if !self.reconnecting {
            self.release_held_as_offline();
        }
        if self.terminal.is_some() {
            return None;
        }
        let delay = if link.close_code == Some(WIRE_MISMATCH_CLOSE) {
            WIRE_MISMATCH_RETRY
        } else {
            MAX_DELAY.min(Duration::from_secs(1) * 2u32.saturating_pow((*attempt).min(5)))
        };
        *attempt += 1;
        Some(delay)
    }

    fn stop_reconnecting(&mut self) {
        if let Some((reason, _)) = &self.terminal {
            eprintln!("[agent-hub] stopped reconnecting: {reason}");
        }
    }

    /// Returns false when the attempt failed and the next one must be scheduled.
    fn reconnect(&mut self) -> bool {
        let status = read_descriptor(&self.inputs.project.state_dir);
        if let Some(status) = &status
            && (status.project_id != self.inputs.initial.project_id
                || status.cwd != self.inputs.initial.cwd)
        {
            self.terminal = terminal_close(Some(4404), &self.inputs.peer);
            self.release_held_as_offline();
            self.stop_reconnecting();
            return true;
        }
        status.and_then(|status| self.connect(&status)).is_some()
    }

    fn serve(mut self) -> i32 {
        let sender = self.sender.clone();
        thread::spawn(move || {
            let mut stdin = io::stdin().lock();
            while let Ok(Some(Some(line))) = read_line(&mut stdin, HOST_LINE_LIMIT) {
                if sender.send(Event::Host(line)).is_err() {
                    return;
                }
            }
            let _ = sender.send(Event::HostEnd);
        });
        let mut attempt = 0u32;
        let mut retry_at: Option<Instant> = None;
        loop {
            let mut wake = retry_at;
            if let Some(deadline) = self.link.as_ref().and_then(|link| link.deadline) {
                wake = Some(wake.map_or(deadline, |w| w.min(deadline)));
            }
            if let Some((at, _, _)) = self.held.front() {
                let expiry = *at + GAP_HOLD;
                wake = Some(wake.map_or(expiry, |w| w.min(expiry)));
            }
            let event = match wake {
                Some(at) => self
                    .events
                    .recv_timeout(at.saturating_duration_since(Instant::now())),
                None => self
                    .events
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected),
            };
            match event {
                Ok(Event::Host(line)) => {
                    let request = frame(&line);
                    self.forward(line, &request);
                }
                Ok(Event::HostEnd) | Err(RecvTimeoutError::Disconnected) => {
                    // A frame read just before EOF may still be queued.
                    if let Some(link) = self.link.as_mut() {
                        link.writer.finish(DRAIN_BOUND);
                    }
                    self.destroy();
                    return 0;
                }
                Ok(Event::Line(generation, line)) => {
                    self.endpoint_line(generation, line);
                    // A refusal settles the connection now, before any later
                    // host line is read: a call that arrives after it is
                    // unsent and gets the rendered tool content.
                    if self.link.as_ref().is_some_and(|link| link.refused) {
                        match self.closed(&mut attempt) {
                            Some(delay) => retry_at = Some(Instant::now() + delay),
                            None => self.stop_reconnecting(),
                        }
                    }
                }
                Ok(Event::Closed(generation)) => {
                    let current = self.link.as_ref().map(|link| link.generation);
                    if Some(generation) == current {
                        match self.closed(&mut attempt) {
                            Some(delay) => retry_at = Some(Instant::now() + delay),
                            None => self.stop_reconnecting(),
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            if self
                .link
                .as_ref()
                .and_then(|link| link.deadline)
                .is_some_and(|deadline| deadline <= now)
            {
                self.destroy();
            }
            self.expire_held();
            if retry_at.is_some_and(|at| at <= now) && self.terminal.is_none() {
                retry_at = None;
                // Scheduled here, never through the event queue: the loop
                // must not send to its own bounded queue.
                if !self.reconnect() && self.terminal.is_none() {
                    let delay =
                        MAX_DELAY.min(Duration::from_secs(1) * 2u32.saturating_pow(attempt.min(5)));
                    attempt += 1;
                    retry_at = Some(Instant::now() + delay);
                }
            }
        }
    }
}

/// The argument list `mcp-shim ahub` accepts: none, or `--contract`.
pub fn contract_probe(args: &[OsString]) -> Option<bool> {
    match args {
        [] => Some(false),
        [flag] if flag == "--contract" => Some(true),
        _ => None,
    }
}
