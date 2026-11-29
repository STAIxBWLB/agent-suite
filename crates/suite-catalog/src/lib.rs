//! Catalog and versioned installation store for the agent tool family.

pub mod catalog;
pub mod manifest;
pub mod npm;
pub mod release;
pub mod store;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
