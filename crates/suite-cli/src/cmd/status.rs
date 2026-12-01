use super::{Context, doctor, print_report, report, sync, write_json};
use std::{
    env,
    path::{Path, PathBuf},
};
use suite_catalog::Result;
use suite_hosts::paths::{Environment, HostEnvironment};

pub(super) struct Paths {
    home: PathBuf,
    pub hub: PathBuf,
    variables: Environment,
}

impl Paths {
    pub fn new() -> Result<Self> {
        let home = PathBuf::from(env::var_os("HOME").ok_or("HOME is not set")?);
        let variables = sync::environment();
        let hub = variables
            .get("AGENTHUB_HOME")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map_or_else(|| home.join(".agenthub"), PathBuf::from);
        if !hub.is_absolute() {
            return Err("AGENTHUB_HOME must be absolute; use an absolute path and retry".into());
        }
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

pub(super) fn run(context: &Context, json: bool) -> Result<()> {
    let paths = Paths::new()?;
    let status = suite_supervisor::status::status(
        &context.store,
        &context.catalog,
        &paths.environment(),
        &paths.hub,
    )?;
    if json {
        return write_json(&status);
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
            "value",
        );
        for process in tool.running {
            human.note(
                &format!("PID {}  version {}", process.pid, process.version),
                "hint",
            );
        }
        for alignment in tool.hosts.iter().chain(tool.console.iter()) {
            human.note(
                &format!(
                    "{}  {}  {}",
                    alignment.target,
                    alignment.state,
                    Path::new(&alignment.file).display()
                ),
                "hint",
            );
        }
    }
    doctor::show_findings(&mut human, &status.findings);
    print_report(&human, color)
}
