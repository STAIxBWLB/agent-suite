use super::{Context, print_report, report, sync, write_json};
use clap::Args;
use staix_cli_output::{MarkerName, Report, Role};
use suite_catalog::{Result, gc};

#[derive(Args)]
pub(super) struct Options {
    /// Show removal candidates without deleting any versions.
    #[arg(long)]
    dry_run: bool,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
    /// Estimate logical bytes for removal candidates. Requires --dry-run.
    #[arg(long, requires = "dry_run")]
    estimate_size: bool,
}

pub(super) fn show_denied(report: &mut Report, pids: &[u32]) {
    for pid in pids {
        report.bullet(
            MarkerName::Warn,
            &format!("Skipped PID {pid}: permission denied"),
            false,
        );
    }
}

pub(super) fn run(context: &Context, options: Options) -> Result<()> {
    let variables = sync::environment();
    let home = sync::canonical_home(&variables)?;
    let hub = sync::hub_home(&home, &variables)?;
    suite_supervisor::adopt::check_gc_location(&context.store, &hub).map_err(|error| {
        format!("Cannot verify the hub release directory boundary for gc: {error}")
    })?;
    let result = if options.estimate_size {
        gc::preview_with_sizes(&context.store)?
    } else {
        gc::collect(&context.store, options.dry_run)?
    };
    if options.json {
        return write_json(&result);
    }
    let (mut report, color) = report();
    report.note(
        &format!("Inspected UID {}", result.inspected_uid),
        Some(Role::Hint),
    );
    show_denied(&mut report, &result.permission_denied_pids);
    let (label, versions) = if result.dry_run {
        ("Would remove", &result.would_remove)
    } else {
        ("Removed", &result.removed)
    };
    report.section(label, Some(&versions.len().to_string()));
    for version in versions {
        report.note(
            &format!("{} {}", version.id, version.version),
            Some(Role::Value),
        );
    }
    if !result.kept.is_empty() {
        report.section("Kept", Some(&result.kept.len().to_string()));
        for entry in &result.kept {
            let mut reasons = Vec::new();
            if entry.current {
                reasons.push("current".into());
            }
            if entry.previous {
                reasons.push("previous".into());
            }
            for pid in &entry.pids {
                reasons.push(format!("PID {pid}"));
            }
            report.note(
                &format!(
                    "{} {} ({})",
                    entry.version.id,
                    entry.version.version,
                    reasons.join(", ")
                ),
                Some(Role::Hint),
            );
        }
    }
    if let Some(estimate) = result.size_estimate {
        report.section("Estimated logical size", None);
        for candidate in estimate.candidates {
            let size = match candidate.logical_bytes {
                Some(bytes) => format!("{bytes} bytes"),
                None => format!(
                    "unknown ({})",
                    candidate.error.as_deref().unwrap_or("unavailable")
                ),
            };
            report.note(
                &format!(
                    "{} {}  {size}",
                    candidate.version.id, candidate.version.version
                ),
                Some(Role::Value),
            );
        }
        let total = estimate
            .logical_bytes
            .map_or_else(|| "unknown".to_owned(), |bytes| format!("{bytes} bytes"));
        report.note(&format!("Total logical size  {total}"), Some(Role::Value));
        report.note("Reclaimable disk space is unknown.", Some(Role::Hint));
    }
    print_report(&report, color)
}
