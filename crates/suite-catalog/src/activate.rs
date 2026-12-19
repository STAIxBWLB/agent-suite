use crate::{
    Result,
    catalog::{Catalog, valid_name},
    compat::{self, Compatibility, State},
    process::{self, LiveProcess},
    store::{LockedStore, Store, file_digest},
};
use semver::Version;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::Builder;

pub const LAUNCHER: &str = ".asuite-launcher";
/// Short name `asuite` owns beside its catalog binaries, unless a catalog tool lists it.
pub const ASUITE_ALIAS: &str = "ast";
const ALIAS_HEADER: &[u8] = b"#!/bin/sh\n# asuite alias, written by asuite activation\n";

#[derive(Clone, Debug, Serialize)]
pub struct VersionChange {
    pub id: String,
    pub current: Version,
    pub previous: Option<Version>,
}

#[derive(Serialize)]
pub struct Activation {
    pub changes: Vec<VersionChange>,
    pub compatibility: Vec<Compatibility>,
    pub live_older: Vec<LiveProcess>,
    pub preserved_links: Vec<PathBuf>,
    pub repointed_links: Vec<PathBuf>,
    pub inspection_warning: Option<String>,
}

pub fn pointer(store: &Store, id: &str, name: &str) -> Result<Option<Version>> {
    let path = store.package_dir(id).join(name);
    let target = match fs::read_link(&path) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("read {}: {error}", path.display()).into()),
    };
    let version = target
        .to_str()
        .ok_or("non-UTF-8 version link")?
        .parse::<Version>()
        .map_err(|error| format!("invalid version pointer {}: {error}", path.display()))?;
    if !fs::symlink_metadata(store.version_dir(id, &version))?.is_dir() {
        return Err(format!(
            "version pointer targets a non-directory: {}",
            path.display()
        )
        .into());
    }
    Ok(Some(version))
}

pub fn current_versions(store: &Store) -> Result<BTreeMap<String, Version>> {
    let mut result = BTreeMap::new();
    for entry in process::optional_directory(&store.home().join("pkgs"))? {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 tool directory")?;
        if !valid_name(&id) {
            return Err(format!("invalid stored tool id {id}").into());
        }
        if let Some(version) = pointer(store, &id, "current")? {
            result.insert(id, version);
        }
    }
    Ok(result)
}

pub fn adopted_version(path: &Path, id: &str) -> Option<Version> {
    fs::read_link(path).ok()?;
    let target = path.canonicalize().ok()?;
    target.ancestors().find_map(|ancestor| {
        let parent = ancestor.parent()?.file_name()?;
        if parent != id {
            return None;
        }
        ancestor.file_name()?.to_str()?.parse().ok()
    })
}

pub fn installed_versions(store: &Store, id: &str) -> Result<Vec<Version>> {
    let mut result = Vec::new();
    for entry in process::optional_directory(&store.package_dir(id))? {
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && let Ok(version) = Version::parse(name)
        {
            result.push(version);
        }
    }
    result.sort_unstable();
    Ok(result)
}

pub fn activate(
    store: &LockedStore<'_>,
    catalog: &Catalog,
    candidates: &BTreeMap<String, Version>,
    executable: &Path,
    user_bin: &Path,
    adopt: bool,
) -> Result<Activation> {
    activate_with_previous(
        store,
        catalog,
        candidates,
        executable,
        user_bin,
        adopt,
        &BTreeMap::new(),
    )
}

