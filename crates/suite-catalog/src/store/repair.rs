//! Remove proven cache additions in place. Only an atomic exchange publishes
//! a copy with repaired permissions.
use super::*;
use crate::{
    activate,
    process::{self, Inspection, VersionRoot},
};
use rustix::{
    fd::OwnedFd,
    fs::{
        AtFlags, CWD, Dev, Dir, FileType, Mode, OFlags, RenameFlags, fstat, open, openat,
        renameat_with, statat, unlinkat,
    },
};
use std::{ffi::CString, os::unix::fs::symlink};

#[derive(Debug, Default, Serialize)]
pub struct RepairReport {
    pub permission_denied_pids: Vec<u32>,
    pub versions: Vec<RepairOutcome>,
}

#[derive(Debug, Serialize)]
pub struct RepairOutcome {
    pub version: Version,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed_caches: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

// Bind the diagnosis to the directory and files observed on the second walk.
// A process using the version can write bytecode without taking the store lock.
#[derive(PartialEq)]
pub struct PythonCache {
    pub path: PathBuf,
    directory: (Dev, u64),
    files: BTreeMap<CString, (Dev, u64)>,
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

fn open_directory(root: &Path, relative: &Path) -> Result<OwnedFd> {
    let mut dir = open(root, DIRECTORY, Mode::empty())?;
    for name in relative {
        dir = openat(&dir, name, DIRECTORY, Mode::empty())?;
    }
    Ok(dir)
}

impl PythonCache {
    pub(super) fn inspect(root: &Path, relative: &Path) -> Result<Self> {
        Self::snapshot(&open_directory(root, relative)?, relative)
    }

    fn snapshot(dir: &OwnedFd, relative: &Path) -> Result<Self> {
        let stat = fstat(dir)?;
        let mut files = BTreeMap::new();
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let file = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if !name.to_bytes().ends_with(b".pyc")
                || FileType::from_raw_mode(file.st_mode) != FileType::RegularFile
            {
                return Err(format!("unexpected entry in {}", relative.display()).into());
            }
            files.insert(name.to_owned(), (file.st_dev, file.st_ino));
        }
        Ok(Self {
            path: relative.to_owned(),
            directory: (stat.st_dev, stat.st_ino),
            files,
        })
    }

    fn remove(&self, home: &Path, installed: &Path) -> Result<()> {
        let relative = installed.strip_prefix(home)?.join(&self.path);
        let parent = open_directory(home, relative.parent().ok_or("missing cache parent")?)?;
        let dir = openat(&parent, PYTHON_CACHE, DIRECTORY, Mode::empty())?;
        if Self::snapshot(&dir, &self.path)? != *self {
            return Err("cache changed during repair".into());
        }
        // Never recursively remove a path. A new entry must block rmdir,
        // and neither a replaced ancestor nor a symlink can redirect unlinkat.
        for (file, identity) in &self.files {
            let stat = statat(&dir, file, AtFlags::SYMLINK_NOFOLLOW)?;
            if (stat.st_dev, stat.st_ino) != *identity {
                return Err("bytecode changed during repair".into());
            }
            unlinkat(&dir, file, AtFlags::empty())?;
        }
        let stat = statat(&parent, PYTHON_CACHE, AtFlags::SYMLINK_NOFOLLOW)?;
        if (stat.st_dev, stat.st_ino) != self.directory {
            return Err("cache directory changed during repair".into());
        }
        unlinkat(&parent, PYTHON_CACHE, AtFlags::REMOVEDIR)?;
        Ok(())
    }
}

impl LockedStore<'_> {
    pub fn repair(&self, tool: &Tool) -> Result<RepairReport> {
        if process::invoking_uid() == 0 {
            return Err("repair cannot inspect root processes. Run it as the suite owner".into());
        }
        self.repair_with(tool, process::inspect_roots, exchange)
    }

    fn repair_with(
        &self,
        tool: &Tool,
        inspect: impl FnOnce(&Store, &[VersionRoot]) -> Result<Inspection>,
        swap: impl Fn(&Path, &Path) -> io::Result<()>,
    ) -> Result<RepairReport> {
        let store = self.store;
        let id = &tool.id;
        permissions::check_package(store.home(), id)?;
        let versions = activate::installed_versions(store, id)?;
        if versions.is_empty() {
            return Err(format!("{id} has no installed versions").into());
        }
        let mut result = RepairReport::default();
        let mut roots = Vec::new();
        let mut copies = Vec::new();
        for version in versions {
            let mut row = RepairOutcome {
                version,
                state: "unchanged",
                removed_caches: Vec::new(),
                reason: None,
            };
            match prepare(store, tool, &mut row) {
                Ok(None) => {}
                Ok(Some((root, copy))) => {
                    roots.push(root);
                    copies.push((result.versions.len(), copy));
                }
                Err(error) => {
                    row.state = "refused";
                    row.reason = Some(error.to_string());
                }
            }
            result.versions.push(row);
        }
        if roots.is_empty() {
            return Ok(result);
        }

        // As for GC, inspect once under the lock after all expensive work.
        // Report skipped own-UID PIDs. A listing or other inspection error
        // blocks every exchange. Defer deletion until all swaps have finished.
        let inspection = inspect(store, &roots);
        for (root, (index, copy)) in roots.iter().zip(&copies) {
            let row = &mut result.versions[*index];
            let refusal = match &inspection {
                Err(error) => Some(format!(
                    "process inspection failed: {error}. Retry after correcting the inspection failure"
                )),
                Ok(report) => {
                    let pids: Vec<_> = report
                        .live
                        .iter()
                        .filter(|p| p.id == *id && p.version == root.version)
                        .map(|p| p.pid)
                        .collect();
                    if !pids.is_empty() {
                        Some(format!("in use by PIDs {pids:?}. Retry when they exit"))
                    } else {
                        swap(copy.path(), &root.path).err().map(|error| format!(
                            "cannot atomically exchange {}: {error}. Check filesystem support and permissions",
                            root.path.display()))
                    }
                }
            };
            row.state = if refusal.is_some() {
                "refused"
            } else {
                "repaired"
            };
            row.reason = refusal;
        }
        for (index, copy) in copies {
            let path = copy.path().to_owned();
            if let Err(error) = copy.close() {
                let reason = result.versions[index]
                    .reason
                    .get_or_insert_with(String::new);
                if !reason.is_empty() {
                    reason.push_str(". ");
                }
                reason.push_str(&format!(
                    "could not remove {}: {error}. Inspect that directory",
                    path.display()
                ));
            }
        }
        if let Ok(report) = inspection {
            result.permission_denied_pids = report.denied_pids;
        }
        Ok(result)
    }
}

