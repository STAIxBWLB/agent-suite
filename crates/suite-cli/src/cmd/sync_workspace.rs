//! Named sync of a tool with one workspace, which is the configured one or the
//! host's launch directory.
use super::{Action, Context, OWNER, Options, change_name, host_entry, suite_path_error};
use std::path::PathBuf;
use suite_catalog::{Result, manifest::Mcp};
use suite_hosts::{
    Refusal,
    entry::{Change, apply_entry, inspect_entry, plan_entry, preview_owned, read_entry_receipt},
    paths::{Environment, HostPaths},
    receipt::{Image, Receipt, Target},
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

/// Tools can share a host file, and an interrupted apply resumes only on the
/// file that it left. Finish those before another tool writes to the file: first
/// one that had already written, then one that had not.
pub(super) fn in_order<'a>(
    registrations: &'a [Registration],
    paths: &HostPaths,
    host: &str,
) -> Vec<&'a Registration> {
    let rank = |registration: &&Registration| {
        let receipt = paths.suite_receipts.as_deref().and_then(|directory| {
            read_entry_receipt(paths, host, &registration.mcp.server, directory).ok()?
        });
        match receipt {
            Some(r) if r.pending.is_some() => {
                let written = std::fs::read(&r.target.file)
                    .is_ok_and(|bytes| Image::new(bytes, r.after.mode) == r.after);
                if written { 0 } else { 1 }
            }
            _ => 2,
        }
    };
    let mut ordered: Vec<_> = registrations.iter().collect();
    ordered.sort_by_key(rank);
    ordered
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

    pub(super) fn sync(
        &self,
        paths: &HostPaths,
        host: &str,
        options: &Options,
        variables: &Environment,
    ) -> Action {
        let mut action = match self.reconcile(paths, host, options, variables) {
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
