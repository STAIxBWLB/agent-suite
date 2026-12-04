//! Private Unix socket transport for version-bound MCP sessions.

mod hello;
mod peercred;
mod socket;
mod start;

pub use socket::{AcceptOutcome, SocketListener, prepare_socket_path};
pub use start::{connect_or_start, connect_or_start_at, stop_backend_at};
