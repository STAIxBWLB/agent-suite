use super::{Context, mcp_shim, print_report, report, write_json};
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
    catalog::{Kind, Tool},
    manifest::{ConsolePlugin, Mcp, McpTool},
    store::file_digest,
};
use suite_hosts::{
    Refusal, console,
    entry::{apply_entry, plan_entry, undo_entry},
    hosts::{Scope, TABLE},
    paths::{
        Environment, HostEnvironment, ResolveOptions, resolve_host_paths, resolve_skill_roots,
    },
    skills,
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
    /// Use the stable tool launcher instead of the MCP shim.
    #[arg(long)]
    direct: bool,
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
        } else {
            self.reason = Some(format!(
                "{error}. {}",
                suite_hosts::refusal_next_step("io-error")
            ));
        }
        self
    }

    fn skipped(mut self, code: &'static str, reason: String) -> Self {
        self.change = "skipped".into();
        self.code = Some(code);
        self.reason = Some(reason);
        self
    }
}

pub(super) fn environment() -> Environment {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

pub(super) fn canonical_home(variables: &Environment) -> Result<PathBuf> {
    let home = PathBuf::from(variables.get("HOME").ok_or("HOME is not set")?);
    home.canonicalize().map_err(|error| {
        format!(
            "resolve HOME {}: {error}; set HOME to an existing directory",
            home.display()
        )
        .into()
    })
}

pub(super) fn run(context: &Context, options: Options) -> Result<()> {
    let variables = environment();
    let home = canonical_home(&variables)?;
    let environment = HostEnvironment {
        home: &home,
        variables: &variables,
    };
    let workspace = options
        .workspace
        .as_ref()
        .map(|path| {
            path.canonicalize().map_err(|error| {
                format!(
                    "resolve workspace {}: {error}; pass an existing directory to --workspace",
                    path.display()
                )
            })
        })
        .transpose()?;
    let explicit_hosts = options.hosts != "all";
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
        return Err(format!(
            "unsupported host {host}; choose a supported host with --hosts or use --hosts all"
        )
        .into());
    }
    if hosts.contains("agy") && workspace.is_none() {
        return Err("agy uses a project config; pass --workspace <dir>".into());
    }
    let store_lock = if (options.apply || options.undo) && context.store.home().exists() {
        Some(context.store.lock()?)
    } else {
        None
    };
    let current = activate::current_versions(&context.store)?;
    let tools = select(
        &options.tools,
        current
            .keys()
            .map(String::as_str)
            .filter(|id| context.catalog.get(id).is_some()),
    )?;
    let mut placements = BTreeMap::new();
    for &id in &tools {
        let tool = context.catalog.get(id).ok_or_else(|| {
            format!("unknown tool {id}; use an ID from the suite catalog or pass --tools all")
        })?;
        let version = current
            .get(id)
            .ok_or_else(|| format!("{id} has no active version; run asuite install {id}"))?;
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
                (
                    context.store.home().join("bin").join(binary),
                    mcp.clone(),
                    tool.uses_mcp_shim() && !options.direct,
                ),
            );
        }
    }
    let capture = if options.apply && hosts.iter().any(|host| *host != "console") {
        let selected: BTreeMap<_, _> = placements
            .iter()
            .filter(|(_, (_, _, use_shim))| *use_shim)
            .map(|(&id, _)| (id.to_owned(), current[id].clone()))
            .collect();
        if !selected.is_empty() {
            activate::provision_launcher(&context.store.home().join("bin"), &context.executable)?;
        }
        selected
    } else {
        BTreeMap::new()
    };
    let shim = context.store.home().join("bin/asuite");
    let mut actions = Vec::new();
    let mut ordered_placements: Vec<_> = placements.iter().collect();
    if options.undo {
        ordered_placements.reverse();
    }
    let mut reported_invalid = BTreeSet::new();
    for host in hosts {
        if host == "console" {
            if !explicit_hosts && let Ok(hub) = hub_home(&home, &variables) {
                // The console's own directory, not the hub home: the default
                // suite home lives under the hub home, so that always exists.
                let root = hub.join("console");
                match missing(&root) {
                    Ok(false) => {}
                    Ok(true) => {
                        let mut action = Action::new(host, "*").skipped(
                            "host-not-installed",
                            format!(
                                "{} does not exist; name console in --hosts to create it",
                                root.display()
                            ),
                        );
                        action.file = Some(root);
                        actions.push(action);
                        continue;
                    }
                    Err(error) => {
                        actions.push(Action::new(host, "*").refused(error.as_ref()));
                        continue;
                    }
                }
            }
            match console_actions(context, &variables, &tools, &current, &options) {
                Ok(results) => actions.extend(results),
                Err(error) => actions.push(Action::new("console", "*").refused(error.as_ref())),
            }
            continue;
        }
        let paths = match resolve_host_paths(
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
        ) {
            Ok(paths) => paths,
            Err(error) => {
                actions.push(Action::new(host, "*").refused(error.as_ref()));
                continue;
            }
        };
        if !explicit_hosts
            && let Some(root) = paths
                .roots
                .get(host)
                .and_then(|roots| roots.current.first())
        {
            match missing(root) {
                Ok(false) => {}
                Ok(true) => {
                    let mut action = Action::new(host, "*").skipped(
                        "host-not-installed",
                        format!(
                            "config root {} does not exist; name {host} in --hosts to create it",
                            root.display()
                        ),
                    );
                    action.file = Some(root.clone());
                    actions.push(action);
                    continue;
                }
                Err(error) => {
                    actions.push(Action::new(host, "*").refused(error.as_ref()));
                    continue;
                }
            }
        }
        let directory = paths.suite_receipts.as_deref();
        let undo = |action: &mut Action, server: &str| -> Result<suite_hosts::entry::Change> {
            let dir = directory.ok_or_else(|| suite_path_error(&paths))?;
            let result = undo_entry(&paths, host, server, dir, Some(OWNER))?;
            action.code = result.code;
            Ok(result.change)
        };
        for &(&id, (executable, mcp, use_shim)) in &ordered_placements {
            let mut action = Action::new(host, id);
            action.file = paths
                .paths
                .get(host)
                .and_then(|files| files.first())
                .cloned();
            let result = if options.undo {
                undo(&mut action, &mcp.server)
            } else {
                let entry = if *use_shim {
                    entry_for(host, &shim, &["mcp-shim", id], mcp)
                } else {
                    entry_for(host, executable, &["mcp"], mcp)
                };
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
        // Only an unrestricted --tools reaches entries outside the active
        // placements; a named selection never touches other tools' entries.
        if options.undo && options.tools == "all" && directory.is_none() {
            actions.push(Action::new(host, "*").refused(suite_path_error(&paths).as_ref()));
        }
        if options.undo
            && options.tools == "all"
            && let Some(dir) = directory
        {
            let known: BTreeSet<_> = placements
                .values()
                .map(|(_, mcp, _)| mcp.server.as_str())
                .collect();
            let files: Vec<_> = paths
                .paths
                .get(host)
                .into_iter()
                .chain(paths.legacy_paths.get(host))
                .flatten()
                .collect();
            match owned_entry_names(dir, host, &files) {
                Ok((names, invalid)) => {
                    for (file, error) in invalid {
                        if !reported_invalid.insert(file.clone()) {
                            continue;
                        }
                        let mut action = Action::new(host, "*").refused(error.as_ref());
                        action.file = Some(file);
                        actions.push(action);
                    }
                    for name in names
                        .iter()
                        .rev()
                        .filter(|name| !known.contains(name.as_str()))
                    {
                        let mut action = Action::new(host, name);
                        action.file = files.first().map(|file| (*file).clone());
                        match undo(&mut action, name).and_then(|change| {
                            Ok(serde_json::to_value(change)?
                                .as_str()
                                .ok_or("change is not a string")?
                                .to_owned())
                        }) {
                            Ok(change) => action.change = change,
                            Err(error) => action = action.refused(error.as_ref()),
                        }
                        actions.push(action);
                    }
                }
                Err(error) => actions.push(Action::new(host, "*").refused(error.as_ref())),
            }
        }
        match skill_actions(
            context,
            &environment,
            host,
            directory,
            &tools,
            &current,
            &options,
        ) {
            Ok(results) => actions.extend(results),
            Err(error) => {
                actions.push(Action::new(&format!("skill:{host}"), "*").refused(error.as_ref()))
            }
        }
    }
    drop(store_lock);
    mcp_shim::capture(context, &capture);
    print_actions(&actions, options.json)?;
    if (options.apply || options.undo) && actions.iter().any(|action| action.change == "refused") {
        return Err("one or more sync targets refused the requested action".into());
    }
    Ok(())
}

/// Whether `path` is absent. Only `NotFound` counts; any other error (for
/// example permission denied) is returned so the host is refused, not skipped.
fn missing(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(format!(
            "inspect {}: {error}; check its permissions and retry",
            path.display()
        )
        .into()),
    }
}

