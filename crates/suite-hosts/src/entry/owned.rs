//! What the receipt of an entry says about the live file.

use super::{Codec, Plan, Recovery, at_result, edit_config, pending, recovery};
use crate::{
    Result,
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

/// The live entry already matches the plan. Only settle a Suite registration
/// whose last recorded entry differs, even if its intent is still the same.
pub(super) fn refresh_owned(
    plan: &Plan,
    stored: &Receipt,
    current: &Image,
) -> Result<Option<Receipt>> {
    if stored.owner.as_deref() != Some("asuite")
        || plan.entry.is_none()
        || stored.after.bytes == current.bytes
    {
        return Ok(None);
    }
    edit_config(&plan.target, || {
        let codec = Codec::new(&plan.target, false);
        if codec.read(&stored.after)? == plan.entry {
            return Ok(None);
        }
        // Immediate undo restores before wholesale. Rebuild it from the live
        // file so that it includes edits to everything except our entry.
        let origin = stored.origin.as_ref();
        let before = match codec {
            Codec::Json(json) => {
                json.restore(&stored.before, current, current, true, origin, None)?
            }
            // The recorded after differs from current, so TOML restores only
            // this entry and can still recognize the newline it originally added.
            Codec::Toml(toml) => {
                toml.restore(&stored.before, &stored.after, current, origin, None)?
            }
        };
        Ok(Some(Receipt {
            version: stored.version,
            target: stored.target.clone(),
            owner: stored.owner.clone(),
            intent: plan.intent.clone(),
            before,
            after: current.clone(),
            origin: stored.origin.clone(),
            pending: None,
        }))
    })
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
        if pending.kind == Operation::Apply
            && matches!(pending::recorded_launcher(receipt), Some(pending::Launcher::Shim(id)) if id == "ajob")
        {
            return Err(refuse(
                "pending-operation",
                path,
                format!(
                    "an interrupted ajob shim registration is pending. Run {} first, then rerun this command",
                    pending::undo_command(receipt)
                ),
            ));
        }
        let cause = if pending.kind == Operation::Apply {
            "an interrupted apply with a different tool version, launcher, --direct option or workspace setting is pending; restore those first, without a workspace setting if there was none, then rerun that command and this one"
        } else {
            "an interrupted undo is pending; rerun that command with its original options first, then this one"
        };
        return Err(refuse("pending-operation", path, cause));
    }
    let backup = recovery(path, &receipt.target, pending)?;
    let done = at_result(&plan.target.file, path, pending, &receipt.after, current)?;
    if !done && !same_result(&plan.target, after, &receipt.after).unwrap_or(false) {
        return Err(refuse(
            "pending-operation",
            path,
            "pending apply image changed",
        ));
    }
    Ok((backup, done))
}

/// A codec upgrade may move whitespace. Compare the whole parsed document,
/// including foreign entries, before using the journal's exact bytes.
fn same_result(target: &Target, next: &Image, recorded: &Image) -> Result<bool> {
    if next == recorded {
        return Ok(true);
    }
    if next.mode != recorded.mode || next.bytes.is_none() || recorded.bytes.is_none() {
        return Ok(false);
    }
    let left = next.text("")?;
    let right = recorded.text("")?;
    Ok(match Codec::new(target, false) {
        Codec::Toml(_) => left.parse::<toml::Table>()? == right.parse::<toml::Table>()?,
        Codec::Json(_) => {
            let parse = |text: &str| -> Result<serde_json::Value> {
                let value = serde_json::from_str(text)?;
                crate::json::unique_keys(text, 0..text.len())?;
                Ok(value)
            };
            parse(&left)? == parse(&right)?
        }
    })
}
