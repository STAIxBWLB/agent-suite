//! An unfinished entry operation needs the entire host file to stay at
//! its start or result until the journal is settled.
use super::{Change, Plan, at_result, inspect_entry, recovery, remove_recovery, scan};
use crate::{
    Refusal, Result,
    receipt::{self, Image, Operation, Pending, Receipt, Target},
    refuse,
};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub enum Launcher {
    Shim(String),
    Binary(String),
}

/// Read the recorded command, including hosts which put argv in command.
pub fn recorded_launcher(receipt: &Receipt) -> Option<Launcher> {
    let entry = inspect_entry(&receipt.target, Some(&receipt.after))
        .ok()
        .flatten()?;
    let command = entry.get("command");
    let argv: Vec<&str> = match command.and_then(Value::as_array) {
        Some(argv) => argv.iter().filter_map(Value::as_str).collect(),
        None => std::iter::once(command.and_then(Value::as_str)?)
            .chain(
                entry
                    .get("args")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            )
            .collect(),
    };
    if let Some(position) = argv.iter().position(|argument| *argument == "mcp-shim") {
        return Some(Launcher::Shim(argv.get(position + 1)?.to_string()));
    }
    Some(Launcher::Binary(
        Path::new(argv.first()?).file_name()?.to_str()?.to_owned(),
    ))
}

fn tool(receipt: &Receipt) -> String {
    match recorded_launcher(receipt) {
        Some(Launcher::Shim(id) | Launcher::Binary(id)) => id,
        None => receipt.target.name.clone(),
    }
}

pub(super) fn undo_command(stored: &Receipt) -> String {
    let host = &stored.target.host;
    let id = tool(stored);
    if super::TABLE.hosts.contains_key(host)
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        format!("asuite sync --hosts {host} --tools {id} --undo")
    } else {
        "the original tool's sync command with --undo".into()
    }
}

pub(super) fn written(actual: &str, pending: &Pending) -> Option<bool> {
    if actual == pending.result {
        Some(true)
    } else {
        (actual == pending.start).then_some(false)
    }
}

/// Successful previews of resumes retire those journals only for this preview.
/// Writers always check the actual directory again under the config lock.
#[derive(Default)]
pub struct Preview {
    pub(super) settled: Vec<Target>,
}

pub(super) fn check_apply(
    plan: &Plan,
    directory: &Path,
    current: &Image,
    change: Change,
    own: Option<&Receipt>,
    settled: &[Target],
) -> Result<()> {
    // Completing an already published result only retires the journal.
    // At the start the recorded result may differ from a fresh plan.
    if let Some(pending) = own.and_then(|stored| stored.pending.as_ref()) {
        if receipt::image_digest(current)? == pending.result {
            return Ok(());
        }
    } else if change == Change::Unchanged {
        return Ok(());
    }
    check(
        &plan.target,
        &plan.legacy_paths,
        directory,
        current,
        own,
        settled,
    )
}

fn check(
    target: &Target,
    legacy: &[PathBuf],
    directory: &Path,
    current: &Image,
    own: Option<&Receipt>,
    settled: &[Target],
) -> Result<()> {
    let candidates = scan::others(target, legacy, directory)?;
    let mut pending = candidates
        .iter()
        .filter(|c| c.pending && !settled.contains(&c.target))
        .peekable();
    if pending.peek().is_none() {
        return Ok(());
    }
    let actual = receipt::image_digest(current)?;
    for candidate in pending {
        // A pending marker for this file must have a valid journal. Never
        // assume a malformed one is stale.
        let Some(other) = receipt::read_receipt(&candidate.path, &candidate.target)?.1 else {
            continue;
        };
        let Some(pending) = &other.pending else {
            continue;
        };
        let Some(done) = written(&actual, pending) else {
            continue;
        };
        let host = &other.target.host;
        let id = tool(&other);
        let mut reason = format!("an interrupted sync of {id} on {host} needs this file unchanged");
        if !done
            && pending.kind == Operation::Apply
            && let Some(own) = own
            && own
                .pending
                .as_ref()
                .is_some_and(|p| p.kind == Operation::Apply && p.start == actual)
        {
            // Both sides must name the same cancellation, independently
            // of selection and iteration order.
            let cancel = if target.name < other.target.name {
                own
            } else {
                &other
            };
            reason.push_str(&format!(
                ". Two applies compete. Run {} first, then rerun the interrupted applies",
                undo_command(cancel)
            ));
        } else {
            reason.push_str(". Finish that operation first, then rerun this command");
        }
        return Err(refuse("pending-operation", &target.file, reason));
    }
    Ok(())
}

/// Settle an earlier apply before undo. With a competing journal we can
/// cancel an unwritten apply, but must stop before undoing a restored entry.
pub(super) fn prepare_undo(
    target: &Target,
    legacy: &[PathBuf],
    directory: &Path,
    current: &Image,
    path: &Path,
    image: &mut Image,
    existing: &mut Option<Receipt>,
) -> Result<bool> {
    let hold = || check(target, legacy, directory, current, None, &[]);
    let Some(stored) = existing.as_mut() else {
        hold()?;
        return Ok(false);
    };
    let Some(pending) = &stored.pending else {
        hold()?;
        return Ok(false);
    };
    let done = at_result(&target.file, path, pending, &stored.after, current)?;
    if pending.kind == Operation::Undo {
        if !done {
            hold()?;
        }
        return Ok(false);
    }
    let backup = recovery(path, &stored.target, pending)?;
    let mut cancelled = false;
    if done {
        // Today's launcher may no longer produce the old intent. The whole
        // file matches the validated result, so finish it before undoing.
        hold()?;
        stored.pending = None;
        *image = receipt::write_receipt(path, image, Some(stored))?;
    } else {
        if let Err(error) = hold() {
            if error
                .downcast_ref::<Refusal>()
                .is_none_or(|r| r.code != "pending-operation")
            {
                return Err(error);
            }
            cancelled = true;
        }
        *image = receipt::write_receipt(path, image, backup.2.as_ref())?;
        *existing = backup.2.clone();
    }
    remove_recovery(backup)?;
    Ok(cancelled)
}
