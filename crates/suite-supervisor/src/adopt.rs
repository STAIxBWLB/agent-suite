//! Preview and copy the legacy npm-prefix store without modifying it.

use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io,
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use suite_catalog::{
    Result, activate,
    catalog::{Catalog, Kind, Tool},
    store::{StagedPackage, Store},
};

mod units;

pub struct Paths<'a> {
    pub user_home: &'a Path,
    pub hub_home: &'a Path,
    pub user_bin: &'a Path,
    pub executable: &'a Path,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Migration {
    pub id: String,
    pub current: Version,
    pub previous: Option<Version>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct HandUnit {
    pub path: PathBuf,
    pub unload: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Conflict {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct AdoptPlan {
    pub legacy_store: PathBuf,
    pub tools: Vec<Migration>,
    pub already_adopted: Vec<String>,
    pub conflicts: Vec<Conflict>,
    pub hand_written_units: Vec<HandUnit>,
    pub applied: bool,
}

// dotfiles v2.88.0, internal/aitooling/family.go (vendored with the CLI fixture).
const LEGACY_STORE: &str = ".local/share/dotfiles/tools";

fn plain_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(format!(
            "{} is not a plain directory. Restore the directory, then retry adoption.",
            path.display()
        )
        .into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "inspect {}: {error}. Check permissions, then retry adoption.",
            path.display()
        )
        .into()),
    }
}

fn version_link(root: &Path, name: &str) -> Result<Option<Version>> {
    let path = root.join(name);
    let target = match fs::read_link(&path) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "read {}: {error}. Restore the legacy version link, then retry.",
                path.display()
            )
            .into());
        }
    };
    let version = target.to_str().and_then(|value| value.parse::<Version>().ok())
        .filter(|version| version.pre.is_empty() && version.build.is_empty())
        .ok_or_else(|| format!("{} must point to a sibling X.Y.Z version. Restore the legacy version link, then retry.", path.display()))?;
    Ok(Some(version))
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: Version,
}

fn inside(root: &Path, path: &Path) -> Result<PathBuf> {
    let resolved = path.canonicalize().map_err(|error| {
        format!(
            "resolve {}: {error}. Restore the legacy installation, then retry.",
            path.display()
        )
    })?;
    if !resolved.starts_with(root) {
        return Err(format!(
            "{} points outside the legacy version. Restore the legacy installation, then retry.",
            path.display()
        )
        .into());
    }
    Ok(resolved)
}

fn verify_version(tool: &Tool, root: &Path, version: &Version) -> Result<()> {
    if !plain_directory(root)? {
        return Err(format!(
            "legacy {} {version} is missing at {}. Restore that version, then retry.",
            tool.id,
            root.display()
        )
        .into());
    }
    let canonical = root.canonicalize()?;
    let package_json = root
        .join("lib/node_modules")
        .join(&tool.source)
        .join("package.json");
    let package: Package = serde_json::from_slice(&fs::read(inside(&canonical, &package_json)?)?)
        .map_err(|error| {
        format!(
            "read {}: {error}. Restore the legacy package metadata, then retry.",
            package_json.display()
        )
    })?;
    if package.name != tool.source || &package.version != version {
        return Err(format!(
            "{} does not identify {} {version}. Restore the legacy package, then retry.",
            package_json.display(),
            tool.source
        )
        .into());
    }
    for binary in &tool.binaries {
        let path = root.join("bin").join(binary);
        let metadata = fs::metadata(inside(&canonical, &path)?)?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "{} is not an executable file. Restore the legacy package, then retry.",
                path.display()
            )
            .into());
        }
    }
    Ok(())
}

/// Resolve existing ancestors so overlap checks also cover destinations that do not yet exist.
fn location(path: &Path) -> Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(error)?;
            Ok(location(parent)?.join(path.file_name().ok_or("invalid adoption path")?))
        }
        Err(error) => Err(format!(
            "resolve {}: {error}. Check the adoption path, then retry.",
            path.display()
        )
        .into()),
    }
}

/// Garbage collection only operates on suite package roots outside hub releases.
pub fn check_gc_location(store: &Store, hub_home: &Path) -> Result<()> {
    let packages = location(&store.home().join("pkgs"))?;
    let releases = location(&hub_home.join("releases"))?;
    if packages.starts_with(&releases) || releases.starts_with(&packages) {
        return Err(format!("{} overlaps the hub release directory. Select a separate AGENT_SUITE_HOME before running gc.", packages.display()).into());
    }
    Ok(())
}

fn check_destinations(paths: &Paths<'_>, store: &Store, legacy: &Path) -> Result<()> {
    check_gc_location(store, paths.hub_home)?;
    let releases = location(&paths.hub_home.join("releases"))?;
    let legacy = location(legacy)?;
    for output in [
        store.home().to_owned(),
        store.home().join("pkgs"),
        store.home().join("bin"),
        paths.user_bin.to_owned(),
    ] {
        let resolved = location(&output)?;
        if resolved.starts_with(&legacy) || resolved.starts_with(&releases) {
            return Err(format!("{} overlaps the legacy store or hub releases. Choose a separate suite or PATH directory, then retry.", output.display()).into());
        }
    }
    Ok(())
}

