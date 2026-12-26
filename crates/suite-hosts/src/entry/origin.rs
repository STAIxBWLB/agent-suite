//! What a host file was before Suite's first registration in it.

use super::{Codec, Format, Plan, TABLE, edit_config, scan};
use crate::{
    Result,
    receipt::{self, Image, Origin, Receipt, Target},
};
use std::path::Path;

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
    Ok(scan::others(&plan.target, &plan.legacy_paths, directory)?
        .into_iter()
        .filter_map(|candidate| {
            let scan::Candidate { path, target, .. } = candidate;
            if !same_container(&plan.target, &target) || !receipt::valid_name(&target.name) {
                return None;
            }
            let receipt = receipt::read_receipt(&path, &target).ok()?.1?;
            let codec = Codec::new(&target, false);
            let live = codec.read(baseline).ok()??;
            let here = Some(live) == codec.read(&receipt.after).ok()?;
            (here && receipt.owner.as_deref() == Some("asuite")).then_some(receipt)
        })
        .collect())
}
