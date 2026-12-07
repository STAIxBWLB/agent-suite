use crate::{
    Result, fs_safe, json,
    receipt::{self, CONFIG_LIMIT, Image, Operation, Pending, Receipt, Target},
    refuse,
};
use serde_json::json;
use std::path::{Path, PathBuf};

const OWNER: &str = "asuite";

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

fn conflict(file: &Path) -> Box<dyn std::error::Error + Send + Sync> {
    refuse(
        "managed-entry-changed",
        file,
        "Claude settings changed since the hook receipt was recorded; reconcile the settings with the receipt before retrying",
    )
}

fn check_owner(stored: &Receipt) -> Result<()> {
    if stored.owner.as_deref() == Some(OWNER) {
        return Ok(());
    }
    Err(refuse(
        "invalid-receipt",
        &stored.target.file,
        "hook receipt belongs to another writer",
    ))
}

pub fn plan(file: &Path, directory: &Path, post_tool: &str, prompt: &str) -> Result<Plan> {
    let target = target(file);
    let path = receipt::receipt_path(directory, &target)?;
    let (prior_receipt, previous) = receipt::read_receipt(&path, &target)?;
    let current = fs_safe::read_image(file, CONFIG_LIMIT)?;
    let groups = [
        (
            "PostToolUse",
            json!({"matcher": "Bash", "hooks": [{"type": "command", "command": post_tool}]}),
        ),
        (
            "UserPromptSubmit",
            json!({"hooks": [{"type": "command", "command": prompt}]}),
        ),
    ];
    let intent = receipt::digest(&groups)?;
    let mut read = None;
    if let Some(stored) = previous {
        check_owner(&stored)?;
        let digest = receipt::image_digest(&current)?;
        match &stored.pending {
            Some(pending)
                if pending.kind == Operation::Apply
                    && stored.intent == intent
                    && (digest == pending.start || digest == pending.result) =>
            {
                read = Some(stored);
            }
            None if stored.intent == intent && current == stored.after => {
                read = Some(stored);
            }
            _ => return Err(conflict(file)),
        }
    }
    let stored = if let Some(stored) = read {
        stored
    } else {
        let after = json::append_arrays(&current, "hooks", &groups)
            .map_err(|error| refuse("invalid-configuration", file, error.to_string()))?;
        if !after.valid() {
            return Err(refuse(
                "size-limit",
                file,
                "hook settings exceed the configuration limit",
            ));
        }
        Receipt {
            version: 1,
            target,
            owner: Some(OWNER.into()),
            intent,
            before: current.clone(),
            after,
            pending: None,
        }
    };
    let change = if stored.after == current {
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
        receipt: stored,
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
            return Err(conflict(file));
        }
        let mut journal = plan.receipt.clone();
        journal.pending = Some(Pending {
            kind: Operation::Apply,
            start: receipt::image_digest(&plan.current)?,
            result: receipt::image_digest(&plan.receipt.after)?,
        });
        let pending = receipt::write_receipt(&plan.path, &image, Some(&journal))?;
        fs_safe::publish(file, CONFIG_LIMIT, &plan.current, &plan.receipt.after)?;
        journal.pending = None;
        receipt::write_receipt(&plan.path, &pending, Some(&journal))?;
        Ok(())
    })
}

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
        check_owner(&stored)?;
        let current = fs_safe::read_image(file, CONFIG_LIMIT)?;
        let digest = receipt::image_digest(&current)?;
        let change = if stored.before.bytes.is_none() {
            "removed"
        } else {
            "restored"
        };
        match &stored.pending {
            Some(pending) if pending.kind == Operation::Undo && digest == pending.result => {
                receipt::write_receipt(&path, &image, None)?;
                return Ok(change);
            }
            Some(pending) if digest == pending.start || digest == pending.result => {}
            None if current == stored.after => {}
            _ => return Err(conflict(file)),
        }
        stored.pending = Some(Pending {
            kind: Operation::Undo,
            start: digest,
            result: receipt::image_digest(&stored.before)?,
        });
        let journal = receipt::write_receipt(&path, &image, Some(&stored))?;
        fs_safe::publish(file, CONFIG_LIMIT, &current, &stored.before)?;
        receipt::write_receipt(&path, &journal, None)?;
        Ok(change)
    })
}
