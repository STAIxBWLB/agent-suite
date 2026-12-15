use super::{Context, doctor, print_report, report, sync, write_json};
use staix_cli_output::Role;
use std::path::{Path, PathBuf};
use suite_catalog::Result;
use suite_hosts::paths::{Environment, HostEnvironment};

pub(super) struct Paths {
    home: PathBuf,
    pub hub: PathBuf,
    variables: Environment,
}

impl Paths {
    pub fn new() -> Result<Self> {
        let variables = sync::environment();
        let home = sync::canonical_home(&variables)?;
        let hub = sync::hub_home(&home, &variables)?;
        Ok(Self {
            home,
            hub,
            variables,
        })
    }

    pub fn environment(&self) -> HostEnvironment<'_> {
        HostEnvironment {
            home: &self.home,
            variables: &self.variables,
        }
    }
}

pub(super) fn run(context: &Context, json: bool, read_only: bool) -> Result<()> {
    let paths = Paths::new()?;
    let status = suite_supervisor::status::status(
        &context.store,
        &context.catalog,
        &paths.environment(),
        &paths.hub,
    )?;
    // Status reports the store; it does not fail because of it.
    let secrets = doctor::secrets_health(context, read_only).map_err(|error| error.to_string());
    if json {
        let mut value = serde_json::to_value(&status)?;
        value["secrets"] = match &secrets {
            Ok(health) => serde_json::json!({
                "entries": health.entries,
                "findings": health.findings.len(),
                "recovered": health.recovered,
            }),
            Err(error) => serde_json::json!({ "error": error }),
        };
        if read_only && let Ok(health) = &secrets {
            value["secrets"]["pending_recovery"] = health.pending_recovery().into();
        }
        return write_json(&value);
    }
    let (mut human, color) = report();
    human.section("Suite status", None);
    for tool in status.tools {
        let installed = tool
            .installed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        human.note(
            &format!(
                "{}  installed [{}]  current {}  previous {}",
                tool.id,
                installed,
                super::version_text(tool.current.as_ref()),
                super::version_text(tool.previous.as_ref())
            ),
            Some(Role::Value),
        );
        for process in tool.running {
            human.note(
                &format!("PID {}  version {}", process.pid, process.version),
                Some(Role::Hint),
            );
        }
        for alignment in tool.hosts.iter().chain(&tool.skills).chain(&tool.console) {
            human.note(
                &format!(
                    "{}  {}  {}",
                    alignment.target,
                    alignment.state,
                    Path::new(&alignment.file).display()
                ),
                Some(Role::Hint),
            );
        }
    }
    doctor::show_findings(&mut human, &status.findings);
    match &secrets {
        Ok(health) => {
            human.note(
                &format!(
                    "Secrets  {} entries  {} findings",
                    health.entries,
                    health.findings.len()
                ),
                Some(Role::Value),
            );
            if health.pending_recovery() {
                human.note(
                    "Secrets recovery pending. Run asuite secrets doctor to attempt recovery.",
                    Some(Role::Value),
                );
            }
            if health.recovered {
                human.note("Completed a pending secrets write.", Some(Role::Value));
            }
        }
        Err(error) => {
            human.note(&format!("Secrets  unreadable: {error}"), Some(Role::Value));
            human.note("asuite secrets doctor", Some(Role::Hint));
        }
    }
    print_report(&human, color)
}
