use super::{Context, print_report, report, status::Paths, write_json};
use staix_cli_output::Role;
use suite_catalog::Result;

pub(super) fn run(context: &Context, json: bool) -> Result<()> {
    let paths = Paths::new()?;
    let result = suite_supervisor::ps::process_table(&context.store, &paths.hub, &context.catalog)?;
    if json {
        return write_json(&result);
    }
    let (mut human, color) = report();
    for layer in result.layers {
        human.section(
            &layer.name,
            Some(&format!(
                "{} processes, {} RSS bytes",
                layer.count, layer.rss_bytes
            )),
        );
        for process in layer.processes {
            human.note(
                &format!(
                    "PID {}  {} RSS bytes  {}  [{}]",
                    process.pid,
                    process.rss_bytes,
                    process.command,
                    process.sockets_or_ports.join(", ")
                ),
                Some(Role::Value),
            );
        }
    }
    for warning in result.warnings {
        human.note(&warning, Some(Role::Hint));
    }
    print_report(&human, color)
}