type InvalidReceipts = Vec<(PathBuf, Box<dyn std::error::Error + Send + Sync>)>;

/// Names of MCP entries whose suite receipts `asuite` owns for `host` and one
/// of its config `files`, so undo reaches entries of deactivated tools and of
/// servers renamed between versions. Receipts that cannot be read or parsed
/// are returned separately so undo refuses instead of reporting success.
fn owned_entry_names(
    directory: &Path,
    host: &str,
    files: &[&PathBuf],
) -> Result<(Vec<String>, InvalidReceipts)> {
    let unreadable = |error: std::io::Error| -> Box<dyn std::error::Error + Send + Sync> {
        format!(
            "read suite receipts {}: {error}; check its permissions and retry",
            directory.display()
        )
        .into()
    };
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => return Err(unreadable(error)),
    };
    let mut names = BTreeSet::new();
    let mut invalid = InvalidReceipts::new();
    for entry in entries {
        let path = entry.map_err(unreadable)?.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !file_name.starts_with("entry-") || !file_name.ends_with(".json") {
            continue;
        }
        let parsed = std::fs::symlink_metadata(&path)
            .map_err(|error| error.to_string())
            .and_then(|metadata| {
                if metadata.is_file() {
                    Ok(())
                } else {
                    Err("not a regular file".to_owned())
                }
            })
            .and_then(|()| std::fs::read(&path).map_err(|error| error.to_string()))
            .and_then(|bytes| {
                serde_json::from_slice::<suite_hosts::receipt::Receipt>(&bytes)
                    .map_err(|error| error.to_string())
            });
        let receipt = match parsed {
            Ok(receipt) => receipt,
            Err(error) => {
                invalid.push((
                    path.clone(),
                    Box::new(Refusal {
                        code: "invalid-receipt",
                        file: path,
                        reason: format!("suite receipt cannot be read for undo: {error}"),
                    }),
                ));
                continue;
            }
        };
        if receipt.owner.as_deref() == Some(OWNER)
            && receipt.target.host == host
            && files.iter().any(|known| **known == receipt.target.file)
        {
            names.insert(receipt.target.name);
        }
    }
    Ok((names.into_iter().collect(), invalid))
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
    "suite receipt directory unavailable; check AGENT_SUITE_HOME and AGENTHUB_HOME".into()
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

