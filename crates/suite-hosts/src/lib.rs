//! Host integration contract from the tagged agent-hosts package.

pub mod console;
pub mod entry;
mod fs_safe;
pub mod hosts;
mod json;
pub mod paths;
pub mod receipt;
mod receipt_legacy;
pub mod skills;
mod toml;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
pub struct Refusal {
    pub code: &'static str,
    pub file: std::path::PathBuf,
    pub reason: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {} ({})",
            self.file.display(),
            self.reason,
            self.code
        )
    }
}

impl std::error::Error for Refusal {}

pub(crate) fn refuse(
    code: &'static str,
    file: &std::path::Path,
    reason: impl Into<String>,
) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(Refusal {
        code,
        file: file.to_owned(),
        reason: reason.into(),
    })
}

fn edit_bytes(mut text: String, mut edits: Vec<(std::ops::Range<usize>, String)>) -> String {
    edits.sort_by_key(|(range, _)| std::cmp::Reverse((range.start, range.end)));
    for (range, replacement) in edits {
        text.replace_range(range, &replacement);
    }
    text
}