fn prepare(
    store: &Store,
    tool: &Tool,
    row: &mut RepairOutcome,
) -> Result<Option<(VersionRoot, TempDir)>> {
    let version = &row.version;
    let installed = store.version_dir(&tool.id, version);
    let metadata = fs::symlink_metadata(&installed)?;
    require_version_directory(store, tool, version, &metadata)?;
    let path = installed.join(RECEIPT);
    let receipt_meta = fs::symlink_metadata(&path)?;
    if !receipt_meta.is_file() {
        return Err(format!("expected a regular receipt at {}", path.display()).into());
    }
    let bytes = fs::read(&path)?;
    let receipt: InstallReceipt = serde_json::from_slice(&bytes)?;
    if receipt.version != *version || receipt.source != tool.source {
        return Err(format!("receipt version or source mismatch at {}", path.display()).into());
    }
    if let InstalledTree::PythonCaches(caches) = inspect_tree(&installed, &receipt)? {
        for cache in caches {
            cache
                .remove(store.home(), &installed)
                .map_err(|e| format!("cannot remove {}: {e}", cache.path.display()))?;
            row.removed_caches.push(cache.path);
        }
        verify_tree(&installed, &receipt)?;
        row.state = "repaired";
    }
    verify_binaries(&installed, tool, &receipt.binaries)?;
    if first_loose_path(&installed)?.is_none() {
        return Ok(None);
    }
    let copy = Builder::new()
        .prefix(".repair-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(store.package_dir(&tool.id))?;
    let stage = copy.path();
    copy_tree(&installed, stage, true)?;
    // Relative links to the receipt must resolve during both digest walks.
    // Its contents and mode are outside the tree digest.
    let file = File::create_new(stage.join(RECEIPT))?;
    // Check the copy against the original digest before changing any hashed mode.
    verify_tree(stage, &receipt)?;
    permissions::tighten_staging(stage)?;

    // Keep even fields unknown to this version of Suite.
    let mut document: serde_json::Value = serde_json::from_slice(&bytes)?;
    document["tree_sha256"] = tree_digest(stage)?.into();
    serde_json::to_writer_pretty(&file, &document)?;
    file.set_permissions(fs::Permissions::from_mode(receipt_meta.mode() & 0o755))?;
    file.sync_all()?;
    fs::set_permissions(stage, fs::Permissions::from_mode(metadata.mode() & 0o755))?;
    verify_tree(stage, &read_receipt(&stage.join(RECEIPT))?)?;
    verify_binaries(stage, tool, &receipt.binaries)?;
    let root = VersionRoot {
        id: tool.id.clone(),
        version: version.clone(),
        path: installed.canonicalize()?,
    };
    Ok(Some((root, copy)))
}

fn copy_tree(source: &Path, target: &Path, top: bool) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if top && entry.file_name() == RECEIPT {
            continue;
        }
        let path = entry.path();
        let to = target.join(entry.file_name());
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_symlink() {
            symlink(fs::read_link(&path)?, to)?;
        } else if metadata.is_dir() {
            fs::create_dir(&to)?;
            copy_tree(&path, &to, false)?;
            fs::set_permissions(to, fs::Permissions::from_mode(metadata.mode() & 0o777))?;
        } else if metadata.is_file() {
            let mut input = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(path)?;
            let mut output = File::create_new(to)?;
            io::copy(&mut input, &mut output)?;
            output.set_permissions(fs::Permissions::from_mode(metadata.mode() & 0o777))?;
        } else {
            return Err(io::Error::other(format!(
                "unsupported package file {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn exchange(staged: &Path, installed: &Path) -> io::Result<()> {
    // Linux releases target glibc 2.17, before its renameat2 wrapper.
    // Keep EXCHANGE mandatory so neither pointer can dangle during repair.
    renameat_with(CWD, staged, CWD, installed, RenameFlags::EXCHANGE).map_err(Into::into)
}

#[cfg(test)]
mod tests;
