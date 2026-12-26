//! What a host file was before Suite's first registration in it.

use super::{Codec, Plan, edit_config, find_receipt};
use crate::{
    Result, fs_safe,
    receipt::{self, Image, Origin, RECEIPT_LIMIT, Receipt, Target},
};
use std::{collections::BTreeSet, path::Path};

/// The origin to record for a Suite entry whose before image is `baseline`.
/// The previous receipt and those of other Suite entries in the same file may
/// be older. One without the file or the container proves that Suite made it.
/// Of the others, the before image with the fewest Suite entries is the oldest.
pub(super) fn first(
    plan: &Plan,
    directory: &Path,
    previous: Option<&Receipt>,
    baseline: &Image,
) -> Result<Option<Origin>> {
    if plan.owner.as_deref() != Some("asuite") {
        return Ok(None);
    }
    let others = other_receipts(plan, directory, baseline)?;
    let names = others
        .iter()
        .map(|receipt| receipt.target.name.as_str())
        .chain([plan.target.name.as_str()])
        .collect::<Vec<_>>();
    let mut candidates = Vec::new();
    for receipt in previous.into_iter().chain(&others) {
        candidates.push(match &receipt.origin {
            Some(origin) => (0, origin.clone()),
            None => of_image(&receipt.target, &receipt.before, &names)?,
        });
    }
    candidates.push(of_image(&plan.target, baseline, &names)?);
    // The first of equal candidates wins, and the baseline comes last.
    Ok(candidates
        .into_iter()
        .min_by_key(|(entries, origin)| (origin.file, origin.container, *entries))
        .map(|(_, origin)| origin))
}

/// The image as an origin, with the number of `names` registered in it.
fn of_image(target: &Target, image: &Image, names: &[&str]) -> Result<(usize, Origin)> {
    edit_config(target, || {
        let mut entries = 0;
        for name in names {
            let target = Target {
                name: (*name).to_owned(),
                ..target.clone()
            };
            entries += usize::from(Codec::new(&target, false).read(image)?.is_some());
        }
        let origin = Origin {
            file: image.bytes.is_some(),
            container: Codec::new(target, false).has_container(image)?,
            digest: receipt::digest(&image.bytes)?,
        };
        Ok((entries, origin))
    })
}

fn unreadable(directory: &Path, error: &std::io::Error) -> String {
    format!(
        "cannot list the receipts in {}: {error}; check its permissions",
        directory.display()
    )
}

/// Suite's receipts for other entries in the same file, in a stable order. The
/// scan only finds their names; the lookup is the one their own commands use.
/// An unreadable one is skipped here: the command for its own entry reports it.
/// One whose entry is not in this file as Suite left it tells nothing about it:
/// the file was replaced, or the entry of a legacy path did not move here.
fn other_receipts(plan: &Plan, directory: &Path, baseline: &Image) -> Result<Vec<Receipt>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(unreadable(directory, &error).into()),
    };
    let mut names = BTreeSet::new();
    for entry in entries {
        let path = entry.map_err(|error| unreadable(directory, &error))?.path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("entry-") && name.ends_with(".json"))
        {
            continue;
        }
        let Some(found) = fs_safe::read_image(&path, RECEIPT_LIMIT)
            .and_then(|image| image.decode())
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Target>(&bytes).ok())
        else {
            continue;
        };
        if found.host == plan.target.host
            && found.name != plan.target.name
            && (found.file == plan.target.file || plan.legacy_paths.contains(&found.file))
        {
            names.insert(found.name);
        }
    }
    Ok(names
        .into_iter()
        .filter_map(|name| {
            let target = Target {
                name,
                ..plan.target.clone()
            };
            let receipt = find_receipt(directory, &target, &plan.legacy_paths)
                .ok()?
                .2?;
            let codec = Codec::new(&target, false);
            let live = codec.read(baseline).ok()??;
            let here = Some(live) == codec.read(&receipt.after).ok()?;
            (here && receipt.owner.as_deref() == Some("asuite")).then_some(receipt)
        })
        .collect())
}