/// Activate staged versions, supplying already-installed predecessors during migration.
pub fn activate_with_previous(
    store: &LockedStore<'_>,
    catalog: &Catalog,
    candidates: &BTreeMap<String, Version>,
    executable: &Path,
    user_bin: &Path,
    adopt: bool,
    previous_versions: &BTreeMap<String, Version>,
) -> Result<Activation> {
    let store = store.store();
    let mut selected = current_versions(store)?;
    let changes = candidates
        .iter()
        .map(|(id, version)| {
            let current = selected.insert(id.clone(), version.clone());
            let previous = pointer(store, id, "previous")?;
            let current_changed = current.as_ref() != Some(version);
            let next_previous = previous_versions.get(id).cloned().or_else(|| {
                if current_changed {
                    current.clone()
                } else {
                    previous.clone()
                }
            });
            let changed = current_changed || next_previous != previous;
            Ok(PointerChange {
                id,
                version,
                current,
                previous,
                next_previous,
                changed,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let compatibility = compat::evaluate(store, catalog, &selected)?;
    if let Some(block) = compatibility
        .iter()
        .find(|rule| rule.state == State::Incompatible)
    {
        return Err(format!("activation refused: {}", block.detail).into());
    }
    let (processes, inspection_warning) = match process::inspect(store) {
        Ok(processes) => (processes, None),
        Err(error) => (process::leases(store)?, Some(error.to_string())),
    };
    let bin = store.home().join("bin");
    provision_launcher(&bin, executable)?;
    let mut preserved_links = Vec::new();
    let mut repointed_links = Vec::new();
    for id in candidates.keys() {
        let tool = catalog
            .get(id)
            .ok_or_else(|| format!("missing catalog entry for {id}"))?;
        let alias = (tool.id == "asuite" && !catalog_owns_alias(catalog)).then_some(ASUITE_ALIAS);
        for binary in tool.binaries.iter().map(String::as_str).chain(alias) {
            let stable = bin.join(binary);
            fs::create_dir_all(user_bin)?;
            let user = user_bin.join(binary);
            let shared = same_entry_dir(user_bin, &bin);
            if Some(binary) == alias {
                // Where the Suite bin is the PATH directory, the dotfiles alias
                // sits at bin/ast and is taken over in place.
                let dotfiles = user_bin
                    .parent()
                    .filter(|_| shared)
                    .map(|local| local.join(DOTFILES_ASUITE));
                match provision_alias(&bin, dotfiles.as_deref())? {
                    AliasState::Current => {}
                    AliasState::Repointed => {
                        repointed_links.push(user);
                        continue;
                    }
                    AliasState::Foreign => {
                        preserved_links.push(stable);
                        continue;
                    }
                }
            } else {
                if binary.eq_ignore_ascii_case(ASUITE_ALIAS) {
                    // A catalog tool now owns the name: take back the alias script.
                    release_alias(&stable)?;
                }
                if !link(&stable, Path::new(LAUNCHER), false)? {
                    return Err(format!("foreign suite launcher {}", stable.display()).into());
                }
            }
            if shared {
                continue;
            }
            // `--adopt` names the catalog binaries, never the alias.
            match user_link(
                &user,
                &stable,
                adopt && Some(binary) != alias,
                tool.id == "asuite",
            )? {
                UserLink::Linked => {}
                UserLink::Repointed => repointed_links.push(user),
                UserLink::Preserved => preserved_links.push(user),
            }
        }
    }

    for (index, item) in changes.iter().enumerate() {
        if !item.changed {
            continue;
        }
        let directory = store.package_dir(item.id);
        let applied = write_pointer(&directory, "previous", item.next_previous.as_ref())
            .and_then(|()| write_pointer(&directory, "current", Some(item.version)));
        if let Err(error) = applied {
            return restore_pointers(store, &changes[..=index], error);
        }
    }

    let live_older = processes
        .into_iter()
        .filter(|process| {
            candidates
                .get(&process.id)
                .is_some_and(|version| process.version != *version)
        })
        .collect();
    let changes = changes
        .into_iter()
        .map(|item| VersionChange {
            id: item.id.clone(),
            current: item.version.clone(),
            previous: item.next_previous,
        })
        .collect();
    Ok(Activation {
        changes,
        compatibility,
        live_older,
        preserved_links,
        repointed_links,
        inspection_warning,
    })
}

struct PointerChange<'a> {
    id: &'a String,
    version: &'a Version,
    current: Option<Version>,
    previous: Option<Version>,
    next_previous: Option<Version>,
    changed: bool,
}

fn restore_pointers(
    store: &Store,
    changes: &[PointerChange<'_>],
    error: Box<dyn std::error::Error + Send + Sync>,
) -> Result<Activation> {
    let mut failures = Vec::new();
    for rollback in changes.iter().rev().filter(|item| item.changed) {
        let directory = store.package_dir(rollback.id);
        for (name, version) in [
            ("current", &rollback.current),
            ("previous", &rollback.previous),
        ] {
            if let Err(restore) = write_pointer(&directory, name, version.as_ref()) {
                failures.push(format!("restore {} {name}: {restore}", rollback.id));
            }
        }
    }
    if failures.is_empty() {
        Err(error)
    } else {
        Err(format!("{error}; {}", failures.join("; ")).into())
    }
}

fn write_pointer(directory: &Path, name: &str, version: Option<&Version>) -> Result<()> {
    let destination = directory.join(name);
    if let Some(version) = version {
        replace_link(&destination, Path::new(&version.to_string()))?;
    } else {
        match fs::remove_file(&destination) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub fn provision_launcher(bin: &Path, executable: &Path) -> Result<()> {
    fs::create_dir_all(bin)?;
    let destination = bin.join(LAUNCHER);
    if !launcher_installed(&destination, executable)? {
        let temporary = Builder::new().prefix(".launcher-").tempfile_in(bin)?;
        fs::copy(executable, temporary.path())?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))?;
        temporary.as_file().sync_all()?;
        temporary.persist(destination)?;
    }
    if !link(&bin.join("asuite"), Path::new(LAUNCHER), false)? {
        return Err(format!("foreign suite launcher {}", bin.join("asuite").display()).into());
    }
    Ok(())
}

/// Whether a catalog tool lists the alias name. The catalog refuses other
/// cases of it, so an exact match is enough.
fn catalog_owns_alias(catalog: &Catalog) -> bool {
    catalog
        .tools
        .iter()
        .flat_map(|tool| &tool.binaries)
        .any(|name| name == ASUITE_ALIAS)
}

/// Whether two directories are the same one, as when the Suite home is
/// `~/.local` and its `bin` is the PATH directory.
pub fn same_entry_dir(left: &Path, right: &Path) -> bool {
    matches!(
        (left.canonicalize(), right.canonicalize()),
        (Ok(left), Ok(right)) if left == right
    )
}

/// Write `bin/ast` as a script that runs `bin/asuite`. The launcher then sees
/// the name `asuite`, so a launcher copied by a release without the alias
/// still serves it. Another file or link, or one that cannot be read, is
/// reported as foreign and left untouched; a link to `dotfiles`, when given, is
/// replaced.
fn provision_alias(bin: &Path, dotfiles: Option<&Path>) -> Result<AliasState> {
    let path = bin.join(ASUITE_ALIAS);
    let target = bin.canonicalize()?.join("asuite");
    let mut script = ALIAS_HEADER.to_vec();
    script.extend_from_slice(b"exec '");
    for &byte in target.as_os_str().as_bytes() {
        if byte == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(byte);
        }
    }
    script.extend_from_slice(b"' \"$@\"\n");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => match read_start(&path, script.len() + 1) {
            Some(current) if current == script => return Ok(AliasState::Current),
            Some(current) if current.starts_with(ALIAS_HEADER) => {}
            _ => return Ok(AliasState::Foreign),
        },
        // A launcher link left by a catalog tool that no longer lists the name.
        Ok(metadata)
            if metadata.file_type().is_symlink() && link_matches(&path, Path::new(LAUNCHER)) => {}
        Ok(metadata)
            if metadata.file_type().is_symlink()
                && dotfiles.is_some_and(|dotfiles| link_matches(&path, dotfiles)) =>
        {
            write_alias(bin, &path, &script)?;
            return Ok(AliasState::Repointed);
        }
        Ok(_) => return Ok(AliasState::Foreign),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    write_alias(bin, &path, &script)?;
    Ok(AliasState::Current)
}

enum AliasState {
    Current,
    Repointed,
    Foreign,
}

fn write_alias(bin: &Path, path: &Path, script: &[u8]) -> Result<()> {
    let temporary = Builder::new().prefix(".alias-").tempfile_in(bin)?;
    fs::write(temporary.path(), script)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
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

/// Remove an alias script written by [`provision_alias`] so a catalog tool can
/// link the name. Anything else is left for the launcher link check to judge.
fn release_alias(stable: &Path) -> Result<()> {
    match fs::symlink_metadata(stable) {
        Ok(metadata)
            if metadata.is_file()
                && read_start(stable, ALIAS_HEADER.len())
                    .is_some_and(|start| start == ALIAS_HEADER) =>
        {
            fs::remove_file(stable)?;
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Add the governor alias without changing the existing launcher binary.
pub fn provision_govern_launcher(bin: &Path) -> Result<()> {
    let alias = bin.join(suite_shim::launch::INSTALLED);
    if !link(&alias, Path::new("asuite"), false)? {
        return Err(format!("foreign governor launcher {}", alias.display()).into());
    }
    Ok(())
}

pub fn preflight_govern_launcher(bin: &Path, executable: &Path) -> Result<()> {
    preflight_launcher(bin, executable)?;
    let alias = bin.join(suite_shim::launch::INSTALLED);
    match fs::symlink_metadata(&alias) {
        Ok(_) if !link_matches(&alias, Path::new("asuite")) => {
            Err(format!("foreign governor launcher {}", alias.display()).into())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Check the existing launcher paths without creating or replacing either file.
pub fn preflight_launcher(bin: &Path, executable: &Path) -> Result<()> {
    match fs::symlink_metadata(bin) {
        Ok(_) if !bin.is_dir() => {
            return Err(format!(
                "launcher parent {} does not resolve to a directory",
                bin.display()
            )
            .into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("inspect {}: {error}", bin.display()).into()),
    }
    launcher_installed(&bin.join(LAUNCHER), executable)?;
    let entry = bin.join("asuite");
    match fs::symlink_metadata(&entry) {
        Ok(_) if !link_matches(&entry, Path::new(LAUNCHER)) => {
            Err(format!("foreign suite launcher {}", entry.display()).into())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("inspect {}: {error}", entry.display()).into()),
    }
}

fn launcher_installed(destination: &Path, executable: &Path) -> Result<bool> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_file() => {
            let digest = file_digest(destination)
                .map_err(|error| format!("read {}: {error}", destination.display()))?;
            Ok(digest == file_digest(executable)?)
        }
        Ok(_) => Err(format!("unsafe launcher file {}", destination.display()).into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("inspect {}: {error}", destination.display()).into()),
    }
}

fn link_matches(path: &Path, target: &Path) -> bool {
    fs::read_link(path)
        .is_ok_and(|current| current == target || same_target(path, &current, target))
}

/// A PATH entry is adoptable if it is absent or is a symlink, including a dangling one.
pub fn check_adopt_link(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => Ok(()),
        Ok(_) => Err(format!(
            "{} is not a symlink. Move or remove it, then rerun the install command.",
            path.display()
        )
        .into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Cannot inspect PATH entry {}: {error}. Check the path and its permissions, then rerun the install command.",
            path.display()
        )
        .into()),
    }
}

fn link(path: &Path, target: &Path, adopt: bool) -> Result<bool> {
    match symlink(target, path) {
        Ok(()) => return Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    if link_matches(path, target) {
        return Ok(true);
    }
    if adopt {
        check_adopt_link(path)?;
        replace_link(path, target)?;
    }
    Ok(adopt)
}

/// Whether two link targets of `path` name the same entry once their parent
/// directories are resolved. Release-candidate links were written through a
/// symlinked suite home; the final component is compared literally so a link
/// to a different launcher name never matches.
fn same_target(path: &Path, left: &Path, right: &Path) -> bool {
    let Some(base) = path.parent() else {
        return false;
    };
    let resolve = |target: &Path| -> Option<PathBuf> {
        let absolute = base.join(target);
        let name = absolute.file_name()?;
        Some(absolute.parent()?.canonicalize().ok()?.join(name))
    };
    matches!((resolve(left), resolve(right)), (Some(left), Some(right)) if left == right)
}

/// Where `dot ai suite install` keeps its own asuite copy, relative to the
/// parent of the user's bin directory (`~/.local`). That copy never follows
/// `asuite update`, so activation takes over an `asuite` or `ast` PATH link
/// that names it.
const DOTFILES_ASUITE: &str = "share/dotfiles/asuite/bin/asuite";

#[derive(Debug, PartialEq)]
enum UserLink {
    Linked,
    Repointed,
    Preserved,
}

fn user_link(user: &Path, stable: &Path, adopt: bool, asuite: bool) -> Result<UserLink> {
    let dotfiles = asuite
        && [Some("asuite".as_ref()), Some(ASUITE_ALIAS.as_ref())].contains(&user.file_name())
        && user
            .parent()
            .and_then(Path::parent)
            .is_some_and(|local| link_matches(user, &local.join(DOTFILES_ASUITE)));
    Ok(match link(user, stable, adopt || dotfiles)? {
        false => UserLink::Preserved,
        true if dotfiles => UserLink::Repointed,
        true => UserLink::Linked,
    })
}

fn replace_link(destination: &Path, target: &Path) -> Result<()> {
    let parent = destination.parent().ok_or("link has no parent")?;
    let directory = Builder::new().prefix(".link-").tempdir_in(parent)?;
    let temporary = directory.path().join("link");
    symlink(target, &temporary)?;
    fs::rename(temporary, destination)?;
    Ok(())
}

pub fn launch(
    store: &Store,
    binary: &str,
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<()> {
    let locked = store.lock()?;
    let catalog = Catalog::load(store.home())?;
    let tool = catalog
        .tools
        .iter()
        .find(|tool| tool.binaries.iter().any(|name| name == binary))
        .ok_or_else(|| format!("unknown suite launcher {binary}"))?;
    let version = pointer(store, &tool.id, "current")?
        .ok_or_else(|| format!("{} has no current version", tool.id))?;
    let receipt = store.read_receipt(&tool.id, &version)?;
    let relative = receipt
        .binaries
        .get(binary)
        .ok_or_else(|| format!("current {} {version} has no {binary}", tool.id))?;
    let root = store.version_dir(&tool.id, &version).canonicalize()?;
    let executable = root.join(relative).canonicalize()?;
    if !executable.starts_with(&root) {
        return Err(format!("launcher {binary} targets a path outside the version root").into());
    }
    let _lease = process::lease(&locked, &tool.id, &version)?;
    drop(locked);
    Err(Command::new(executable).args(arguments).exec().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_recognizes_a_target_written_through_a_symlinked_home() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().canonicalize().unwrap().join("real");
        fs::create_dir_all(real.join("bin")).unwrap();
        let alias = temp.path().join("alias");
        symlink(&real, &alias).unwrap();
        let user = temp.path().join("user");
        fs::create_dir(&user).unwrap();
        symlink(alias.join("bin/tool"), user.join("tool")).unwrap();
        symlink(alias.join("bin/other"), user.join("other")).unwrap();

        assert!(link(&user.join("tool"), &real.join("bin/tool"), false).unwrap());
        assert_eq!(
            fs::read_link(user.join("tool")).unwrap(),
            alias.join("bin/tool")
        );
        assert!(!link(&user.join("other"), &real.join("bin/tool"), false).unwrap());
    }

    #[test]
    fn a_foreign_or_unreadable_alias_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path();
        let alias = bin.join(ASUITE_ALIAS);
        assert!(matches!(
            provision_alias(bin, None).unwrap(),
            AliasState::Current
        ));
        let script = fs::read(&alias).unwrap();
        assert!(matches!(
            provision_alias(bin, None).unwrap(),
            AliasState::Current
        ));
        assert_eq!(fs::read(&alias).unwrap(), script);

        fs::write(&alias, "foreign").unwrap();
        assert!(matches!(
            provision_alias(bin, None).unwrap(),
            AliasState::Foreign
        ));
        fs::set_permissions(&alias, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(matches!(
            provision_alias(bin, None).unwrap(),
            AliasState::Foreign
        ));
        release_alias(&alias).unwrap();
        fs::set_permissions(&alias, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(fs::read_to_string(&alias).unwrap(), "foreign");

        // A dotfiles link is foreign unless the caller names it.
        fs::remove_file(&alias).unwrap();
        let dotfiles = bin.join("dotfiles-asuite");
        symlink(&dotfiles, &alias).unwrap();
        assert!(matches!(
            provision_alias(bin, None).unwrap(),
            AliasState::Foreign
        ));
        assert!(matches!(
            provision_alias(bin, Some(&dotfiles)).unwrap(),
            AliasState::Repointed
        ));
        assert_eq!(fs::read(&alias).unwrap(), script);
        fs::remove_file(&alias).unwrap();
        symlink(LAUNCHER, &alias).unwrap();
        assert!(matches!(
            provision_alias(bin, None).unwrap(),
            AliasState::Current
        ));
        release_alias(&alias).unwrap();
        assert!(fs::symlink_metadata(&alias).is_err());
    }

    #[test]
    fn user_link_repoints_only_an_asuite_link_to_the_dotfiles_copy() {
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().canonicalize().unwrap().join(".local");
        let user_bin = local.join("bin");
        fs::create_dir_all(&user_bin).unwrap();
        let dotfiles = local.join(DOTFILES_ASUITE);
        let stable = temp.path().join("suite/bin/asuite");

        let asuite = user_bin.join("asuite");
        symlink(&dotfiles, &asuite).unwrap();
        assert_eq!(
            user_link(&asuite, &stable, false, true).unwrap(),
            UserLink::Repointed
        );
        assert_eq!(fs::read_link(&asuite).unwrap(), stable);
        assert_eq!(
            user_link(&asuite, &stable, false, true).unwrap(),
            UserLink::Linked
        );
        fs::remove_file(&asuite).unwrap();
        symlink(&dotfiles, &asuite).unwrap();
        assert_eq!(
            user_link(&asuite, &stable, true, true).unwrap(),
            UserLink::Repointed
        );
        assert_eq!(fs::read_link(&asuite).unwrap(), stable);

        let alias = user_bin.join(ASUITE_ALIAS);
        symlink(&dotfiles, &alias).unwrap();
        let stable_alias = temp.path().join("suite/bin").join(ASUITE_ALIAS);
        assert_eq!(
            user_link(&alias, &stable_alias, false, true).unwrap(),
            UserLink::Repointed
        );
        assert_eq!(fs::read_link(&alias).unwrap(), stable_alias);

        let other = user_bin.join("ahub");
        symlink(&dotfiles, &other).unwrap();
        let ahub = temp.path().join("suite/bin/ahub");
        assert_eq!(
            user_link(&other, &ahub, false, true).unwrap(),
            UserLink::Preserved
        );
        assert_eq!(fs::read_link(&other).unwrap(), dotfiles);

        fs::remove_file(&asuite).unwrap();
        symlink(temp.path().join("standalone"), &asuite).unwrap();
        assert_eq!(
            user_link(&asuite, &stable, false, true).unwrap(),
            UserLink::Preserved
        );
        assert_eq!(
            fs::read_link(&asuite).unwrap(),
            temp.path().join("standalone")
        );

        fs::remove_file(&asuite).unwrap();
        fs::write(&asuite, "foreign").unwrap();
        assert_eq!(
            user_link(&asuite, &stable, false, true).unwrap(),
            UserLink::Preserved
        );
        assert_eq!(fs::read_to_string(&asuite).unwrap(), "foreign");
    }
}
