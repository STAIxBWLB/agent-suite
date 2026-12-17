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
    Foreign(&'static str),
}

pub(super) struct Registration {
    launcher: PathBuf,
    mcp: Mcp,
    workspace: Option<String>,
}

impl Registration {
    pub(super) fn load(context: &Context, mcp: &Mcp, actions: &mut Vec<Action>) -> Option<Self> {
        let home = context.store.home();
        // An unreadable or invalid setting must never retire an existing entry.
        let Ok(workspace) = load_achan_workspace(home) else {
            let mut action = Action::new("config", "achan").skipped(
                "achan-workspace-invalid",
                "Suite could not load tools.achan.workspace. Check that config.toml is readable and the setting is an absolute path to an existing directory, then rerun asuite sync.".into(),
            );
            action.file = Some(home.join("config.toml"));
            actions.push(action);
            return None;
        };
        Some(Self {
            launcher: home.join("bin/achan"),
            mcp: mcp.clone(),
            workspace,
        })
    }

    pub(super) fn sync(
        &self,
        paths: &HostPaths,
        host: &str,
        options: &Options,
        variables: &Environment,
    ) -> Option<Action> {
        let mut action = match self.reconcile(paths, host, options, variables) {
            Ok(action) => action?,
            Err(error) => Action::new(host, "achan").refused(error.as_ref()),
        };
        if action.file.is_none() {
            action.file = paths
                .paths
                .get(host)
                .and_then(|files| files.first())
                .cloned();
        }
        Some(action)
    }

    // Another tool could have used this server name. Check the recorded
    // launcher as well as the owner before changing or retiring an entry.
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
        let (program, args) = match entry["command"].as_array().and_then(|a| a.split_first()) {
            Some((program, args)) => (program, args),
            None => (
                &entry["command"],
                entry["args"].as_array().map_or(&[][..], Vec::as_slice),
            ),
        };
        if program.as_str().map(std::path::Path::new) != Some(self.launcher.as_path()) {
            return Ok(Previous::Foreign("the recorded launcher differs"));
        }
        Ok(match args {
            [mcp] if mcp == "mcp" => Previous::LaunchDirectory,
            [mcp, flag, _] if mcp == "mcp" && flag == "--workspace" => Previous::Workspace,
            _ => Previous::Foreign("the recorded launcher arguments differ"),
        })
    }

    fn reconcile(
        &self,
        paths: &HostPaths,
        host: &str,
        options: &Options,
        variables: &Environment,
    ) -> Result<Option<Action>> {
        let directory = paths
            .suite_receipts
            .as_deref()
            .ok_or_else(|| suite_path_error(paths))?;
        let server = &self.mcp.server;
        let receipt = read_entry_receipt(paths, host, server, directory)?;
        let previous = self.previous(receipt.as_ref())?;
        let register = self.workspace.is_some() || options.tools != "all";
        let blocked = |reason: &str| {
            register.then(|| Action::new(host, "achan").skipped(
                "existing-mcp-entry",
                format!(
                    "Suite preserved the existing {server} MCP entry because {reason}. Review the entry in the host configuration before retrying."
                ),
            ))
        };
        if let Previous::Foreign(reason) = previous {
            return Ok(blocked(reason));
        }
        let changed = |change| -> Result<Option<Action>> {
            let mut action = Action::new(host, "achan");
            action.change = change_name(change)?;
            Ok(Some(action))
        };
        if !register {
            // Removing the setting retires only our workspace-bound entry.
            // A named placement without the flag must survive default sync.
            if previous != Previous::Workspace {
                return Ok(None);
            }
            return changed(if options.apply {
                undo_entry(paths, host, server, directory, Some(OWNER))?.change
            } else {
                plan_entry(paths, host, server, None, Some(OWNER))?.change
            });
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
            return Ok(blocked("there is no Suite receipt"));
        }
        changed(if options.apply {
            apply_entry(&plan, directory, variables)?.change
        } else {
            plan.change
        })
    }
}
