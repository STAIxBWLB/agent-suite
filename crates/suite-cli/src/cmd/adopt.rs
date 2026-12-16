use super::{Context, add_activation_report, mcp_shim, print_report, report, sync, write_json};
use serde::Serialize;
use staix_cli_output::Role;
use std::collections::BTreeMap;
use suite_catalog::Result;
use suite_catalog::activate;
use suite_supervisor::adopt::{self, AdoptPlan, Paths};

/// Pin the suggested takeover to the version the user just installed.
pub(super) fn alean_takeover(result: &activate::Activation) -> Option<String> {
    let change = result.changes.iter().find(|change| change.id == "alean")?;
    result
        .preserved_links
        .iter()
        .find(|path| path.ends_with("alean") && path.is_symlink())?;
    Some(format!(
        "asuite install alean --version {} --adopt",
        change.current
    ))
}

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
    let (outcome, activation) = if apply {
        adopt::apply(&paths, &context.store, &context.catalog)?
    } else {
        (adopt::plan(&paths, &context.store, &context.catalog)?, None)
    };
    let mut console_warnings = Vec::new();
    if let Some(activation) = &activation {
        let versions: BTreeMap<_, _> = activation
            .changes
            .iter()
            .map(|change| (change.id.clone(), change.current.clone()))
            .collect();
        // A store operation can run after adoption releases its lock. Only
        // refresh console entries for versions that are still active.
        let locked = context.store.lock()?;
        let current = activate::current_versions(&context.store)?;
        let active = versions
            .iter()
            .filter(|(id, version)| current.get(*id) == Some(*version))
            .map(|(id, version)| (id.clone(), version.clone()))
            .collect();
        console_warnings = sync::refresh_console(context, &active);
        drop(locked);
        mcp_shim::capture(context, &versions);
    }
    if json {
        #[derive(Serialize)]
        struct Output<'a> {
            #[serde(flatten)]
            plan: &'a AdoptPlan,
            #[serde(skip_serializing_if = "Option::is_none")]
            activation: Option<&'a activate::Activation>,
            console_warnings: &'a [String],
        }
        return write_json(&Output {
            plan: &outcome,
            activation: activation.as_ref(),
            console_warnings: &console_warnings,
        });
    }
    let (mut output, color) = report();
    if let Some(activation) = &activation {
        add_activation_report(&mut output, activation, &console_warnings)?;
    } else if outcome.tools.is_empty() {
        if outcome.conflicts.is_empty() {
            output.line("No legacy tool versions to adopt.")?;
        } else {
            let count = outcome.conflicts.len();
            let conflicts = if count == 1 {
                "conflict needs"
            } else {
                "conflicts need"
            };
            output.line(&format!("No tools adopted. {count} {conflicts} attention."))?;
        }
    } else {
        output.section("Tools to adopt", None);
        for tool in outcome.tools {
            let previous = tool
                .previous
                .map_or_else(String::new, |version| format!(" (previous {version})"));
            output.note(
                &format!("{} {}{previous}", tool.id, tool.current),
                Some(Role::Value),
            );
        }
        output.next("asuite adopt --apply");
    }
    if !outcome.already_adopted.is_empty() {
        output.section("Already adopted", None);
        for id in outcome.already_adopted {
            output.note(&id, Some(Role::Value));
        }
    }
    if !outcome.conflicts.is_empty() {
        output.section("Conflicts", None);
        for conflict in outcome.conflicts {
            output.note(
                &format!("{}: {}", conflict.id, conflict.reason),
                Some(Role::Value),
            );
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
