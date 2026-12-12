//! Relay inputs: project, state directory, descriptor and hello (contract "Relay inputs" and "Startup and hello").

use serde_json::Value;
use std::{
    env, fs,
    io::Read,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::Instant,
};

pub(super) struct Project {
    pub(super) root: String,
    pub(super) state_dir: PathBuf,
    pub(super) session: bool,
}

#[derive(Clone)]
pub(super) struct Descriptor {
    pub(super) project_id: String,
    pub(super) instance_id: String,
    pub(super) cwd: String,
    pub(super) socket: Option<PathBuf>,
}

pub(super) struct Inputs {
    pub(super) project: Project,
    pub(super) initial: Descriptor,
    pub(super) peer: String,
    pub(super) tools: bool,
    pub(super) cwd: String,
    pub(super) home: String,
    pub(super) channel_requested: bool,
    pub(super) native_session: Option<String>,
    pub(super) launch_id: Option<String>,
    pub(super) permission_tool: bool,
    pub(super) delivery_only: bool,
}

pub(super) fn var(name: &str) -> Option<String> {
    env::var(name).ok()
}

pub(super) fn absolute_var(name: &str) -> Option<String> {
    var(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && Path::new(value).is_absolute())
}

pub(super) fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

pub(super) fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(super) fn git_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_owned)
}

pub(super) fn has_config(dir: &Path) -> bool {
    dir.join(".agenthub").join("config.json").is_file()
}

pub(super) fn project_root(cwd: &Path) -> Option<PathBuf> {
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

pub(super) fn state_marker(state_dir: &Path) -> Option<PathBuf> {
    ["project.json", "status.json"].iter().find_map(|file| {
        let value: Value = serde_json::from_slice(&fs::read(state_dir.join(file)).ok()?).ok()?;
        let root = value.get("root").or_else(|| value.get("cwd"))?.as_str()?;
        Some(canonical(Path::new(root)))
    })
}

/// Resolve the project and state directory as the contract's "Relay inputs" say.
pub(super) fn resolve_project(cwd: &Path, tools: bool) -> Option<Project> {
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

pub(super) fn valid_project_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(super) fn read_descriptor(state_dir: &Path) -> Option<Descriptor> {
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

pub(super) fn owned_endpoint(path: &Path) -> bool {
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

pub(super) fn read_token(state_dir: &Path) -> Option<String> {
    let token = fs::read_to_string(state_dir.join("control-token")).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

pub(super) fn valid_peer(peer: &str) -> bool {
    let bytes = peer.as_bytes();
    (1..=32).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

pub(super) fn uuid_shaped(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) fn random_uuid() -> String {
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
    pub(super) fn from_env() -> Option<Self> {
        let tools = var("AGENTHUB_MODE").as_deref() == Some("tools");
        let peer = match var("AGENTHUB_PEER_ID") {
            Some(peer) => peer,
            None if tools => return None,
            None => "claude".to_owned(),
        };
        if !valid_peer(&peer) {
            return None;
        }
        // A channel-mode relay with a non-default peer and a declared project
        // may be a declared extra instance in its managed worktree. Proving
        // that needs the hub's instance and role configuration, which is hub
        // logic the contract does not publish, so the bundled relay owns it.
        if !tools && peer != "claude" && absolute_var("AGENTHUB_PROJECT_DIR").is_some() {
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
            let base = env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .or_else(account_home)
                .unwrap_or_else(|| PathBuf::from("/"));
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
    pub(super) fn hello(
        &self,
        instance_id: &str,
        token: &str,
        standby: bool,
        reconnect: bool,
    ) -> String {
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

/// The process user's home directory from the account database.
pub(super) fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: getpwuid returns null or a pointer to static storage; the
    // directory is copied before any other passwd call.
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() || (*entry).pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr((*entry).pw_dir);
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
    }
}

pub(super) fn absolute_var_raw(name: &str) -> Option<String> {
    var(name).filter(|value| Path::new(value).is_absolute())
}
