use super::{Context, print_report, report, status::Paths, write_json};
use staix_cli_output::{Report, Role, Span};
use suite_catalog::Result;
use suite_supervisor::Finding;

pub(super) fn secrets_health(context: &Context, read_only: bool) -> Result<suite_secrets::Health> {
    let secrets = suite_secrets::Secrets::new(context.store.home())?;
    if read_only {
        secrets.doctor_read_only()
    } else {
        secrets.doctor()
    }
}

pub(super) fn run(context: &Context, json: bool, read_only: bool) -> Result<()> {
    let paths = Paths::new()?;
    let result = suite_supervisor::doctor::doctor(
        &context.store,
        &context.catalog,
        &paths.environment(),
        &paths.hub,
    )?;
    let secrets = secrets_health(context, read_only)?;
    if json {
        let mut value = serde_json::to_value(&result)?;
        value["secrets"] = serde_json::to_value(&secrets)?;
        if read_only {
            value["secrets"]["pending_recovery"] = secrets.pending_recovery().into();
        }
        return write_json(&value);
    }
    let (mut human, color) = report();
    human.section("Doctor", None);
    human.note(
        &format!(
            "Hub releases  {} directories  {} bytes",
            result
                .hub_release_directory
                .count
                .map_or_else(|| "unknown".into(), |count| count.to_string()),
            result
                .hub_release_directory
                .bytes
                .map_or_else(|| "unknown".into(), |bytes| bytes.to_string())
        ),
        Some(Role::Value),
    );
    for command in &result.hub_release_directory.prune {
        human.next(command);
    }
    show_findings(&mut human, &result.findings);
    super::secrets::show_health(&mut human, &secrets);
    print_report(&human, color)
}

pub(super) fn show_findings(report: &mut Report, findings: &[Finding]) {
    for finding in findings {
        report.note(
            &format!("{}  {}", finding.code, finding.detail),
            Some(Role::Value),
        );
        // Lines after the first are for a file or a shell, so they never wrap.
        let mut lines = finding.repair.lines();
        report.note(lines.next().unwrap_or_default(), Some(Role::Hint));
        let lines: Vec<_> = lines
            .map(|line| vec![Span::role(format!("  {line}"), Role::Hint)])
            .collect();
        report.append(&lines);
    }
}
