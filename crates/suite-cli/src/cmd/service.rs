use super::{Context, print_report, report, write_json};
use clap::{Args, Subcommand};
use staix_cli_output::{KvOptions, MarkerName, Role};
use std::path::PathBuf;
use suite_catalog::Result;
use suite_supervisor::service::{self, Manager, Paths, Plan};

#[derive(Args, Clone, Copy)]
pub(super) struct Flags {
    /// Write, load or restart; without it, only print what would happen.
    #[arg(long)]
    apply: bool,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
pub(super) enum Command {
    /// Print the unit, or with --apply write and load it.
    Enable(Flags),
    /// Print what would be removed, or with --apply unload and remove the unit.
    Disable(Flags),
    /// Print the restart command, or with --apply run it.
    Restart(Flags),
    /// Report the unit, whether it is loaded, and the declared services.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Run the declared services (what the unit starts).
    #[command(hide = true)]
    Run,
}

fn user_home() -> Result<PathBuf> {
    super::sync::canonical_home(&super::sync::environment())
}

/// Quote a word so the printed command can be pasted into a shell.
fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-:=@%+,".contains(&byte))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn show(plan: &Plan, json: bool) -> Result<()> {
    if json {
        return write_json(plan);
    }
    let (mut human, color) = report();
    let verb = if plan.applied { "applied" } else { "preview" };
    human.section(
        &format!("service {}", plan.action),
        Some(&format!("{verb}, {}", plan.change)),
    );
    if !plan.unit.as_os_str().is_empty() {
        human.note(&format!("unit {}", plan.unit.display()), Some(Role::Value));
    }
    if let Some(text) = &plan.text
        && !plan.applied
    {
        for line in text.lines() {
            human.line(&format!("    {line}"))?;
        }
    }
    for command in &plan.commands {
        let line = command
            .iter()
            .map(|word| shell_word(word))
            .collect::<Vec<_>>()
            .join(" ");
        if plan.applied {
            human.note(&format!("ran {line}"), Some(Role::Hint));
        } else {
            human.next(&line);
        }
    }
    for warning in &plan.warnings {
        human.bullet(MarkerName::Warn, warning, false);
    }
    if !plan.applied && !plan.commands.is_empty() {
        human.note(
            &format!("Rerun with --apply to {} the service.", plan.action),
            Some(Role::Hint),
        );
    }
    print_report(&human, color)
}

