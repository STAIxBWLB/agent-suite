//! Catalog and versioned installation store for the agent tool family.

pub mod catalog;
pub mod manifest;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
