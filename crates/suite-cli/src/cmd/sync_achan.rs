//! An explicit achan selection can use the host's launch directory. Default
//! sync manages only registrations with a workspace supplied by Suite.
use super::{Action, Context, OWNER, Options, change_name, host_entry, suite_path_error};
use std::path::PathBuf;
use suite_catalog::{Result, manifest::Mcp};
use suite_hosts::{
    entry::{Change, apply_entry, inspect_entry, plan_entry, read_entry_receipt, undo_entry},
    paths::{Environment, HostPaths},
    receipt::Receipt,
};
use suite_supervisor::service::load_achan_workspace;

#[derive(PartialEq)]
enum Previous {
    Absent,
    LaunchDirectory,
    Workspace,
    Foreign,
}

pub(super) struct Registration {
    launcher: PathBuf,
    mcp: Mcp,
    workspace: Option<String>,
}

impl Registration {
    pub(super) fn load(context: &Context, mcp: &Mcp) -> Result<Self> {
        let home = context.store.home();
        Ok(Self {
            launcher: home.join("bin/achan"),
            mcp: mcp.clone(),
            workspace: load_achan_workspace(home)?,
        })
    }

    pub(super) fn sync(
        &self,
        paths: &HostPaths,
        host: &str,
        options: &Options,
        variables: &Environment,
    ) -> Option<Action> {
        let mut action = Action::new(host, "achan");
        action.file = paths
            .paths
            .get(host)
            .and_then(|files| files.first())
            .cloned();
        match self
            .reconcile(paths, host, options, variables)
            .and_then(|change| change.map(change_name).transpose())
        {
            // Only default sync can omit an unselected entry. For a named
            // selection, no change here means an existing entry blocked it.
            Ok(None) if options.tools != "all" => Some(action.skipped(
                "existing-mcp-entry",
                format!(
                    "Suite could not verify ownership of the existing {} MCP entry and left it untouched. Review the entry in the host configuration before retrying.",
                    self.mcp.server
                ),
            )),
            Ok(None) => None,
            Ok(Some(change)) => {
                action.change = change;
                Some(action)
            }
            Err(error) => Some(action.refused(error.as_ref())),
        }
    }

    // Another tool could have used this server name. Check the recorded
    // launcher as well as the owner before changing or retiring an entry.
    fn previous(&self, receipt: Option<&Receipt>) -> Result<Previous> {
        let Some(r) = receipt else {
            return Ok(Previous::Absent);
        };
        if r.owner.as_deref() != Some(OWNER) {
            return Ok(Previous::Foreign);
        }
        let Some(entry) = inspect_entry(&r.target, Some(&r.after))? else {
            return Ok(Previous::Foreign);
        };
        let (program, args) = match entry["command"].as_array().and_then(|a| a.split_first()) {
            Some((program, args)) => (program, args),
            None => (
                &entry["command"],
                entry["args"].as_array().map_or(&[][..], Vec::as_slice),
            ),
        };
        if program.as_str().map(std::path::Path::new) != Some(self.launcher.as_path()) {
            return Ok(Previous::Foreign);
        }
        Ok(match args {
            [mcp] if mcp == "mcp" => Previous::LaunchDirectory,
            [mcp, flag, _] if mcp == "mcp" && flag == "--workspace" => Previous::Workspace,
            _ => Previous::Foreign,
        })
    }

    fn reconcile(
        &self,
        paths: &HostPaths,
        host: &str,
        options: &Options,
        variables: &Environment,
    ) -> Result<Option<Change>> {
        let directory = paths
            .suite_receipts
            .as_deref()
            .ok_or_else(|| suite_path_error(paths))?;
        let server = &self.mcp.server;
        let receipt = read_entry_receipt(paths, host, server, directory)?;
        let previous = self.previous(receipt.as_ref())?;
        if previous == Previous::Foreign {
            return Ok(None);
        }
        if self.workspace.is_none() && options.tools == "all" {
            // Removing the setting retires only our workspace-bound entry.
            // A named placement without the flag must survive default sync.
            if previous != Previous::Workspace {
                return Ok(None);
            }
            if options.apply {
                return Ok(Some(
                    undo_entry(paths, host, server, directory, Some(OWNER))?.change,
                ));
            }
            return Ok(Some(
                plan_entry(paths, host, server, None, Some(OWNER))?.change,
            ));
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
        let plan = plan_entry(paths, host, server, Some(entry), Some(OWNER))?;
        if previous == Previous::Absent && plan.change != Change::Add {
            // Never adopt an existing entry, even if it already matches.
            return Ok(None);
        }
        if options.apply {
            return Ok(Some(apply_entry(&plan, directory, variables)?.change));
        }
        Ok(Some(plan.change))
    }
}
