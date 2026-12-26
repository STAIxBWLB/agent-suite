//! What the receipt of an entry says about the live file.

use super::{Change, Codec, Plan, Recovery, at_result, edit_config, find_receipt, recovery};
use crate::{
    Result, fs_safe,
    receipt::{Image, Operation, Pending, Receipt, Target},
    refuse,
};
use std::path::Path;

fn assert_entry_unchanged(target: &Target, receipt: &Receipt, current: &Image) -> Result<()> {
    edit_config(target, || {
        let codec = Codec::new(target, false);
        if codec.read(current)? != codec.read(&receipt.after)? {
            return Err(refuse(
                "managed-entry-changed",
                &target.file,
                "managed entry changed since installation; compare the named config with the receipt and reconcile the entry before retrying",
            ));
        }
        Ok(())
    })
}

pub(super) fn restore_owned(target: &Target, receipt: &Receipt, current: &Image) -> Result<Image> {
    assert_entry_unchanged(target, receipt, current)?;
    edit_config(target, || {
        let next = if current.bytes == receipt.after.bytes {
            receipt.before.clone()
        } else {
            Codec::new(target, false).restore(
                &receipt.before,
                &receipt.after,
                current,
                false,
                receipt.origin.as_ref(),
                receipt
                    .pending
                    .as_ref()
                    .map(|pending| pending.result.as_str()),
            )?
        };
        Ok(Image {
            mode: current.mode,
            ..next
        })
    })
}

/// Whether applying the plan needs no write and no new receipt because the file
/// holds the entry and the receipt has the same owner.
pub(super) fn nothing_to_apply(plan: &Plan, receipt: &Receipt, change: Change) -> bool {
    change == Change::Unchanged && receipt.owner == plan.owner
}

/// Check that `plan` can complete the interrupted operation of `receipt`.
/// Returns the recovery receipt and whether the file already has the result.
pub(super) fn resume(
    plan: &Plan,
    path: &Path,
    receipt: &Receipt,
    pending: &Pending,
    current: &Image,
    after: &Image,
) -> Result<(Recovery, bool)> {
    if pending.kind != Operation::Apply || receipt.intent != plan.intent {
        let cause = if pending.kind == Operation::Apply {
            "an interrupted apply with a different tool version, launcher, --direct option or workspace setting is pending; restore those first, without a workspace setting if there was none, then rerun that command and this one"
        } else {
            "an interrupted undo is pending; rerun that command with its original options first, then this one"
        };
        return Err(refuse("pending-operation", path, cause));
    }
    let backup = recovery(path, &receipt.target, pending)?;
    let done = at_result(&plan.target.file, path, pending, &receipt.after, current)?;
    if !done && *after != receipt.after {
        return Err(refuse(
            "pending-operation",
            path,
            "pending apply image changed",
        ));
    }
    Ok((backup, done))
}

/// Refuse in a preview what `apply_entry` refuses because of a leftover lock or
/// the receipt.
pub fn preview_owned(plan: &Plan, directory: &Path) -> Result<()> {
    fs_safe::check_config_lock(&plan.target.file)?;
    let (path, _, receipt) = find_receipt(directory, &plan.target, &plan.legacy_paths)?;
    let Some(receipt) = receipt else {
        return Ok(());
    };
    if let Some(pending) = &receipt.pending {
        return resume(plan, &path, &receipt, pending, &plan.before, &plan.after).map(|_| ());
    }
    if nothing_to_apply(plan, &receipt, plan.change) {
        return Ok(());
    }
    assert_entry_unchanged(&plan.target, &receipt, &plan.before)
}
