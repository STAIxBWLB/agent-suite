mod ledger;
mod report;
mod sources;

pub use ledger::Ledger;
pub use report::{parse_date, report, status};
pub use sources::{CollectReport, Sources, collect};

#[derive(Debug, Clone, Copy)]
pub struct GovernError(&'static str);

impl std::fmt::Display for GovernError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for GovernError {}

impl From<rusqlite::Error> for GovernError {
    fn from(_: rusqlite::Error) -> Self {
        Self("govern ledger operation failed")
    }
}

fn epoch_ms(time: std::time::SystemTime) -> i64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|value| value.as_millis().try_into().ok())
        .unwrap_or_default()
}
