use super::{Context, print_report, report, write_json};
use clap::Args;
use semver::Version;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use suite_catalog::{
    Result, activate,
    catalog::Kind,
    manifest::{Mcp, McpTool},
    store::file_digest,
};
use suite_hosts::{
    Refusal, console,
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
            .chain(["console"])
            .filter(|id| *id != "agy" || workspace.is_some()),
    )?;
    if let Some(host) = hosts
        .iter()
        .find(|host| **host != "console" && !TABLE.hosts.contains_key(**host))
    {
        return Err(format!("unsupported host {host}").into());
    }
    let _store_lock = if (options.apply || options.undo) && context.store.home().exists() {
        Some(context.store.lock()?)
    } else {
        None
    };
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
        if host == "console" {
            actions.extend(console_actions(
                context, &variables, &tools, &current, &options,
            )?);
            continue;
        }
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

fn entry_for(host: &str, executable: &Path, mcp: &Mcp) -> Value {
    match host {
        "claude" => json!({ "command": executable, "args": ["mcp"], "type": "stdio" }),
        "opencode" => {
            json!({ "type": "local", "command": [executable, Path::new("mcp")], "enabled": true })
        }
        "codex" => {
            let grants = read_only_tools(mcp)
                .into_iter()
                .map(|name| (name.to_owned(), json!({"approval_mode": "approve"})))
                .collect::<serde_json::Map<_, _>>();
            let mut entry = json!({"command": executable, "args": ["mcp"]});
            if !grants.is_empty() {
                entry["tools"] = Value::Object(grants);
            }
            entry
        }
        "copilot" => {
            json!({ "command": executable, "args": ["mcp"], "type": "local", "tools": ["*"] })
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

fn read_only_tools(mcp: &Mcp) -> BTreeSet<&str> {
    let mut permissions = BTreeMap::new();
    for tool in &mcp.tools {
        let (name, allow) = match tool {
            McpTool::Detail { name, read_only } => (name.as_str(), *read_only == Some(true)),
            McpTool::Name(name) => (name.as_str(), false),
        };
        if !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            permissions
                .entry(name)
                .and_modify(|stored| *stored &= allow)
                .or_insert(allow);
        }
    }
    permissions
        .into_iter()
        .filter_map(|(name, allow)| allow.then_some(name))
        .collect()
}

fn console_locations(context: &Context, variables: &Environment) -> Result<(PathBuf, PathBuf)> {
    let home = PathBuf::from(variables.get("HOME").ok_or("HOME is not set")?);
    let hub = variables
        .get("AGENTHUB_HOME")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map_or_else(|| home.join(".agenthub"), PathBuf::from);
    if !hub.is_absolute() {
        return Err(
            "AGENTHUB_HOME must be absolute to resolve the console plugin directory".into(),
        );
    }
    Ok((console::root(&hub)?, context.store.home().join("receipts")))
}

fn plugin(context: &Context, id: &str, version: &Version) -> Result<Option<console::Plugin>> {
    let tool = context
        .catalog
        .get(id)
        .ok_or_else(|| format!("unknown tool {id}"))?;
    let manifest = context.store.read_receipt(id, version)?.manifest;
    let metadata = manifest
        .as_ref()
        .and_then(|manifest| manifest.console_plugin.as_ref())
        .or(tool.console_plugin.as_ref());
    let Some(metadata) = metadata else {
        return Ok(None);
    };
    let root = context.store.version_dir(id, version);
    let package = match tool.kind {
        Kind::Npm => root.join("node_modules").join(&tool.source),
        Kind::Release => root.clone(),
    }
    .canonicalize()?;
    let module = package.join(&metadata.path).canonicalize()?;
    if !package.starts_with(root.canonicalize()?)
        || !module.starts_with(&package)
        || !module.is_file()
    {
        return Err(format!(
            "{id} console module is outside the installed package or is not a file"
        )
        .into());
    }
    let api = metadata.api.ok_or_else(|| {
        format!("{id} has no console plugin API in its manifest or catalog entry")
    })?;
    Ok(Some(console::Plugin {
        api,
        tool: id.into(),
        sha256: file_digest(&module)?,
        module,
    }))
}

fn console_actions(
    context: &Context,
    variables: &Environment,
    tools: &BTreeSet<&str>,
    current: &BTreeMap<String, Version>,
    options: &Options,
) -> Result<Vec<Action>> {
    let (root, directory) = console_locations(context, variables)?;
    let mut actions = Vec::new();
    for &id in tools {
        let mut action = Action::new("console", id);
        action.file = Some(root.join(format!("{id}.json")));
        let result = if options.undo {
            console::undo(&root, &directory, id).map(Some)
        } else {
            plugin(context, id, &current[id]).and_then(|plugin| {
                let Some(plugin) = plugin else {
                    return Ok(None);
                };
                let plan = console::plan(&root, &directory, &plugin)?;
                let change = plan.change;
                if options.apply {
                    console::apply(plan)?;
                }
                Ok(Some(change))
            })
        };
        match result {
            Ok(None) => continue,
            Ok(Some(change)) => action.change = change.into(),
            Err(error) => action = action.refused(error.as_ref()),
        }
        actions.push(action);
    }
    Ok(actions)
}

pub(super) fn refresh_console(
    context: &Context,
    candidates: &BTreeMap<String, Version>,
) -> Result<()> {
    let (root, directory) = console_locations(context, &environment())?;
    let mut plans = Vec::new();
    for (id, version) in candidates {
        if console::owned(&root, &directory, id)? {
            let plugin = plugin(context, id, version)?.ok_or_else(|| {
                format!("{id} {version} has no module for its managed console manifest")
            })?;
            plans.push(console::plan(&root, &directory, &plugin)?);
        }
    }
    let mut applied = Vec::new();
    for plan in plans {
        match console::apply(plan) {
            Ok(receipt) => applied.push(receipt),
            Err(error) => {
                let failures = applied
                    .into_iter()
                    .rev()
                    .filter_map(|receipt| receipt.rollback().err())
                    .collect::<Vec<_>>();
                if failures.is_empty() {
                    return Err(error);
                }
                return Err(format!(
                    "{error}; console rollback failed: {}",
                    failures
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ")
                )
                .into());
            }
        }
    }
    Ok(())
}
