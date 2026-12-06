use clap::{Subcommand, ValueEnum};
use std::{
    path::Path,
    time::{Duration, SystemTime},
};
use suite_catalog::Result;
use suite_govern::{Ledger, parse_date, report, status};

#[derive(Subcommand)]
pub(super) enum Command {
    /// Show quota pace, projected exhaustion, credits, and gateway health.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Summarize observed usage for the past seven days or a specified range.
    Report {
        /// Start of the report range, as a UTC date or RFC 3339 timestamp.
        #[arg(long, value_parser = parse_date)]
        since: Option<SystemTime>,
        #[arg(long, value_enum, default_value = "md")]
        format: Format,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Format {
    Md,
    Json,
}

pub(super) fn run(home: &Path, command: Command) -> Result<()> {
    let ledger = Ledger::open(home)?;
    let now = SystemTime::now();
    match command {
        Command::Status { json } => {
            let results = status(&ledger, now)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                print!("{}", results.markdown());
            }
        }
        Command::Report { since, format } => {
            let results = report(
                &ledger,
                since.or_else(|| now.checked_sub(Duration::from_secs(7 * 86_400))),
            )?;
            match format {
                Format::Md => print!("{}", results.markdown()),
                Format::Json => println!("{}", serde_json::to_string_pretty(&results)?),
            }
        }
    }
    Ok(())
}