fn check_links(
    paths: &Paths<'_>,
    store: &Store,
    legacy: &Path,
    tool: &Tool,
    migration: &Migration,
) -> Result<()> {
    for binary in &tool.binaries {
        let link = paths.user_bin.join(binary);
        let stable = store.home().join("bin").join(binary);
        if link == stable {
            continue;
        }
        activate::check_adopt_link(&link)?;
        match fs::read_link(&link) {
            Ok(target) if target == stable => {}
            Ok(_) if link.canonicalize().is_ok_and(|actual| {
                [&migration.current].into_iter().chain(migration.previous.as_ref()).any(|version| {
                    legacy.join(version.to_string()).join("bin").join(binary)
                        .canonicalize().is_ok_and(|expected| actual == expected)
                })
            }) => {}
            Ok(_) => return Err(format!("{} does not point into this tool's legacy installation. Move it aside, then retry adoption.", link.display()).into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("read {}: {error}. Check the PATH link, then retry.", link.display()).into()),
        }
    }
    Ok(())
}

#[derive(Default, PartialEq, Eq)]
struct PlannedTools {
    migrate: Vec<Migration>,
    already_adopted: Vec<String>,
    conflicts: Vec<Conflict>,
}

fn link_points_to_suite(link: &Path, stable: &Path) -> bool {
    fs::symlink_metadata(link).is_ok_and(|metadata| metadata.is_symlink())
        && link
            .canonicalize()
            .ok()
            .zip(stable.canonicalize().ok())
            .is_some_and(|(actual, expected)| actual == expected)
}

fn links_point_to_suite(paths: &Paths<'_>, store: &Store, tool: &Tool) -> bool {
    tool.binaries.iter().all(|binary| {
        link_points_to_suite(
            &paths.user_bin.join(binary),
            &store.home().join("bin").join(binary),
        )
    })
}

