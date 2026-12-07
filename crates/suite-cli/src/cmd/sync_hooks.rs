use super::{Action, Context, Options, shell_quote};
use std::path::{Path, PathBuf};
use suite_catalog::{Result, activate};
use suite_hosts::{hooks, launcher, paths::HostEnvironment};

pub(super) fn receipt_directory(suite: &Path) -> PathBuf {
    suite.join("govern/hooks-receipts")
}

pub(super) fn check_state_paths(context: &Context) -> Result<()> {
    let suite = context.store.home();
    let policy = suite_govern::Policy::load(suite)
        .map_err(|error| format!("{error}. Check govern/policy.toml before retrying"))?;
    policy.check_state_path(suite).map_err(|error| {
        format!("{error}. Set AGENT_SUITE_HOME to a directory outside the account homes").into()
    })
}

pub(super) fn action(
    context: &Context,
    options: &Options,
    environment: &HostEnvironment<'_>,
) -> Result<Action> {
    let mut action = Action::new("hooks", "claude");
    if options.tools != "all" && !options.tools.split(',').any(|tool| tool.trim() == "claude") {
        return Ok(action.skipped(
            "tool-not-selected",
            "Select claude to manage its hooks".into(),
        ));
    }
    let root = environment
        .variables
        .get("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| environment.home.join(".claude"), PathBuf::from);
    let file = root.join("settings.json");
    action.file = Some(file.clone());
    match change(context, options, &file) {
        Ok(change) => action.change = change.into(),
        Err(error) => action = action.refused(error.as_ref()),
    }
    Ok(action)
}

fn change(context: &Context, options: &Options, file: &Path) -> Result<&'static str> {
    let suite = context.store.home();
    let receipts = receipt_directory(suite);
    if options.undo {
        return hooks::undo(file, &receipts);
    }
    let home = suite.to_str().ok_or("suite home is not UTF-8")?;
    let bin = suite.join("bin");
    let launcher = bin.join("asuite");
    let launcher = launcher
        .to_str()
        .ok_or("suite launcher path is not UTF-8")?;
    let command = format!(
        "AGENT_SUITE_HOME={} {} govern hook",
        shell_quote(home),
        shell_quote(launcher)
    );
    let plan = hooks::plan(
        file,
        &receipts,
        &format!("{command} post-tool-use"),
        &format!("{command} user-prompt-submit"),
    )?;
    let change = plan.change;
    launcher::check_directory(&bin)?;
    activate::preflight_launcher(&bin, &context.executable)?;
    if options.apply {
        activate::provision_launcher(&bin, &context.executable)?;
        hooks::apply(plan)?;
    }
    Ok(change)
}
