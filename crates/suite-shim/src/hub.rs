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
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{fs::FileTypeExt, fs::MetadataExt, net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

/// The relay contract version this shim advertises to the plugin launcher.
pub const CONTRACT_VERSION: u32 = 1;

const POLICY: &str = include_str!(
    "../../../contracts/agent-hub-relay-v1/test/fixtures/relay/connection-policy.json"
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

struct Project {
    root: String,
    state_dir: PathBuf,
    session: bool,
}

#[derive(Clone)]
struct Descriptor {
    project_id: String,
    instance_id: String,
    cwd: String,
    socket: Option<PathBuf>,
}

struct Inputs {
    project: Project,
    initial: Descriptor,
    peer: String,
    tools: bool,
    cwd: String,
    home: String,
    channel_requested: bool,
    native_session: Option<String>,
    launch_id: Option<String>,
    permission_tool: bool,
    delivery_only: bool,
}

fn var(name: &str) -> Option<String> {
    env::var(name).ok()
}

fn absolute_var(name: &str) -> Option<String> {
    var(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && Path::new(value).is_absolute())
}

fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn git_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_owned)
}

fn has_config(dir: &Path) -> bool {
    dir.join(".agenthub").join("config.json").is_file()
}

fn project_root(cwd: &Path) -> Option<PathBuf> {
    let dir = fs::canonicalize(cwd).ok().filter(|dir| dir.is_dir())?;
    let boundary = git_root(&dir);
    for current in dir.ancestors() {
        if has_config(current) {
            return Some(canonical(current));
        }
        if Some(current) == boundary.as_deref() {
            break;
        }
    }
    Some(boundary.unwrap_or(dir))
}

fn state_marker(state_dir: &Path) -> Option<PathBuf> {
    ["project.json", "status.json"].iter().find_map(|file| {
        let value: Value = serde_json::from_slice(&fs::read(state_dir.join(file)).ok()?).ok()?;
        let root = value.get("root").or_else(|| value.get("cwd"))?.as_str()?;
        Some(canonical(Path::new(root)))
    })
}

/// Resolve the project and state directory as the contract's "Relay inputs" say.
fn resolve_project(cwd: &Path, tools: bool) -> Option<Project> {
    let override_dir = absolute_var("AGENTHUB_STATE_DIR").map(|dir| canonical(Path::new(&dir)));
    let declared = absolute_var("AGENTHUB_PROJECT_DIR").map(|dir| canonical(Path::new(&dir)));
    if tools && let (Some(state_dir), Some(root)) = (&override_dir, &declared) {
        return Some(Project {
            root: text(root),
            state_dir: state_dir.clone(),
            session: false,
        });
    }
    let as_session = || {
        override_dir.as_ref().map(|state_dir| Project {
            root: declared.as_deref().map(text).unwrap_or_default(),
            state_dir: state_dir.clone(),
            session: true,
        })
    };
    let Some(root) = project_root(cwd) else {
        return as_session();
    };
    if let Some(state_dir) = &override_dir {
        let recorded = state_marker(state_dir);
        let inherited = match recorded {
            Some(recorded) => recorded == root,
            None => declared.as_deref() == Some(root.as_path()),
        };
        if inherited {
            return Some(Project {
                root: text(&root),
                state_dir: state_dir.clone(),
                session: false,
            });
        }
        if !has_config(&root) {
            return as_session();
        }
    }
    let state_dir = canonical(&root.join(".agenthub").join("state"));
    Some(Project {
        root: text(&root),
        state_dir,
        session: false,
    })
}

fn valid_project_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn read_descriptor(state_dir: &Path) -> Option<Descriptor> {
    let value: Value =
        serde_json::from_slice(&fs::read(state_dir.join("status.json")).ok()?).ok()?;
    let field = |name: &str| value.get(name)?.as_str().map(str::to_owned);
    let (project_id, instance_id, cwd) = (field("projectId")?, field("instanceId")?, field("cwd")?);
    let socket = (value.get("mcpServing") == Some(&Value::Bool(true)))
        .then(|| field("mcpSocket"))
        .flatten()
        .map(PathBuf::from)
        .filter(|path| {
            path.is_absolute()
                && valid_project_id(&project_id)
                && path.ends_with(Path::new("run").join(&project_id).join("mcp.sock"))
                && owned_endpoint(path)
        });
    Some(Descriptor {
        project_id,
        instance_id,
        cwd,
        socket,
    })
}

