//! Catalog and versioned installation store for the agent tool family.

pub mod activate;
pub mod alias;
pub mod catalog;
pub mod compat;
pub mod gc;
pub mod manifest;
pub mod npm;
pub mod process;
pub mod release;
pub mod snapshot;
pub mod store;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
