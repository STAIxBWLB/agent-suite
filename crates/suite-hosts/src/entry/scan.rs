//! Find other entry receipts for a resolved host file, including other hosts.
use super::inspect_entry;
use crate::{
    Result, fs_safe,
    receipt::{self, Image, RECEIPT_LIMIT, Receipt, Target},
    refuse,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

fn unreadable(directory: &Path, error: &std::io::Error) -> String {
    format!(
        "cannot list the receipts in {}: {error}; check its permissions",
        directory.display()
    )
}

pub(super) struct Candidate {
    pub path: PathBuf,
    pub target: Target,
    pub pending: bool,
}

impl Candidate {
    /// Discovery alone does not prove ownership. A replaced file or a
    /// legacy path may have left a valid receipt for an entry no longer here.
    pub fn live(&self, current: &Image) -> Option<Receipt> {
        if !receipt::valid_name(&self.target.name) {
            return None;
        }
        let stored = receipt::read_receipt(&self.path, &self.target).ok()?.1?;
        let live = inspect_entry(&self.target, Some(current)).ok()??;
        (stored.owner.as_deref() == Some("asuite")
            && Some(live) == inspect_entry(&self.target, Some(&stored.after)).ok()?)
        .then_some(stored)
    }
}

pub(super) fn others(
    target: &Target,
    legacy_paths: &[PathBuf],
    directory: &Path,
) -> Result<Vec<Candidate>> {
    let mut entries = for_file(target, legacy_paths, directory)?;
    entries.retain(|entry| entry.target.name != target.name);
    Ok(entries)
}

pub(super) fn for_file(
    target: &Target,
    legacy_paths: &[PathBuf],
    directory: &Path,
) -> Result<Vec<Candidate>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(unreadable(directory, &error).into()),
    };
    let mut targets = BTreeMap::new();
    for entry in entries {
        let path = entry.map_err(|error| unreadable(directory, &error))?.path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("entry-") && name.ends_with(".json"))
        {
            continue;
        }
        // Discovery cannot attribute an unreadable file to a host config.
        // The named operation still reads its own receipt strictly.
        let Some(raw) = fs_safe::read_image(&path, RECEIPT_LIMIT)
            .and_then(|image| image.decode())
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        else {
            continue;
        };
        let Some(file) = raw["file"].as_str().map(Path::new) else {
            continue;
        };
        let Some(rank) = std::iter::once(&target.file)
            .chain(legacy_paths)
            .position(|known| file == known)
        else {
            continue;
        };
        let pending = raw.get("pending").is_some();
        let Ok(found) = serde_json::from_value::<Target>(raw) else {
            if pending {
                return Err(refuse(
                    "invalid-receipt",
                    &path,
                    "cannot identify the pending operation for this file",
                ));
            }
            continue;
        };
        if path != receipt::receipt_path(directory, &found)? {
            continue;
        }
        // Match find_receipt's current-before-legacy order. The path encodes
        // file and name only, so validate against the actual writer's host.
        if targets.get(&found.name).is_none_or(|(old, _)| rank < *old) {
            targets.insert(
                found.name.clone(),
                (
                    rank,
                    Candidate {
                        path,
                        target: found,
                        pending,
                    },
                ),
            );
        }
    }
    Ok(targets
        .into_values()
        .map(|(_, candidate)| candidate)
        .collect())
}
