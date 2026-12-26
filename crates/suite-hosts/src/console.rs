use crate::{
    Result, fs_safe, json,
    paths::canonical,
    receipt::{self, CONFIG_LIMIT, Image, Operation, Pending, Receipt, Target},
    refuse,
};
use serde::Serialize;
use std::path::{Path, PathBuf};

const OWNER: &str = "asuite";

#[derive(Serialize)]
pub struct Plugin {
    pub api: u32,
    pub tool: String,
    pub module: PathBuf,
    pub sha256: String,
}

pub struct Plan {
    pub file: PathBuf,
    pub change: &'static str,
    path: PathBuf,
    prior_receipt: Image,
    before: Image,
    after: Image,
    receipt: Receipt,
}

pub fn root(hub: &Path) -> Result<PathBuf> {
    Ok(canonical(hub)?.join("console/plugins"))
}

/// Where the console reads the workspace of a plugin, next to the `plugins`
/// directory that [`root`] names.
pub fn workspaces_root(plugins: &Path) -> PathBuf {
    plugins.with_file_name("workspaces")
}

/// Refuse an explicit arev takeover until the upstream writer releases its slot.
pub fn check_arev_takeover(hub: &Path) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::{fs, io, path::Component};

    // arev resolves the absolute manifest lexically before hashing it.
    // See contracts/fixtures/arev-setup/setup.ts at v0.20.1.
    let mut home = PathBuf::from("/");
    for component in hub.components() {
        match component {
            Component::Normal(segment) => home.push(segment),
            Component::ParentDir => {
                home.pop();
            }
            _ => {}
        }
    }
    let manifest = home.join("console/plugins/arev.json");
    let key = format!(
        "{:x}",
        Sha256::digest(manifest.to_string_lossy().as_bytes())
    );
    let receipt = home
        .join("setup")
        .join(format!("console-{}.json", &key[..16]));
    match fs::symlink_metadata(&receipt) {
        Ok(_) => Err(refuse(
            "arev-setup-receipt",
            &manifest,
            "the console slot still has an arev setup receipt",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn target(root: &Path, tool: &str) -> Result<Target> {
    if tool.is_empty()
        || !tool
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(
            "invalid console plugin tool ID; check the package manifest and catalog slot".into(),
        );
    }
    Ok(Target {
        host: "console".into(),
        file: root.join(format!("{tool}.json")),
        name: tool.into(),
    })
}

pub fn owned_by_package(root: &Path, directory: &Path, tool: &str, package: &Path) -> Result<bool> {
    // A slot with an interrupted undo is not refreshed implicitly: only
    // `asuite sync --undo` finishes it, or an explicit apply plans over it.
    Ok(!pending_undo(root, directory, tool)? && registered_by(root, directory, tool, package)?)
}

/// Whether the slot has an asuite receipt for a module of `package`, also while
/// its undo is interrupted.
pub fn registered_by(root: &Path, directory: &Path, tool: &str, package: &Path) -> Result<bool> {
    let target = target(root, tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    let (_, stored) = receipt::read_receipt(&path, &target)?;
    let Some(stored) = stored.filter(|receipt| receipt.owner.as_deref() == Some(OWNER)) else {
        return Ok(false);
    };
    let manifest: serde_json::Value = serde_json::from_str(&stored.after.text("{}")?)?;
    Ok(manifest["module"]
        .as_str()
        .is_some_and(|module| Path::new(module).starts_with(package)))
}

/// Whether the slot has an asuite receipt with an interrupted undo, which
/// `undo` finishes or resumes.
pub fn pending_undo(root: &Path, directory: &Path, tool: &str) -> Result<bool> {
    let target = target(root, tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    let (_, stored) = receipt::read_receipt(&path, &target)?;
    Ok(stored.is_some_and(|receipt| {
        receipt.owner.as_deref() == Some(OWNER)
            && receipt
                .pending
                .as_ref()
                .is_some_and(|pending| pending.kind == Operation::Undo)
    }))
}

/// Whether an interrupted undo of the slot already published its result:
/// the live manifest matches the journal's result, so only clearing the
/// receipt remains.
pub fn undo_at_result(root: &Path, directory: &Path, tool: &str) -> Result<bool> {
    let target = target(root, tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    let (_, stored) = receipt::read_receipt(&path, &target)?;
    let Some(pending) = stored
        .filter(|receipt| receipt.owner.as_deref() == Some(OWNER))
        .and_then(|receipt| receipt.pending)
        .filter(|pending| pending.kind == Operation::Undo)
    else {
        return Ok(false);
    };
    let live = fs_safe::read_image(&target.file, CONFIG_LIMIT)?;
    Ok(receipt::image_digest(&live)? == pending.result)
}

/// The step that restores a console manifest to its receipt's before image.
/// Receipt images are base64; a first install has no before image, so the
/// restore means deleting the manifest.
pub fn restore_before_step(receipt: &Path) -> String {
    format!(
        "restore the manifest from the before image (base64) in receipt {}, or delete the manifest when that image is absent (a first install)",
        receipt.display()
    )
}

/// Another writer changed the manifest during an interrupted operation.
/// Restoring the receipt's after image (an apply's result) or before image
/// (an undo's result) lets the operation be finished.
fn foreign_edit(
    file: &Path,
    receipt_path: &Path,
    kind: &Operation,
) -> Box<dyn std::error::Error + Send + Sync> {
    // The image that matches the journal's result: an apply's after image,
    // an undo's before image (then undo only clears the receipt).
    let (restore, next) = match kind {
        Operation::Apply => (
            format!(
                "restore the manifest from the after image (base64) in receipt {}",
                receipt_path.display()
            ),
            "rerun the command",
        ),
        Operation::Undo => (
            restore_before_step(receipt_path),
            "rerun asuite sync --hosts console --undo with --tools naming the package that provides this slot",
        ),
    };
    refuse(
        "pending-operation",
        file,
        format!(
            "{} changed during an interrupted console {}; keep a copy if the edit matters, {restore}, then {next}",
            file.display(),
            if *kind == Operation::Apply {
                "apply"
            } else {
                "undo"
            }
        ),
    )
}

/// The receipt of an interrupted undo whose manifest another writer changed
/// (it matches neither the journal's start nor its result): `undo` refuses
/// until the manifest is restored from that receipt's before image.
pub fn pending_undo_conflict(root: &Path, directory: &Path, tool: &str) -> Result<Option<PathBuf>> {
    let target = target(root, tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    let (_, stored) = receipt::read_receipt(&path, &target)?;
    let Some(pending) = stored
        .filter(|receipt| receipt.owner.as_deref() == Some(OWNER))
        .and_then(|receipt| receipt.pending)
        .filter(|pending| pending.kind == Operation::Undo)
    else {
        return Ok(None);
    };
    let live = receipt::image_digest(&fs_safe::read_image(&target.file, CONFIG_LIMIT)?)?;
    Ok((live != pending.start && live != pending.result).then_some(path))
}

pub fn plan(root: &Path, directory: &Path, plugin: &Plugin, repair_drift: bool) -> Result<Plan> {
    let target = target(root, &plugin.tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    let (prior_receipt, previous) = receipt::read_receipt(&path, &target)?;
    let before = fs_safe::read_image(&target.file, CONFIG_LIMIT)?;
    if let Some(previous) = &previous
        && previous.owner.as_deref() != Some(OWNER)
    {
        return Err(refuse(
            "invalid-receipt",
            &target.file,
            "console receipt belongs to another writer",
        ));
    }
    let file = target.file.clone();
    let desired = serde_json::to_value(plugin)?;
    let fields = desired.as_object().ok_or("invalid plugin fields")?;
    let intent = receipt::digest(&(&target.host, &target.file, &target.name, &desired))?;
    if let Some(previous) = &previous
        && let Some(pending) = &previous.pending
    {
        let live = receipt::image_digest(&before)?;
        if pending.kind == Operation::Undo && live == pending.result {
            // Never re-add what the user undid; finishing the undo clears it.
            return Err(refuse(
                "pending-operation",
                &file,
                "an interrupted console undo already restored this manifest; finish it with asuite sync --hosts console --undo and --tools naming the package that provides this slot, then apply again",
            ));
        }
        if live != pending.start && live != pending.result {
            return Err(foreign_edit(&file, &path, &pending.kind));
        }
        if pending.kind == Operation::Apply && previous.intent == intent {
            let change = if before == previous.after {
                "unchanged"
            } else if before.bytes.is_none() {
                "add"
            } else {
                "replace"
            };
            return Ok(Plan {
                file,
                change,
                path,
                prior_receipt,
                before,
                after: previous.after.clone(),
                receipt: previous.clone(),
            });
        }
        // The interrupted operation left either its start or its result in
        // place, both owned by asuite: plan the current intent over it and
        // keep the original before image.
    }
    if let Some(previous) = &previous
        && previous.pending.is_none()
        && !repair_drift
        && before != previous.after
    {
        return Err(refuse(
            "managed-entry-changed",
            &file,
            "console manifest changed since installation; preview asuite sync --hosts console and apply the intended replacement",
        ));
    }
    if let Some(existing) = before.decode()? {
        let existing: serde_json::Value = serde_json::from_slice(&existing)
            .map_err(|error| refuse("invalid-configuration", &file, error.to_string()))?;
        if existing["tool"].as_str() != Some(&plugin.tool) {
            return Err(refuse(
                "invalid-configuration",
                &file,
                "console manifest belongs to another tool",
            ));
        }
    }
    let after = json::patch_root(&before, fields)
        .map_err(|error| refuse("invalid-configuration", &file, error.to_string()))?;
    let change = if before == after {
        "unchanged"
    } else if before.bytes.is_none() {
        "add"
    } else {
        "replace"
    };
    let baseline = previous.map_or_else(|| before.clone(), |receipt| receipt.before);
    let receipt = Receipt {
        version: 1,
        target,
        owner: Some(OWNER.into()),
        intent,
        before: baseline,
        after: after.clone(),
        origin: None,
        pending: None,
    };
    Ok(Plan {
        file,
        change,
        path,
        prior_receipt,
        before,
        after,
        receipt,
    })
}

/// Plan the workspace file of one plugin, or its removal without a workspace.
/// `None` means that Suite does not own the slot: there is nothing to remove, or
/// a file without a receipt, which is never adopted.
///
/// The file has no content besides the setting, so an interrupted operation is
/// planned over and a file that someone deleted is written again.
pub fn plan_workspace(
    root: &Path,
    directory: &Path,
    tool: &str,
    workspace: Option<&str>,
) -> Result<Option<Plan>> {
    let target = target(root, tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    let (prior_receipt, previous) = receipt::read_receipt(&path, &target)?;
    // The presence is enough here: a file of someone else is never read, and
    // one that appears later does not match the plan.
    if previous.is_none()
        && (workspace.is_none() || fs_safe::check_path(&target.file, false)?.is_some())
    {
        return Ok(None);
    }
    let before = if previous.is_none() {
        Image::absent()
    } else {
        fs_safe::read_image(&target.file, CONFIG_LIMIT)?
    };
    match &previous {
        None => {}
        Some(previous) => {
            if previous.owner.as_deref() != Some(OWNER) {
                return Err(refuse(
                    "invalid-receipt",
                    &target.file,
                    "console workspace receipt belongs to another writer",
                ));
            }
            let live = receipt::image_digest(&before)?;
            let written = before.bytes.is_none()
                || previous.pending.as_ref().map_or_else(
                    || before == previous.after,
                    |pending| live == pending.start || live == pending.result,
                );
            if !written {
                return Err(refuse(
                    "managed-entry-changed",
                    &target.file,
                    format!(
                        "{} changed since Suite wrote it; keep a copy if the edit matters, delete the file, then rerun the command",
                        target.file.display()
                    ),
                ));
            }
        }
    }
    let after = match workspace {
        Some(workspace) => {
            let content = serde_json::json!({ "api": 1, "workspace": workspace });
            Image::new(
                format!("{}\n", serde_json::to_string_pretty(&content)?),
                0o600,
            )
        }
        None => Image::absent(),
    };
    let change = if workspace.is_none() {
        "remove"
    } else if before == after {
        "unchanged"
    } else if before.bytes.is_none() {
        "add"
    } else {
        "replace"
    };
    Ok(Some(Plan {
        file: target.file.clone(),
        change,
        path,
        prior_receipt,
        before,
        receipt: Receipt {
            version: 1,
            intent: receipt::digest(&(&target.host, &target.file, &target.name, workspace))?,
            target,
            owner: Some(OWNER.into()),
            before: Image::absent(),
            after: after.clone(),
            origin: None,
            pending: None,
        },
        after,
    }))
}

/// The console ignores the workspaces in a directory that others can write to
/// or own, and reports it for every plugin. A missing one is created private.
pub fn check_console_reads(root: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid has no preconditions and cannot fail.
    let user = unsafe { libc::getuid() };
    match fs_safe::check_path(root, true)? {
        Some(directory) if directory.uid() != user || directory.mode() & 0o022 != 0 => Err(refuse(
            "unsafe-path",
            root,
            "the console ignores a workspace directory that others own or can write to; make it yours with mode 0700, then rerun the command",
        )),
        _ => Ok(()),
    }
}

/// The operation that settles a workspace file that Suite wrote and that does
/// not match the setting: the interrupted one, or an apply.
pub fn workspace_skew(
    root: &Path,
    directory: &Path,
    tool: &str,
    workspace: Option<&str>,
) -> Result<Option<Operation>> {
    let target = target(root, tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    let Some(stored) = receipt::read_receipt(&path, &target)?.1 else {
        return Ok(None);
    };
    if let Some(pending) = stored.pending {
        return Ok(Some(pending.kind));
    }
    check_console_reads(root)?;
    Ok(plan_workspace(root, directory, tool, workspace)?
        .is_some_and(|plan| plan.change != "unchanged")
        .then_some(Operation::Apply))
}

pub fn apply(plan: Plan) -> Result<()> {
    let file = plan.file.clone();
    fs_safe::with_config_lock(&file, || write(plan))
}

/// [`apply`] for a file that only Suite writes. The caller holds the store
/// lock, so it needs no lock file, which a killed writer would leave in the
/// way of the retry.
pub fn apply_unshared(plan: Plan) -> Result<()> {
    write(plan)
}

fn write(plan: Plan) -> Result<()> {
    let (image, existing) = receipt::read_receipt(&plan.path, &plan.receipt.target)?;
    if image != plan.prior_receipt || fs_safe::read_image(&plan.file, CONFIG_LIMIT)? != plan.before
    {
        return Err(refuse(
            "changed-since-preview",
            &plan.file,
            "console manifest or receipt changed since preview",
        ));
    }
    if plan.change == "unchanged"
        && existing
            .as_ref()
            .is_some_and(|receipt| receipt.pending.is_none() && receipt == &plan.receipt)
    {
        return Ok(());
    }
    let mut completed = plan.receipt.clone();
    completed.pending = None;
    let mut journal = completed.clone();
    let remove = plan.change == "remove";
    journal.pending = Some(Pending {
        kind: if remove {
            Operation::Undo
        } else {
            Operation::Apply
        },
        start: receipt::image_digest(&plan.before)?,
        result: receipt::image_digest(&plan.after)?,
    });
    let pending = receipt::write_receipt(&plan.path, &image, Some(&journal))?;
    if let Err(error) = fs_safe::publish(&plan.file, CONFIG_LIMIT, &plan.before, &plan.after) {
        fs_safe::publish(&plan.path, receipt::RECEIPT_LIMIT, &pending, &image)?;
        return Err(error);
    }
    match receipt::write_receipt(&plan.path, &pending, (!remove).then_some(&completed)) {
        Ok(_) => Ok(()),
        Err(error) => {
            fs_safe::publish(&plan.file, CONFIG_LIMIT, &plan.after, &plan.before)?;
            fs_safe::publish(&plan.path, receipt::RECEIPT_LIMIT, &pending, &image)?;
            Err(error)
        }
    }
}

pub fn undo(root: &Path, directory: &Path, tool: &str) -> Result<&'static str> {
    let target = target(root, tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    if receipt::read_receipt(&path, &target)?.1.is_none() {
        return Ok("unchanged");
    }
    fs_safe::with_config_lock(&target.file, || {
        undo_unshared(root, directory, tool, || true)
    })
}

/// [`undo`] for a file that only Suite writes, see [`apply_unshared`].
///
/// `dependents` runs once the file is undone and removes what belongs to the
/// slot. The journal stays until it returns true, so that an undo that stops
/// anywhere is still reported as one.
pub fn undo_unshared(
    root: &Path,
    directory: &Path,
    tool: &str,
    dependents: impl FnOnce() -> bool,
) -> Result<&'static str> {
    let target = target(root, tool)?;
    let path = receipt::receipt_path(directory, &target)?;
    let (image, Some(mut stored)) = receipt::read_receipt(&path, &target)? else {
        return Ok("unchanged");
    };
    if stored.owner.as_deref() != Some(OWNER) {
        return Err(refuse(
            "invalid-receipt",
            &target.file,
            "console receipt belongs to another writer",
        ));
    }
    let current = fs_safe::read_image(&target.file, CONFIG_LIMIT)?;
    let change = if stored.before.bytes.is_none() {
        "removed"
    } else {
        "restored"
    };
    let digest = receipt::image_digest(&current)?;
    let mut interrupted_apply = false;
    if let Some(pending) = &stored.pending {
        if pending.kind == Operation::Undo && digest == pending.result {
            if dependents() {
                receipt::write_receipt(&path, &image, None)?;
            }
            return Ok(change);
        }
        if digest != pending.start && digest != pending.result {
            return Err(foreign_edit(&target.file, &path, &pending.kind));
        }
        // An interrupted apply left its start or result; an undo that
        // stopped after its journal left its start. Both are owned.
        interrupted_apply = pending.kind == Operation::Apply || digest == pending.start;
    }
    if !interrupted_apply && current != stored.after {
        return Err(refuse(
            "managed-entry-changed",
            &target.file,
            "console manifest changed since installation; preview asuite sync --hosts console and apply the intended replacement",
        ));
    }
    stored.pending = Some(Pending {
        kind: Operation::Undo,
        start: digest,
        result: receipt::image_digest(&stored.before)?,
    });
    let journal = receipt::write_receipt(&path, &image, Some(&stored))?;
    fs_safe::publish(&target.file, CONFIG_LIMIT, &current, &stored.before)?;
    if dependents() {
        receipt::write_receipt(&path, &journal, None)?;
    }
    Ok(change)
}
