pub mod hooks;
mod launch;
mod ledger;
mod plan;
mod policy;
mod report;
mod sources;

pub use launch::LaunchOverrides;
pub use ledger::Ledger;
pub use plan::{LaunchPlan, plan, plan_with_route};
pub use policy::{Mode, Policy, ToolKind};
pub use report::{parse_date, report, status};
pub use sources::{CollectReport, Sources, allows_overflow, collect, load_and_collect};

#[derive(Debug, Clone, Copy)]
pub struct GovernError(&'static str);

impl std::fmt::Display for GovernError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for GovernError {}

impl From<rusqlite::Error> for GovernError {
    fn from(error: rusqlite::Error) -> Self {
        Self::sqlite(
            error,
            "govern ledger operation failed: check database integrity",
        )
    }
}

impl GovernError {
    fn sqlite(error: rusqlite::Error, fallback: &'static str) -> Self {
        use rusqlite::ErrorCode;

        Self(match error.sqlite_error_code() {
            Some(ErrorCode::CannotOpen | ErrorCode::PermissionDenied | ErrorCode::ReadOnly) => {
                "govern ledger open failed: check directory permissions and database symlinks"
            }
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
                "govern ledger busy: check for another ledger writer and retry"
            }
            Some(ErrorCode::ConstraintViolation) => {
                "govern ledger constraint failed: check the configured source labels and retry"
            }
            Some(
                ErrorCode::SchemaChanged | ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase,
            ) => "govern ledger schema failed: check database integrity",
            _ => fallback,
        })
    }
}

fn epoch_ms(time: std::time::SystemTime) -> i64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|value| value.as_millis().try_into().ok())
        .unwrap_or_default()
}
