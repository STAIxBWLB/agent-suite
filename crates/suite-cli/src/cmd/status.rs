use super::{Context, doctor, print_report, report, sync, write_json};
use semver::Version;
use serde::Serialize;
use staix_cli_output::Role;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};
use suite_catalog::Result;
use suite_hosts::paths::{Environment, HostEnvironment};
use suite_supervisor::status::Status;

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

#[derive(Debug, PartialEq, Serialize)]
struct Summary<'a> {
    tools: Vec<ToolSummary<'a>>,
    findings: BTreeSet<&'static str>,
}

#[derive(Debug, PartialEq, Serialize)]
struct ToolSummary<'a> {
    id: &'a str,
    state: &'static str,
    current: Option<&'a Version>,
    running: BTreeSet<&'a Version>,
}

fn summarize(status: &Status) -> Summary<'_> {
    let findings: BTreeSet<_> = status
        .findings
        .iter()
        .map(|finding| finding.code)
        .filter(|code| {
            matches!(
                *code,
                "process-inspection-failed"
                    | "process-permission-denied"
                    | "running-version-skew"
                    | "version-pointer-invalid"
            )
        })
        .collect();
    // A process that could not be inspected may belong to any tool.
    let incomplete = findings.contains("process-inspection-failed")
        || findings.contains("process-permission-denied");
    let tools = status
        .tools
        .iter()
        .map(|tool| {
            let current = tool.current.as_ref();
            let running: BTreeSet<_> = tool.running.iter().map(|live| &live.version).collect();
            let state = match current {
                Some(current) if running.iter().any(|version| *version != current) => "drift",
                _ if incomplete => "unknown",
                _ if running.is_empty() => "unobserved",
                Some(_) => "aligned",
                None => "unknown",
            };
            ToolSummary {
                id: &tool.id,
                state,
                current,
                running,
            }
        })
        .collect();
    Summary { tools, findings }
}

fn show_summary(summary: &Summary<'_>, json: bool) -> Result<()> {
    if json {
        return write_json(&serde_json::to_value(summary)?);
    }
    let (mut human, color) = report();
    human.section("Runtime versions", None);
    for tool in &summary.tools {
        let running: Vec<_> = tool.running.iter().map(ToString::to_string).collect();
        human.note(
            &format!(
                "{}  {}  current {}  running [{}]",
                tool.id,
                tool.state,
                super::version_text(tool.current),
                running.join(", ")
            ),
            Some(Role::Value),
        );
    }
    for code in &summary.findings {
        human.note(code, Some(Role::Hint));
    }
    print_report(&human, color)
}

pub(super) fn run(context: &Context, json: bool, read_only: bool, summary: bool) -> Result<()> {
    let paths = Paths::new()?;
    let status = suite_supervisor::status::status(
        &context.store,
        &context.catalog,
        &paths.environment(),
        &paths.hub,
    )?;
    if summary {
        // Return before the secrets check, which can replay an interrupted write.
        return show_summary(&summarize(&status), json);
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use suite_catalog::process::LiveProcess;
    use suite_supervisor::{Finding, status::ToolStatus};

    fn status(current: Option<&str>, running: &[&str], codes: &[&'static str]) -> Status {
        let version = |value: &str| Version::parse(value).unwrap();
        Status {
            tools: vec![ToolStatus {
                id: "fixture".into(),
                installed: vec![version("1.0.0"), version("2.0.0")],
                current: current.map(version),
                previous: None,
                running: (1..)
                    .zip(running)
                    .map(|(pid, value)| LiveProcess {
                        id: "fixture".into(),
                        version: version(value),
                        pid,
                    })
                    .collect(),
                hosts: Vec::new(),
                skills: Vec::new(),
                console: None,
            }],
            findings: codes
                .iter()
                .map(|code| Finding {
                    code,
                    detail: "synthetic-detail".into(),
                    repair: "synthetic-repair".into(),
                })
                .collect(),
        }
    }

    #[test]
    fn summary_states() {
        const DENIED: &[&str] = &["process-permission-denied"];
        const FAILED: &[&str] = &["process-inspection-failed"];
        let two = Some("2.0.0");
        for (current, running, codes, expected) in [
            (two, &["2.0.0", "2.0.0"][..], &[][..], "aligned"),
            (two, &["2.0.0", "1.0.0", "1.0.0"], &[], "drift"),
            (two, &["1.0.0"], DENIED, "drift"),
            (two, &["2.0.0", "1.0.0"], FAILED, "drift"),
            (two, &["2.0.0"], DENIED, "unknown"),
            (two, &["2.0.0"], FAILED, "unknown"),
            (two, &[], DENIED, "unknown"),
            (two, &[], FAILED, "unknown"),
            (two, &[], &[], "unobserved"),
            (None, &["1.0.0"], &[], "unknown"),
            (None, &[], &[], "unobserved"),
            // Host drift is not runtime drift.
            (two, &["2.0.0"], &["host-entry-stale"], "aligned"),
        ] {
            let status = status(current, running, codes);
            let summary = summarize(&status);
            assert_eq!(
                summary.tools[0].state, expected,
                "current {current:?}, running {running:?}, findings {codes:?}"
            );
        }
    }

    #[test]
    fn summary_lists_each_version_and_code_once() {
        let status = status(
            Some("2.0.0"),
            &["2.0.0", "1.0.0", "2.0.0", "1.0.0"],
            &[
                "running-version-skew",
                "host-entry-stale",
                "running-version-skew",
            ],
        );
        assert_eq!(
            serde_json::to_value(summarize(&status)).unwrap(),
            serde_json::json!({
                "tools": [{
                    "id": "fixture",
                    "state": "drift",
                    "current": "2.0.0",
                    "running": ["1.0.0", "2.0.0"],
                }],
                "findings": ["running-version-skew"],
            })
        );
    }
}
