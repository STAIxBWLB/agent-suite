use crate::{
    Result,
    catalog::{Kind, Tool},
    manifest::Manifest,
};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::{Builder, TempDir};

pub const RECEIPT: &str = ".suite.json";

#[derive(Deserialize, Serialize)]
pub struct InstallReceipt {
    pub source: String,
    pub version: Version,
    pub registry: Option<String>,
    pub resolved_versions: BTreeMap<String, Version>,
    pub lockfile_sha256: Option<String>,
    pub archive_sha256: Option<String>,
    /// Digest of the compiled-executable archive; absent for a JIT entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled_sha256: Option<String>,
    pub tree_sha256: String,
    pub installed_at: u64,
    pub binaries: BTreeMap<String, PathBuf>,
    pub manifest: Option<Manifest>,
}

#[derive(Default)]
pub struct StagedPackage {
    pub registry: Option<String>,
    pub resolved_versions: BTreeMap<String, Version>,
    pub lockfile_sha256: Option<String>,
    pub archive_sha256: Option<String>,
    pub compiled_sha256: Option<String>,
    pub binaries: BTreeMap<String, PathBuf>,
    pub manifest: Option<Manifest>,
}

pub struct Store {
    home: PathBuf,
}

pub struct LockedStore<'a> {
    store: &'a Store,
    _lock: File,
}

pub struct PreparedInstall<'a> {
    store: &'a Store,
    tool: &'a Tool,
    version: &'a Version,
    directory: Option<TempDir>,
}

impl Store {
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn package_dir(&self, id: &str) -> PathBuf {
        self.home.join("pkgs").join(id)
    }

    pub fn version_dir(&self, id: &str, version: &Version) -> PathBuf {
        self.package_dir(id).join(version.to_string())
    }

    pub fn current_asset_path(&self, tool: &Tool, relative: &Path) -> PathBuf {
        let current = self.package_dir(&tool.id).join("current");
        match tool.kind {
            Kind::Npm => current.join("node_modules").join(&tool.source),
            Kind::Release => current,
        }
        .join(relative)
    }

    pub fn package_asset(
        &self,
        tool: &Tool,
        version: &Version,
        relative: &Path,
    ) -> Result<PathBuf> {
        let resolve = |path: &Path| {
            path.canonicalize().map_err(|error| {
        format!("resolve {} for {} {version}: {error}; reinstall with asuite install {} --version {version} or correct its package metadata", path.display(), tool.id, tool.id)
    })
        };
        let root = resolve(&self.version_dir(&tool.id, version))?;
        let package = match tool.kind {
            Kind::Npm => resolve(&root.join("node_modules").join(&tool.source))?,
            Kind::Release => root.clone(),
        };
        let asset = resolve(&package.join(relative))?;
        if !package.starts_with(&root) || !asset.starts_with(&package) {
            return Err(format!(
            "{} is outside the installed {} package; correct its metadata or reinstall from the catalog",
            asset.display(),
            tool.id
        )
        .into());
        }
        Ok(asset)
    }

    pub fn lock(&self) -> Result<LockedStore<'_>> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.home)?;
        self.validate_home()?;
        let lock = open_lock(&self.home.join(".lock"))?;
        lock.lock()?;
        Ok(LockedStore {
            store: self,
            _lock: lock,
        })
    }

    pub(crate) fn validate_home(&self) -> Result<()> {
        let metadata = fs::symlink_metadata(&self.home)?;
        if !metadata.is_dir()
            || metadata.uid() != crate::process::invoking_uid()
            || metadata.permissions().mode() & 0o777 != 0o700
        {
            return Err(format!(
                "suite home must be an owner-owned directory with mode 0700: {}",
                self.home.display()
            )
            .into());
        }
        Ok(())
    }

    pub fn read_receipt(&self, id: &str, version: &Version) -> Result<InstallReceipt> {
        let path = self.version_dir(id, version).join(RECEIPT);
        let receipt = read_receipt(&path)?;
        if receipt.version != *version {
            return Err(format!("receipt version mismatch at {}", path.display()).into());
        }
        Ok(receipt)
    }
}

impl Store {
    pub fn install_staged(
        &self,
        tool: &Tool,
        version: &Version,
        stage: impl FnOnce(&Path) -> Result<StagedPackage>,
    ) -> Result<InstallReceipt> {
        let prepared = self.prepare_install(tool, version, stage)?;
        self.lock()?.promote(prepared)
    }

