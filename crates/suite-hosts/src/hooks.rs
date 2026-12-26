//! Asuite-owned Claude Code hook groups in a user settings file.
//!
//! The receipt records the settings before and after the first apply. Only the
//! hook groups the suite added (present in `after`, absent from `before`) are
//! owned: a later edit anywhere else in the file, by the person or by Claude
//! Code, is kept by re-sync and by undo.

use crate::{
    Result, fs_safe, json,
    receipt::{self, CONFIG_LIMIT, Image, Operation, Pending, Receipt, Target},
    refuse,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const OWNER: &str = "asuite";
const CONTAINER: &str = "hooks";
const EVENTS: [&str; 2] = ["PostToolUse", "UserPromptSubmit"];

pub struct Plan {
    pub change: &'static str,
    path: PathBuf,
    prior_receipt: Image,
    current: Image,
    receipt: Receipt,
}

fn target(file: &Path) -> Target {
    Target {
        host: "hooks".into(),
        file: file.to_owned(),
        name: "claude".into(),
    }
}

fn conflict(file: &Path, receipt: &Path) -> Box<dyn std::error::Error + Send + Sync> {
    refuse(
        "managed-entry-changed",
        file,
        format!(
            "the settings file changed during the operation, or an interrupted operation left receipt {} that no longer matches it; rerun the same asuite sync --hosts hooks command, and if it is refused again, remove the asuite govern hook groups from the settings file by hand and delete that receipt",
            receipt.display()
        ),
    )
}

fn check_owner(stored: &Receipt, receipt: &Path) -> Result<()> {
    if stored.owner.as_deref() == Some(OWNER) {
        return Ok(());
    }
    Err(refuse(
        "invalid-receipt",
        &stored.target.file,
        format!(
            "hook receipt {} belongs to another writer; inspect it, then move it aside before rerunning asuite sync --hosts hooks",
            receipt.display()
        ),
    ))
}

fn hook_groups(image: &Image) -> Vec<(&'static str, Value)> {
    let root: Value = image
        .decode()
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    EVENTS
        .iter()
        .flat_map(|event| {
            root[CONTAINER][event]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(move |group| (*event, group))
        })
        .collect()
}

/// The hook groups the suite added: in `after`, not in `before`.
fn owned(stored: &Receipt) -> Vec<(&'static str, Value)> {
    let before = hook_groups(&stored.before);
    hook_groups(&stored.after)
        .into_iter()
        .filter(|group| !before.contains(group))
        .collect()
}

fn invalid(file: &Path, error: impl std::fmt::Display) -> Box<dyn std::error::Error + Send + Sync> {
    refuse(
        "invalid-configuration",
        file,
        format!("{error}; fix the settings file, then rerun asuite sync --hosts hooks"),
    )
}

pub fn plan(file: &Path, directory: &Path, post_tool: &str, prompt: &str) -> Result<Plan> {
    let target = target(file);
    let path = receipt::receipt_path(directory, &target)?;
    let (prior_receipt, previous) = receipt::read_receipt(&path, &target)?;
    let current = fs_safe::read_image(file, CONFIG_LIMIT)?;
    let groups = [
        (
            EVENTS[0],
            json!({"matcher": "Bash", "hooks": [{"type": "command", "command": post_tool}]}),
        ),
        (
            EVENTS[1],
            json!({"hooks": [{"type": "command", "command": prompt}]}),
        ),
    ];
    let intent = receipt::digest(&groups)?;
    if let Some(stored) = &previous {
        check_owner(stored, &path)?;
        if let Some(pending) = &stored.pending {
            let digest = receipt::image_digest(&current)?;
            if pending.kind == Operation::Apply
                && stored.intent == intent
                && (digest == pending.start || digest == pending.result)
            {
                return Ok(Plan {
                    change: "replace",
                    path,
                    prior_receipt,
                    current,
                    receipt: stored.clone(),
                });
            }
            return Err(conflict(file, &path));
        }
        if stored.intent == intent
            && json::arrays_contain(&current, CONTAINER, &groups).map_err(|e| invalid(file, e))?
        {
            return Ok(Plan {
                change: "unchanged",
                path,
                prior_receipt,
                current: current.clone(),
                receipt: Receipt {
                    after: current,
                    ..stored.clone()
                },
            });
        }
    }
    // Drop groups an earlier apply owned (for example an older command), then
    // add the current ones. Foreign groups and keys are untouched.
    let base = match &previous {
        Some(stored) => json::remove_from_arrays(&current, CONTAINER, &owned(stored))
            .map_err(|e| invalid(file, e))?,
        None => current.clone(),
    };
    let missing: Vec<_> = groups
        .iter()
        .filter(|group| !hook_groups(&base).contains(group))
        .cloned()
        .collect();
    let after = json::append_arrays(&base, CONTAINER, &missing).map_err(|e| invalid(file, e))?;
    if !after.valid() {
        return Err(refuse(
            "size-limit",
            file,
            format!(
                "settings with the hook groups would exceed {CONFIG_LIMIT} bytes; shrink the settings file, then rerun asuite sync --hosts hooks --apply"
            ),
        ));
    }
    let before = previous
        .as_ref()
        .map_or_else(|| current.clone(), |stored| stored.before.clone());
    let change = if after == current {
        "unchanged"
    } else if current.bytes.is_none() {
        "add"
    } else {
        "replace"
    };
    Ok(Plan {
        change,
        path,
        prior_receipt,
        current,
        receipt: Receipt {
            version: 1,
            target,
            owner: Some(OWNER.into()),
            intent,
            before,
            after,
            origin: None,
            pending: None,
        },
    })
}

pub fn apply(plan: Plan) -> Result<()> {
    let file = &plan.receipt.target.file;
    if plan.change == "unchanged" && plan.receipt.pending.is_none() {
        return Ok(());
    }
    fs_safe::with_config_lock(file, || {
        let (image, _) = receipt::read_receipt(&plan.path, &plan.receipt.target)?;
        if image != plan.prior_receipt || fs_safe::read_image(file, CONFIG_LIMIT)? != plan.current {
            return Err(conflict(file, &plan.path));
        }
        let mut journal = plan.receipt.clone();
        journal.pending = Some(Pending {
            kind: Operation::Apply,
            start: receipt::image_digest(&plan.current)?,
            result: receipt::image_digest(&plan.receipt.after)?,
        });
        let pending = receipt::write_receipt(&plan.path, &image, Some(&journal))?;
        if plan.current != plan.receipt.after {
            fs_safe::publish(file, CONFIG_LIMIT, &plan.current, &plan.receipt.after)?;
        }
        journal.pending = None;
        receipt::write_receipt(&plan.path, &pending, Some(&journal))?;
        Ok(())
    })
}

/// Remove the owned hook groups. When the file is exactly as the suite left
/// it, the before image is restored byte for byte; otherwise only the owned
/// groups are removed and every other edit is kept.
pub fn undo(file: &Path, directory: &Path) -> Result<&'static str> {
    let target = target(file);
    let path = receipt::receipt_path(directory, &target)?;
    if receipt::read_receipt(&path, &target)?.1.is_none() {
        return Ok("unchanged");
    }
    fs_safe::with_config_lock(file, || {
        let (image, Some(mut stored)) = receipt::read_receipt(&path, &target)? else {
            return Ok("unchanged");
        };
        check_owner(&stored, &path)?;
        let current = fs_safe::read_image(file, CONFIG_LIMIT)?;
        let digest = receipt::image_digest(&current)?;
        if let Some(pending) = &stored.pending
            && pending.kind == Operation::Undo
            && digest == pending.result
        {
            receipt::write_receipt(&path, &image, None)?;
            return Ok("removed");
        }
        let result = if current == stored.after {
            stored.before.clone()
        } else {
            json::remove_from_arrays(&current, CONTAINER, &owned(&stored))
                .map_err(|e| invalid(file, e))?
        };
        let change = if current == stored.after && stored.before.bytes.is_some() {
            "restored"
        } else {
            "removed"
        };
        stored.pending = Some(Pending {
            kind: Operation::Undo,
            start: digest,
            result: receipt::image_digest(&result)?,
        });
        let journal = receipt::write_receipt(&path, &image, Some(&stored))?;
        if result != current {
            fs_safe::publish(file, CONFIG_LIMIT, &current, &result)?;
        }
        receipt::write_receipt(&path, &journal, None)?;
        Ok(change)
    })
}
