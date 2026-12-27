//! Rebuild loose versions offline. Only an atomic exchange publishes a copy.
use super::*;
use crate::{
    activate,
    process::{self, Inspection, VersionRoot},
};
use std::{ffi::CString, os::unix::fs::symlink};

#[derive(Debug, Serialize)]
pub struct RepairOutcome {
    pub version: Version,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl LockedStore<'_> {
    pub fn repair(&self, tool: &Tool) -> Result<Vec<RepairOutcome>> {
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
    ) -> Result<Vec<RepairOutcome>> {
        let store = self.store;
        let id = &tool.id;
        permissions::check_package(store.home(), id)?;
        let versions = activate::installed_versions(store, id)?;
        if versions.is_empty() {
            return Err(format!("{id} has no installed versions").into());
        }
        let mut results = Vec::new();
        let mut roots = Vec::new();
        let mut copies = Vec::new();
        for version in versions {
            let mut row = RepairOutcome {
                version,
                state: "unchanged",
                reason: None,
            };
            match prepare(store, tool, &row.version) {
                Ok(None) => {}
                Ok(Some((root, copy))) => {
                    roots.push(root);
                    copies.push((results.len(), copy));
                }
                Err(error) => {
                    row.state = "refused";
                    row.reason = Some(error.to_string());
                }
            }
            results.push(row);
        }
        if roots.is_empty() {
            return Ok(results);
        }

        // As for GC, inspect once under the lock after all expensive work.
        // A denied PID could hold any candidate. Never partially publish in
        // that case. Defer deletion until all exchanges have finished.
        let inspection = inspect(store, &roots);
        for (root, (index, copy)) in roots.iter().zip(&copies) {
            let row = &mut results[*index];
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
                    } else if !report.denied_pids.is_empty() {
                        Some(format!(
                            "permission denied inspecting PIDs {:?}. Retry when inspection is possible",
                            report.denied_pids
                        ))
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
                let reason = results[index].reason.get_or_insert_with(String::new);
                if !reason.is_empty() {
                    reason.push_str(". ");
                }
                reason.push_str(&format!(
                    "could not remove {}: {error}. Inspect that directory",
                    path.display()
                ));
            }
        }
        Ok(results)
    }
}

fn prepare(
    store: &Store,
    tool: &Tool,
    version: &Version,
) -> Result<Option<(VersionRoot, TempDir)>> {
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
    verify_tree(&installed, &receipt)?;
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
    let a = CString::new(staged.as_os_str().as_bytes())?;
    let b = CString::new(installed.as_os_str().as_bytes())?;
    // SAFETY: both strings are NUL-terminated and live through the syscall.
    // There is deliberately no fallback that could leave a pointer dangling.
    let result = unsafe {
        #[cfg(target_os = "macos")]
        {
            libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP)
        }
        #[cfg(target_os = "linux")]
        {
            libc::renameat2(
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        }
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests;
