use crate::{
    Refusal, Result, fs_safe,
    hosts::{Format, TABLE},
    json,
    paths::{Environment, HostPaths},
    receipt::{self, CONFIG_LIMIT, Image, Operation, Pending, Receipt, Target},
    receipt_legacy::{self, Legacy},
    refuse, toml,
};
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Change {
    Add,
    Replace,
    Unchanged,
    Remove,
    Removed,
    Restored,
}

pub struct Plan {
    pub target: Target,
    pub change: Change,
    owner: Option<String>,
    entry: Option<Value>,
    before: Image,
    after: Image,
    intent: String,
    legacy_paths: Vec<PathBuf>,
    suite_receipts: Option<PathBuf>,
}

#[derive(Serialize)]
pub struct Outcome {
    pub file: PathBuf,
    pub receipt: PathBuf,
    pub change: Change,
    pub code: Option<&'static str>,
}

enum Codec<'a> {
    Json(json::Codec<'a>),
    Toml(toml::Codec<'a>),
}

impl<'a> Codec<'a> {
    fn new(target: &'a Target, legacy: bool) -> Self {
        match &TABLE.hosts[&target.host].format {
            Format::Json { key, aliases } => Self::Json(json::Codec {
                key,
                aliases,
                name: &target.name,
                prefer_canonical: legacy && target.host == "jcode",
            }),
            Format::Toml { table } => Self::Toml(toml::Codec {
                table,
                name: &target.name,
            }),
        }
    }

    fn read(&self, image: &Image) -> Result<Option<Value>> {
        match self {
            Self::Json(codec) => codec.read(image),
            Self::Toml(codec) => codec.read(image),
        }
    }

    fn edit(
        &self,
        image: &Image,
        value: Option<&Value>,
        keep_empty: Option<bool>,
    ) -> Result<Image> {
        match (self, keep_empty) {
            (Self::Json(codec), None) => codec.put(image, value),
            (Self::Json(codec), Some(keep_empty)) => codec.put_with_empty(image, value, keep_empty),
            (Self::Toml(codec), None) => codec.put(image, value),
            (Self::Toml(codec), Some(keep_empty)) => codec.edit(image, value, keep_empty),
        }
    }

    fn restore(
        &self,
        before: &Image,
        after: &Image,
        current: &Image,
        owned_only: bool,
    ) -> Result<Image> {
        match self {
            Self::Json(codec) => codec.restore(before, after, current, owned_only),
            Self::Toml(codec) => codec.restore(before, after, current),
        }
    }
}

fn target(paths: &HostPaths, host: &str, name: &str) -> Result<Target> {
    if let Some(refusal) = paths
        .refusals
        .iter()
        .find(|item| item.host == host && item.code != "opencode-config-route")
    {
        return Err(refuse(
            refusal.code,
            refusal.file.as_deref().unwrap_or(Path::new(host)),
            &refusal.reason,
        ));
    }
    let Some([file]) = paths.paths.get(host).map(Vec::as_slice) else {
        return Err(refuse(
            "invalid-target",
            Path::new(host),
            "select exactly one configuration path",
        ));
    };
    if !TABLE.hosts.contains_key(host) {
        return Err(refuse("invalid-target", file, "unsupported host"));
    }
    if !receipt::valid_name(name) {
        return Err(refuse(
            "invalid-entry",
            file,
            "provide a nonempty entry name of at most 256 bytes without control characters",
        ));
    }
    Ok(Target {
        host: host.into(),
        name: name.into(),
        file: file.clone(),
    })
}

fn host_guard(
    target: &Target,
    entry: Option<&Value>,
    routes: impl IntoIterator<Item = String>,
) -> Result<()> {
    if target.host == "opencode" {
        if let Some(variable) = routes.into_iter().next() {
            return Err(refuse(
                "opencode-config-route",
                &target.file,
                format!("{variable} routes OpenCode away from this file"),
            ));
        }
        let parent = target.file.parent().ok_or("missing configuration parent")?;
        for sibling in &TABLE.hosts["opencode"].files[0].merged_files {
            let sibling = parent.join(sibling);
            match std::fs::symlink_metadata(&sibling) {
                Ok(_) => {
                    return Err(refuse(
                        "opencode-merged-config",
                        &target.file,
                        format!(
                            "{} is merged with this file; consolidate the configuration",
                            sibling.display()
                        ),
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    if target.host == "jcode"
        && let Some(value) = entry
    {
        let command = value.get("command").into_iter();
        let args = value
            .get("args")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        if command
            .chain(args)
            .filter_map(Value::as_str)
            .any(|value| value.contains("${"))
        {
            return Err(refuse(
                "jcode-interpolation",
                &target.file,
                "Jcode interpolates placeholders in commands and arguments",
            ));
        }
    }
    Ok(())
}

fn assert_suite_owner(
    target: &Target,
    directory: Option<&Path>,
    owner: Option<&str>,
) -> Result<()> {
    if let Some(directory) = directory {
        let path = receipt::receipt_path(directory, target)?;
        let (_, stored) = receipt::read_receipt(&path, target).map_err(|error| {
            refuse(
                "invalid-receipt",
                &target.file,
                format!("cannot read suite receipt: {error}"),
            )
        })?;
        if stored.as_ref().and_then(|receipt| receipt.owner.as_deref()) == Some("asuite")
            && owner != Some("asuite")
        {
            return Err(refuse(
                "suite-managed",
                &target.file,
                "this entry is managed by asuite; run asuite sync",
            ));
        }
    }
    Ok(())
}

fn edit_config<T>(target: &Target, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    operation().map_err(|error| {
        if let Some(refusal) = error.downcast_ref::<Refusal>() {
            if refusal.file.as_os_str().is_empty() {
                refuse(refusal.code, &target.file, &refusal.reason)
            } else {
                error
            }
        } else {
            refuse(
                "invalid-configuration",
                &target.file,
                format!("{error}; inspect the configuration syntax and managed entry"),
            )
        }
    })
}

fn plan_images(target: &Target, before: &Image, entry: Option<&Value>) -> Result<(Image, Change)> {
    edit_config(target, || {
        let codec = Codec::new(target, false);
        let current = codec.read(before)?;
        let after = if entry.is_none() && current.is_none() {
            before.clone()
        } else {
            codec.edit(before, entry, None)?
        };
        if codec.read(&after)?.as_ref() != entry {
            return Err(refuse(
                "invalid-entry",
                &target.file,
                "codec did not produce the requested entry",
            ));
        }
        let change = if after == *before {
            Change::Unchanged
        } else if entry.is_none() {
            Change::Remove
        } else if current.is_none() {
            Change::Add
        } else {
            Change::Replace
        };
        Ok((after, change))
    })
}

pub fn plan_entry(
    paths: &HostPaths,
    host: &str,
    name: &str,
    entry: Option<Value>,
    owner: Option<&str>,
) -> Result<Plan> {
    let target = target(paths, host, name)?;
    if let Some(refusal) = &paths.suite_receipt_refusal {
        return Err(refuse(refusal.code, &target.file, &refusal.reason));
    }
    if owner.is_some_and(|owner| !receipt::valid_name(owner))
        || entry.as_ref().is_some_and(|entry| !entry.is_object())
    {
        return Err(refuse(
            "invalid-entry",
            &target.file,
            "provide a valid owner and an entry object",
        ));
    }
    if serde_json::to_vec(&entry)?.len() > CONFIG_LIMIT {
        return Err(refuse("size-limit", &target.file, "entry exceeds 8 MiB"));
    }
    assert_suite_owner(&target, paths.suite_receipts.as_deref(), owner)?;
    host_guard(
        &target,
        entry.as_ref(),
        paths
            .refusals
            .iter()
            .filter(|item| item.host == host && item.code == "opencode-config-route")
            .map(|item| item.variable.clone()),
    )?;
    let before = fs_safe::read_image(&target.file, CONFIG_LIMIT)?;
    let (after, change) = plan_images(&target, &before, entry.as_ref())?;
    let intent = receipt::digest(&(&target.host, &target.file, &target.name, &entry))?;
    Ok(Plan {
        target,
        change,
        owner: owner.map(str::to_owned),
        entry,
        before,
        after,
        intent,
        legacy_paths: paths.legacy_paths.get(host).cloned().unwrap_or_default(),
        suite_receipts: paths.suite_receipts.clone(),
    })
}

/// Whether the file is still where an interrupted operation left it, so
/// rerunning that operation with its original options can complete it.
pub fn pending_resumable(target: &Target, pending: &Pending) -> Result<bool> {
    let actual = receipt::image_digest(&fs_safe::read_image(&target.file, CONFIG_LIMIT)?)?;
    Ok(actual == pending.start || actual == pending.result)
}

/// Inspect the MCP value with the same codec used by sync. An image selects a receipt
/// snapshot; otherwise the current file is read without taking a write lock.
pub fn inspect_entry(target: &Target, image: Option<&Image>) -> Result<Option<Value>> {
    if !TABLE.hosts.contains_key(&target.host) {
        return Err(format!("unknown MCP host {}", target.host).into());
    }
    let codec = Codec::new(target, false);
    match image {
        Some(image) => codec.read(image),
        None => codec.read(&fs_safe::read_image(&target.file, CONFIG_LIMIT)?),
    }
}

pub fn read_entry_receipt(
    paths: &HostPaths,
    host: &str,
    name: &str,
    directory: &Path,
) -> Result<Option<Receipt>> {
    let target = target(paths, host, name)?;
    let legacy_paths = paths.legacy_paths.get(host).map_or(&[][..], Vec::as_slice);
    Ok(find_receipt(directory, &target, legacy_paths)?.2)
}

/// Look up the current target first, then its legacy paths in sync order.
pub fn find_receipt(
    directory: &Path,
    target: &Target,
    legacy_paths: &[PathBuf],
) -> Result<(PathBuf, Image, Option<Receipt>)> {
    let path = receipt::receipt_path(directory, target)?;
    let (image, receipt) = receipt::read_receipt(&path, target)?;
    if receipt.is_some() {
        return Ok((path, image, receipt));
    }
    for file in legacy_paths.iter().filter(|file| **file != target.file) {
        let historical = Target {
            file: file.clone(),
            ..target.clone()
        };
        let alternate = receipt::receipt_path(directory, &historical)?;
        let (image, receipt) = receipt::read_receipt(&alternate, &historical)?;
        if receipt.is_some() {
            return Ok((alternate, image, receipt));
        }
    }
    Ok((path, image, None))
}

fn outcome(target: &Target, path: PathBuf, change: Change, code: Option<&'static str>) -> Outcome {
    Outcome {
        file: target.file.clone(),
        receipt: path,
        change,
        code,
    }
}

pub fn apply_entry(plan: &Plan, directory: &Path, environment: &Environment) -> Result<Outcome> {
    let target = &plan.target;
    fs_safe::with_config_lock(&target.file, || {
        assert_suite_owner(
            target,
            plan.suite_receipts.as_deref(),
            plan.owner.as_deref(),
        )?;
        host_guard(
            target,
            plan.entry.as_ref(),
            TABLE.hosts[&target.host]
                .files
                .iter()
                .flat_map(|file| &file.route_variables)
                .filter(|key| {
                    environment
                        .get(*key)
                        .is_some_and(|value| !value.trim().is_empty())
                })
                .cloned(),
        )?;
        let current = fs_safe::read_image(&target.file, CONFIG_LIMIT)?;
        let (after, change) = plan_images(target, &current, plan.entry.as_ref())?;
        let (path, image, previous) = find_receipt(directory, target, &plan.legacy_paths)?;
        if let Some(previous) = &previous
            && let Some(pending) = &previous.pending
        {
            if pending.kind != Operation::Apply || previous.intent != plan.intent {
                let cause = if pending.kind == Operation::Apply {
                    "an interrupted apply with different options (tool version, launcher or --direct) is pending"
                } else {
                    "an interrupted undo is pending"
                };
                return Err(refuse(
                    "pending-operation",
                    &path,
                    format!(
                        "{cause}; rerun that command with its original options first, then this one"
                    ),
                ));
            }
            let backup = recovery(&path, &previous.target, pending)?;
            if !at_result(&target.file, &path, pending, &previous.after, &current)? {
                if after != previous.after {
                    return Err(refuse(
                        "pending-operation",
                        &path,
                        "pending apply image changed",
                    ));
                }
                fs_safe::publish(&target.file, CONFIG_LIMIT, &current, &after)?;
            }
            let mut completed = previous.clone();
            completed.pending = None;
            receipt::write_receipt(&path, &image, Some(&completed))?;
            remove_recovery(backup)?;
            return Ok(outcome(target, path, change, None));
        }
        if previous
            .as_ref()
            .is_some_and(|previous| previous.intent == plan.intent && previous.owner == plan.owner)
            && change == Change::Unchanged
        {
            return Ok(outcome(target, path, change, None));
        }
        if current != plan.before || after != plan.after {
            return Err(refuse(
                "changed-since-preview",
                &target.file,
                "configuration changed since preview; generate a fresh plan",
            ));
        }
        let legacy = if previous.is_none() {
            receipt_legacy::find(directory, target, &plan.legacy_paths)?
        } else {
            None
        };
        if change == Change::Unchanged
            && legacy.is_none()
            && previous
                .as_ref()
                .is_none_or(|receipt| receipt.owner == plan.owner)
        {
            return Ok(outcome(target, path, change, None));
        }
        let baseline = if let Some(previous) = &previous {
            restore_owned(target, previous, &current)?
        } else if let Some(legacy) = &legacy {
            legacy_baseline(target, legacy, &current)?
        } else {
            current.clone()
        };
        let mut completed = Receipt {
            version: 1,
            target: previous
                .as_ref()
                .map_or_else(|| target.clone(), |receipt| receipt.target.clone()),
            owner: plan.owner.clone(),
            intent: plan.intent.clone(),
            before: baseline,
            after,
            pending: None,
        };
        if change == Change::Unchanged {
            receipt::write_receipt(&path, &image, Some(&completed))?;
            return Ok(outcome(target, path, change, None));
        }
        let pending = Pending {
            kind: Operation::Apply,
            start: receipt::image_digest(&current)?,
            result: receipt::image_digest(&completed.after)?,
        };
        let backup = recovery(&path, &completed.target, &pending)?;
        if let Some(previous) = &previous {
            receipt::write_receipt(&backup.0, &backup.1, Some(previous))?;
        } else if backup.2.is_some() {
            receipt::write_receipt(&backup.0, &backup.1, None)?;
        }
        completed.pending = Some(pending);
        let journal = receipt::write_receipt(&path, &image, Some(&completed))?;
        fs_safe::publish(&target.file, CONFIG_LIMIT, &current, &completed.after)?;
        completed.pending = None;
        receipt::write_receipt(&path, &journal, Some(&completed))?;
        if previous.is_some() {
            remove_recovery(recovery(
                &path,
                &completed.target,
                &Pending {
                    kind: Operation::Apply,
                    start: receipt::image_digest(&current)?,
                    result: receipt::image_digest(&completed.after)?,
                },
            )?)?;
        }
        Ok(outcome(target, path, change, None))
    })
}

fn at_result(
    file: &Path,
    path: &Path,
    pending: &Pending,
    after: &Image,
    current: &Image,
) -> Result<bool> {
    let actual = receipt::image_digest(current)?;
    if actual == pending.start {
        return Ok(false);
    }
    if actual == pending.result {
        return Ok(true);
    }
    // Another writer changed the file mid-operation. An apply journal's
    // result is the receipt's after image, so an apply always gets the
    // restore step; the second step is reached only for an undo, whose
    // journal records the whole live file at its start (later entries and
    // edits included), so restoring an older image would drop them.
    let after = receipt::image_digest(after)?;
    let step = if pending.kind == Operation::Apply
        && (after == pending.start || after == pending.result)
    {
        format!(
            "keep a copy if the edit matters, restore the file from the after image (base64) in receipt {}; in a file the host shares, that also replaces anything the host wrote since; then rerun the command with its original options",
            path.display()
        )
    } else {
        format!(
            "undo only the foreign change so the file is again as the interrupted command left it, keeping every other entry (the pending journal in receipt {} records the expected digests), then rerun the command",
            path.display()
        )
    };
    Err(refuse(
        "pending-operation",
        file,
        format!(
            "{} changed during an interrupted operation; {step}",
            file.display()
        ),
    ))
}

fn recovery(
    path: &Path,
    target: &Target,
    pending: &Pending,
) -> Result<(PathBuf, Image, Option<Receipt>)> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".previous-{}",
        receipt::digest(&(&pending.start, &pending.result))?
    ));
    let path = PathBuf::from(name);
    let (image, receipt) = receipt::read_receipt(&path, target)?;
    if receipt
        .as_ref()
        .is_some_and(|receipt| receipt.pending.is_some())
    {
        return Err(refuse(
            "invalid-receipt",
            &path,
            "recovery receipt holds a pending operation",
        ));
    }
    Ok((path, image, receipt))
}

fn remove_recovery(backup: (PathBuf, Image, Option<Receipt>)) -> Result<()> {
    if backup.2.is_some() {
        receipt::write_receipt(&backup.0, &backup.1, None)?;
    }
    Ok(())
}

fn restore_owned(target: &Target, receipt: &Receipt, current: &Image) -> Result<Image> {
    edit_config(target, || {
        let codec = Codec::new(target, false);
        if codec.read(current)? != codec.read(&receipt.after)? {
            return Err(refuse(
                "managed-entry-changed",
                &target.file,
                "managed entry changed since installation; compare the named config with the receipt and reconcile the entry before retrying",
            ));
        }
        let next = if current.bytes == receipt.after.bytes {
            receipt.before.clone()
        } else {
            codec.restore(&receipt.before, &receipt.after, current, false)?
        };
        Ok(Image {
            mode: current.mode,
            ..next
        })
    })
}

pub fn undo_entry(
    paths: &HostPaths,
    host: &str,
    name: &str,
    directory: &Path,
    owner: Option<&str>,
) -> Result<Outcome> {
    let target = target(paths, host, name)?;
    if owner.is_some_and(|owner| !receipt::valid_name(owner)) {
        return Err(refuse(
            "invalid-entry",
            &target.file,
            "provide a valid owner and an entry object",
        ));
    }
    let known = paths.legacy_paths.get(host).map_or(&[][..], Vec::as_slice);
    let (path, _, existing) = find_receipt(directory, &target, known)?;
    if existing.is_none()
        && (owner.is_some() || receipt_legacy::find(directory, &target, known)?.is_none())
    {
        return Ok(outcome(
            &target,
            path,
            Change::Unchanged,
            Some("no-receipt"),
        ));
    }
    if let Some(refusal) = &paths.suite_receipt_refusal {
        return Err(refuse(refusal.code, &target.file, &refusal.reason));
    }
    assert_suite_owner(&target, paths.suite_receipts.as_deref(), owner)?;
    fs_safe::with_config_lock(&target.file, || {
        assert_suite_owner(&target, paths.suite_receipts.as_deref(), owner)?;
        let (path, mut image, mut existing) = find_receipt(directory, &target, known)?;
        let current = fs_safe::read_image(&target.file, CONFIG_LIMIT)?;
        if let Some(stored) = &existing {
            if owner.is_some() && stored.owner.as_deref() != owner {
                return Err(refuse(
                    "invalid-receipt",
                    &target.file,
                    "receipt belongs to another writer",
                ));
            }
            if let Some(pending) = &stored.pending
                && pending.kind == Operation::Apply
            {
                if receipt::image_digest(&current)? != pending.start {
                    // At the apply's result the apply can be retried; any
                    // other image is a foreign edit, refused with its recovery.
                    at_result(&target.file, &path, pending, &stored.after, &current)?;
                    return Err(refuse(
                        "pending-operation",
                        &path,
                        "rerun the interrupted apply with its original options (asuite sync --apply for this host and tool, with the same --direct and --workspace), then the undo",
                    ));
                }
                let backup = recovery(&path, &stored.target, pending)?;
                image = receipt::write_receipt(&path, &image, backup.2.as_ref())?;
                existing = backup.2.clone();
                remove_recovery(backup)?;
            }
        }
        let Some(stored) = existing else {
            return if owner.is_none() {
                undo_legacy(&target, directory, known, &current, path)
            } else {
                Ok(outcome(
                    &target,
                    path,
                    Change::Unchanged,
                    Some("no-receipt"),
                ))
            };
        };
        let codec = Codec::new(&target, false);
        let read = |image| edit_config(&target, || codec.read(image));
        let change = if read(&stored.before)?.is_some() {
            Change::Restored
        } else {
            Change::Removed
        };
        if let Some(pending) = &stored.pending
            && at_result(&target.file, &path, pending, &stored.after, &current)?
        {
            receipt::write_receipt(&path, &image, None)?;
            return Ok(outcome(&target, path, change, None));
        }
        if read(&current)?.is_none() && read(&stored.after)?.is_some() {
            if owner.is_some() {
                return Err(refuse(
                    "managed-entry-changed",
                    &target.file,
                    format!(
                        "managed entry was removed from {} since installation; restore just the installed entry from the after image in receipt {} and retry undo",
                        target.file.display(),
                        path.display()
                    ),
                ));
            }
            receipt::write_receipt(&path, &image, None)?;
            return Ok(outcome(
                &target,
                path,
                Change::Unchanged,
                Some("entry-already-absent"),
            ));
        }
        let restored = restore_owned(&target, &stored, &current)?;
        let pending = Pending {
            kind: Operation::Undo,
            start: receipt::image_digest(&current)?,
            result: receipt::image_digest(&restored)?,
        };
        let journal = if let Some(previous) = &stored.pending {
            if previous.result != pending.result {
                return Err(refuse(
                    "pending-operation",
                    &path,
                    "pending undo image changed",
                ));
            }
            image
        } else {
            receipt::write_receipt(
                &path,
                &image,
                Some(&Receipt {
                    pending: Some(pending),
                    ..stored
                }),
            )?
        };
        fs_safe::publish(&target.file, CONFIG_LIMIT, &current, &restored)?;
        receipt::write_receipt(&path, &journal, None)?;
        Ok(outcome(&target, path, change, None))
    })
}

fn legacy_prior(codec: &Codec<'_>, legacy: &Legacy, mode: u32) -> Result<Option<Value>> {
    match legacy {
        Legacy::Memory { before, .. } => codec.read(before),
        Legacy::Entry {
            prior, prior_toml, ..
        } => match prior_toml {
            Some(text) => Ok(Some(
                codec
                    .read(&Image::new(text, mode))?
                    .ok_or("prior TOML block has no managed entry")?,
            )),
            None => Ok(prior.clone()),
        },
    }
}

fn legacy_baseline(target: &Target, legacy: &Legacy, current: &Image) -> Result<Image> {
    edit_config(target, || {
        let codec = Codec::new(target, true);
        let live = codec.read(current)?;
        let prior = legacy_prior(&codec, legacy, current.mode)?;
        if live.is_none() || live == prior {
            return Ok(current.clone());
        }
        let installed = match legacy {
            Legacy::Memory { after, .. } => codec.read(after)?.filter(Value::is_object),
            Legacy::Entry { installed, .. } => Some(installed.clone()),
        };
        if installed.is_none() {
            return Err(refuse(
                "invalid-receipt",
                &target.file,
                "legacy receipt has no installed MCP entry; inspect the original receipt",
            ));
        }
        if live != installed {
            return Err(refuse(
                "managed-entry-changed",
                &target.file,
                "legacy managed entry changed since installation",
            ));
        }
        Ok(match legacy {
            Legacy::Memory { before, after, .. } => Image {
                mode: current.mode,
                ..codec.restore(before, after, current, true)?
            },
            Legacy::Entry {
                key_existed,
                existed,
                ..
            } => {
                let restored = codec.edit(current, prior.as_ref(), Some(*key_existed))?;
                let text = restored.text("")?;
                let empty = match codec {
                    Codec::Toml(_) => text.trim().is_empty(),
                    Codec::Json(_) => serde_json::from_str::<Value>(&text)
                        .is_ok_and(|value| value.as_object().is_some_and(|map| map.is_empty())),
                };
                if !existed && empty {
                    Image {
                        bytes: None,
                        mode: current.mode,
                    }
                } else {
                    restored
                }
            }
        })
    })
}

fn undo_legacy(
    target: &Target,
    directory: &Path,
    paths: &[PathBuf],
    current: &Image,
    default_path: PathBuf,
) -> Result<Outcome> {
    let Some(legacy) = receipt_legacy::find(directory, target, paths)? else {
        return Ok(outcome(
            target,
            default_path,
            Change::Unchanged,
            Some("no-receipt"),
        ));
    };
    let codec = Codec::new(target, true);
    let prior = edit_config(target, || legacy_prior(&codec, &legacy, current.mode))?;
    let live = edit_config(target, || codec.read(current))?;
    let path = legacy.path().to_owned();
    if live.is_none() || live == prior {
        return Ok(outcome(
            target,
            path,
            Change::Unchanged,
            Some(if live.is_none() {
                "entry-already-absent"
            } else {
                "entry-already-restored"
            }),
        ));
    }
    let restored = legacy_baseline(target, &legacy, current)?;
    fs_safe::publish(&target.file, CONFIG_LIMIT, current, &restored)?;
    Ok(outcome(
        target,
        path,
        if prior.is_none() {
            Change::Removed
        } else {
            Change::Restored
        },
        None,
    ))
}