fn owned_endpoint(path: &Path) -> bool {
    let uid = unsafe { libc::getuid() };
    let (Ok(file), Some(Ok(parent))) = (
        fs::symlink_metadata(path),
        path.parent().map(fs::symlink_metadata),
    ) else {
        return false;
    };
    file.file_type().is_socket()
        && parent.is_dir()
        && file.mode() & 0o777 == 0o600
        && parent.mode() & 0o777 == 0o700
        && file.uid() == uid
        && parent.uid() == uid
}

fn read_token(state_dir: &Path) -> Option<String> {
    let token = fs::read_to_string(state_dir.join("control-token")).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

fn valid_peer(peer: &str) -> bool {
    let bytes = peer.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn uuid_shaped(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    if fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_err()
    {
        let seed = Instant::now().elapsed().as_nanos() ^ u128::from(std::process::id());
        bytes = (seed.wrapping_mul(0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c835)).to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

impl Inputs {
    fn from_env() -> Option<Self> {
        let tools = var("AGENTHUB_MODE").as_deref() == Some("tools");
        let peer = match var("AGENTHUB_PEER_ID") {
            Some(peer) => peer,
            None if tools => return None,
            None => "claude".to_owned(),
        };
        if !valid_peer(&peer) {
            return None;
        }
        let cwd = env::current_dir().ok()?;
        let project = resolve_project(&cwd, tools)?;
        let initial = read_descriptor(&project.state_dir)?;
        // A session relay (empty root) skips the descriptor root check.
        if !project.root.is_empty() && project.root != initial.cwd {
            return None;
        }
        let home = absolute_var_raw("CLAUDE_CONFIG_DIR").unwrap_or_else(|| {
            let base = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            text(&base.join(".claude"))
        });
        Some(Self {
            project,
            initial,
            peer,
            tools,
            cwd: text(&cwd),
            home,
            channel_requested: var("AGENTHUB_CHANNEL").as_deref() == Some("1"),
            native_session: var("CLAUDE_CODE_SESSION_ID").filter(|id| uuid_shaped(id)),
            launch_id: var("AGENTHUB_LAUNCH_ID")
                .filter(|id| !id.is_empty() && id.chars().count() <= 128),
            permission_tool: tools && var("AGENTHUB_PERMISSION_TOOL").as_deref() == Some("1"),
            delivery_only: var("AGENTHUB_DELIVERY_ONLY").as_deref() == Some("true"),
        })
    }

    /// The hello line, with keys in contract order.
    fn hello(&self, instance_id: &str, token: &str, standby: bool, reconnect: bool) -> String {
        let s = |value: &str| Value::String(value.to_owned()).to_string();
        let mut line = format!(
            "{{\"v\":1,\"mode\":{},\"relay\":true,\"peer\":{},\"pid\":{},\"ppid\":{},\"cwd\":{},\"home\":{},\"token\":{},\"projectId\":{},\"instanceId\":{},\"projectRoot\":{},\"channelRequested\":{},\"standby\":{},\"reconnect\":{}",
            s(if self.tools { "tools" } else { "channel" }),
            s(&self.peer),
            std::process::id(),
            unsafe { libc::getppid() },
            s(&self.cwd),
            s(&self.home),
            s(token),
            s(&self.initial.project_id),
            s(instance_id),
            s(&self.initial.cwd),
            self.channel_requested,
            standby,
            reconnect,
        );
        if self.project.session {
            line.push_str(",\"session\":\"\"");
        }
        if let Some(id) = &self.native_session {
            line.push_str(&format!(",\"claudeSessionId\":{}", s(id)));
        }
        if let Some(id) = &self.launch_id {
            line.push_str(&format!(",\"launchId\":{}", s(id)));
        }
        if self.permission_tool {
            line.push_str(",\"permissionTool\":true");
        }
        if self.delivery_only {
            line.push_str(",\"deliveryOnly\":true");
        }
        line.push('}');
        line
    }
}

fn absolute_var_raw(name: &str) -> Option<String> {
    var(name).filter(|value| Path::new(value).is_absolute())
}

/// Terminal reason and rendered text for a close code, from the vendored policy.
fn terminal_close(code: Option<i64>, peer: &str) -> Option<(String, String)> {
    let policy: Value = serde_json::from_str(POLICY).ok()?;
    let key = code?.to_string();
    let pick = |map: &str| {
        policy[map][&key]
            .as_str()
            .map(|text| text.replace("<peer>", peer))
    };
    Some((pick("codes")?, pick("rendered")?))
}

enum Event {
    Host(Vec<u8>),
    HostEnd,
    Line(u64, Vec<u8>),
    Closed(u64),
}

/// Read newline-delimited lines up to `limit`; `None` on overflow.
fn read_line(reader: &mut impl BufRead, limit: usize) -> io::Result<Option<Option<Vec<u8>>>> {
    let mut line = Vec::new();
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(if line.is_empty() {
                None
            } else {
                Some(Some(line))
            });
        }
        let (take, done) = match buffer.iter().position(|b| *b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buffer.len(), false),
        };
        line.extend_from_slice(&buffer[..take]);
        reader.consume(take);
        if line.len() > limit + 1 {
            return Ok(Some(None));
        }
        if done {
            line.pop();
            return Ok(Some(Some(line)));
        }
    }
}

struct Link {
    generation: u64,
    stream: UnixStream,
    instance_id: String,
    served: bool,
    deadline: Option<Instant>,
    early: Vec<Vec<u8>>,
    close_code: Option<i64>,
    refused: bool,
}

struct Relay {
    inputs: Inputs,
    ready_id: String,
    events: Receiver<Event>,
    sender: Sender<Event>,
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
        let (sender, events) = mpsc::channel();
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
        let path = status.socket.as_ref()?;
        let token = read_token(&self.inputs.project.state_dir)?;
        let stream = UnixStream::connect(path).ok()?;
        let hello = self
            .inputs
            .hello(&status.instance_id, &token, self.standby, self.initialized);
        let ping = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":\"{}\",\"method\":\"ping\"}}",
            self.ready_id
        );
        (&stream)
            .write_all(format!("{hello}\n{ping}\n").as_bytes())
            .ok()?;
        self.generation += 1;
        let generation = self.generation;
        let reader = stream.try_clone().ok()?;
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
            instance_id: status.instance_id.clone(),
            served: false,
            deadline: Some(Instant::now() + READY_TIMEOUT),
            early: Vec::new(),
            close_code: None,
            refused: false,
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
        if let Some(id) = request_id(&response)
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
        if !self.ready() || self.pending.len() >= MAX_PENDING {
            if let Some(id) = id {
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
        if let (Some(id), false) = (&id, method.is_empty()) {
            self.pending.insert(id.to_string(), (id.clone(), method));
        }
        let mut bytes = line;
        bytes.push(b'\n');
        let written = self
            .link
            .as_ref()
            .is_some_and(|link| (&link.stream).write_all(&bytes).is_ok());
        if !written {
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
            self.delayed_reason = Some(format!(
                "another session is attached to the hub as \"{}\"; this one is standing by and takes the peer back when that session leaves",
                self.inputs.peer
            ));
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

    fn reconnect(&mut self) {
        let status = read_descriptor(&self.inputs.project.state_dir);
        if let Some(status) = &status
            && (status.project_id != self.inputs.initial.project_id
                || status.cwd != self.inputs.initial.cwd)
        {
            self.terminal = terminal_close(Some(4404), &self.inputs.peer);
            self.release_held_as_offline();
            self.stop_reconnecting();
            return;
        }
        if status.and_then(|status| self.connect(&status)).is_none() {
            // Count as an unserved attempt: schedule the next one.
            let _ = self.sender.send(Event::Closed(u64::MAX));
        }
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
                    self.destroy();
                    return 0;
                }
                Ok(Event::Line(generation, line)) => {
                    self.endpoint_line(generation, line);
                }
                Ok(Event::Closed(generation)) => {
                    let current = self.link.as_ref().map(|link| link.generation);
                    if generation == u64::MAX && current.is_none() && self.terminal.is_none() {
                        let delay = MAX_DELAY
                            .min(Duration::from_secs(1) * 2u32.saturating_pow(attempt.min(5)));
                        attempt += 1;
                        retry_at = Some(Instant::now() + delay);
                    } else if Some(generation) == current {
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
                self.reconnect();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_texts_come_from_the_vendored_fixture() {
        let (reason, rendered) = terminal_close(Some(4405), "codex").unwrap();
        assert_eq!(reason, "detached by the person");
        assert!(rendered.contains("no longer acts as codex"));
        assert!(terminal_close(Some(4426), "codex").is_none());
        assert!(terminal_close(None, "codex").is_none());
    }

    #[test]
    fn peer_and_uuid_shapes() {
        assert!(
            valid_peer("codex")
                && !valid_peer("Codex")
                && !valid_peer("")
                && !valid_peer(&"a".repeat(33))
        );
        assert!(uuid_shaped(&random_uuid()));
        assert!(!uuid_shaped("feedface"));
    }

    #[test]
    fn line_reader_enforces_the_limit() {
        let mut input = io::Cursor::new(b"ab\ncdef\n".to_vec());
        assert_eq!(
            read_line(&mut input, 4).unwrap(),
            Some(Some(b"ab".to_vec()))
        );
        assert_eq!(read_line(&mut input, 3).unwrap(), Some(None));
    }
}
