//! Host integration contract from the tagged agent-hosts package.

pub mod hosts;
pub mod paths;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
