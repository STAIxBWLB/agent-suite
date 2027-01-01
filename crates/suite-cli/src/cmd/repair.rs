use super::{Context, gc, print_report, report, status::Paths, write_json};
use staix_cli_output::Role;
use suite_catalog::Result;

pub(super) fn run(context: &Context, id: &str, json: bool) -> Result<()> {
    let tool = context
        .catalog
        .get(id)
        .ok_or_else(|| format!("unknown tool {id}"))?;
    suite_supervisor::adopt::check_gc_location(&context.store, &Paths::new()?.hub)?;
    let result = context.store.lock()?.repair(tool)?;
    if json {
        write_json(&result)?;
    } else {
        let (mut report, color) = report();
        gc::show_denied(&mut report, &result.permission_denied_pids);
        for row in &result.versions {
            report.note(
                &format!("{id} {}  {}", row.version, row.state),
                Some(Role::Value),
            );
            for path in &row.removed_caches {
                report.note(&format!("Removed {}", path.display()), Some(Role::Value));
            }
            if let Some(reason) = &row.reason {
                report.note(reason, Some(Role::Hint));
            }
        }
        print_report(&report, color)?;
    }
    if result.versions.iter().any(|row| row.reason.is_some()) {
        return Err(
            format!("repair of {id} was incomplete. Check the version results above").into(),
        );
    }
    Ok(())
}
