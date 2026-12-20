//! The short alias `ast` that asuite activation owns beside its binaries.

use crate::{
    Result,
    activate::{LAUNCHER, link_matches},
    catalog::{Catalog, Tool},
};
use std::{
    fs, io,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::Path,
};
use tempfile::Builder;

/// Short name `asuite` owns beside its catalog binaries, unless a catalog tool
/// lists it.
pub const ASUITE_ALIAS: &str = "ast";
const HEADER: &[u8] = b"#!/bin/sh\n# asuite alias, written by asuite activation\n";

/// The alias to manage while activating `tool`: only for asuite, when no
/// catalog tool lists the name and the Suite bin is not the PATH directory.
pub(crate) fn managed(
    catalog: &Catalog,
    tool: &Tool,
    bin: &Path,
    user_bin: &Path,
) -> Option<&'static str> {
    let owned = catalog
        .tools
        .iter()
        .flat_map(|tool| &tool.binaries)
        .any(|name| name == ASUITE_ALIAS);
    // The script runs bin/asuite, so the entry must still serve that name.
    let serves = tool.binaries.iter().any(|name| name == "asuite");
    (tool.id == "asuite" && serves && !owned && !same_dir(bin, user_bin)).then_some(ASUITE_ALIAS)
}

/// Whether two directories are the same one, as when the Suite home is
/// `~/.local` and its `bin` is the PATH directory.
pub fn same_dir(left: &Path, right: &Path) -> bool {
    matches!(
        (left.canonicalize(), right.canonicalize()),
        (Ok(left), Ok(right)) if left == right
    )
}

/// Whether `path` is an alias script written by [`provision`].
pub fn is_script(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
        && read_start(path, HEADER.len()).is_some_and(|start| start == HEADER)
}

/// Write `bin/ast` as a script that runs `bin/asuite`. The launcher then sees
/// the name `asuite`, so a launcher copied by a release without the alias
/// still serves it. Returns false, touching nothing, when `bin/ast` is another
/// file or link, or cannot be read.
pub(crate) fn provision(bin: &Path) -> Result<bool> {
    let path = bin.join(ASUITE_ALIAS);
    let target = bin.canonicalize()?.join("asuite");
    let mut script = HEADER.to_vec();
    script.extend_from_slice(b"exec '");
    for &byte in target.as_os_str().as_bytes() {
        if byte == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(byte);
        }
    }
    script.extend_from_slice(b"' \"$@\"\n");
    let mut absent = false;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => match read_start(&path, script.len() + 1) {
            Some(current)
                if current == script && metadata.permissions().mode() & 0o111 == 0o111 =>
            {
                return Ok(true);
            }
            Some(current) if current.starts_with(HEADER) => {}
            _ => return Ok(false),
        },
        // A launcher link left by a catalog tool that no longer lists the name.
        Ok(metadata)
            if metadata.file_type().is_symlink() && link_matches(&path, Path::new(LAUNCHER)) => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => absent = true,
        Err(error) => return Err(error.into()),
    }
    let temporary = Builder::new().prefix(".alias-").tempfile_in(bin)?;
    fs::write(temporary.path(), &script)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    temporary.as_file().sync_all()?;
    if !absent {
        temporary.persist(path)?;
    } else if let Err(error) = temporary.persist_noclobber(&path) {
        // Another writer created bin/ast since the check: keep theirs.
        return match error.error.kind() {
            io::ErrorKind::AlreadyExists => Ok(false),
            _ => Err(error.error.into()),
        };
    }
    Ok(true)
}

/// Refuse, before anything changes, a `bin/ast` that a catalog owner could not
/// take over: anything but an alias script or a launcher link. Returns whether
/// it is the alias script, to restore if the handoff fails.
pub(crate) fn check_handoff(stable: &Path) -> Result<bool> {
    match fs::symlink_metadata(stable) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        _ if is_script(stable) => Ok(true),
        _ if link_matches(stable, Path::new(LAUNCHER)) => Ok(false),
        _ => Err(format!("foreign suite launcher {}", stable.display()).into()),
    }
}

/// Remove an alias script written by [`provision`] so a catalog tool can link
/// the name. Anything else is left for the launcher link check to judge.
pub(crate) fn release(stable: &Path) -> Result<()> {
    if is_script(stable) {
        fs::remove_file(stable)?;
    }
    Ok(())
}

/// The first `limit` bytes of a regular file, or `None` when it cannot be read.
fn read_start(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut start = Vec::new();
    fs::File::open(path)
        .and_then(|file| io::Read::read_to_end(&mut io::Read::take(file, limit as u64), &mut start))
        .ok()?;
    Some(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_foreign_or_unreadable_alias_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path();
        let alias = bin.join(ASUITE_ALIAS);
        assert!(provision(bin).unwrap());
        let script = fs::read(&alias).unwrap();
        assert!(provision(bin).unwrap());
        assert_eq!(fs::read(&alias).unwrap(), script);
        fs::set_permissions(&alias, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(provision(bin).unwrap());
        assert_eq!(
            fs::metadata(&alias).unwrap().permissions().mode() & 0o777,
            0o755
        );

        fs::write(&alias, "foreign").unwrap();
        assert!(!provision(bin).unwrap());
        fs::set_permissions(&alias, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(!provision(bin).unwrap());
        release(&alias).unwrap();
        fs::set_permissions(&alias, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(fs::read_to_string(&alias).unwrap(), "foreign");

        fs::remove_file(&alias).unwrap();
        symlink("elsewhere", &alias).unwrap();
        assert!(!provision(bin).unwrap());
        fs::remove_file(&alias).unwrap();
        symlink(LAUNCHER, &alias).unwrap();
        assert!(provision(bin).unwrap());
        assert_eq!(fs::read(&alias).unwrap(), script);
        release(&alias).unwrap();
        assert!(fs::symlink_metadata(&alias).is_err());
    }

    #[test]
    fn a_shared_bin_or_catalog_owner_turns_the_alias_off() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        let user_bin = temp.path().join("user");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&user_bin).unwrap();
        symlink(&bin, temp.path().join("same")).unwrap();
        let catalog = |extra: &str| {
            Catalog::parse(&format!(
                "version = 1\n[[tools]]\nid = \"asuite\"\nkind = \"release\"\nsource = \"example/asuite\"\nbinaries = [\"asuite\"]\n{extra}"
            ))
            .unwrap()
        };
        let alone = catalog("");
        let asuite = alone.get("asuite").unwrap();
        assert_eq!(managed(&alone, asuite, &bin, &user_bin), Some("ast"));
        assert_eq!(
            managed(&alone, asuite, &bin, &temp.path().join("same")),
            None
        );
        let owned = catalog(
            "[[tools]]\nid = \"other\"\nkind = \"release\"\nsource = \"example/other\"\nbinaries = [\"ast\"]\n",
        );
        assert_eq!(managed(&owned, asuite, &bin, &user_bin), None);
        assert_eq!(
            managed(&owned, owned.get("other").unwrap(), &bin, &user_bin),
            None
        );
    }
}
