//! Read-only planning in sync order. Only a successful step can supply the
//! before image for another entry, including one reached through another host.
use super::{
    Change, Plan, Recovery, assert_suite_owner, find_receipt, host_guard, legacy_baseline, origin,
    owned::{refresh_owned, restore_owned, resume},
    pending, plan_images, shared, target,
};
use crate::{
    Result, fs_safe,
    paths::HostPaths,
    receipt::{self, CONFIG_LIMIT, Image, Receipt, Target},
    receipt_legacy, refuse,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Preview {
    files: BTreeMap<PathBuf, Image>,
    settled: Vec<Target>,
    registrations: Vec<shared::Registration>,
}

impl Preview {
    pub fn plan(
        &self,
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
        if let Some(directory) = paths.suite_receipts.as_deref() {
            assert_suite_owner(&target, Some(directory), owner)
                .map_err(|error| shared::collision(error, &target, directory, &[]))?;
        }
        host_guard(
            &target,
            entry.as_ref(),
            paths
                .refusals
                .iter()
                .filter(|item| item.host == host && item.code == "opencode-config-route")
                .map(|item| item.variable.clone()),
        )?;
        let before = match self.files.get(&target.file) {
            Some(image) => image.clone(),
            None => fs_safe::read_image(&target.file, CONFIG_LIMIT)?,
        };
        let (after, change) = plan_images(&target, &before, entry.as_ref())?;
        if change != Change::Unchanged {
            shared::check_name(&target, &self.registrations)?;
        }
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

    /// Check the same operation as the writer, without taking a lock or
    /// publishing either file. A resume uses the journal's actual bytes.
    pub fn accept(&mut self, plan: Plan, directory: &Path) -> Result<Change> {
        fs_safe::check_config_lock(&plan.target.file)?;
        let (_, _, step) = prepare(
            &plan,
            directory,
            &plan.before,
            plan.after.clone(),
            plan.change,
            self,
        )?;
        let receipt = match step {
            Step::Unchanged => return Ok(plan.change),
            Step::Resume { stored, .. } => {
                self.settled.push(stored.target.clone());
                stored
            }
            Step::Register { completed, .. } => completed,
        };
        if receipt.owner.as_deref() == Some("asuite") && plan.entry.is_some() {
            self.registrations
                .push(shared::Registration::new(&plan.target, &receipt));
        }
        self.files.insert(plan.target.file, receipt.after);
        Ok(plan.change)
    }
}

pub(super) enum Step {
    Unchanged,
    Resume {
        stored: Receipt,
        backup: Recovery,
        done: bool,
    },
    Register {
        previous: Option<Receipt>,
        completed: Receipt,
    },
}

/// The writer supplies the images it read and recomputed under the lock.
pub(super) fn prepare(
    plan: &Plan,
    directory: &Path,
    current: &Image,
    after: Image,
    change: Change,
    preview: &Preview,
) -> Result<(PathBuf, Image, Step)> {
    let target = &plan.target;
    let (path, image, previous) = find_receipt(directory, target, &plan.legacy_paths)
        .map_err(|error| shared::collision(error, target, directory, &plan.legacy_paths))?;
    let others = pending::check_apply(
        plan,
        directory,
        current,
        change,
        previous.as_ref(),
        &preview.settled,
    )?;
    let mut refreshed = None;
    let previous = match previous {
        Some(mut stored) => {
            if let Some(pending) = stored.pending.take() {
                let (backup, done) = resume(plan, &path, &stored, &pending, current, &after)?;
                if !done {
                    shared::check(
                        target,
                        current,
                        &stored.after,
                        &others,
                        &preview.registrations,
                        Some(&stored),
                    )?;
                }
                return Ok((
                    path,
                    image,
                    Step::Resume {
                        stored,
                        backup,
                        done,
                    },
                ));
            }
            if change == Change::Unchanged && stored.owner == plan.owner {
                refreshed = refresh_owned(plan, &stored, current)?;
                if refreshed.is_none() && stored.intent == plan.intent {
                    return Ok((path, image, Step::Unchanged));
                }
            }
            Some(stored)
        }
        None => None,
    };
    if current != &plan.before || after != plan.after {
        return Err(refuse(
            "changed-since-preview",
            &target.file,
            "configuration changed since preview; generate a fresh plan",
        ));
    }
    if let Some(completed) = refreshed {
        return Ok((
            path,
            image,
            Step::Register {
                previous,
                completed,
            },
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
        return Ok((path, image, Step::Unchanged));
    }
    let baseline = if let Some(previous) = &previous {
        restore_owned(target, previous, current)?
    } else if let Some(legacy) = &legacy {
        legacy_baseline(target, legacy, current)?
    } else {
        current.clone()
    };
    shared::check(
        target,
        current,
        &after,
        &others,
        &preview.registrations,
        None,
    )?;
    let origin = origin::first(plan, directory, previous.as_ref(), &baseline)?;
    let completed = Receipt {
        version: 1,
        target: previous
            .as_ref()
            .map_or_else(|| target.clone(), |receipt| receipt.target.clone()),
        owner: plan.owner.clone(),
        intent: plan.intent.clone(),
        before: baseline,
        after,
        origin,
        pending: None,
    };
    Ok((
        path,
        image,
        Step::Register {
            previous,
            completed,
        },
    ))
}
