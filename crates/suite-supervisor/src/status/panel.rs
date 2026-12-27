use super::shell_quote;
use crate::Result;
use semver::Version;
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use suite_catalog::{
    catalog::Tool,
    manifest::ConsolePlugin,
    process::invoking_uid,
    store::{Store, first_loose_path},
};
use suite_hosts::console;

/// Shared by the workspace registration gate and diagnostics for all panels.
/// Only the two real, user-owned store directories are safe to chmod.
pub fn refused_panel(
    store: &Store,
    tool: &Tool,
    version: &Version,
    plugin: &ConsolePlugin,
) -> Result<Option<(PathBuf, String)>> {
    let id = &tool.id;
    for path in [store.home().join("pkgs"), store.package_dir(id)] {
        let info = fs::symlink_metadata(&path)?;
        if !info.is_dir() || info.uid() != invoking_uid() {
            return Ok(Some(inspect(path)));
        }
        if info.mode() & 0o022 != 0 {
            let repair = format!("chmod go-w {}", shell_quote(&path));
            return Ok(Some((path, repair)));
        }
    }
    let root = store.version_dir(id, version);
    if let Some(part) = first_loose_path(&root)? {
        return Ok(Some((part, format!("asuite repair {id}"))));
    }
    let module = store.package_asset(tool, version, Path::new(&plugin.path))?;
    Ok(console::refused_module_path(&module)?.map(inspect))
}

fn inspect(part: PathBuf) -> (PathBuf, String) {
    let command = format!("ls -ld -- {}", shell_quote(&part));
    (part, command)
}
