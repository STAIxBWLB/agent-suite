//! What a host file was before Suite's first registration in it.

use super::{Codec, Plan, edit_config};
use crate::{
    Result, fs_safe,
    receipt::{self, Image, Origin, RECEIPT_LIMIT, Receipt, Target},
};
use std::path::Path;

/// The origin to record for a Suite entry whose before image is `baseline`.
/// The previous receipt and those of other Suite entries in the same file may
/// be older. One without the file or the container proves that Suite made it.
pub(super) fn first(
    plan: &Plan,
    directory: &Path,
    previous: Option<&Receipt>,
    baseline: &Image,
) -> Result<Option<Origin>> {
    if plan.owner.as_deref() != Some("asuite") {
        return Ok(None);
    }
    let others = other_receipts(&plan.target, directory)?;
    let mut candidates = Vec::new();
    for receipt in previous.into_iter().chain(&others) {
        candidates.push(match &receipt.origin {
            Some(origin) => origin.clone(),
            None => of_image(&receipt.target, &receipt.before)?,
        });
    }
    candidates.push(of_image(&plan.target, baseline)?);
    // The first of equal candidates wins, and the baseline comes last.
    Ok(candidates
        .into_iter()
        .min_by_key(|origin| (origin.file, origin.container)))
}

fn of_image(target: &Target, image: &Image) -> Result<Origin> {
    Ok(Origin {
        file: image.bytes.is_some(),
        container: edit_config(target, || Codec::new(target, false).has_container(image))?,
        digest: receipt::digest(&image.bytes)?,
    })
}

/// Suite's receipts for other entries in the same file, in a stable order. An
/// unreadable one is skipped here: the command for its own entry reports it.
fn other_receipts(target: &Target, directory: &Path) -> Result<Vec<Receipt>> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = entries
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>>>()?;
    paths.retain(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("entry-") && name.ends_with(".json"))
    });
    paths.sort();
    Ok(paths
        .iter()
        .filter_map(|path| {
            let bytes = fs_safe::read_image(path, RECEIPT_LIMIT)
                .ok()?
                .decode()
                .ok()??;
            let found: Target = serde_json::from_slice(&bytes).ok()?;
            if found.host != target.host || found.file != target.file || found.name == target.name {
                return None;
            }
            receipt::read_receipt(path, &found).ok()?.1
        })
        .filter(|receipt| receipt.owner.as_deref() == Some("asuite"))
        .collect())
}

/// Adding a TOML entry ends the last line of a file that had no final newline.
/// Drop that newline when this gives the original bytes.
pub(super) fn without_added_newline(image: Image, origin: Option<&Origin>) -> Result<Image> {
    let (Some(origin), Some(bytes)) = (origin, image.decode()?) else {
        return Ok(image);
    };
    let Some(shorter) = bytes.strip_suffix(b"\n") else {
        return Ok(image);
    };
    let shorter = shorter.strip_suffix(b"\r").unwrap_or(shorter);
    let shorter = Image::new(shorter, image.mode);
    Ok(if receipt::digest(&shorter.bytes)? == origin.digest {
        shorter
    } else {
        image
    })
}