fn entry_for(host: &str, executable: &Path, args: &[&str], mcp: &Mcp) -> Value {
    match host {
        "claude" => json!({ "command": executable, "args": args, "type": "stdio" }),
        "opencode" => {
            let command: Vec<_> = std::iter::once(json!(executable))
                .chain(args.iter().map(|arg| json!(arg)))
                .collect();
            json!({ "type": "local", "command": command, "enabled": true })
        }
        "codex" => {
            let grants = read_only_tools(mcp)
                .into_iter()
                .map(|name| (name.to_owned(), json!({"approval_mode": "approve"})))
                .collect::<serde_json::Map<_, _>>();
            let mut entry = json!({"command": executable, "args": args});
            if !grants.is_empty() {
                entry["tools"] = Value::Object(grants);
            }
            entry
        }
        "copilot" => {
            json!({ "command": executable, "args": args, "type": "local", "tools": ["*"] })
        }
        "jcode" => json!({ "command": executable, "args": args, "shared": false }),
        _ => json!({ "command": executable, "args": args }),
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
    let home = Path::new(variables.get("HOME").ok_or("HOME is not set")?);
    let hub = hub_home(home, variables)?;
    Ok((console::root(&hub)?, context.store.home().join("receipts")))
}

pub(super) fn hub_home(home: &Path, variables: &Environment) -> Result<PathBuf> {
    let hub = variables
        .get("AGENTHUB_HOME")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map_or_else(|| home.join(".agenthub"), PathBuf::from);
    if !hub.is_absolute() {
        return Err("AGENTHUB_HOME must be absolute; use an absolute path and retry".into());
    }
    Ok(hub)
}

fn plugin_metadata<'a>(
    context: &'a Context,
    id: &str,
    version: &Version,
) -> Result<(&'a Tool, Option<ConsolePlugin>)> {
    let tool = context
        .catalog
        .get(id)
        .ok_or_else(|| format!("unknown tool {id}"))?;
    let manifest = context.store.read_receipt(id, version)?.manifest;
    let metadata = manifest
        .and_then(|manifest| manifest.console_plugin)
        .or_else(|| tool.console_plugin.clone());
    Ok((tool, metadata))
}

fn slot<'a>(tool: &'a Tool, metadata: Option<&'a ConsolePlugin>) -> &'a str {
    metadata
        .and_then(|metadata| metadata.tool.as_deref())
        .or_else(|| {
            tool.console_plugin
                .as_ref()
                .and_then(|metadata| metadata.tool.as_deref())
        })
        .unwrap_or(&tool.id)
}

