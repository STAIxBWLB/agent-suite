//! What a host file was before Suite's first registration in it.

use super::{Codec, Format, Plan, TABLE, edit_config};
use crate::{
    Result, fs_safe,
    receipt::{self, Image, Origin, RECEIPT_LIMIT, Receipt, Target},
};
use std::{collections::BTreeMap, path::Path};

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
    let mut first = candidates
        .into_iter()
        .min_by_key(|(entries, origin)| (origin.file, origin.container, *entries))
        .map(|(_, origin)| origin);
    // 0.1.47 recorded a digest but no spelling. On replacement only, recover
    // the name from an image or another origin for those exact bytes.
    if let Some(origin) = &mut first
        && origin.container
        && origin.container_name.is_none()
        && let Codec::Json(codec) = Codec::new(&plan.target, false)
        && !codec.aliases.is_empty()
    {
        for prior in previous.into_iter().chain(&others) {
            if let Some(known) = &prior.origin
                && known.digest == origin.digest
                && known.container_name.is_some()
            {
                origin.container_name.clone_from(&known.container_name);
                break;
            }
            if receipt::digest(&prior.before.bytes)? == origin.digest {
                origin.container_name = codec.container_name(&prior.before)?;
                break;
            }
        }
    }
    Ok(first)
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
        let (container, container_name) = match Codec::new(target, false) {
            Codec::Json(codec) => {
                let name = codec.container_name(image)?;
                (name.is_some(), name.filter(|_| !codec.aliases.is_empty()))
            }
            Codec::Toml(codec) => (codec.has_container(image)?, None),
        };
        let origin = Origin {
            file: image.bytes.is_some(),
            container,
            container_name,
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

fn same_container(left: &Target, right: &Target) -> bool {
    left.host == right.host
        || matches!(
            (&TABLE.hosts[&left.host].format, TABLE.hosts.get(&right.host).map(|host| &host.format)),
            (Format::Json { key, .. }, Some(Format::Json { key: other, .. })) if key == other
        )
}

/// Suite's receipts for other entries in the same file, in a stable order.
/// An unreadable one is skipped here: the command for its own entry reports it.
/// One whose entry is not in this file as Suite left it tells nothing about it:
/// the file was replaced, or the entry of a legacy path did not move here.
fn other_receipts(plan: &Plan, directory: &Path, baseline: &Image) -> Result<Vec<Receipt>> {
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
        let Some(found) = fs_safe::read_image(&path, RECEIPT_LIMIT)
            .and_then(|image| image.decode())
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Target>(&bytes).ok())
        else {
            continue;
        };
        if found.name == plan.target.name
            || !receipt::valid_name(&found.name)
            || !same_container(&plan.target, &found)
            || path != receipt::receipt_path(directory, &found)?
        {
            continue;
        }
        // Match find_receipt's current-before-legacy order. The path encodes
        // file and name only, so validate against the actual writer's host.
        let rank = std::iter::once(&plan.target.file)
            .chain(&plan.legacy_paths)
            .position(|file| file == &found.file);
        if let Some(rank) = rank
            && targets
                .get(&found.name)
                .is_none_or(|(old, _, _)| rank < *old)
        {
            targets.insert(found.name.clone(), (rank, path, found));
        }
    }
    Ok(targets
        .into_values()
        .filter_map(|(_, path, target)| {
            let receipt = receipt::read_receipt(&path, &target).ok()?.1?;
            let codec = Codec::new(&target, false);
            let live = codec.read(baseline).ok()??;
            let here = Some(live) == codec.read(&receipt.after).ok()?;
            (here && receipt.owner.as_deref() == Some("asuite")).then_some(receipt)
        })
        .collect())
}