    pub fn prepare_install<'a>(
        &'a self,
        tool: &'a Tool,
        version: &'a Version,
        stage: impl FnOnce(&Path) -> Result<StagedPackage>,
    ) -> Result<PreparedInstall<'a>> {
        let mut prepared = PreparedInstall {
            store: self,
            tool,
            version,
            directory: None,
        };
        {
            let _locked = self.lock()?;
            if let Some(metadata) = version_metadata(self, tool, version)? {
                require_version_directory(self, tool, version, &metadata)?;
                return Ok(prepared);
            }
        }
        let package = self.package_dir(&tool.id);
        fs::create_dir_all(&package)?;
        let directory = Builder::new()
            .prefix(&format!(".staging-{version}-"))
            .tempdir_in(&package)?;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
        let mut staged = stage(directory.path())?;
        verify_binaries(directory.path(), tool, &staged.binaries)?;
        if staged.manifest.is_none() {
            let binary = tool
                .binaries
                .first()
                .and_then(|name| staged.binaries.get(name));
            staged.manifest = read_manifest(
                directory.path(),
                binary.map(PathBuf::as_path),
                &tool.id,
                version,
            )?;
        }
        if let Some(manifest) = &staged.manifest
            && manifest.version != *version
        {
            return Err(format!(
                "{} manifest version {} does not match {version}",
                tool.id, manifest.version
            )
            .into());
        }
        if staged.archive_sha256.is_some()
            && let Some(block) = staged
                .manifest
                .as_ref()
                .and_then(|m| m.instruction_block.as_ref())
            && !directory.path().join(block).is_file()
        {
            return Err(format!(
                "{} {version} archive is missing instructionBlock {block}",
                tool.id
            )
            .into());
        }
        let receipt = InstallReceipt {
            source: tool.source.clone(),
            version: version.clone(),
            registry: staged.registry,
            resolved_versions: staged.resolved_versions,
            lockfile_sha256: staged.lockfile_sha256,
            archive_sha256: staged.archive_sha256,
            compiled_sha256: staged.compiled_sha256,
            tree_sha256: tree_digest(directory.path())?,
            installed_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            binaries: staged.binaries,
            manifest: staged.manifest,
        };
        let receipt_path = directory.path().join(RECEIPT);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&receipt_path)?;
        serde_json::to_writer_pretty(&file, &receipt)?;
        file.sync_all()?;
        prepared.directory = Some(directory);
        Ok(prepared)
    }
}

impl LockedStore<'_> {
    pub fn store(&self) -> &Store {
        self.store
    }

    pub fn promote(&self, prepared: PreparedInstall<'_>) -> Result<InstallReceipt> {
        if !std::ptr::eq(self.store, prepared.store) {
            return Err("prepared install belongs to another store".into());
        }
        let PreparedInstall {
            tool,
            version,
            directory,
            ..
        } = prepared;
        let into = self.store.version_dir(&tool.id, version);
        if let Some(metadata) = version_metadata(self.store, tool, version)? {
            require_version_directory(self.store, tool, version, &metadata)?;
            let receipt = self.store.read_receipt(&tool.id, version)?;
            if receipt.source != tool.source {
                return Err(format!(
                    "{} {version} is already installed from {}",
                    tool.id, receipt.source
                )
                .into());
            }
            verify_tree(&into, &receipt)?;
            verify_binaries(&into, tool, &receipt.binaries)?;
            return Ok(receipt);
        }
        let directory = directory.ok_or_else(|| {
            format!(
                "{} {version} was removed while preparing the install; retry",
                tool.id
            )
        })?;
        let recorded = read_receipt(&directory.path().join(RECEIPT))?;
        verify_tree(directory.path(), &recorded)?;
        fs::rename(directory.path(), &into)?;
        Ok(recorded)
    }
}

fn version_metadata(
    store: &Store,
    tool: &Tool,
    version: &Version,
) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(store.version_dir(&tool.id, version)) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn require_version_directory(
    store: &Store,
    tool: &Tool,
    version: &Version,
    metadata: &fs::Metadata,
) -> Result<()> {
    if !metadata.is_dir() {
        return Err(format!(
            "existing version path is not a directory: {}",
            store.version_dir(&tool.id, version).display()
        )
        .into());
    }
    Ok(())
}

pub(crate) fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

fn read_receipt(path: &Path) -> Result<InstallReceipt> {
    let input =
        fs::read(path).map_err(|error| format!("read receipt {}: {error}", path.display()))?;
    Ok(serde_json::from_slice(&input)?)
}

