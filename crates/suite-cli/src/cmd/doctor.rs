use super::{Context, print_report, report, status::Paths, write_json};
use suite_catalog::Result;
use suite_cli::output::Report;
use suite_supervisor::Finding;

pub(super) fn run(context: &Context, json: bool) -> Result<()> {
    let paths = Paths::new()?;
    let result = suite_supervisor::doctor::doctor(
        &context.store,
        &context.catalog,
        &paths.environment(),
        &paths.hub,
    )?;
    if json {
        return write_json(&result);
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
        "value",
    );
    for command in &result.hub_release_directory.prune {
        human.next(command);
    }
    show_findings(&mut human, &result.findings);
    print_report(&human, color)
}

pub(super) fn show_findings(report: &mut Report, findings: &[Finding]) {
    for finding in findings {
        report.note(&format!("{}  {}", finding.code, finding.detail), "value");
        report.note(&finding.repair, "hint");
    }
}
