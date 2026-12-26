//! Named sync of a tool with one workspace, which is the configured one or the
//! host's launch directory.
use super::{Action, Context, OWNER, Options, change_name, host_entry, suite_path_error};
use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};
use suite_catalog::{Result, manifest::Mcp};
use suite_hosts::{
    Refusal, console,
    entry::{
        Change, Plan, apply_entry, inspect_entry, pending_written, plan_entry, preview_owned,
        read_entry_receipt,
    },
    paths::{Environment, HostPaths},
    receipt::{Receipt, Target},
};
use suite_supervisor::status::foreign_workspace_entry;

#[derive(PartialEq)]
enum Previous {
    Absent,
    Owned,
    Foreign(&'static str),
}

pub(super) struct Registration {
    id: String,
    launcher: PathBuf,
    mcp: Mcp,
    workspace: Option<String>,
}

/// The console reads its plugins and their workspaces when it starts.
pub(super) fn restart_note(mut action: Action) -> Action {
    if action.change != "unchanged" {
        action.reason = Some("Restart the agent-hub console to load this change.".into());
    }
    action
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
    let rank = |registration: &&Registration| match registration.interrupted(paths, host) {
        Some(true) => 0,
        Some(false) => 1,
        None => 2,
    };
    let mut ordered: Vec<_> = registrations.iter().collect();
    ordered.sort_by_key(rank);
    ordered
}

/// Refuse a write to a file that another tool needs as it is to finish an
/// interrupted operation.
pub(super) fn refuse_held(plan: &Plan, held: Option<&str>) -> Result<()> {
    match held {
        Some(id) if plan.change != Change::Unchanged => Err(Box::new(Refusal {
            code: "pending-operation",
            file: plan.target.file.clone(),
            reason: format!(
                "an interrupted sync of {id} is pending for this file and a write would break its resume; settle it first, then rerun this command"
            ),
        })),
        _ => Ok(()),
    }
}

impl Registration {
    pub(super) fn new(context: &Context, id: &str, mcp: &Mcp, workspace: Option<String>) -> Self {
        Self {
            id: id.into(),
            launcher: context.store.home().join("bin").join(id),
            mcp: mcp.clone(),
            workspace,
        }
    }

    /// Whether an interrupted operation that can still finish has written the
    /// file. A receipt or file that cannot be read safely gives `None`, because
    /// the sync of the entry refuses it.
    fn interrupted(&self, paths: &HostPaths, host: &str) -> Option<bool> {
        let directory = paths.suite_receipts.as_deref()?;
        let receipt = read_entry_receipt(paths, host, &self.mcp.server, directory).ok()??;
        let file = paths.paths.get(host)?.first()?;
        pending_written(file, receipt.pending.as_ref()?).ok()?
    }

    /// `held` names the tool whose interrupted operation this file waits for,
    /// and is set when this sync leaves one behind.
    pub(super) fn sync(
        &self,
        paths: &HostPaths,
        host: &str,
        options: &Options,
        variables: &Environment,
        held: &mut Option<String>,
    ) -> Action {
        let mut action = match self.reconcile(paths, host, options, variables, held.as_deref()) {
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
        if held.is_none()
            && matches!(action.change.as_str(), "refused" | "skipped")
            && self.interrupted(paths, host).is_some()
        {
            *held = Some(self.id.clone());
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
        held: Option<&str>,
    ) -> Result<Action> {
        let directory = paths
            .suite_receipts
            .as_deref()
            .ok_or_else(|| suite_path_error(paths))?;
        let server = &self.mcp.server;
        let receipt = read_entry_receipt(paths, host, server, directory)?;
        let previous = self.previous(receipt.as_ref())?;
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
        let mut args = vec!["mcp"];
        if let Some(dir) = self.workspace.as_deref() {
            args.extend(["--workspace", dir]);
        }
        let entry = host_entry(
            host,
            &self.launcher,
            &args,
            &self.mcp,
            options.workspace.as_deref(),
        );
        let plan = match plan_entry(paths, host, server, Some(entry), Some(OWNER)) {
            Ok(plan) => plan,
            // An inline table cannot be edited, but it can hold an entry that
            // Suite would leave alone anyway.
            Err(error)
                if previous == Previous::Absent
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
        if previous == Previous::Absent && plan.change != Change::Add {
            // Never adopt an existing entry, even if it already matches.
            return Ok(blocked("there is no Suite receipt"));
        }
        refuse_held(&plan, held)?;
        let mut action = Action::new(host, &self.id);
        action.change = change_name(if options.apply {
            apply_entry(&plan, directory, variables)?.change
        } else {
            preview_owned(&plan, directory)?;
            plan.change
        })?;
        Ok(action)
    }
}
