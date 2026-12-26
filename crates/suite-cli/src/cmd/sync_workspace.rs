//! Named sync of a tool with one workspace, which is the configured one or the
//! host's launch directory.
use super::{Action, Context, OWNER, Options, change_name, host_entry, suite_path_error};
use std::path::{Path, PathBuf};
use suite_catalog::{Result, manifest::Mcp};
use suite_hosts::{
    Refusal,
    entry::{Change, apply_entry, inspect_entry, plan_entry, read_entry_receipt},
    paths::{Environment, HostPaths},
    receipt::{Receipt, Target},
};
use suite_supervisor::service::load_workspace;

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

impl Registration {
    pub(super) fn load(context: &Context, id: &str, mcp: &Mcp) -> Result<Self> {
        let home = context.store.home();
        let workspace = load_workspace(home, id)?;
        Ok(Self {
            id: id.into(),
            launcher: home.join("bin").join(id),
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
        let (program, args) = match entry["command"].as_array().and_then(|a| a.split_first()) {
            Some((program, args)) => (program, args),
            None => (
                &entry["command"],
                entry["args"].as_array().map_or(&[][..], Vec::as_slice),
            ),
        };
        let program = program.as_str().map(Path::new);
        // Suite 0.1.45 registered ajob through its shim, which cannot start it now.
        if program == Some(&*self.launcher.with_file_name("asuite"))
            && matches!(args, [shim, id] if shim == "mcp-shim" && id == self.id.as_str())
        {
            return Ok(Previous::Owned);
        }
        if program != Some(&*self.launcher) {
            return Ok(Previous::Foreign("the recorded launcher differs"));
        }
        Ok(match args {
            [mcp] if mcp == "mcp" => Previous::Owned,
            [mcp, flag, _] if mcp == "mcp" && flag == "--workspace" => Previous::Owned,
            _ => Previous::Foreign("the recorded launcher arguments differ"),
        })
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
            plan.change
        })?;
        Ok(action)
    }
}
