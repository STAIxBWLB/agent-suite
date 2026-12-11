mod backend;
pub mod capture;
pub mod hub;
pub mod launch;
mod relay;
mod shared;

use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::PathBuf, time::Duration};

pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Snapshot {
    pub lazy: bool,
    /// The handshake over the shared socket, which may differ from stdio.
    /// Hosts are always answered from the stdio handshake; this only verifies
    /// shared sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<Box<Snapshot>>,
    #[serde(default)]
    pub initialize: std::collections::BTreeMap<String, InitializeSnapshot>,
    #[serde(default)]
    pub server_discover: Option<serde_json::Value>,
    #[serde(default)]
    pub stateless_tools_list: Option<serde_json::Value>,
    #[serde(default)]
    pub skills_list: Option<serde_json::Value>,
    #[serde(default)]
    pub skills_get: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub resources_list: Option<serde_json::Value>,
    #[serde(default)]
    pub resources_templates_list: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct InitializeSnapshot {
    pub initialize: serde_json::Value,
    pub tools_list: serde_json::Value,
}

#[derive(Clone, Debug)]
pub struct Backend {
    pub tool: String,
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

pub use capture::{Connector, capture};

pub fn run(
    backend: &Backend,
    snapshot: Option<Snapshot>,
    idle_timeout: Option<Duration>,
    on_stale: impl Fn(&str),
) -> Result<()> {
    relay::run(
        backend,
        snapshot,
        idle_timeout,
        &on_stale,
        None,
        std::io::stdin(),
        std::io::stdout(),
    )
}

/// Relay through a new shared session when available, with stdio child fallback.
/// The connector returns a stream after sending the session hello.
pub fn run_shared(
    backend: &Backend,
    snapshot: Option<Snapshot>,
    idle_timeout: Option<Duration>,
    on_stale: impl Fn(&str),
    connect: impl Fn() -> std::io::Result<std::os::unix::net::UnixStream>,
) -> Result<()> {
    relay::run(
        backend,
        snapshot,
        idle_timeout,
        &on_stale,
        Some(&connect),
        std::io::stdin(),
        std::io::stdout(),
    )
}
