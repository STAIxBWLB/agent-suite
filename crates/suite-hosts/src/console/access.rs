//! The ownership and modes that the console requires of what it loads.
use crate::{Result, fs_safe, refuse};
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// The part of a module's path that makes the console refuse the module, because
/// others own it or can write to it, and the command to run on that part.
// ponytail: the console also checks the rest of the package; Suite installs that
// without write permission for others. Walk the package if one is edited later.
pub fn refused_module_path(module: &Path) -> Result<Option<(PathBuf, &'static str)>> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let user = unsafe { libc::getuid() };
    for path in module.canonicalize()?.ancestors() {
        let metadata = path.metadata()?;
        let sticky = metadata.is_dir() && metadata.mode() & 0o1000 != 0;
        if ![user, 0].contains(&metadata.uid()) {
            return Ok(Some((path.into(), "ls -ld")));
        }
        if metadata.mode() & 0o022 != 0 && !sticky {
            return Ok(Some((path.into(), "chmod go-w")));
        }
    }
    Ok(None)
}

/// The console ignores the workspaces in a directory that others can write to
/// or own, and reports it for every plugin. A missing one is created private.
pub fn check_console_reads(root: &Path) -> Result<()> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let user = unsafe { libc::getuid() };
    match fs_safe::check_path(root, true)? {
        Some(directory) if directory.uid() != user || directory.mode() & 0o022 != 0 => Err(refuse(
            "unsafe-path",
            root,
            "the console ignores a workspace directory that others own or can write to; make it yours with mode 0700, then rerun the command",
        )),
        _ => Ok(()),
    }
}