pub fn verify_tree(root: &Path, receipt: &InstallReceipt) -> Result<()> {
    compare_digest("tree", &receipt.tree_sha256, &tree_digest(root)?)?;
    if let Some(expected) = &receipt.lockfile_sha256 {
        compare_digest("bun.lock", expected, &file_digest(&root.join("bun.lock"))?)?;
    }
    Ok(())
}

pub(crate) fn compare_digest(label: &str, expected: &str, actual: &str) -> Result<()> {
    if expected.eq_ignore_ascii_case(actual) {
        return Ok(());
    }
    Err(format!("{label} SHA-256 mismatch: expected {expected}, actual {actual}").into())
}

pub fn file_digest(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn hash_field(digest: &mut Sha256, data: &[u8]) {
    digest.update((data.len() as u64).to_be_bytes());
    digest.update(data);
}

fn tree_digest(root: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    let canonical = root.canonicalize()?;
    hash_dir(root, root, &canonical, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

fn hash_dir(root: &Path, dir: &Path, canonical: &Path, digest: &mut Sha256) -> Result<()> {
    let mut paths = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort_unstable();
    for path in paths {
        let relative = path.strip_prefix(root)?;
        if relative == Path::new(RECEIPT) {
            continue;
        }
        hash_field(digest, relative.as_os_str().as_bytes());
        let metadata = fs::symlink_metadata(&path)?;
        digest.update((metadata.permissions().mode() & 0o777).to_be_bytes());
        let kind = metadata.file_type();
        if kind.is_dir() {
            digest.update(b"d");
            hash_dir(root, &path, canonical, digest)?;
        } else if kind.is_file() {
            digest.update(b"f");
            digest.update(metadata.len().to_be_bytes());
            io::copy(&mut File::open(&path)?, digest)?;
        } else if kind.is_symlink() {
            let target = fs::read_link(&path)?;
            if target.is_absolute() || !path.canonicalize()?.starts_with(canonical) {
                return Err(format!(
                    "package symlink escapes staging root: {}",
                    relative.display()
                )
                .into());
            }
            digest.update(b"l");
            hash_field(digest, target.as_os_str().as_bytes());
        } else {
            return Err(
                format!("unsupported type in staged package: {}", relative.display()).into(),
            );
        }
    }
    Ok(())
}

fn verify_binaries(root: &Path, tool: &Tool, binaries: &BTreeMap<String, PathBuf>) -> Result<()> {
    let canonical = root.canonicalize()?;
    for name in &tool.binaries {
        let file = binaries
            .get(name)
            .ok_or_else(|| format!("missing {name} in {}", tool.id))?;
        let path = root.join(file).canonicalize()?;
        let metadata = path.metadata()?;
        if !path.starts_with(&canonical)
            || !metadata.is_file()
            || metadata.permissions().mode() & 0o111 == 0
        {
            return Err(format!("binary {name} is not an executable inside the package").into());
        }
    }
    Ok(())
}

/// Runs a binary just written into a staging root, from that root.
pub(crate) fn run_staged(
    binary: &Path,
    root: &Path,
    args: &[&str],
) -> io::Result<std::process::Output> {
    // The binary was just written; a child forked meanwhile by another
    // thread can hold its write descriptor until it execs (ETXTBSY, #106).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match std::process::Command::new(binary)
            .args(args)
            .current_dir(root)
            .output()
        {
            Err(error)
                if error.kind() == io::ErrorKind::ExecutableFileBusy
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

fn read_manifest(
    root: &Path,
    binary: Option<&Path>,
    tool: &str,
    version: &Version,
) -> Result<Option<Manifest>> {
    let Some(binary) = binary else {
        return Ok(None);
    };
    let binary = root.join(binary);
    let run = |args: &[&str]| run_staged(&binary, root, args);
    let output = run(&["manifest", "--json"])?;
    if output.status.success()
        && output
            .stdout
            .iter()
            .copied()
            .find(|byte| !byte.is_ascii_whitespace())
            == Some(b'{')
    {
        return Manifest::parse(&output.stdout).map(Some).map_err(|error| {
            format!(
                "{tool} {version}: manifest --json from {} does not match the asuite tool manifest contract (contracts/tool-manifest-v1.schema.json): {error}. Report this to the tool maintainers, or install the other tools by naming them.",
                binary.display()
            )
            .into()
        });
    }
    let help = run(&["--help"])?;
    let advertises_manifest = String::from_utf8_lossy(&help.stdout)
        .lines()
        .any(|line| line.split_whitespace().next() == Some("manifest"));
    if advertises_manifest {
        return Err(format!(
            "manifest --json failed for {}: {}",
            binary.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn staged_manifest_errors_name_tool_version_binary_and_field() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store"));
        let catalog = crate::catalog::Catalog::parse(
            r#"version = 1
[[tools]]
id = "fixture"
kind = "release"
source = "example/fixture"
binaries = ["fixture"]
"#,
        )
        .unwrap();
        let tool = catalog.get("fixture").unwrap();
        let version = Version::new(2, 4, 1);

        for (skills, cause) in [
            (
                r#"[{"name":"x","version":"1.0.0"}]"#,
                "skills: expected a path string or {name, path}",
            ),
            (
                r#"["../outside"]"#,
                "skills: expected a relative package path",
            ),
        ] {
            let error = store.install_staged(tool, &version, |root| {
                let binary = root.join("fixture");
                fs::write(
                    &binary,
                    format!(
                        "#!/bin/sh\nprintf '%s' '{{\"version\":\"2.4.1\",\"skills\":{skills}}}'\n"
                    ),
                )?;
                fs::set_permissions(&binary, fs::Permissions::from_mode(0o755))?;
                Ok(StagedPackage {
                    binaries: BTreeMap::from([("fixture".into(), PathBuf::from("fixture"))]),
                    ..StagedPackage::default()
                })
            });
            let Err(error) = error else {
                panic!("invalid manifest installed");
            };
            let error = error.to_string();
            for expected in [
                "fixture 2.4.1: manifest --json",
                "/fixture",
                cause,
                "contracts/tool-manifest-v1.schema.json",
                "Report this to the tool maintainers",
                "install the other tools by naming them",
            ] {
                assert!(error.contains(expected), "{expected}: {error}");
            }
            assert!(!store.version_dir(&tool.id, &version).exists());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn manifest_probe_waits_for_a_busy_binary() {
        use std::{io::Write, time::Duration};
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("tool");
        let mut writer = File::create(&binary).unwrap();
        writer
            .write_all(b"#!/bin/sh\necho '{\"version\":\"1.0.0\"}'\n")
            .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        // Linux refuses to exec a file open for writing (ETXTBSY) until it closes.
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(writer);
        });
        let manifest = read_manifest(
            root.path(),
            Some(Path::new("tool")),
            "tool",
            &Version::new(1, 0, 0),
        )
        .unwrap();
        release.join().unwrap();
        assert_eq!(manifest.unwrap().version, Version::new(1, 0, 0));
    }

    /// A receipt written before `compiled_sha256` existed has no such key,
    /// and still reads and verifies; a compiled receipt round-trips the key.
    #[test]
    fn receipts_read_with_and_without_compiled_sha256() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("store"));
        let catalog = crate::catalog::Catalog::parse(
            "version = 1\n[[tools]]\nid = \"fixture\"\nkind = \"release\"\nsource = \"example/fixture\"\nbinaries = [\"fixture\"]\n",
        )
        .unwrap();
        let tool = catalog.get("fixture").unwrap();
        for (version, binary, compiled) in [
            (Version::new(1, 0, 0), "fixture", None),
            (
                Version::new(2, 0, 0),
                "compiled/fixture-v2/fixture",
                Some("ab".repeat(32)),
            ),
        ] {
            store
                .install_staged(tool, &version, |root| {
                    let path = root.join(binary);
                    fs::create_dir_all(path.parent().unwrap())?;
                    fs::write(&path, "#!/bin/sh\nexit 0\n")?;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
                    Ok(StagedPackage {
                        binaries: BTreeMap::from([("fixture".into(), PathBuf::from(binary))]),
                        compiled_sha256: compiled.clone(),
                        ..StagedPackage::default()
                    })
                })
                .unwrap();
            let root = store.version_dir(&tool.id, &version);
            let json: serde_json::Value =
                serde_json::from_slice(&fs::read(root.join(RECEIPT)).unwrap()).unwrap();
            assert_eq!(json.get("compiled_sha256").is_some(), compiled.is_some());
            let receipt = store.read_receipt(&tool.id, &version).unwrap();
            assert_eq!(receipt.compiled_sha256, compiled);
            assert_eq!(receipt.binaries["fixture"], PathBuf::from(binary));
            verify_tree(&root, &receipt).unwrap();
        }
    }
}
