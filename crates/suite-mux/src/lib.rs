//! Private Unix socket transport for version-bound MCP sessions.

mod peercred;
mod socket;

pub use socket::SocketListener;