pub(super) fn run(context: &Context, command: Command) -> Result<()> {
    let manager = Manager::current();
    let user_home = user_home()?;
    // Only the actions that render the unit need PATH as text.
    let renders = matches!(command, Command::Enable(_) | Command::Status { .. });
    // A rendering refusal is collected, not returned: enable --apply hands
    // it to the supervisor, which withdraws a pending install link first.
    let mut invalid: Option<&'static str> = None;
    let search_path = match std::env::var("PATH") {
        Ok(path) => path,
        Err(std::env::VarError::NotPresent) => "/usr/bin:/bin".into(),
        Err(std::env::VarError::NotUnicode(path)) => {
            if renders {
                invalid = Some(
                    "PATH is not valid UTF-8, so the unit cannot carry it; fix PATH, then retry",
                );
            }
            path.to_string_lossy().into_owned()
        }
    };
    let raw_hub = std::env::var_os("AGENTHUB_HOME").filter(|value| !value.is_empty());
    // enable refuses a set AGENTHUB_HOME it cannot carry, instead of
    // dropping it.
    if matches!(command, Command::Enable(_))
        && invalid.is_none()
        && raw_hub
            .as_deref()
            .is_some_and(|value| !std::path::Path::new(value).is_absolute())
    {
        invalid = Some(
            "AGENTHUB_HOME is set but not an absolute path, so the unit cannot carry it; fix it, then retry",
        );
    }
    let hub_home = raw_hub.map(PathBuf::from).filter(|path| path.is_absolute());
    if renders && std::env::var_os("AGENT_SUITE_HOME").is_some_and(|value| value.to_str().is_none())
    {
        return Err(
            "AGENT_SUITE_HOME is not valid UTF-8, so the unit cannot carry it; fix it, then retry"
                .into(),
        );
    }
    if renders && context.store.home().to_str().is_none() {
        return Err(
            "the suite home path is not valid UTF-8, so the unit cannot carry it; move it, then retry"
                .into(),
        );
    }
    if renders
        && invalid.is_none()
        && hub_home
            .as_deref()
            .is_some_and(|home| home.to_str().is_none())
    {
        invalid = Some(
            "AGENTHUB_HOME is not valid UTF-8, so the unit cannot carry it; fix it, then retry",
        );
    }
    if let Some(error) = invalid
        && !matches!(command, Command::Enable(_))
    {
        return Err(error.into());
    }
    let paths = Paths {
        user_home: &user_home,
        suite_home: context.store.home(),
        search_path: &search_path,
        hub_home: hub_home.as_deref(),
    };
    match command {
        Command::Enable(flags) => {
            // enable validates the declarations before writing a unit that
            // runs them.
            show(
                &service::enable(&paths, manager, flags.apply, &context.catalog, invalid)?,
                flags.json,
            )
        }
        Command::Disable(flags) => {
            show(&service::disable(&paths, manager, flags.apply)?, flags.json)
        }
        Command::Restart(flags) => {
            // The restarted runner reads the declarations; refuse a broken file first.
            service::load_config(paths.suite_home, &context.catalog)?;
            show(&service::restart(&paths, manager, flags.apply)?, flags.json)
        }
        Command::Status { json } => {
            let status = service::status(&paths, manager, &context.catalog)?;
            if json {
                return write_json(&status);
            }
            let (mut human, color) = report();
            human.section("service", None);
            let loaded = match &status.loaded {
                service::Probe::Loaded(Some(path)) if *path == status.unit => "loaded".to_owned(),
                service::Probe::Loaded(Some(path)) => format!("loaded from {}", path.display()),
                service::Probe::Loaded(None) => "loaded from an unnamed file".to_owned(),
                service::Probe::Absent => "not loaded".to_owned(),
                service::Probe::Unknown => {
                    "unknown (the service manager could not be asked)".to_owned()
                }
            };
            let unit = match (status.present, status.matches) {
                (false, _) => "absent",
                (true, true) => "present",
                (true, false) => "present, differs from what enable writes",
            };
            human.kv::<String, String>(
                &[
                    ("unit".into(), status.unit.display().to_string()),
                    ("state".into(), unit.into()),
                    (
                        "receipt".into(),
                        match status.state {
                            service::UnitState::NotEnabled => "not enabled",
                            service::UnitState::Enabled => "enabled",
                            service::UnitState::Interrupted => {
                                "interrupted; rerun the last enable or disable"
                            }
                            service::UnitState::Foreign => {
                                "foreign; asuite will not touch this unit"
                            }
                        }
                        .into(),
                    ),
                    ("manager".into(), loaded),
                    (
                        "drift".into(),
                        if status.drift.is_empty() {
                            "none".into()
                        } else {
                            format!(
                                "{} changed since enable; rerun enable --apply",
                                status.drift.join(", ")
                            )
                        },
                    ),
                ],
                2,
                &KvOptions {
                    colon: Some(true),
                    omit_empty: false,
                },
            );
            human.section(
                "declared services",
                Some(&status.services.len().to_string()),
            );
            for declared in &status.services {
                human.note(
                    &format!(
                        "{}  {} {}",
                        declared.name,
                        declared.program.display(),
                        declared.args.join(" ")
                    ),
                    Some(Role::Value),
                );
            }
            print_report(&human, color)
        }
        Command::Run => {
            let services = service::load_config(paths.suite_home, &context.catalog)?;
            service::run(services, paths.suite_home)
        }
    }
}
