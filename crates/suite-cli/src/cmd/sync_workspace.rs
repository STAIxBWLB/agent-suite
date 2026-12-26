//! Finish interrupted registrations first, across ordinary and workspace tools.
use super::{
    Action, Context, OWNER, Options, change_name, console_providers, plugin, priority_of,
    suite_path_error,
};
use semver::Version;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::{Path, PathBuf},
};
use suite_catalog::{
    Result,
    catalog::Tool,
    manifest::{ConsolePlugin, Mcp},
};
use suite_hosts::{
    Refusal, console,
    entry::{Change, Preview, apply_entry, inspect_entry, pending_written, read_entry_receipt},
    paths::{Environment, HostPaths},
    receipt::{Receipt, Target},
};
use suite_supervisor::status::{foreign_workspace_entry, host_entry};

#[derive(PartialEq)]
enum Previous {
    Absent,
    Owned,
    Foreign(&'static str),
}

pub(super) struct Registration {
    pub(super) id: String,
    launcher: PathBuf,
    mcp: Mcp,
    launch: Launch,
}

enum Launch {
    Workspace(Option<String>),
    Direct,
    Shim,
}

/// The console reads its plugins and their workspaces when it starts.
pub(super) fn restart_note(mut action: Action) -> Action {
    if action.change != "unchanged" {
        action.reason = Some("Restart the agent-hub console to load this change.".into());
    }
    action
}

/// The workspace tools whose panel this sync will refuse because others can
/// replace it. The sync then writes nothing for them in any host. The console
/// step reports the refusal, and every other failure, itself.
pub(super) fn refused_panels<'a>(
    context: &'a Context,
    tools: &BTreeSet<&'a str>,
    current: &BTreeMap<String, Version>,
    options: &Options,
) -> BTreeSet<&'a str> {
    let Ok((providers, priorities)) = console_providers(context, tools, current, options) else {
        return BTreeSet::new();
    };
    let refused = |id: &str, tool: &Tool, metadata: &ConsolePlugin| {
        let wins = (priority_of(tool, metadata), 1);
        tool.uses_workspace()
            && priorities[tool.console_slot(Some(metadata))] == wins
            && plugin(context, tool, &current[id], metadata).is_err_and(|error| {
                error
                    .downcast_ref::<Refusal>()
                    .is_some_and(|refusal| refusal.code == "console-module-unsafe")
            })
    };
    providers
        .iter()
        .filter_map(|(&id, (tool, metadata))| refused(id, tool, metadata.as_ref()?).then_some(id))
        .collect()
}

/// The file that gives the console the workspace of a plugin. It follows the
/// setting, and an undo removes it. `None` means that there is nothing to do.
pub(super) fn console_file(
    plugins: &Path,
    receipts: &Path,
    id: &str,
    slot: &str,
    setting: Option<&str>,
    options: &Options,
) -> Option<Action> {
    let root = console::workspaces_root(plugins);
    let mut action = Action::new("console", id);
    action.file = Some(root.join(format!("{slot}.json")));
    let result = (|| -> Result<_> {
        // An undo leaves no plugin that needs the directory.
        if !options.undo {
            console::check_console_reads(&root)?;
        }
        let Some(plan) = console::plan_workspace(&root, receipts, slot, setting)? else {
            return Ok(None);
        };
        let change = plan.change;
        if options.apply || options.undo {
            console::apply_unshared(plan)?;
        }
        Ok(Some(change))
    })();
    Some(match result {
        Ok(Some("remove")) if options.undo => {
            action.change = "removed".into();
            restart_note(action)
        }
        Ok(Some(change)) => {
            action.change = change.into();
            restart_note(action)
        }
        Ok(None) => {
            // Nothing is planned: either a file without a receipt, or no file.
            match action.file.as_ref()?.symlink_metadata() {
                Ok(_) => {}
                // The console cannot read a file there either.
                Err(error) if !options.undo && error.kind() != ErrorKind::NotFound => {
                    return Some(action.refused(&error));
                }
                Err(_) => return None,
            }
            let advice = if options.undo {
                String::new()
            } else {
                format!(
                    " Review it; to follow tools.{id}.workspace, delete the file and rerun the named sync."
                )
            };
            action.skipped(
                "existing-console-workspace",
                format!(
                    "Suite preserved the existing {slot} console workspace file because it has no Suite receipt.{advice}"
                ),
            )
        }
        Err(error) => action.refused(error.as_ref()),
    })
}

/// Tools can share a host file, and an interrupted apply resumes only on the
/// file that it left. Finish those before another tool writes to the file: first
/// one that had already written, then one that had not.
pub(super) fn in_order<'a>(
    registrations: &'a [Registration],
    paths: &HostPaths,
    host: &str,
) -> Vec<&'a Registration> {
    let mut ordered: Vec<_> = registrations.iter().collect();
    ordered.sort_by_cached_key(|r| priority(paths, host, &r.mcp.server));
    ordered
}

