use super::{Context, mcp_shim, print_report, report, write_json};
use clap::Args;
use semver::Version;
use serde::Serialize;
use staix_cli_output::Role;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use suite_catalog::{Result, activate, catalog::Tool, manifest::ConsolePlugin, store::file_digest};
use suite_hosts::{
    Refusal, console,
    entry::{Preview, shell_quote, undo_entry},
    hosts::{Scope, TABLE},
    paths::{
        Environment, HostEnvironment, ResolveOptions, resolve_host_paths, resolve_skill_roots,
    },
    skills,
};
use suite_supervisor::{service::load_workspace, status::mcp_binary};

#[path = "sync_hooks.rs"]
mod hooks;
#[path = "sync_launchers.rs"]
mod launchers;
#[path = "sync_undo.rs"]
mod undo;
#[path = "sync_workspace.rs"]
mod workspace;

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
    /// Also list unchanged entries in human output.
    #[arg(long)]
    verbose: bool,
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

pub(super) fn run(context: &Context, mut options: Options) -> Result<()> {
    let variables = environment();
    let home = canonical_home(&variables)?;
    let environment = HostEnvironment {
        home: &home,
        variables: &variables,
    };
    options.workspace = options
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
    let workspace = &options.workspace;
    let explicit_hosts = options.hosts != "all";
    let mut hosts = select(
        &options.hosts,
        TABLE
            .hosts
            .keys()
            .map(String::as_str)
            .chain(["console"])
            .filter(|id| *id != "agy" || workspace.is_some()),
    )?;
    if options.undo && !explicit_hosts && context.store.home().join("govern/launchers").exists() {
        hosts.insert("launchers");
    }
    if options.undo && !explicit_hosts && hooks::receipt_directory(context.store.home()).exists() {
        hosts.insert("hooks");
    }
    if let Some(host) = hosts.iter().find(|host| {
        !matches!(**host, "console" | "launchers" | "hooks") && !TABLE.hosts.contains_key(**host)
    }) {
        return Err(format!(
            "unsupported host {host}; choose a supported host with --hosts or use --hosts all"
        )
        .into());
    }
    if hosts.contains("agy") && workspace.is_none() {
        return Err("agy uses a project config; pass --workspace <dir>".into());
    }
    if hosts.contains("launchers") && (options.apply || options.undo) {
        launchers::check_state_paths(context)?;
    }
    if hosts.contains("hooks") && (options.apply || options.undo) {
        hooks::check_state_paths(context)?;
    }
    let store_lock = if (options.apply || options.undo)
        && (context.store.home().exists()
            || (options.apply && (hosts.contains("launchers") || hosts.contains("hooks"))))
    {
        Some(context.store.lock()?)
    } else {
        None
    };
    let current = activate::current_versions(&context.store)?;
    let mut tools = select(
        &options.tools,
        current
            .keys()
            .map(String::as_str)
            .filter(|id| context.catalog.get(id).is_some()),
    )?;
    let launcher_tools = hosts.contains("launchers").then(|| {
        if options.tools == "all" {
            suite_shim::launch::TOOLS.into_iter().collect()
        } else {
            tools
                .iter()
                .copied()
                .filter(|id| hosts.len() == 1 || suite_shim::launch::TOOLS.contains(id))
                .collect()
        }
    });
    if hosts
        .iter()
        .all(|host| matches!(*host, "hooks" | "launchers"))
    {
        tools.clear();
    } else if hosts.contains("launchers") {
        tools.retain(|id| !suite_shim::launch::TOOLS.contains(id));
    }
    let mut alean_block = false;
    let mut registrations = Vec::new();
    let mut placements = BTreeMap::new();
    let mut undo_servers = BTreeMap::new();
    let mut workspaces = BTreeMap::new();
    for &id in &tools {
        let tool = context.catalog.get(id).ok_or_else(|| {
            format!("unknown tool {id}; use an ID from the suite catalog or pass --tools all")
        })?;
        let version = current
            .get(id)
            .ok_or_else(|| format!("{id} has no active version; run asuite install {id}"))?;
        if options.undo
            && let Some(server) = tool.mcp_undo_server.as_deref()
        {
            undo_servers.insert(id, server);
        }
        let named_workspace = !options.undo && options.tools != "all" && tool.uses_workspace();
        // Check the setting of every named tool, also for a release without a
        // server, before the first host write.
        let workspace = if named_workspace {
            let setting = load_workspace(context.store.home(), id)?;
            workspaces.insert(id, setting.clone());
            setting
        } else {
            None
        };
        let manifest = context.store.read_receipt(id, version)?.manifest;
        if id == "alean" {
            alean_block = manifest
                .as_ref()
                .is_some_and(|m| m.instruction_block.is_some());
        }
        if let Some(mcp) = tool.mcp_for(manifest.as_ref()) {
            if !options.undo && tool.uses_workspace() {
                if named_workspace {
                    registrations.push(workspace::Registration::new(context, id, mcp, workspace));
                }
                continue;
            }
            if !options.undo && options.tools == "all" && !(tool.include_in_all && tool.mcp_in_all)
            {
                continue;
            }
            let binary = mcp_binary(tool, mcp).ok_or("tool has no launcher")?;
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
    let capture = if options.apply
        && hosts
            .iter()
            .any(|host| !matches!(*host, "console" | "launchers" | "hooks"))
    {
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
    if !options.undo {
        for (&id, (executable, mcp, use_shim)) in &placements {
            registrations.push(workspace::Registration::ordinary(
                id,
                mcp,
                executable,
                use_shim.then_some(shim.as_path()),
            ));
        }
    }
    // Known before the first host write, like an invalid workspace.
    let visits_console = hosts.contains("console")
        && (explicit_hosts
            || hub_home(&home, &variables)
                .is_ok_and(|hub| matches!(missing(&hub.join("console")), Ok(false))));
    let refused_panels = if visits_console && !options.undo {
        workspace::refused_panels(context, &tools, &current, &options)
    } else {
        BTreeSet::new()
    };
    let skill_tools = &tools - &refused_panels;
    let mut preview = Preview::default();
    let mut owned: Option<OwnedReceipts> = None;
    for host in hosts {
        if host == "hooks" {
            actions.push(hooks::action(context, &options, &environment)?);
            continue;
        }
        if host == "launchers" {
            if let Some(tools) = &launcher_tools {
                match launchers::actions(context, &options, tools) {
                    Ok(results) => actions.extend(results),
                    Err(error) => actions.push(Action::new(host, "*").refused(error.as_ref())),
                }
            }
            continue;
        }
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
                            if options.undo {
                                format!("{} does not exist; nothing to undo", root.display())
                            } else {
                                format!(
                                    "{} does not exist; name console in --hosts to create it",
                                    root.display()
                                )
                            },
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
            match console_actions(context, &variables, &tools, &current, &workspaces, &options) {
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
        let directory = paths.suite_receipts.as_deref();
        // Only an all-tools undo reports unattributed receipts.
        let walk = options.undo && options.tools == "all";
        // Every undo reads the receipts to decide whether a rootless host is
        // still visited; only an all-tools undo reports unrelated failures.
        if options.undo
            && owned.is_none()
            && let Some(dir) = directory
        {
            // A failed scan refuses any undo: it decides which hosts are skipped.
            let scan = scan_owned_receipts(dir).unwrap_or_else(|error| {
                actions.push(Action::new("receipts", "*").refused(error.as_ref()));
                OwnedReceipts::default()
            });
            if walk {
                for (file, error) in &scan.unattributed {
                    let mut action = Action::new("receipts", "*").refused(error.as_ref());
                    action.file = Some(file.clone());
                    actions.push(action);
                }
            }
            owned = Some(scan);
        }
        // An undo still visits a host whose root is gone while an owned
        // receipt targets it (claude keeps ~/.claude.json outside ~/.claude);
        // a named --tools undo counts only the selected tools' receipts.
        // Only a receipt for an existing file outside the missing root counts:
        // one inside it would make the undo recreate the root.
        let root = paths
            .roots
            .get(host)
            .and_then(|roots| roots.current.first());
        // Only the host's resolved current or legacy files count, so a
        // receipt left from another profile never makes the undo visit.
        let host_files: Vec<&PathBuf> = paths
            .paths
            .get(host)
            .into_iter()
            .chain(paths.legacy_paths.get(host))
            .flatten()
            .collect();
        let reachable = |file: &Path| {
            host_files.iter().any(|known| known.as_path() == file)
                && root.is_none_or(|root| !file.starts_with(root))
                && file.exists()
        };
        let mut entries = if options.undo {
            let declared = placements
                .iter()
                .map(|(&id, (_, mcp, _))| (id, mcp.server.as_str()))
                .chain(undo_servers.iter().map(|(&id, &server)| (id, server)));
            undo::entries(
                declared,
                (!walk).then_some(&tools),
                owned.as_ref().filter(|_| directory.is_some()),
                host,
                &host_files,
                context,
            )
        } else {
            Vec::new()
        };
        let selected = |name: &str| walk || entries.iter().any(|(_, server)| server == name);
        // An undo refuses an invalid receipt of a selected tool (every tool
        // for --tools all) once, before the host may be skipped. Only
        // receipts for this profile's files count: another profile's corrupt
        // receipt (an earlier CODEX_HOME) never blocks the current one.
        let mut reported_invalid = BTreeSet::new();
        if options.undo
            && let Some(scan) = owned.as_ref()
        {
            for (name, target_file, file, error) in scan.invalid.get(host).into_iter().flatten() {
                if selected(name) && host_files.contains(&target_file) {
                    let mut action = Action::new(host, name).refused(error.as_ref());
                    action.file = Some(file.clone());
                    actions.push(action);
                    reported_invalid.insert(name.clone());
                }
            }
        }
        let root_state = root.map(|path| missing(path));
        let root_missing = matches!(root_state, Some(Ok(true)));
        if host == "claude" && alean_block && !options.undo && matches!(root_state, Some(Ok(false)))
        {
            actions.push(Action::new("block:claude", "alean").skipped(
                "plugin-block-unverified",
                "Skipping the alean instruction block because the Claude plugin may already supply it at session start.".into(),
            ));
        }
        let owned_here = owned.as_ref().is_some_and(|scan| {
            scan.receipts.iter().any(|receipt| {
                receipt.target.host == host
                    && reachable(&receipt.target.file)
                    && selected(&receipt.target.name)
            })
        });
        let undo_visits = options.undo && owned_here;
        let may_skip = !explicit_hosts && !undo_visits;
        if may_skip && let (Some(root), Some(state)) = (root, root_state) {
            match state {
                Ok(false) => {}
                Ok(true) => {
                    // An undo never creates a root. It names the explicit
                    // step only for a host whose skill root lies outside it
                    // (agy's user scope, an OPENCODE_CONFIG_DIR elsewhere).
                    let reason = if options.undo {
                        let skills_outside = resolve_skill_roots(
                            &environment,
                            &ResolveOptions {
                                hosts: &[host],
                                ..ResolveOptions::default()
                            },
                        )
                        .ok()
                        .and_then(|roots| {
                            roots
                                .roots
                                .get(host)
                                .and_then(|roots| roots.first())
                                .cloned()
                        })
                        .is_some_and(|skills| !skills.starts_with(root));
                        let mut reason = format!(
                            "config root {} does not exist and no owned MCP entry of {host} is outside it",
                            root.display()
                        );
                        if skills_outside {
                            let workspace = workspace
                                .as_ref()
                                .filter(|_| host == "agy")
                                .map(|dir| {
                                    format!(
                                        " --workspace {}",
                                        shell_quote(&dir.display().to_string())
                                    )
                                })
                                .unwrap_or_default();
                            reason.push_str(&format!(
                                "; skills outside it are undone with asuite sync --hosts {host}{workspace} --undo"
                            ));
                        }
                        reason
                    } else {
                        format!(
                            "config root {} does not exist; name {host} in --hosts to create it",
                            root.display()
                        )
                    };
                    let mut action = Action::new(host, "*").skipped("host-not-installed", reason);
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
        let first_file = paths
            .paths
            .get(host)
            .and_then(|files| files.first())
            .cloned();
        if options.undo {
            if walk && directory.is_none() {
                actions.push(Action::new(host, "*").refused(suite_path_error(&paths).as_ref()));
            }
            entries.sort_by_cached_key(|(_, server)| workspace::priority(&paths, host, server));
            for (label, server) in entries {
                // Already refused once for its invalid receipt.
                if reported_invalid.contains(&server) {
                    continue;
                }
                let mut action = Action::new(host, &label);
                action.file = first_file.clone();
                // Never undo against a file under a missing root: the config
                // lock would recreate it.
                if root_missing
                    && let (Some(root), Some(file)) = (root, first_file.as_ref())
                    && file.starts_with(root)
                {
                    actions.push(action.skipped(
                        "host-not-installed",
                        format!("config root {} does not exist", root.display()),
                    ));
                    continue;
                }
                let result = directory
                    .ok_or_else(|| suite_path_error(&paths))
                    .and_then(|dir| undo_entry(&paths, host, &server, dir, Some(OWNER)))
                    .and_then(|result| {
                        action.code = result.code;
                        if let Some(reason) = result.reason {
                            action.reason = Some(reason);
                            return Ok("skipped".into());
                        }
                        change_name(result.change)
                    });
                match result {
                    Ok(change) => action.change = change,
                    Err(error) => action = action.refused(error.as_ref()),
                }
                actions.push(action);
            }
        }
        for registration in workspace::in_order(&registrations, &paths, host) {
            if refused_panels.contains(registration.id.as_str()) {
                let mut action = Action::new(host, &registration.id).skipped(
                    "console-module-unsafe",
                    "left alone, because the console panel of the tool is refused".into(),
                );
                action.file = first_file.clone();
                actions.push(action);
                continue;
            }
            actions.push(registration.sync(&paths, host, &options, &variables, &mut preview));
        }
        // An undo leaves skill roots under a missing config root alone (the
        // undo would recreate them) and reports one skipped line. Roots
        // elsewhere (agy's user-scope skills, an OPENCODE_CONFIG_DIR) are
        // undone when the host is visited: named in --hosts, or reached by an
        // owned receipt; a default undo skips a rootless host before this.
        if let Some(missing) = root.filter(|_| options.undo && root_missing)
            && let Some(skills) = resolve_skill_roots(
                &environment,
                &ResolveOptions {
                    hosts: &[host],
                    ..ResolveOptions::default()
                },
            )
            .ok()
            .and_then(|roots| {
                roots
                    .roots
                    .get(host)
                    .and_then(|roots| roots.first())
                    .cloned()
            })
            .filter(|skills| skills.starts_with(missing))
        {
            let mut action = Action::new(&format!("skill:{host}"), "*").skipped(
                "host-not-installed",
                format!(
                    "skill root {} is under the missing config root {}; nothing to undo",
                    skills.display(),
                    missing.display()
                ),
            );
            action.file = Some(skills);
            actions.push(action);
            continue;
        }
        match skill_actions(
            context,
            &environment,
            host,
            directory,
            &skill_tools,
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
    let mode = if options.undo {
        Mode::Undo
    } else if options.apply {
        Mode::Apply
    } else {
        Mode::Preview
    };
    print_actions(&actions, mode, options.verbose, options.json, Some(&home))?;
    let refused = actions
        .iter()
        .filter(|action| action.change == "refused")
        .count();
    if mode != Mode::Preview && refused > 0 {
        let targets = if refused == 1 { "target" } else { "targets" };
        let written = actions
            .iter()
            .any(|action| !matches!(action.change.as_str(), "refused" | "skipped" | "unchanged"));
        let others = if written {
            "the other changes were written"
        } else {
            "no other changes were written"
        };
        return Err(format!(
            "{refused} sync {targets} refused the requested action; {others}. Resolve each refusal listed above, then rerun the same asuite sync command"
        )
        .into());
    }
    Ok(())
}

fn change_name(change: suite_hosts::entry::Change) -> Result<String> {
    Ok(serde_json::to_value(change)?
        .as_str()
        .ok_or("change is not a string")?
        .to_owned())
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

type Error = Box<dyn std::error::Error + Send + Sync>;

/// The MCP entry receipts `asuite` owns, read once per run.
#[derive(Default)]
struct OwnedReceipts {
    /// Owned entry receipts that read_receipt accepted.
    receipts: Vec<suite_hosts::receipt::Receipt>,
    /// Invalid receipts whose target names a host, by that host.
    invalid: BTreeMap<String, Vec<(String, PathBuf, PathBuf, Error)>>,
    /// Receipts without a readable target, reported once outside any host.
    unattributed: Vec<(PathBuf, Error)>,
}

impl OwnedReceipts {
    /// Owned entries for `host` in one of its config `files`, so undo
    /// reaches entries of deactivated tools and renamed servers, each with
    /// the tool its recorded launcher names, when it names one.
    fn entries<'a>(
        &'a self,
        host: &str,
        files: &[&PathBuf],
        context: &Context,
    ) -> Vec<(&'a str, Option<String>)> {
        self.receipts
            .iter()
            .filter(|receipt| receipt.target.host == host && files.contains(&&receipt.target.file))
            .map(|receipt| {
                (
                    receipt.target.name.as_str(),
                    recorded_tool(receipt, context),
                )
            })
            .collect()
    }

    /// How many owned receipts in the same file were applied before this
    /// server's, following the before -> after image chain.
    fn depth(&self, host: &str, server: &str) -> usize {
        // A server can have receipts in a current and a legacy file; take
        // the deepest chain so the order does not depend on read_dir.
        self.receipts
            .iter()
            .filter(|receipt| receipt.target.host == host && receipt.target.name == server)
            .map(|start| {
                let mut depth = 0;
                let mut seen = BTreeSet::from([server.to_owned()]);
                let mut current = Some(start);
                while let Some(receipt) = current {
                    current = self.receipts.iter().find(|earlier| {
                        earlier.target.host == host
                            && earlier.target.file == receipt.target.file
                            && !seen.contains(&earlier.target.name)
                            && earlier.after == receipt.before
                    });
                    if let Some(earlier) = current {
                        seen.insert(earlier.target.name.clone());
                        depth += 1;
                    }
                }
                depth
            })
            .max()
            .unwrap_or(0)
    }
}

/// The tool whose launcher an owned entry's after image runs: the shim's
/// `mcp-shim <tool>` argument, or a stable launcher binary of a catalog tool.
fn recorded_tool(receipt: &suite_hosts::receipt::Receipt, context: &Context) -> Option<String> {
    use suite_hosts::entry::{Launcher, recorded_launcher};
    let binary = match recorded_launcher(receipt)? {
        Launcher::Shim(id) => return Some(id),
        Launcher::Binary(name) => name,
    };
    context
        .catalog
        .tools
        .iter()
        .find(|tool| tool.binaries.contains(&binary))
        .map(|tool| tool.id.clone())
}

fn invalid_receipt(path: &Path, error: impl std::fmt::Display) -> Error {
    Box::new(Refusal {
        code: "invalid-receipt",
        file: path.to_owned(),
        reason: format!("suite receipt cannot be read for undo: {error}"),
    })
}

fn scan_owned_receipts(directory: &Path) -> Result<OwnedReceipts> {
    let unreadable = |error: std::io::Error| -> Error {
        format!(
            "read suite receipts {}: {error}; check its permissions and retry",
            directory.display()
        )
        .into()
    };
    let mut scan = OwnedReceipts::default();
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(scan),
        Err(error) => return Err(unreadable(error)),
    };
    for entry in entries {
        let path = entry.map_err(unreadable)?.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !file_name.starts_with("entry-") || !file_name.ends_with(".json") {
            continue;
        }
        let target = std::fs::symlink_metadata(&path)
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
                serde_json::from_slice::<suite_hosts::receipt::Target>(&bytes)
                    .map_err(|error| error.to_string())
            });
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                scan.unattributed
                    .push((path.clone(), invalid_receipt(&path, error)));
                continue;
            }
        };
        if target.host == "console" {
            continue;
        }
        match suite_hosts::receipt::read_receipt(&path, &target) {
            Ok((_, Some(receipt))) if receipt.owner.as_deref() == Some(OWNER) => {
                scan.receipts.push(receipt);
            }
            Ok(_) => {}
            Err(error) => scan.invalid.entry(target.host.clone()).or_default().push((
                target.name.clone(),
                target.file.clone(),
                path.clone(),
                invalid_receipt(&path, error),
            )),
        }
    }
    Ok(scan)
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Preview,
    Apply,
    Undo,
}

/// The change named in the tense of the mode: future for a preview, past
/// once written.
fn tense(mode: Mode, change: &str) -> String {
    let past = match change {
        "add" => "added",
        "replace" => "replaced",
        "remove" | "removed" => "removed",
        "restored" => "restored",
        other => return other.into(),
    };
    match mode {
        Mode::Preview if matches!(change, "add" | "replace" | "remove") => format!("will {change}"),
        _ => past.into(),
    }
}

/// `path` with the home directory shown as `~`.
fn tilde(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// The file a host header names: the config file, or for console rows
/// (each a different manifest) their plugins directory.
fn config_label(action: &Action, home: Option<&Path>) -> Option<String> {
    let file = action.file.as_deref()?;
    if action.target == "console" {
        file.parent()
            .map(|directory| format!("{}/", tilde(directory, home)))
    } else {
        Some(tilde(file, home))
    }
}

fn host_of(target: &str) -> &str {
    target
        .strip_prefix("skill:")
        .or_else(|| target.strip_prefix("block:"))
        .unwrap_or(target)
}

/// Sort MCP entries, skills, instruction blocks and console manifests within each host.
fn kind_of(target: &str) -> (u8, &'static str) {
    if target.starts_with("skill:") {
        (1, "skill")
    } else if target.starts_with("block:") {
        (2, "block")
    } else if target == "console" {
        (3, "console")
    } else {
        (0, "mcp")
    }
}

fn print_actions(
    actions: &[Action],
    mode: Mode,
    verbose: bool,
    json: bool,
    home: Option<&Path>,
) -> Result<()> {
    if json {
        return write_json(&actions);
    }
    let (mut report, color) = report();
    let mut hosts: Vec<&str> = Vec::new();
    for action in actions {
        let host = host_of(&action.target);
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    for host in hosts {
        let mut rows: Vec<&Action> = actions
            .iter()
            .filter(|action| host_of(&action.target) == host)
            .collect();
        rows.sort_by_key(|action| kind_of(&action.target).0);
        let unchanged = rows
            .iter()
            .filter(|action| action.change == "unchanged")
            .count();
        let shown: Vec<&&Action> = rows
            .iter()
            .filter(|action| {
                !matches!(action.change.as_str(), "refused" | "skipped")
                    && (verbose || action.change != "unchanged")
            })
            .collect();
        let config = rows
            .iter()
            .find(|action| kind_of(&action.target).0 != 1)
            .and_then(|action| config_label(action, home));
        let mut detail = Vec::new();
        if let Some(config) = &config {
            detail.push(config.clone());
        }
        if unchanged > 0 {
            detail.push(format!("{unchanged} unchanged"));
        }
        if shown.is_empty() {
            // Nothing to list: one line for the host.
            let mut line = vec![host.to_owned()];
            line.extend(detail);
            report.line(&line.join("  "))?;
            continue;
        }
        report.section(host, Some(&detail.join(", ")));
        let mut notes = BTreeSet::new();
        for action in shown {
            let (_, kind) = kind_of(&action.target);
            let mut text = format!("{kind} {} {}", action.tool, tense(mode, &action.change));
            // A console change with a note is one of two files.
            let note = action.reason.as_deref().filter(|_| kind == "console");
            if (kind == "skill" || note.is_some())
                && let Some(file) = &action.file
            {
                text.push_str(&format!(" {}", tilde(file, home)));
            }
            let role = if action.change == "unchanged" {
                Role::Hint
            } else {
                Role::Value
            };
            report.note(&text, Some(role));
            notes.extend(note);
        }
        for note in notes {
            report.note(note, Some(Role::Hint));
        }
    }

    // One block per refusal or skip code (or per reason when there is no
    // code), with the shared text once and each target's own path.
    let mut blocks: Vec<(&str, &str, Vec<&Action>)> = Vec::new();
    for action in actions {
        if !matches!(action.change.as_str(), "refused" | "skipped") {
            continue;
        }
        let key = action
            .code
            .unwrap_or_else(|| action.reason.as_deref().unwrap_or(""));
        match blocks
            .iter_mut()
            .find(|block| block.0 == action.change && block.1 == key)
        {
            Some(block) => block.2.push(action),
            None => blocks.push((&action.change, key, vec![action])),
        }
    }
    for (change, key, members) in &blocks {
        let coded = members[0].code.is_some();
        let label = if coded {
            format!("{change} {key}")
        } else {
            (*change).to_owned()
        };
        report.section(&label, Some(&members.len().to_string()));
        struct ReasonRows<'a> {
            text: &'a str,
            members: Vec<(&'a Action, Option<&'a str>)>,
        }

        let mut groups: Vec<ReasonRows<'_>> = Vec::new();
        for action in members {
            let reason = action.reason.as_deref().unwrap_or("");
            let (path, rest) = match reason.split_once(": ") {
                Some((path, rest)) if path.starts_with('/') => (Some(path), rest),
                _ => (None, reason),
            };
            match groups.iter_mut().find(|group| group.text == rest) {
                Some(group) => group.members.push((action, path)),
                None => groups.push(ReasonRows {
                    text: rest,
                    members: vec![(action, path)],
                }),
            }
        }
        for group in groups {
            if !group.text.is_empty() {
                // Text naming a command stays copyable as printed.
                let reason = match home {
                    Some(home) if !group.text.contains("asuite ") => {
                        group.text.replace(&format!("{}/", home.display()), "~/")
                    }
                    _ => group.text.to_owned(),
                };
                report.note(&reason, Some(Role::Hint));
            }
            for (action, path) in group.members {
                let path = action
                    .file
                    .as_deref()
                    .or_else(|| path.map(Path::new))
                    .map(|file| tilde(file, home));
                let mut line = format!("{} {}", action.target, action.tool);
                if let Some(path) = path {
                    line.push_str(&format!("  {path}"));
                }
                report.note(&line, Some(Role::Value));
            }
        }
    }

    let count = |change: &[&str]| {
        actions
            .iter()
            .filter(|action| change.contains(&action.change.as_str()))
            .count()
    };
    let (added, replaced, removed, restored) = (
        count(&["add"]),
        count(&["replace"]),
        count(&["remove", "removed"]),
        count(&["restored"]),
    );
    let (refused, skipped) = (count(&["refused"]), count(&["skipped"]));
    let mut changes = Vec::new();
    for (number, future, past) in [
        (added, "to add", "added"),
        (replaced, "to replace", "replaced"),
        (removed, "to remove", "removed"),
        (restored, "to restore", "restored"),
    ] {
        if number > 0 {
            let word = if mode == Mode::Preview { future } else { past };
            changes.push(format!("{number} {word}"));
        }
    }
    if changes.is_empty() {
        changes.push("no changes".into());
    }
    let mut problems = Vec::new();
    if refused > 0 {
        problems.push(format!("{refused} refused"));
    }
    if skipped > 0 {
        problems.push(format!("{skipped} skipped"));
    }
    let mut summary = format!(
        "{}: {}",
        match mode {
            Mode::Preview => "Preview",
            Mode::Apply => "Applied",
            Mode::Undo => "Undone",
        },
        changes.join(", ")
    );
    if !problems.is_empty() {
        summary.push_str(&format!("; {}", problems.join(", ")));
    }
    summary.push('.');
    if mode == Mode::Preview && added + replaced + removed + restored > 0 {
        summary.push_str(" Rerun with --apply to write.");
    }
    report.section("Summary", None);
    report.note(&summary, Some(Role::Value));
    print_report(&report, color)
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
    let metadata = tool.plugin_for(manifest.as_ref()).cloned();
    Ok((tool, metadata))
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
    // Default sync still registers ordinary tools. Status diagnoses all panels.
    if tool.uses_workspace()
        && let Some((file, repair)) =
            suite_supervisor::status::refused_panel(&context.store, tool, version, metadata)?
    {
        return Err(Box::new(Refusal {
            code: "console-module-unsafe",
            file,
            reason: format!(
                "the console cannot load the {id} panel while others own or can write to this path. Run {repair}"
            ),
        }));
    }
    let api = metadata.api.ok_or_else(|| {
        format!("{id} has no console plugin API in its manifest or catalog entry")
    })?;
    Ok(console::Plugin {
        api,
        tool: tool.console_slot(Some(metadata)).into(),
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

/// Only Suite registers the plugin of a workspace tool. Other tools' setups
/// also write their slots, and share a lock file with Suite.
fn apply_console(tool: &Tool, plan: console::Plan) -> Result<()> {
    if tool.uses_workspace() {
        console::apply_unshared(plan)
    } else {
        console::apply(plan)
    }
}

type Providers<'a> = BTreeMap<&'a str, (&'a Tool, Option<ConsolePlugin>)>;
type Priorities = BTreeMap<String, (i32, usize)>;

fn priority_of(tool: &Tool, metadata: &ConsolePlugin) -> i32 {
    tool.console_plugin
        .as_ref()
        .map_or(metadata.priority, |catalog| catalog.priority)
}

/// The packages this sync considers for the console, and for each slot the best
/// priority with the number of packages that have it.
fn console_providers<'a>(
    context: &'a Context,
    tools: &BTreeSet<&'a str>,
    current: &BTreeMap<String, Version>,
    options: &Options,
) -> Result<(Providers<'a>, Priorities)> {
    let mut providers = Providers::new();
    for &id in tools {
        let (tool, metadata) = plugin_metadata(context, id, &current[id])?;
        // Default sync leaves the entries of a workspace tool alone.
        if !options.undo && options.tools == "all" && tool.uses_workspace() {
            continue;
        }
        providers.insert(id, (tool, metadata));
    }
    let mut priorities = Priorities::new();
    for (tool, metadata) in providers.values() {
        if let Some(metadata) = metadata {
            let priority = priority_of(tool, metadata);
            let best = priorities
                .entry(tool.console_slot(Some(metadata)).into())
                .or_insert((priority, 0));
            if priority > best.0 {
                *best = (priority, 1);
            } else if priority == best.0 {
                best.1 += 1;
            }
        }
    }
    Ok((providers, priorities))
}

fn console_actions(
    context: &Context,
    variables: &Environment,
    tools: &BTreeSet<&str>,
    current: &BTreeMap<String, Version>,
    workspaces: &BTreeMap<&str, Option<String>>,
    options: &Options,
) -> Result<Vec<Action>> {
    let (root, directory) = console_locations(context, variables)?;
    let workspace_file = |id: &str, name: &str| {
        let setting = workspaces.get(id).and_then(Option::as_deref);
        workspace::console_file(&root, &directory, id, name, setting, options)
    };
    let mut actions = Vec::new();
    let (providers, priorities) = console_providers(context, tools, current, options)?;
    for (&id, (tool, metadata)) in &providers {
        let name = tool.console_slot(metadata.as_ref());
        // Written before the registration and removed after it, so that no
        // registered plugin gets a workspace that is about to change. Only the
        // package that gets the slot writes it, once it can be registered.
        if !options.undo
            && tool.uses_workspace()
            && metadata
                .as_ref()
                .filter(|metadata| priorities[name] == (priority_of(tool, metadata), 1))
                .and_then(|metadata| plugin(context, tool, &current[id], metadata).ok())
                .is_some_and(|plugin| console::plan(&root, &directory, &plugin, true).is_ok())
            && let Some(action) = workspace_file(id, name)
        {
            let refused = action.change == "refused";
            actions.push(action);
            if refused {
                continue;
            }
        }
        let mut action = Action::new("console", id);
        action.file = Some(root.join(format!("{name}.json")));
        let mut removed = None;
        let result = if options.undo {
            console::owned_by_package(&root, &directory, name, &context.store.package_dir(id))
                .and_then(|owned| Ok(owned || console::pending_undo(&root, &directory, name)?))
                .and_then(|owned| {
                    if owned && tool.uses_workspace() {
                        console::undo_unshared(&root, &directory, name, || {
                            removed = Some(workspace_file(id, name));
                            !matches!(&removed, Some(Some(file)) if file.change == "refused")
                        })
                        .map(Some)
                    } else if owned {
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
                    if id == "arev" && name == "arev" {
                        let home = Path::new(variables.get("HOME").ok_or("HOME is not set")?);
                        console::check_arev_takeover(&hub_home(home, variables)?)?;
                    }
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
                        apply_console(tool, plan)?;
                    }
                    Ok(Some(change))
                })
            }
        } else {
            Ok(None)
        };
        let refused = result.is_err();
        match result {
            Ok(None) => {}
            Ok(Some(change)) => {
                action.change = change.into();
                if tool.uses_workspace() {
                    action = workspace::restart_note(action);
                }
                actions.push(action);
            }
            Err(error) => actions.push(action.refused(error.as_ref())),
        }
        if let Some(removed) = removed {
            actions.extend(removed);
        } else if options.undo && !refused && tool.uses_workspace() && id != "achan" {
            // Without a registration, the file can still be there on its own.
            // achan has no console plugin, so no such file is its own.
            actions.extend(workspace_file(id, name));
        }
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
        let mut conflict = None;
        let mut unprovided = false;
        let refresh = (|| -> Result<()> {
            let (tool, metadata) = plugin_metadata(context, id, version)?;
            let name = tool.console_slot(metadata.as_ref());
            file = root.join(format!("{name}.json"));
            // A foreign edit during the undo makes --undo refuse: name the
            // receipt and its before image instead.
            if let Some(receipt) = console::pending_undo_conflict(&root, &directory, name)? {
                conflict = Some(receipt);
                return Ok(());
            }
            if console::pending_undo(&root, &directory, name)? {
                pending = true;
                return Ok(());
            }
            if console::owned_by_package(&root, &directory, name, &context.store.package_dir(id))? {
                let Some(metadata) = metadata.as_ref() else {
                    unprovided = true;
                    return Ok(());
                };
                let plugin = plugin(context, tool, version, metadata)?;
                apply_console(tool, console::plan(&root, &directory, &plugin, false)?)?;
            }
            Ok(())
        })();
        if let Some(receipt) = &conflict {
            warnings.push(format!(
                "{}: console refresh skipped because the manifest changed during an interrupted undo; keep a copy if the edit matters, {}, then run asuite sync --hosts console --tools {id} --undo",
                file.display(),
                console::restore_before_step(receipt)
            ));
        }
        if pending {
            warnings.push(format!(
                "{}: console refresh skipped because an interrupted undo is pending; run asuite sync --hosts console --tools {id} --undo to finish it",
                file.display()
            ));
        }
        if unprovided {
            warnings.push(format!(
                "{}: {id} {version} has no console plugin, so the console still loads the one of another version; run asuite sync --hosts console --tools {id} --undo to remove it, then restart the console",
                file.display()
            ));
        }
        if let Err(error) = refresh {
            let code = error.downcast_ref::<Refusal>().map(|refusal| refusal.code);
            warnings.push(if code == Some("console-module-unsafe") {
                // An apply would refuse too.
                format!("{}: {error}", file.display())
            } else if code == Some("pending-operation") {
                // An apply would refuse too; the reason names the recovery,
                // whose final rerun is an explicit console apply.
                let explicit = format!("then run asuite sync --hosts console --tools {id} --apply");
                // The refusal's own reason, without Display's generic hint,
                // so the warning ends with exactly one step.
                let reason = error
                    .downcast_ref::<Refusal>()
                    .map_or_else(|| error.to_string(), |refusal| refusal.reason.clone());
                let reason = if reason.contains("then rerun the command") {
                    reason.replacen("then rerun the command", &explicit, 1)
                } else {
                    format!("{reason}; {explicit}")
                };
                format!("{}: {reason}", file.display())
            } else {
                format!("{}: {error}; run asuite sync --hosts console --tools {id} to review, then add --apply to repair", file.display())
            });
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
        if !options.undo
            && ((options.tools == "all" && !tool.include_in_all)
                || tool.skill_hosts_skip.iter().any(|skip| skip == host))
        {
            continue;
        }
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
    // A skill root that is (or sits under) a symlink belongs to another
    // manager: skip its rows instead of refusing them as unsafe-path on
    // every run. Every other refusal stays a refusal.
    let candidate = match roots.refusals.first() {
        Some(refusal) if refusal.code == "unsafe-path" => refusal.file.as_deref(),
        Some(_) => None,
        // The root resolves, but linking under it would be refused later.
        None => roots
            .roots
            .get(host)
            .and_then(|roots| roots.first())
            .map(PathBuf::as_path),
    };
    let linked = candidate.and_then(|file| linked_skill_root(file, environment.home));
    for (name, providers) in placements {
        let mut action = Action::new(&format!("skill:{host}"), &name);
        if let Some((link, target)) = &linked {
            action.file = Some(link.clone());
            actions.push(action.skipped(
                "skill-root-linked",
                format!(
                    "{}: skill root links to {}, which another manager owns; sync does not write through the link and leaves it alone",
                    link.display(),
                    target.display()
                ),
            ));
            continue;
        }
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
            let asset = Path::new(asset);
            let source = package_path(context, tool, version, asset)?;
            let stable = context.store.current_asset_path(tool, asset);
            let instructions = tool.skill_handover.as_ref().map(|template| {
                let owner_command = template.replace("<host>", host);
                let mut sync_command = format!("asuite sync --tools {} --apply", tool.id);
                if host == "agy"
                    && let Some(workspace) = &options.workspace
                {
                    sync_command.push_str(" --workspace ");
                    sync_command.push_str(&shell_quote(&workspace.display().to_string()));
                }
                format!("run `{owner_command}`, then `{sync_command}`")
            });
            let handover = instructions.as_deref().map(|text| (tool.id.as_str(), text));
            let plan = skills::plan_link_with_handover(&target, &stable, &source, handover)
                .inspect_err(|_| planning_refused = true)?;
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

/// The first symlink at `file` or among its ancestors below `home`, with
/// the link's target. Reads link metadata only and never follows the link.
fn linked_skill_root(file: &Path, home: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut path = file;
    while path != home && path.starts_with(home) {
        if std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Some((path.to_path_buf(), std::fs::read_link(path).ok()?));
        }
        path = path.parent()?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

    #[test]
    fn shell_quote_wraps_paths_outside_the_safe_set() {
        assert_eq!(shell_quote("/tmp/work-1/a_b.c"), "/tmp/work-1/a_b.c");
        assert_eq!(shell_quote("/tmp/my work"), "'/tmp/my work'");
        assert_eq!(shell_quote("/tmp/it's"), r"'/tmp/it'\''s'");
    }

    #[test]
    fn instruction_blocks_belong_to_their_host() {
        assert_eq!(super::host_of("block:claude"), "claude");
        assert_eq!(super::kind_of("block:claude").1, "block");
    }

    #[test]
    fn host_header_names_the_console_plugin_directory() {
        use super::{Action, config_label};
        use std::path::Path;
        let home = Path::new("/home/user");
        let mut console = Action::new("console", "vmem");
        console.file = Some(home.join(".agenthub/console/plugins/ahub.json"));
        assert_eq!(
            config_label(&console, Some(home)).as_deref(),
            Some("~/.agenthub/console/plugins/")
        );
        let mut claude = Action::new("claude", "amem");
        claude.file = Some(home.join(".claude.json"));
        assert_eq!(
            config_label(&claude, Some(home)).as_deref(),
            Some("~/.claude.json")
        );
    }
}
