//! A registration must leave the other hosts' Suite entries readable.
use super::{inspect_entry, origin, pending, scan};
use crate::{
    Refusal, Result, fs_safe,
    receipt::{CONFIG_LIMIT, Image, Receipt, Target},
    refuse,
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Only the resolved target and undo command need to survive a preview step.
pub(super) struct Registration {
    target: Target,
    undo: String,
}

impl Registration {
    pub fn new(target: &Target, stored: &Receipt) -> Self {
        Self {
            target: target.clone(),
            undo: pending::undo_command(stored),
        }
    }

    fn shares_file(&self, target: &Target) -> bool {
        self.target.file == target.file && !origin::same_container(target, &self.target)
    }
}

fn conflict(target: &Target, hosts: &str, commands: &str) -> Error {
    refuse(
        "invalid-configuration",
        &target.file,
        format!(
            "{} shares this file with {hosts}. Their server containers conflict. Point the host homes at different directories or undo the conflicting registrations first. Run {commands}",
            target.host
        ),
    )
}

/// A workspace tool can skip an unowned replacement before Preview::accept.
/// Mirror the strict receipt lookup even for a registration still in memory.
pub(super) fn check_name(target: &Target, staged: &[Registration]) -> Result<()> {
    if let Some(other) = staged
        .iter()
        .find(|r| r.target.name == target.name && r.shares_file(target))
    {
        return Err(conflict(target, &other.target.host, &other.undo));
    }
    Ok(())
}

/// Reuse the pending-operation scan, under the config lock for an apply.
pub(super) fn check(
    target: &Target,
    current: &Image,
    after: &Image,
    others: &[scan::Candidate],
    staged: &[Registration],
    resuming: Option<&Receipt>,
) -> Result<()> {
    if current == after {
        return Ok(());
    }
    let mut hosts = BTreeSet::new();
    let mut commands = BTreeSet::new();
    let mut check_entry = |other: &Target, undo: String| {
        // A missing key and two competing keys both fail the owning codec.
        if !matches!(inspect_entry(other, Some(after)), Ok(Some(_))) {
            hosts.insert(other.host.clone());
            commands.insert(undo);
        }
    };
    for entry in staged.iter().filter(|r| r.shares_file(target)) {
        check_entry(&entry.target, entry.undo.clone());
    }
    for candidate in others {
        if !origin::same_container(target, &candidate.target)
            && let Some(stored) = candidate.live(current)
        {
            check_entry(&stored.target, pending::undo_command(&stored));
        }
    }
    if !hosts.is_empty() {
        let mut steps = commands.into_iter().collect::<Vec<_>>().join(", then ");
        // A pending apply holds the file against the other host's undo.
        if let Some(stored) = resuming {
            steps = format!(
                "{} to cancel the interrupted apply, then {steps}",
                pending::undo_command(stored)
            );
        }
        return Err(conflict(
            target,
            &hosts.into_iter().collect::<Vec<_>>().join(" and "),
            &steps,
        ));
    }
    Ok(())
}

/// Receipt paths encode file and server, not host. An exact-name collision
/// fails the strict owner read before planning. Only improve that diagnostic
/// for a validated live Suite registration. Never accept the other receipt.
pub(super) fn collision(
    error: Error,
    target: &Target,
    directory: &Path,
    legacy: &[PathBuf],
) -> Error {
    if error
        .downcast_ref::<Refusal>()
        .is_some_and(|r| r.code == "invalid-receipt")
        && let Ok(candidates) = scan::for_file(target, legacy, directory)
        && let Some(candidate) = candidates.iter().find(|c| c.target.name == target.name)
        && !origin::same_container(target, &candidate.target)
        && let Ok(current) = fs_safe::read_image(&target.file, CONFIG_LIMIT)
        && let Some(stored) = candidate.live(&current)
    {
        return conflict(target, &stored.target.host, &pending::undo_command(&stored));
    }
    error
}
