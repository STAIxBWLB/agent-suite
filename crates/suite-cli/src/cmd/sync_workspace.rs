//! Named sync of a tool with one workspace, which is the configured one or the
//! host's launch directory.
use super::{Action, Context, OWNER, Options, change_name, host_entry, suite_path_error};
use std::path::PathBuf;
use suite_catalog::{Result, manifest::Mcp};
use suite_hosts::{
    entry::{Change, apply_entry, inspect_entry, plan_entry, read_entry_receipt},
    paths::{Environment, HostPaths},
    receipt::Receipt,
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
        let workspace = load_workspace(home, id).map_err(|error| {
            // The settings loader has already formatted the TOML error. Only
            // the lines after the caret are safe to show with the location.
            let message = error.to_string();
            let Some((location, detail)) = message.split_once('\n') else {
                return error;
            };
            let mut lines = detail.lines();
            if !lines.any(|line| {
                line.trim_start()
                    .strip_prefix('|')
                    .is_some_and(|marker| marker.trim_start().starts_with('^'))
            }) {
                return format!("{location}. Correct the file and retry.").into();
            }
            let cause = lines.collect::<Vec<_>>().join("\n").replace("\n;", ";");
            format!("{location}: {cause}").into()
        })?;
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
        if program.as_str().map(std::path::Path::new) != Some(self.launcher.as_path()) {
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
        let plan = plan_entry(paths, host, server, Some(entry), Some(OWNER))?;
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
