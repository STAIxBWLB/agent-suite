use super::{Context, print_report, report, sync, write_json};
use staix_cli_output::Role;
use suite_catalog::Result;
use suite_supervisor::adopt::{self, Paths};

pub(super) fn run(context: &Context, apply: bool, json: bool) -> Result<()> {
    let variables = sync::environment();
    let user_home = sync::canonical_home(&variables)?;
    let hub_home = sync::hub_home(&user_home, &variables)?;
    let paths = Paths {
        user_home: &user_home,
        hub_home: &hub_home,
        user_bin: &context.user_bin,
        executable: &context.executable,
    };
    let outcome = if apply {
        adopt::apply(&paths, &context.store, &context.catalog)?
    } else {
        adopt::plan(&paths, &context.store, &context.catalog)?
    };
    if json {
        return write_json(&outcome);
    }
    let (mut output, color) = report();
    if outcome.tools.is_empty() {
        output.line("No legacy tool versions to adopt.")?;
    } else {
        output.section(
            if apply {
                "Adopted tools"
            } else {
                "Tools to adopt"
            },
            None,
        );
        for tool in outcome.tools {
            let previous = tool
                .previous
                .map_or_else(String::new, |version| format!(" (previous {version})"));
            output.note(
                &format!("{} {}{previous}", tool.id, tool.current),
                Some(Role::Value),
            );
        }
        if !apply {
            output.next("asuite adopt --apply");
        }
    }
    if !outcome.hand_written_units.is_empty() {
        output.section("Existing hand-written service units", None);
        for unit in outcome.hand_written_units {
            output.note(&unit.path.display().to_string(), Some(Role::Value));
            let command = unit
                .unload
                .iter()
                .map(|word| shell_word(word))
                .collect::<Vec<_>>()
                .join(" ");
            output.next(&command);
        }
    }
    print_report(&output, color)
}

fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._:-".contains(&byte))
    {
        word.into()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}
