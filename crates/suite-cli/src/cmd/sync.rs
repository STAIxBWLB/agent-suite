use super::{Context, print_report, report, write_json};
use clap::Args;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use suite_catalog::{Result, activate, manifest::Mcp};
use suite_hosts::{
    Refusal,
    entry::{apply_entry, plan_entry, undo_entry},
    hosts::{Scope, TABLE},
    paths::{Environment, HostEnvironment, ResolveOptions, resolve_host_paths},
};

const OWNER: &str = "asuite";

#[derive(Args)]
pub(super) struct Options {
    #[arg(long, value_name = "CSV|all", default_value = "all")]
    hosts: String,
    #[arg(long, value_name = "CSV|all", default_value = "all")]
    tools: String,
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// Point hosts at the tools' stable launchers.
    #[arg(long = "direct")]
    _direct: bool,
    #[arg(long, conflicts_with = "undo")]
    apply: bool,
    #[arg(long)]
    undo: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
pub(super) struct Action {
    pub target: String,
    pub tool: String,
    pub file: Option<PathBuf>,
    pub change: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Action {
    fn new(target: &str, tool: &str) -> Self {
        Self {
            target: target.into(),
            tool: tool.into(),
            file: None,
            change: "unchanged".into(),
            code: None,
            reason: None,
        }
    }

    fn refused(mut self, error: &(dyn std::error::Error + 'static)) -> Self {
        self.change = "refused".into();
        self.reason = Some(error.to_string());
        self.code = Some("io-error");
        if let Some(refusal) = error.downcast_ref::<Refusal>() {
            self.code = Some(refusal.code);
            if refusal.file.is_absolute() {
                self.file = Some(refusal.file.clone());
            }
        }
        self
    }
}

pub(super) fn environment() -> Environment {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

pub(super) fn run(context: &Context, options: Options) -> Result<()> {
    let variables = environment();
    let home = PathBuf::from(variables.get("HOME").ok_or("HOME is not set")?).canonicalize()?;
    let environment = HostEnvironment {
        home: &home,
        variables: &variables,
    };
    let workspace = options
        .workspace
        .as_ref()
        .map(|path| path.canonicalize())
        .transpose()?;
    let hosts = select(
        &options.hosts,
        TABLE
            .hosts
            .keys()
            .map(String::as_str)
            .filter(|id| *id != "agy" || workspace.is_some()),
    )?;
    if let Some(host) = hosts.iter().find(|host| !TABLE.hosts.contains_key(**host)) {
        return Err(format!("unsupported host {host}").into());
    }
    let current = activate::current_versions(&context.store)?;
    let tools = select(&options.tools, current.keys().map(String::as_str))?;
    let mut placements = BTreeMap::new();
    for &id in &tools {
        let tool = context
            .catalog
            .get(id)
            .ok_or_else(|| format!("unknown tool {id}"))?;
        let version = current
            .get(id)
            .ok_or_else(|| format!("{id} has no active version"))?;
        let manifest = context.store.read_receipt(id, version)?.manifest;
        if let Some(mcp) = manifest
            .as_ref()
            .and_then(|manifest| manifest.mcp.as_ref())
            .or(tool.mcp.as_ref())
        {
            let binary = tool
                .binaries
                .iter()
                .find(|binary| **binary == mcp.server)
                .or_else(|| tool.binaries.first())
                .ok_or("tool has no launcher")?;
            placements.insert(
                id,
                (context.store.home().join("bin").join(binary), mcp.clone()),
            );
        }
    }
    let mut actions = Vec::new();
    for host in hosts {
        let paths = resolve_host_paths(
            &environment,
            &ResolveOptions {
                hosts: &[host],
                workspace: workspace.as_deref(),
                scopes: if host == "agy" {
                    &[Scope::Project]
                } else {
                    &[Scope::User]
                },
                ..ResolveOptions::default()
            },
        )?;
        let directory = paths.suite_receipts.as_deref();
        for (&id, (executable, mcp)) in &placements {
            let mut action = Action::new(host, id);
            action.file = paths
                .paths
                .get(host)
                .and_then(|files| files.first())
                .cloned();
            let result = if options.undo {
                directory
                    .ok_or_else(|| suite_path_error(&paths))
                    .and_then(|dir| {
                        undo_entry(&paths, host, &mcp.server, dir, Some(OWNER)).map(|result| {
                            action.code = result.code;
                            result.change
                        })
                    })
            } else {
                let entry = entry_for(host, executable, mcp);
                plan_entry(&paths, host, &mcp.server, Some(entry), Some(OWNER)).and_then(|plan| {
                    if options.apply {
                        let directory = directory.ok_or_else(|| suite_path_error(&paths))?;
                        Ok(apply_entry(&plan, directory, &variables)?.change)
                    } else {
                        Ok(plan.change)
                    }
                })
            };
            match result {
                Ok(change) => {
                    action.change = serde_json::to_value(change)?
                        .as_str()
                        .ok_or("change is not a string")?
                        .into()
                }
                Err(error) => action = action.refused(error.as_ref()),
            }
            actions.push(action);
        }
    }
    print_actions(&actions, options.json)?;
    if (options.apply || options.undo) && actions.iter().any(|action| action.change == "refused") {
        return Err("one or more sync targets refused the requested action".into());
    }
    Ok(())
}

fn suite_path_error(
    paths: &suite_hosts::paths::HostPaths,
) -> Box<dyn std::error::Error + Send + Sync> {
    if let Some(refusal) = &paths.suite_receipt_refusal {
        return Box::new(Refusal {
            code: refusal.code,
            file: refusal.file.clone().unwrap_or_default(),
            reason: refusal.reason.clone(),
        });
    }
    "suite receipt directory unavailable".into()
}

pub(super) fn select<'a>(
    input: &'a str,
    all: impl Iterator<Item = &'a str>,
) -> Result<BTreeSet<&'a str>> {
    if input == "all" {
        return Ok(all.collect());
    }
    let selected: BTreeSet<_> = input.split(',').map(str::trim).collect();
    if selected.contains("") || selected.contains("all") {
        return Err("provide a comma-separated list or all".into());
    }
    Ok(selected)
}

fn entry_for(host: &str, executable: &Path, _mcp: &Mcp) -> Value {
    match host {
        "claude" => json!({ "command": executable, "args": ["mcp"], "type": "stdio" }),
        "opencode" => {
            json!({ "type": "local", "command": [executable, Path::new("mcp")], "enabled": true })
        }
        "copilot" => {
            json!({ "command": executable, "args": ["mcp"], "type": "local", "tools": [] })
        }
        "jcode" => json!({ "command": executable, "args": ["mcp"], "shared": false }),
        _ => json!({ "command": executable, "args": ["mcp"] }),
    }
}

fn print_actions(actions: &[Action], json: bool) -> Result<()> {
    if json {
        return write_json(&actions);
    }
    let (mut report, color) = report();
    report.section("Host sync", Some(&actions.len().to_string()));
    for action in actions {
        let file = action
            .file
            .as_deref()
            .map_or_else(String::new, |file| format!(" {}", file.display()));
        let detail = action
            .reason
            .as_deref()
            .map_or_else(String::new, |reason| format!(" ({reason})"));
        report.note(
            &format!(
                "{} {} {}{file}{detail}",
                action.target, action.tool, action.change
            ),
            "value",
        );
    }
    print_report(&report, color)
}