fn conflict_reason(
    paths: &Paths<'_>,
    store: &Store,
    tool: &Tool,
    differences: &[String],
    repair_version: &Version,
) -> String {
    let mut details = vec![format!("{}.", differences.join("; "))];
    for binary in &tool.binaries {
        let link = paths.user_bin.join(binary);
        let stable = store.home().join("bin").join(binary);
        if link_points_to_suite(&link, &stable) {
            continue;
        }
        let state = match fs::symlink_metadata(&link) {
            Ok(metadata) if metadata.is_symlink() => match fs::read_link(&link) {
                Ok(target) => format!("points to {}", target.display()),
                Err(error) => format!("cannot be read ({error}); fix it before continuing"),
            },
            Ok(_) => "is not a symlink; move it aside before continuing".into(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => "is missing".into(),
            Err(error) => format!("cannot be inspected ({error}); fix it before continuing"),
        };
        details.push(format!("{} {state}.", link.display()));
    }
    details.push(format!(
        "To use the suite version and repoint its PATH links, run asuite install {} --adopt --version {repair_version}.",
        tool.id
    ));
    details.join(" ")
}

fn plan_tools(
    paths: &Paths<'_>,
    store: &Store,
    catalog: &Catalog,
    legacy: &Path,
) -> Result<PlannedTools> {
    check_destinations(paths, store, legacy)?;
    let mut parent = paths.user_home.to_owned();
    for part in LEGACY_STORE.split('/') {
        parent.push(part);
        if !plain_directory(&parent)? {
            return Ok(PlannedTools::default());
        }
    }
    plain_directory(&store.home().join("pkgs"))?;
    let mut planned = PlannedTools::default();
    for tool in catalog
        .tools
        .iter()
        .filter(|tool| matches!(tool.kind, Kind::Npm))
    {
        let root = legacy.join(&tool.id);
        if !plain_directory(&root)? {
            continue;
        }
        let Some(current) = version_link(&root, "current")? else {
            continue;
        };
        let previous = version_link(&root, "previous")?.filter(|version| version != &current);
        plain_directory(&store.package_dir(&tool.id))?;
        let suite_current = activate::pointer(store, &tool.id, "current")?;
        // Doctor checks suite tree integrity; this branch only classifies launcher ownership.
        if suite_current.is_some() && links_point_to_suite(paths, store, tool) {
            planned.already_adopted.push(tool.id.clone());
            continue;
        }
        let installed = store.version_dir(&tool.id, &current);
        if suite_current.is_some() && plain_directory(&installed)? {
            let receipt = store.read_receipt(&tool.id, &current)?;
            if receipt.source == tool.source {
                suite_catalog::store::verify_tree(&installed, &receipt)?;
                planned.already_adopted.push(tool.id.clone());
                continue;
            }
        }
        let suite_previous = activate::pointer(store, &tool.id, "previous")?;
        let differences: Vec<_> = [
            ("current", suite_current.as_ref(), Some(&current)),
            ("previous", suite_previous.as_ref(), previous.as_ref()),
        ]
        .into_iter()
        .filter_map(|(name, suite, legacy)| {
            let (suite, legacy) = suite.zip(legacy)?;
            (suite != legacy).then(|| format!("suite {name} is {suite}, legacy {name} is {legacy}"))
        })
        .collect();
        if !differences.is_empty() {
            planned.conflicts.push(Conflict {
                id: tool.id.clone(),
                reason: conflict_reason(
                    paths,
                    store,
                    tool,
                    &differences,
                    suite_current
                        .as_ref()
                        .or(suite_previous.as_ref())
                        .unwrap_or(&current),
                ),
            });
            continue;
        }
        for version in [&current].into_iter().chain(previous.as_ref()) {
            verify_version(tool, &root.join(version.to_string()), version)?;
        }
        let migration = Migration {
            id: tool.id.clone(),
            current,
            previous,
        };
        check_links(paths, store, &root, tool, &migration)?;
        planned.migrate.push(migration);
    }
    Ok(planned)
}

pub fn plan(paths: &Paths<'_>, store: &Store, catalog: &Catalog) -> Result<AdoptPlan> {
    let legacy_store = paths.user_home.join(LEGACY_STORE);
    let tools = plan_tools(paths, store, catalog, &legacy_store)?;
    let hand_written_units = units::list(paths.user_home, store, catalog)?;
    Ok(AdoptPlan {
        legacy_store,
        tools: tools.migrate,
        already_adopted: tools.already_adopted,
        conflicts: tools.conflicts,
        hand_written_units,
        applied: false,
    })
}

fn copy_prefix(root: &Path, from: &Path, to: &Path) -> Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let source = entry.path();
        let destination = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&destination)?;
            copy_prefix(root, &source, &destination)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(&source)?;
            if link.is_absolute() {
                return Err(format!(
                    "{} is an absolute package symlink. Restore a relocatable package, then retry.",
                    source.display()
                )
                .into());
            }
            inside(root, &source)?;
            symlink(link, destination)?;
        } else if kind.is_file() {
            let mut source = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&source)?;
            let metadata = source.metadata()?;
            if !metadata.is_file() {
                return Err(
                    "legacy file changed during adoption. Stop writes to that store, then retry."
                        .into(),
                );
            }
            let mut copy = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&destination)?;
            io::copy(&mut source, &mut copy)?;
            copy.set_permissions(fs::Permissions::from_mode(
                metadata.permissions().mode() & 0o777,
            ))?;
        } else {
            return Err(format!(
                "{} has an unsupported type. Restore the legacy package, then retry.",
                source.display()
            )
            .into());
        }
    }
    Ok(())
}

pub fn apply(
    paths: &Paths<'_>,
    store: &Store,
    catalog: &Catalog,
) -> Result<(AdoptPlan, Option<activate::Activation>)> {
    let mut plan = plan(paths, store, catalog)?;
    let mut prepared = Vec::new();
    let mut current = BTreeMap::new();
    let mut previous = BTreeMap::new();
    for migration in &plan.tools {
        let tool = catalog.get(&migration.id).expect("planned catalog tool");
        current.insert(migration.id.clone(), migration.current.clone());
        if let Some(version) = &migration.previous {
            previous.insert(migration.id.clone(), version.clone());
        }
        for version in [&migration.current]
            .into_iter()
            .chain(migration.previous.as_ref())
        {
            let source = plan
                .legacy_store
                .join(&migration.id)
                .join(version.to_string());
            prepared.push(store.prepare_install(tool, version, |destination| {
                copy_prefix(&source.canonicalize()?, &source, destination)?;
                // Preserve npm's relative bin links, and expose the package at
                // the normal suite asset location without copying it twice.
                symlink("lib/node_modules", destination.join("node_modules"))?;
                Ok(StagedPackage {
                    binaries: tool
                        .binaries
                        .iter()
                        .map(|name| (name.clone(), Path::new("bin").join(name)))
                        .collect(),
                    ..StagedPackage::default()
                })
            })?);
        }
    }
    let activation = if prepared.is_empty() {
        None
    } else {
        let locked = store.lock()?;
        if self::plan(paths, store, catalog)? != plan {
            return Err("The adoption plan changed before activation. Review asuite adopt, then retry with --apply.".into());
        }
        for package in prepared {
            locked.promote(package)?;
        }
        Some(activate::activate_with_previous(
            &locked,
            catalog,
            &current,
            paths.executable,
            paths.user_bin,
            true,
            &previous,
        )?)
    };
    plan.applied = true;
    Ok((plan, activation))
}
