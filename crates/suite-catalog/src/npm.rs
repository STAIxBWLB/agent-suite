use crate::{
    Result,
    catalog::{Kind, Tool},
    store::{PreparedInstall, StagedPackage, Store, file_digest},
};
use semver::Version;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::Builder;

pub const DEFAULT_REGISTRY: &str = "https://registry.npmjs.org";
pub const VERIFIED_BUN: Version = Version::new(1, 4, 4);

#[derive(Deserialize)]
struct PackageMetadata {
    version: Version,
}

pub fn latest(registry: &str, source: &str) -> Result<Version> {
    let config = tempfile::tempdir()
        .map_err(|error| format!("cannot create the npm lookup directory: {}", error.kind()))?;
    let path = config.path().join("bunfig.toml");
    fs::write(&path, "").map_err(|error| {
        format!(
            "cannot write the npm lookup configuration: {}",
            error.kind()
        )
    })?;
    let output = Command::new("bun")
        .args(["info", "--no-env-file", "--silent"])
        .arg(format!("--registry={registry}"))
        .arg(path_option("--config=", &path))
        .arg(path_option("--cache-dir=", &config.path().join("cache")))
        .arg(format!("{source}@latest"))
        .arg("version")
        .current_dir(config.path())
        .output()
        .map_err(|error| format!("cannot run bun registry lookup: {}", error.kind()))?;
    // Registry subprocess output can contain configured credentials.
    if !output.status.success() {
        return Err(format!("bun registry lookup failed ({})", output.status).into());
    }
    let version =
        std::str::from_utf8(&output.stdout).map_err(|_| "registry version is not UTF-8")?;
    Version::parse(version.trim())
        .map_err(|_| "registry returned an invalid semantic version".into())
}

pub fn prepare<'a>(
    store: &'a Store,
    tool: &'a Tool,
    version: &'a Version,
    registry: &str,
) -> Result<PreparedInstall<'a>> {
    if tool.kind != Kind::Npm {
        return Err(format!("{} is not an npm tool", tool.id).into());
    }
    store.prepare_install(tool, version, |directory| {
        stage(directory, tool, version, registry)
    })
}

fn stage(
    directory: &Path,
    tool: &Tool,
    version: &Version,
    registry: &str,
) -> Result<StagedPackage> {
    use std::os::unix::fs::PermissionsExt;

    let manifest = json!({
        "name": "asuite-staged-install",
        "version": "0.0.0",
        "private": true,
        "dependencies": { (&tool.source): version.to_string() },
        "trustedDependencies": [],
    });
    fs::write(
        directory.join("package.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    let cache = Builder::new()
        .prefix(".bun-cache-")
        .tempdir_in(directory.parent().ok_or("missing staging parent")?)?;
    fs::set_permissions(cache.path(), fs::Permissions::from_mode(0o700))?;
    run_install(directory, cache.path(), registry)?;
    let modules = directory.join("node_modules");
    let actual = package_version(&modules.join(&tool.source))?;
    if actual != *version {
        return Err(format!("{} resolved to {actual}, expected {version}", tool.source).into());
    }
    let mut resolved_versions = BTreeMap::new();
    record_dependencies(directory, &modules, &mut resolved_versions)?;
    let binaries = tool
        .binaries
        .iter()
        .map(|name| {
            (
                name.to_owned(),
                PathBuf::from("node_modules/.bin").join(name),
            )
        })
        .collect();
    Ok(StagedPackage {
        registry: Some(registry.to_owned()),
        resolved_versions,
        lockfile_sha256: Some(file_digest(&directory.join("bun.lock"))?),
        binaries,
        ..StagedPackage::default()
    })
}

fn run_install(directory: &Path, cache: &Path, registry: &str) -> Result<()> {
    let version = bun_output(Command::new("bun").arg("--version").output()?, "version")?;
    let version = Version::parse(std::str::from_utf8(&version)?.trim())?;
    if version < VERIFIED_BUN {
        return Err(format!("Bun {VERIFIED_BUN} or newer is required; found {version}").into());
    }

    let config = cache.join("bunfig.toml");
    fs::write(&config, "")?;
    let output = Command::new("bun")
        .args([
            "install",
            "--ignore-scripts",
            "--no-env-file",
            "--save-text-lockfile",
            "--no-progress",
            "--backend=copyfile",
            "--linker=hoisted",
            "--network-concurrency=2",
        ])
        .arg(format!("--registry={registry}"))
        .arg(path_option("--config=", &config))
        .arg(path_option("--cache-dir=", &cache.join("packages")))
        .current_dir(directory)
        .output()?;
    bun_output(output, "install").map(|_| ())
}

fn path_option(option: &str, path: &Path) -> std::ffi::OsString {
    let mut value = std::ffi::OsString::from(option);
    value.push(path);
    value
}

fn bun_output(output: Output, operation: &str) -> Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(format!(
        "bun {operation} exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
    .into())
}

fn package_version(path: &Path) -> Result<Version> {
    let metadata: PackageMetadata = serde_json::from_slice(&fs::read(path.join("package.json"))?)?;
    Ok(metadata.version)
}

fn record_dependencies(
    root: &Path,
    modules: &Path,
    versions: &mut BTreeMap<String, Version>,
) -> Result<()> {
    for entry in fs::read_dir(modules)? {
        let entry = entry?;
        let filename = entry.file_name();
        let name = filename.to_str().ok_or("non-UTF-8 node_modules entry")?;
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !entry.file_type()?.is_dir() {
            return Err(format!("expected node_modules directory at {}", path.display()).into());
        }
        if name.starts_with('@') {
            record_dependencies(root, &path, versions)?;
            continue;
        }
        versions.insert(
            path.strip_prefix(root)?
                .to_str()
                .ok_or("non-UTF-8 package path")?
                .into(),
            package_version(&path)?,
        );
        let nested = path.join("node_modules");
        if nested.is_dir() {
            record_dependencies(root, &nested, versions)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
