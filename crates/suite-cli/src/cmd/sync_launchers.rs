use super::{Action, Context, Options};
use std::{
    collections::BTreeSet,
    env, fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use suite_catalog::{Result, activate};
use suite_hosts::{launcher, receipt::Image};
use suite_shim::launch::{self, BINARY, INSTALLED, LauncherReceipt, TOOLS};
use tempfile::Builder;

pub(super) fn actions(
    context: &Context,
    options: &Options,
    selected: &BTreeSet<&str>,
) -> Result<Vec<Action>> {
    let home = context.store.home();
    let home = suite_path(home)?;
    let user_bin = suite_path(&context.user_bin)?;
    let shim = home.join("bin").join(INSTALLED);
    let mut actions = Vec::new();
    for &kind in selected {
        let mut action = Action::new("launchers", kind);
        if !TOOLS.contains(&kind) {
            actions.push(action.refused(&io::Error::other("unsupported governor launcher")));
            continue;
        }
        let file = user_bin.join(kind);
        action.file = Some(file.clone());
        match change(context, options, &home, &file, &shim, kind) {
            Ok(change) => action.change = change.into(),
            Err(error) => action = action.refused(error.as_ref()),
        }
        actions.push(action);
    }
    Ok(actions)
}

/// Resolve ancestor aliases, such as the macOS temporary root, while leaving the
/// final path untrusted so the host filesystem helpers can refuse symlinks.
fn suite_path(path: &Path) -> Result<PathBuf> {
    let mut parent = path.parent().ok_or("launcher directory has no parent")?;
    let mut suffix = PathBuf::from(path.file_name().ok_or("invalid launcher directory")?);
    loop {
        match parent.canonicalize() {
            Ok(parent) => return Ok(parent.join(suffix)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                suffix = PathBuf::from(parent.file_name().ok_or("invalid launcher parent")?)
                    .join(suffix);
                parent = parent.parent().ok_or("invalid launcher parent")?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn change(
    context: &Context,
    options: &Options,
    home: &Path,
    file: &Path,
    shim: &Path,
    kind: &str,
) -> Result<&'static str> {
    let route = launch::receipt_path(home, kind);
    let before = launcher::read_receipt(&route)?;
    let previous = before
        .decode()?
        .map(|bytes| {
            LauncherReceipt::parse(&bytes)
                .filter(|receipt| receipt.link == file && before.mode & 0o077 == 0)
                .ok_or("invalid governor launcher receipt; inspect the receipt before retrying")
        })
        .transpose()?;
    if options.undo && previous.is_none() {
        return Ok("unchanged");
    }
    let linked = launcher::linked(file, shim)?;
    if options.undo {
        launcher::undo(file, shim)?;
        launcher::write_receipt(&route, &before, &Image::absent())?;
        return Ok(if linked { "restored" } else { "unchanged" });
    }
    if linked && previous.is_none() {
        return Err("launcher link has no asuite receipt; inspect it before retrying".into());
    }
    let receipt = if let Some(previous) = previous {
        previous
    } else {
        let original = match original(file, shim, kind)? {
            Some(original) => original,
            None if options.tools == "all" => return Ok("skipped"),
            None => return Err("agent executable not found on PATH".into()),
        };
        LauncherReceipt {
            version: 1,
            original,
            link: file.to_owned(),
        }
    };
    let bin = shim.parent().ok_or("shim has no parent")?;
    launcher::check_directory(bin)?;
    let source = shim_source(&context.executable, shim)?;
    if options.apply {
        activate::provision_launcher(bin, &context.executable)?;
        provision_shim(&source, shim)?;
        // The private receipt doubles as the route. Publish it first so an
        // interrupted install is resumable and cannot leave an active orphan.
        let after = Image::new(serde_json::to_vec(&receipt)?, 0o600);
        launcher::write_receipt(&route, &before, &after)?;
        launcher::install(file, shim)?;
    }
    Ok(if linked { "unchanged" } else { "add" })
}

fn original(file: &Path, shim: &Path, kind: &str) -> Result<Option<PathBuf>> {
    let path = env::var_os("PATH").ok_or("PATH is not set")?;
    let destination = file.parent().ok_or("launcher has no parent")?;
    let cwd = env::current_dir()?;
    let mut after_slot = false;
    for directory in env::split_paths(&path) {
        let directory = cwd.join(directory);
        if suite_path(&directory).is_ok_and(|entry| entry == destination)
            || directory
                .canonicalize()
                .is_ok_and(|entry| entry == destination)
        {
            after_slot = true;
            continue;
        }
        let candidate = directory.join(kind);
        if launch::is_executable(&candidate)
            && candidate.canonicalize().is_ok_and(|entry| {
                entry != shim && entry.file_name().is_some_and(|name| name != INSTALLED)
            })
        {
            if !after_slot {
                return Err("put the asuite user bin before the original agent on PATH".into());
            }
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

fn shim_source(executable: &Path, shim: &Path) -> Result<PathBuf> {
    if fs::symlink_metadata(shim)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    {
        return Ok(shim.to_owned());
    }
    let sibling = executable.with_file_name(BINARY);
    if launch::is_executable(&sibling) {
        return Ok(sibling);
    }
    Err("asuite-govern-launcher is missing beside asuite; build both binaries from source".into())
}

fn provision_shim(source: &Path, shim: &Path) -> Result<()> {
    if source == shim {
        return Ok(());
    }
    let directory = shim.parent().ok_or("shim has no parent")?;
    let temporary = Builder::new()
        .prefix(".govern-launcher-")
        .tempfile_in(directory)?;
    fs::copy(source, temporary.path())?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    temporary.as_file().sync_all()?;
    temporary.persist_noclobber(shim)?;
    Ok(())
}
