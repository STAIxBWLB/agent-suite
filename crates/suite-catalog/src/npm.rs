use crate::{
    Result,
    catalog::{Kind, Tool},
    release::{self, Assets, DownloadError},
    store::{PreparedInstall, StagedPackage, Store, file_digest, read_manifest, run_staged},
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
        stage_with(
            directory,
            tool,
            version,
            registry,
            release::target().ok(),
            release::download,
        )
    })
}

fn stage_with(
    directory: &Path,
    tool: &Tool,
    version: &Version,
    registry: &str,
    target: Option<&str>,
    fetch: impl Fn(&str, &Path) -> std::result::Result<(), DownloadError>,
) -> Result<StagedPackage> {
    let mut staged = stage(directory, tool, version, registry)?;
    stage_compiled(directory, tool, version, target, fetch, &mut staged)?;
    Ok(staged)
}

/// Points the binaries listed in `compiled` at the executables from the
/// release assets. A 404 or an unsupported target keeps the JIT entries; any
/// other failure fails the install.
// ponytail: a version installed before its assets were published stays JIT,
// because an installed version directory is reused; publishing a new version
// is the upgrade path until a re-stage command exists.
fn stage_compiled(
    directory: &Path,
    tool: &Tool,
    version: &Version,
    target: Option<&str>,
    fetch: impl Fn(&str, &Path) -> std::result::Result<(), DownloadError>,
    staged: &mut StagedPackage,
) -> Result<()> {
    let (Some(compiled), Some(target)) = (&tool.compiled, target) else {
        return Ok(());
    };
    let assets = Builder::new()
        .prefix(".compiled-assets-")
        .tempdir_in(directory.parent().ok_or("missing staging parent")?)?;
    let (archive, sha256) = match release::fetch_assets(
        &tool.id,
        &compiled.source,
        version,
        target,
        assets.path(),
        fetch,
    )? {
        Assets::Found { archive, sha256 } => (archive, sha256),
        Assets::Missing(_) => return Ok(()),
    };
    let asset = archive
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let report = format!(
        "Report it at https://github.com/{}/issues. The version in use stays active; install the other tools by naming them.",
        compiled.source
    );
    let context = |error: &dyn std::fmt::Display| {
        format!(
            "{} {version} compiled executable for {target} ({asset}): {error}. The release asset is broken or changed after publishing. {report}",
            tool.id
        )
    };
    let unrunnable = |error: &dyn std::fmt::Display| {
        format!(
            "{} {version} compiled executable for {target} ({asset}): {error}. It does not run on this host. {report} Include this host's OS version.",
            tool.id
        )
    };
    let (digest, paths) = release::extract(&directory.join("compiled"), &archive, &sha256)
        .map_err(|error| context(&error))?;
    let binaries =
        release::locate(directory, &paths, &compiled.binaries).map_err(|error| context(&error))?;
    for (name, path) in &binaries {
        let output = run_staged(&directory.join(path), directory, &["--version"])
            .map_err(|error| unrunnable(&format!("cannot run {name}: {}", error.kind())))?;
        if !output.status.success() {
            return Err(unrunnable(&format!("{name} --version failed ({})", output.status)).into());
        }
    }
    // Tool metadata keeps coming from the npm entry, never the compiled one.
    if staged.manifest.is_none() {
        let entry = tool
            .binaries
            .first()
            .and_then(|name| staged.binaries.get(name));
        staged.manifest = read_manifest(directory, entry.map(PathBuf::as_path), &tool.id, version)?;
    }
    staged.binaries.extend(binaries);
    staged.compiled_sha256 = Some(digest);
    Ok(())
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
