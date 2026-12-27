use super::{Context, print_report, report, status::Paths, write_json};
use staix_cli_output::Role;
use suite_catalog::Result;

pub(super) fn run(context: &Context, id: &str, json: bool) -> Result<()> {
    let tool = context
        .catalog
        .get(id)
        .ok_or_else(|| format!("unknown tool {id}"))?;
    suite_supervisor::adopt::check_gc_location(&context.store, &Paths::new()?.hub)?;
    let rows = context.store.lock()?.repair(tool)?;
    if json {
        write_json(&rows)?;
    } else {
        let (mut report, color) = report();
        for row in &rows {
            report.note(
                &format!("{id} {}  {}", row.version, row.state),
                Some(Role::Value),
            );
            if let Some(reason) = &row.reason {
                report.note(reason, Some(Role::Hint));
            }
        }
        print_report(&report, color)?;
    }
    if rows.iter().any(|row| row.reason.is_some()) {
        return Err(
            format!("repair of {id} was incomplete. Check the version results above").into(),
        );
    }
    Ok(())
}
