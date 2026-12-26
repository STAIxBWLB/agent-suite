//! What the receipt of an entry says about the live file.

use super::{Change, Codec, Plan, edit_config};
use crate::{
    Result,
    receipt::{Image, Receipt, Target},
    refuse,
};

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
            Codec::new(target, false).restore(&receipt.before, &receipt.after, current, false)?
        };
        Ok(Image {
            mode: current.mode,
            ..next
        })
    })
}

/// Whether the plan asks for what `receipt` already recorded and the file
/// already holds. Applying it then changes nothing.
pub(super) fn already_applied(plan: &Plan, receipt: &Receipt, change: Change) -> bool {
    change == Change::Unchanged && receipt.intent == plan.intent && receipt.owner == plan.owner
}

/// Refuse in a preview what `apply_entry` refuses for an entry that was edited
/// since `receipt`. An interrupted operation has its own refusals there.
pub fn preview_owned(plan: &Plan, receipt: &Receipt) -> Result<()> {
    if receipt.pending.is_some() || already_applied(plan, receipt, plan.change) {
        return Ok(());
    }
    assert_entry_unchanged(&plan.target, receipt, &plan.before)
}