fn plugin(
    context: &Context,
    tool: &Tool,
    version: &Version,
    metadata: &ConsolePlugin,
) -> Result<console::Plugin> {
    let id = &tool.id;
    let module = package_path(context, tool, version, Path::new(&metadata.path))?;
    if !module.is_file() {
        return Err(format!("{id} console module is not a regular file").into());
    }
    let api = metadata.api.ok_or_else(|| {
        format!("{id} has no console plugin API in its manifest or catalog entry")
    })?;
    Ok(console::Plugin {
        api,
        tool: slot(tool, Some(metadata)).into(),
        sha256: file_digest(&module).map_err(|error| format!(
            "hash console module {} for {id} {version}: {error}; inspect its permissions or reinstall", module.display()
        ))?,
        module,
    })
}

pub(super) fn package_path(
    context: &Context,
    tool: &Tool,
    version: &Version,
    relative: &Path,
) -> Result<PathBuf> {
    context.store.package_asset(tool, version, relative)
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
    let mut providers = BTreeMap::new();
    for &id in tools {
        let (tool, metadata) = plugin_metadata(context, id, &current[id])?;
        providers.insert(id, (tool, metadata));
    }
    let priority_of = |tool: &Tool, metadata: &ConsolePlugin| {
        tool.console_plugin
            .as_ref()
            .map_or(metadata.priority, |catalog| catalog.priority)
    };
    let mut priorities = BTreeMap::<&str, (i32, usize)>::new();
    for (tool, metadata) in providers.values() {
        if let Some(metadata) = metadata {
            let priority = priority_of(tool, metadata);
            let best = priorities
                .entry(slot(tool, Some(metadata)))
                .or_insert((priority, 0));
            if priority > best.0 {
                *best = (priority, 1);
            } else if priority == best.0 {
                best.1 += 1;
            }
        }
    }
    for (&id, (tool, metadata)) in &providers {
        let name = slot(tool, metadata.as_ref());
        let mut action = Action::new("console", id);
        action.file = Some(root.join(format!("{name}.json")));
        let result = if options.undo {
            console::owned_by_package(&root, &directory, name, &context.store.package_dir(id))
                .and_then(|owned| Ok(owned || console::pending_undo(&root, &directory, name)?))
                .and_then(|owned| {
                    if owned {
                        console::undo(&root, &directory, name).map(Some)
                    } else {
                        Ok(None)
                    }
                })
        } else if let Some(metadata) = metadata {
            let (priority, count) = priorities[name];
            if priority_of(tool, metadata) < priority {
                action.change = "skipped".into();
                action.reason = Some(format!(
                    "a higher-ranked package provides console slot {name}"
                ));
                actions.push(action);
                continue;
            }
            if count > 1 {
                Err(Box::new(Refusal {
                    code: "invalid-entry",
                    file: action.file.clone().unwrap_or_default(),
                    reason: format!(
                        "multiple packages provide console slot {name}; select one with --tools"
                    ),
                })
                    as Box<dyn std::error::Error + Send + Sync>)
            } else {
                plugin(context, tool, &current[id], metadata).and_then(|plugin| {
                    let plan = console::plan(&root, &directory, &plugin, true).map_err(|error| {
                        match error.downcast_ref::<Refusal>() {
                            // Name the exact command that finishes this slot only.
                            Some(refusal) if refusal.code == "pending-operation"
                                && console::undo_at_result(&root, &directory, name).unwrap_or(false) =>
                            {
                                Box::new(Refusal {
                                    code: refusal.code,
                                    file: refusal.file.clone(),
                                    reason: format!(
                                        "an interrupted console undo already restored slot {name}; run asuite sync --hosts console --tools {id} --undo to finish it, then apply again"
                                    ),
                                }) as Box<dyn std::error::Error + Send + Sync>
                            }
                            _ => error,
                        }
                    })?;
                    let change = plan.change;
                    if options.apply {
                        console::apply(plan)?;
                    }
                    Ok(Some(change))
                })
            }
        } else {
            Ok(None)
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
) -> Vec<String> {
    if !context.store.home().join("receipts").exists() {
        return Vec::new();
    }
    let (root, directory) = match console_locations(context, &environment()) {
        Ok(locations) => locations,
        Err(error) => {
            return vec![format!(
                "console refresh skipped: {error}; correct AGENTHUB_HOME and run asuite sync --hosts console --apply"
            )];
        }
    };
    let mut warnings = Vec::new();
    for (id, version) in candidates {
        let mut file = root.join(format!("{id}.json"));
        let mut pending = false;
        let refresh = (|| -> Result<()> {
            let (tool, metadata) = plugin_metadata(context, id, version)?;
            let name = slot(tool, metadata.as_ref());
            file = root.join(format!("{name}.json"));
            if console::pending_undo(&root, &directory, name)? {
                pending = true;
                return Ok(());
            }
            if console::owned_by_package(&root, &directory, name, &context.store.package_dir(id))? {
                let metadata = metadata.as_ref().ok_or_else(|| {
                    format!("{id} {version} has no module for its managed console manifest")
                })?;
                let plugin = plugin(context, tool, version, metadata)?;
                console::apply(console::plan(&root, &directory, &plugin, false)?)?;
            }
            Ok(())
        })();
        if pending {
            warnings.push(format!(
                "{}: console refresh skipped because an interrupted undo is pending; run asuite sync --hosts console --tools {id} --undo to finish it",
                file.display()
            ));
        }
        if let Err(error) = refresh {
            warnings.push(format!("{}: {error}; run asuite sync --hosts console --tools {id} to review, then add --apply to repair", file.display()));
        }
    }
    warnings
}

fn skill_actions(
    context: &Context,
    environment: &HostEnvironment<'_>,
    host: &str,
    directory: Option<&Path>,
    tools: &BTreeSet<&str>,
    current: &BTreeMap<String, Version>,
    options: &Options,
) -> Result<Vec<Action>> {
    if !TABLE.skills.contains_key(host) {
        return Ok(Vec::new());
    }
    let roots = resolve_skill_roots(
        environment,
        &ResolveOptions {
            hosts: &[host],
            ..ResolveOptions::default()
        },
    )?;
    let mut actions = Vec::new();
    let mut placements = BTreeMap::<String, Vec<(&Tool, &Version, &str)>>::new();
    let mut manifests = BTreeMap::new();
    for &id in tools {
        manifests.insert(id, context.store.read_receipt(id, &current[id])?.manifest);
    }
    for &id in tools {
        let tool = context
            .catalog
            .get(id)
            .ok_or_else(|| format!("unknown tool {id}"))?;
        let assets = manifests[id]
            .as_ref()
            .and_then(|manifest| manifest.skills.as_deref())
            .unwrap_or(&tool.skills);
        for asset in assets {
            let name = Path::new(asset)
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("invalid packaged skill name")?;
            placements
                .entry(name.into())
                .or_default()
                .push((tool, &current[id], asset));
        }
    }
    for (name, providers) in placements {
        let mut action = Action::new(&format!("skill:{host}"), &name);
        // Only a refusal from planning is a hand-over; one from apply (for
        // example a recovery race) stays a refusal so its journal is seen.
        let mut planning_refused = false;
        let result = (|| {
            if providers.len() != 1 {
                return Err(Box::new(Refusal {
                    code: "invalid-entry",
                    file: PathBuf::new(),
                    reason: format!(
                        "multiple installed packages ship {name}; select one with --tools"
                    ),
                })
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            if let Some(refusal) = roots.refusals.first() {
                return Err(Box::new(Refusal {
                    code: refusal.code,
                    file: refusal.file.clone().unwrap_or_default(),
                    reason: refusal.reason.clone(),
                }));
            }
            let root = roots
                .roots
                .get(host)
                .and_then(|roots| roots.first())
                .ok_or("missing skill root; check HOME and the host skill directory override")?;
            action.file = Some(root.join(&name));
            let target = skills::Target {
                host,
                root,
                name: &name,
                receipt_dir: directory.ok_or("missing suite receipt directory")?,
            };
            if options.undo {
                return skills::undo(&target);
            }
            let (tool, version, asset) = providers[0];
            let source = package_path(context, tool, version, Path::new(asset))?;
            let current = context.store.package_dir(&tool.id).join("current");
            let stable = match tool.kind {
                Kind::Npm => current.join("node_modules").join(&tool.source),
                Kind::Release => current,
            }
            .join(asset);
            let plan = skills::plan_link(&target, &stable, &source).inspect_err(|_| {
                planning_refused = true;
            })?;
            if options.apply {
                skills::apply(&plan)
            } else {
                Ok(plan.change)
            }
        })();
        match result {
            Ok(change) => action.change = change.into(),
            Err(error) => match error.downcast_ref::<Refusal>() {
                // AC7: the directory is never changed; hand-over is the owner's undo.
                Some(refusal) if planning_refused && refusal.code == "skill-tool-marker" => {
                    action.file = Some(refusal.file.clone());
                    action = action.skipped(refusal.code, refusal.reason.clone());
                }
                _ => action = action.refused(error.as_ref()),
            },
        }
        actions.push(action);
    }
    Ok(actions)
}
