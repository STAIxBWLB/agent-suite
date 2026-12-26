//! An unfinished entry operation needs the entire host file to stay at
//! its start or result until the journal is settled.
use super::{Change, Plan, at_result, inspect_entry, recovery, remove_recovery, scan};
use crate::{
    Result,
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

/// Quotes a value for a POSIX shell when it holds anything outside
/// `[A-Za-z0-9_./-]`, so a printed step can be pasted as is.
pub fn shell_quote(value: &str) -> std::borrow::Cow<'_, str> {
    if !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./-".contains(&byte))
    {
        return value.into();
    }
    format!("'{}'", value.replace('\'', "'\\''")).into()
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
        let mut command = format!("asuite sync --hosts {host} --tools {id} --undo");
        if host == "agy" {
            // The project root is the prefix before the host's configured suffix.
            let file = &stored.target.file;
            let suffix = Path::new(&super::TABLE.hosts[host].files[0].path);
            if file.ends_with(suffix)
                && let Some(workspace) = file.ancestors().nth(suffix.components().count())
                && let Some(root) = workspace.to_str()
            {
                command.push_str(&format!(" --workspace {}", shell_quote(root)));
            } else {
                return "the original agy sync command with --undo and --workspace".into();
            }
        }
        command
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
    if let Some(hold) = blocker(
        &plan.target,
        &plan.legacy_paths,
        directory,
        current,
        own,
        settled,
    )? {
        return Err(refuse("pending-operation", &plan.target.file, hold.reason));
    }
    Ok(())
}

struct Hold {
    reason: String,
    cancel_here: bool,
    other: String,
}

fn blocker(
    target: &Target,
    legacy: &[PathBuf],
    directory: &Path,
    current: &Image,
    own: Option<&Receipt>,
    settled: &[Target],
) -> Result<Option<Hold>> {
    let candidates = scan::others(target, legacy, directory)?;
    let mut pending = candidates
        .iter()
        .filter(|c| c.pending && !settled.contains(&c.target))
        .peekable();
    if pending.peek().is_none() {
        return Ok(None);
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
        let mut cancel_here = false;
        if !done
            && let Some(own) = own
            && let Some(started) = &own.pending
            && started.start == actual
        {
            // Cancel an apply before an undo. With equal operations both
            // sides pick the same journal, regardless of selection order.
            cancel_here = (started.kind == Operation::Undo, &target.name)
                < (pending.kind == Operation::Undo, &other.target.name);
            let cancel = if cancel_here { own } else { &other };
            reason.push_str(&format!(
                ". Two operations compete. Run {} to cancel its unwritten operation first, then finish the other operation and retry",
                undo_command(cancel)
            ));
        } else {
            reason.push_str(". Finish that operation first, then rerun this command");
        }
        let next = match pending.kind {
            Operation::Undo => format!("Run {}", undo_command(&other)),
            Operation::Apply => format!("Finish the interrupted apply of {id} on {host}"),
        };
        return Ok(Some(Hold {
            reason,
            cancel_here,
            other: next,
        }));
    }
    Ok(None)
}

/// Only the selected journal can change while another entry holds the file.
/// Return a code and next step when the requested removal must wait.
pub(super) fn prepare_undo(
    target: &Target,
    legacy: &[PathBuf],
    directory: &Path,
    current: &Image,
    path: &Path,
    image: &mut Image,
    existing: &mut Option<Receipt>,
) -> Result<Option<(&'static str, String)>> {
    let hold = blocker(target, legacy, directory, current, existing.as_ref(), &[])?;
    let allow_write = || match &hold {
        Some(hold) => Err(refuse("pending-operation", &target.file, &hold.reason)),
        None => Ok(()),
    };
    let Some(stored) = existing.as_mut() else {
        allow_write()?;
        return Ok(None);
    };
    let Some(pending) = &stored.pending else {
        allow_write()?;
        return Ok(None);
    };
    let done = at_result(&target.file, path, pending, &stored.after, current)?;
    if pending.kind == Operation::Undo {
        if !done {
            if let Some(hold) = &hold
                && hold.cancel_here
            {
                // Both undos still have their original entries. Withdraw only
                // this marker so the other undo can publish its recorded bytes.
                stored.pending = None;
                receipt::write_receipt(path, image, Some(stored))?;
                return Ok(Some((
                    "undo-cancelled",
                    format!(
                        "Cancelled only the interrupted undo. The entry is still registered. {}, then rerun this undo.",
                        hold.other
                    ),
                )));
            }
            allow_write()?;
        }
        return Ok(None);
    }
    let backup = recovery(path, &stored.target, pending)?;
    let mut skipped = None;
    if done {
        // Today's launcher may no longer produce the old intent. The whole
        // file matches the validated result, so finish it before undoing.
        stored.pending = None;
        *image = receipt::write_receipt(path, image, Some(stored))?;
        if let Some(hold) = &hold {
            skipped = Some((
                "apply-completed",
                format!(
                    "Finished the interrupted apply. The entry is still registered. {}, then rerun this undo.",
                    hold.other
                ),
            ));
        }
    } else {
        if let Some(hold) = &hold {
            let step = if backup.2.is_some() {
                format!(
                    "The previous entry is still registered. {}, then rerun this undo to remove it.",
                    hold.other
                )
            } else {
                format!("{} before retrying the apply.", hold.other)
            };
            skipped = Some((
                "apply-cancelled",
                format!("Cancelled the interrupted apply. {step}"),
            ));
        }
        *image = receipt::write_receipt(path, image, backup.2.as_ref())?;
        *existing = backup.2.clone();
    }
    remove_recovery(backup)?;
    Ok(skipped)
}