/// Ordering only. Unsafe paths and receipts are reported by the operation.
pub(super) fn priority(paths: &HostPaths, host: &str, server: &str) -> u8 {
    let interrupted = || {
        let directory = paths.suite_receipts.as_deref()?;
        let receipt = read_entry_receipt(paths, host, server, directory).ok()??;
        let file = paths.paths.get(host)?.first()?;
        pending_written(file, receipt.pending.as_ref()?).ok()?
    };
    match interrupted() {
        Some(true) => 0,
        Some(false) => 1,
        None => 2,
    }
}

impl Registration {
    pub(super) fn ordinary(id: &str, mcp: &Mcp, executable: &Path, shim: Option<&Path>) -> Self {
        let (launcher, launch) = match shim {
            Some(path) => (path.to_owned(), Launch::Shim),
            None => (executable.to_owned(), Launch::Direct),
        };
        Self {
            id: id.into(),
            launcher,
            mcp: mcp.clone(),
            launch,
        }
    }

    pub(super) fn new(context: &Context, id: &str, mcp: &Mcp, workspace: Option<String>) -> Self {
        Self {
            id: id.into(),
            launcher: context.store.home().join("bin").join(id),
            mcp: mcp.clone(),
            launch: Launch::Workspace(workspace),
        }
    }

    pub(super) fn sync(
        &self,
        paths: &HostPaths,
        host: &str,
        options: &Options,
        variables: &Environment,
        preview: &mut Preview,
    ) -> Action {
        let mut action = match self.reconcile(paths, host, options, variables, preview) {
            Ok(action) => action,
            Err(error) => Action::new(host, &self.id).refused(error.as_ref()),
        };
        if action.file.is_none() {
            action.file = paths
                .paths
                .get(host)
                .and_then(|files| files.first())
                .cloned();
        }
        action
    }

    // Another tool could have used this server name. Check the recorded
    // launcher as well as the owner before changing an entry.
    fn previous(&self, receipt: Option<&Receipt>) -> Result<Previous> {
        let Some(r) = receipt else {
            return Ok(Previous::Absent);
        };
        if r.owner.as_deref() != Some(OWNER) {
            return Ok(Previous::Foreign("the receipt belongs to another owner"));
        }
        let Some(entry) = inspect_entry(&r.target, Some(&r.after))? else {
            return Ok(Previous::Foreign("the receipt lacks an installed entry"));
        };
        Ok(foreign_workspace_entry(&self.launcher, &self.id, &entry)
            .map_or(Previous::Owned, Previous::Foreign))
    }

    fn reconcile(
        &self,
        paths: &HostPaths,
        host: &str,
        options: &Options,
        variables: &Environment,
        preview: &mut Preview,
    ) -> Result<Action> {
        let directory = paths
            .suite_receipts
            .as_deref()
            .ok_or_else(|| suite_path_error(paths))?;
        let server = &self.mcp.server;
        let workspace = matches!(self.launch, Launch::Workspace(_));
        let previous = if workspace {
            let receipt = read_entry_receipt(paths, host, server, directory)?;
            self.previous(receipt.as_ref())?
        } else {
            Previous::Absent
        };
        let blocked = |reason: &str| {
            Action::new(host, &self.id).skipped(
                "existing-mcp-entry",
                format!(
                    "Suite preserved the existing {server} MCP entry because {reason}. Review the entry in the host configuration before retrying."
                ),
            )
        };
        if let Previous::Foreign(reason) = previous {
            return Ok(blocked(reason));
        }
        let args = match &self.launch {
            Launch::Workspace(Some(dir)) => vec!["mcp", "--workspace", dir.as_str()],
            Launch::Shim => vec!["mcp-shim", self.id.as_str()],
            _ => vec!["mcp"],
        };
        let entry = host_entry(
            host,
            &self.launcher,
            &args,
            &self.mcp,
            options.workspace.as_deref(),
        );
        let plan = match preview.plan(paths, host, server, Some(entry), Some(OWNER)) {
            Ok(plan) => plan,
            // An inline table cannot be edited, but it can hold an entry that
            // Suite would leave alone anyway.
            Err(error)
                if workspace
                    && previous == Previous::Absent
                    && error
                        .downcast_ref::<Refusal>()
                        .is_some_and(|refusal| refusal.code == "invalid-configuration") =>
            {
                let file = paths.paths.get(host).and_then(|files| files.first());
                let existing = file.is_some_and(|file| {
                    let target = Target {
                        host: host.into(),
                        file: file.clone(),
                        name: server.clone(),
                    };
                    matches!(inspect_entry(&target, None), Ok(Some(_)))
                });
                if existing {
                    return Ok(blocked("there is no Suite receipt"));
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if workspace && previous == Previous::Absent && plan.change != Change::Add {
            // Never adopt an existing entry, even if it already matches.
            return Ok(blocked("there is no Suite receipt"));
        }
        let mut action = Action::new(host, &self.id);
        action.change = change_name(if options.apply {
            apply_entry(&plan, directory, variables)?.change
        } else {
            preview.accept(plan, directory)?
        })?;
        Ok(action)
    }
}
