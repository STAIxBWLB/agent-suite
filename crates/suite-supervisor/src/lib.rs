//! Read-only process, installation and integration diagnostics.

use serde::Serialize;
pub use suite_catalog::Result;

pub mod doctor;
pub mod ps;
pub mod status;

#[derive(Debug, Serialize)]
pub struct Finding {
    pub code: &'static str,
    pub detail: String,
    pub repair: String,
}

pub fn finding(
    code: &'static str,
    detail: impl Into<String>,
    repair: impl Into<String>,
) -> Finding {
    Finding {
        code,
        detail: detail.into(),
        repair: repair.into(),
    }
}
