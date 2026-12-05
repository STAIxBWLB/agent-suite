//! The one user service: declared services, the unit that runs them, and
//! the runner that restarts a declared service when it exits.

use crate::systemd;
use serde::Serialize;
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use suite_catalog::{Result, catalog::Catalog};
use suite_hosts::receipt::{self, Image, Receipt};

/// The launchd label; the systemd unit is `agent-suite.service`.
pub const LABEL: &str = "ai.staix.agent-suite";

mod config;
mod runner;
mod unit;

pub use config::{Service, load_config};
pub use runner::run;
use unit::*;
pub use unit::{Manager, Plan, Probe};

pub struct Paths<'a> {
    pub user_home: &'a Path,
    pub suite_home: &'a Path,
    /// The `PATH` written into the unit.
    pub search_path: &'a str,
    /// `AGENTHUB_HOME` when the enabling shell set it.
    pub hub_home: Option<&'a Path>,
}

/// Where the unit stands against this suite home's receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnitState {
    /// No receipt and no unit.
    NotEnabled,
    /// The unit is what this suite home's last enable wrote.
    Enabled,
    /// A receipt with the unit absent or at its before image: an enable or
    /// disable stopped part way; rerunning the same command completes it.
    Interrupted,
    /// The unit differs from every image the receipt knows, or exists with
    /// no receipt.
    Foreign,
}

fn unit_state(current: &Image, record: Option<&Receipt>, applied: Option<&str>) -> UnitState {
    let is_applied = || {
        applied.is_some_and(|digest| receipt::image_digest(current).is_ok_and(|own| own == digest))
    };
    match record {
        None if current.bytes.is_none() => UnitState::NotEnabled,
        None => UnitState::Foreign,
        Some(record) if *current == record.after => UnitState::Enabled,
        Some(record) if current.bytes.is_none() || *current == record.before || is_applied() => {
            UnitState::Interrupted
        }
        Some(_) => UnitState::Foreign,
    }
}

/// `applied` sits beside the receipt: the digest of the unit image the
/// manager last loaded through a successful enable sequence.
fn applied_file(receipt_file: &Path) -> PathBuf {
    receipt_file.with_extension("applied")
}

fn read_applied(receipt_file: &Path) -> Result<Option<String>> {
    let file = applied_file(receipt_file);
    match fs::read_to_string(&file) {
        Ok(text) => Ok(Some(text.trim().to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(refuse(&file, &format!("cannot be read: {error}"))),
    }
}

fn write_applied(receipt_file: &Path, image: &Image) -> Result<()> {
    let file = applied_file(receipt_file);
    let temporary = file.with_extension(format!("applied.{}.tmp", std::process::id()));
    fs::write(&temporary, format!("{}\n", receipt::image_digest(image)?))?;
    fs::rename(&temporary, &file)?;
    Ok(())
}

fn remove_applied(receipt_file: &Path) -> Result<()> {
    match fs::remove_file(applied_file(receipt_file)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn foreign(
    unit: &Path,
    receipt_file: &Path,
    has_receipt: bool,
) -> Box<dyn std::error::Error + Send + Sync> {
    if has_receipt {
        refuse(
            unit,
            &format!(
                "changed since asuite wrote it (receipt {}); move it aside or restore it, then retry",
                receipt_file.display()
            ),
        )
    } else {
        refuse(
            unit,
            "exists and was not written by asuite service enable; move it aside, then retry",
        )
    }
}

/// Replace `expected` with `image`: a temporary file in the unit directory
/// renamed over the unit, or a removal when `image` is absent.
fn publish(unit: &Path, expected: &Image, image: &Image) -> Result<()> {
    if expected == image {
        return Ok(());
    }
    let Some(bytes) = image.decode()? else {
        return match fs::remove_file(unit) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    };
    let directory = unit.parent().ok_or("unit path has no parent")?;
    let temporary = directory.join(format!(
        ".{}.asuite-{}",
        unit.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unit"),
        std::process::id()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(image.mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .map_err(|error| {
            refuse(
                &temporary,
                &format!("cannot be created: {error}; remove it if no asuite command is running, then retry"),
            )
        })?;
    // Only the temporary file this call created is ever removed.
    let written = (|| -> Result<()> {
        file.set_permissions(fs::Permissions::from_mode(image.mode))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, unit)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

fn receipt_file(paths: &Paths<'_>, unit: &Path) -> Result<PathBuf> {
    receipt::receipt_path(&paths.suite_home.join("receipts"), &target(unit))
}

/// Preview or apply `enable`. `invalid` carries a caller-side refusal (an
/// environment value the unit cannot carry).
pub fn enable(
    paths: &Paths<'_>,
    manager: Manager,
    apply: bool,
    catalog: &Catalog,
    invalid: Option<&str>,
) -> Result<Plan> {
    if let Some(error) = invalid {
        return Err(error.into());
    }
    // Validate the declarations before writing a unit that runs them.
    load_config(paths.suite_home, catalog)?;
    let _lock = if apply {
        Some(lock(paths, manager)?)
    } else {
        None
    };
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, &manager.unit_root(paths.user_home))?;
    // A line break would end a unit directive early.
    for (what, value) in [
        (
            "the suite home",
            paths.suite_home.to_string_lossy().into_owned(),
        ),
        ("PATH", paths.search_path.to_owned()),
        (
            "AGENTHUB_HOME",
            paths
                .hub_home
                .map(|home| home.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ),
    ] {
        if value.chars().any(char::is_control) {
            return Err(format!(
                "{what} contains a control character, which a unit file cannot carry; remove it, then retry"
            )
            .into());
        }
    }
    let text = manager.unit_text(paths.suite_home, paths.search_path, paths.hub_home);
    let after = Image::new(&text, 0o644);
    let current = read_unit(&unit)?;
    let receipt_file = receipt_file(paths, &unit)?;
    let (receipt_image, existing) = receipt::read_receipt(&receipt_file, &target(&unit))?;
    let applied = read_applied(&receipt_file)?;
    // The image enable writes now is also owned, so a changed re-enable
    // interrupted between the receipt and the rename stays recoverable.
    let state = unit_state(&current, existing.as_ref(), applied.as_deref());
    if state == UnitState::Foreign && current != after {
        return Err(foreign(&unit, &receipt_file, existing.is_some()));
    }
    // One check before acting: the label must not be loaded from another
    // file, and without a receipt it must not be loaded at all.
    let probe = manager.probe();
    check_manager(&probe, &unit)?;
    if probe == Probe::Unknown && apply {
        return Err(refuse(
            &unit,
            "the service manager could not be asked whether this label is loaded; check that it runs, then retry",
        ));
    }
    if existing.is_none() && matches!(probe, Probe::Loaded(_)) {
        return Err(refuse(
            &unit,
            "the service manager has this label loaded but asuite has no receipt for it; unload it by hand, then retry",
        ));
    }
    let changed = current != after;
    let desired = receipt::image_digest(&after)?;
    let loaded = probe.loaded_from(&unit);
    let settled =
        !changed && applied.as_deref() == Some(desired.as_str()) && loaded && manager.active();
    // Nothing is sent only when disk, desired and applied agree and the job
    // runs; otherwise the full sequence runs again.
    let commands = match (settled, manager) {
        (true, _) => Vec::new(),
        (false, Manager::Launchd) if loaded => [manager.unload(), manager.load(&unit)].concat(),
        (false, Manager::Launchd) => manager.load(&unit),
        (false, Manager::Systemd) if applied.as_deref() != Some(desired.as_str()) && loaded => {
            [manager.load(&unit), vec![manager.restart()]].concat()
        }
        (false, Manager::Systemd) => manager.load(&unit),
    };
    let change = match (current.bytes.is_some(), changed) {
        (false, _) => "add",
        (true, true) => "replace",
        (true, false) => "unchanged",
    };
    let mut plan = Plan {
        action: "enable",
        manager,
        unit: unit.clone(),
        change,
        text: Some(text),
        commands,
        applied: false,
        warnings: if probe == Probe::Unknown {
            vec!["the service manager could not be asked; --apply refuses until it answers".into()]
        } else {
            Vec::new()
        },
    };
    if !apply {
        return Ok(plan);
    }
    let launcher = paths.suite_home.join("bin/asuite");
    let executable = {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::CString::new(launcher.as_os_str().as_bytes()).is_ok_and(|path| {
            // SAFETY: access reads a NUL-terminated path and has no other effect.
            fs::metadata(&launcher).is_ok_and(|metadata| metadata.is_file())
                && unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0
        })
    };
    if !executable {
        return Err(format!(
            "{}: the stable launcher the unit runs is missing or not executable; install asuite into this suite home, then retry",
            launcher.display()
        )
        .into());
    }
    fs::create_dir_all(paths.suite_home.join("logs"))?;
    if changed {
        // The receipt goes first, so an interruption leaves the unit at its
        // before image with a receipt that names it, and rerunning enable
        // completes the transition.
        let record = Receipt {
            version: 1,
            target: target(&unit),
            intent: receipt::digest(&("asuite-service-enable", &after))?,
            before: existing.map_or(current.clone(), |receipt| receipt.before),
            after: after.clone(),
            owner: Some("asuite".into()),
            pending: None,
        };
        receipt::write_receipt(&receipt_file, &receipt_image, Some(&record))?;
        publish(&unit, &current, &after)?;
    }
    run_commands(&plan.commands)
        .map_err(|error| format!("{error}; the unit was written, rerun enable to load it"))?;
    write_applied(&receipt_file, &after)?;
    plan.applied = true;
    Ok(plan)
}

/// Preview or apply `disable`: unload, restore the before image, drop the
/// receipt.
pub fn disable(paths: &Paths<'_>, manager: Manager, apply: bool) -> Result<Plan> {
    let _lock = if apply {
        Some(lock(paths, manager)?)
    } else {
        None
    };
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, &manager.unit_root(paths.user_home))?;
    let current = read_unit(&unit)?;
    let receipt_file = receipt_file(paths, &unit)?;
    let (receipt_image, existing) = receipt::read_receipt(&receipt_file, &target(&unit))?;
    let state = unit_state(
        &current,
        existing.as_ref(),
        read_applied(&receipt_file)?.as_deref(),
    );
    let mut plan = Plan {
        action: "disable",
        manager,
        unit: unit.clone(),
        change: "unchanged",
        text: None,
        commands: Vec::new(),
        applied: false,
        warnings: Vec::new(),
    };
    let existing = match existing {
        None if current.bytes.is_none() => {
            // Nothing to undo; an applied no-op is still applied.
            plan.applied = apply;
            return Ok(plan);
        }
        None => return Err(foreign(&unit, &receipt_file, false)),
        Some(_) if state == UnitState::Foreign => {
            return Err(foreign(&unit, &receipt_file, true));
        }
        Some(existing) => existing,
    };
    let reload = if manager == Manager::Systemd {
        vec![systemd::reload()]
    } else {
        Vec::new()
    };
    // The unload is skipped when the manager reports the label not loaded,
    // so a rerun after the unload goes on to restore the unit.
    let probe = manager.probe();
    check_manager(&probe, &unit)?;
    let unload = if probe == Probe::Absent {
        Vec::new()
    } else {
        manager.unload()
    };
    plan.commands = [unload.clone(), reload.clone()].concat();
    plan.change = if existing.before.bytes.is_none() {
        "remove"
    } else {
        "restore"
    };
    if !apply {
        return Ok(plan);
    }
    // Unload first; when it fails, the unit and the receipt stay.
    run_commands(&unload).map_err(|error| {
        format!("{error}; the unit and its receipt were kept, retry disable once the service manager answers")
    })?;
    publish(&unit, &current, &existing.before)?;
    run_commands(&reload).map_err(|error| {
        format!("{error}; the unit was removed and its receipt kept, rerun disable")
    })?;
    remove_applied(&receipt_file)?;
    receipt::write_receipt(&receipt_file, &receipt_image, None)?;
    plan.applied = true;
    Ok(plan)
}

/// Preview or apply `restart` of the unit this suite home enabled.
pub fn restart(paths: &Paths<'_>, manager: Manager, apply: bool) -> Result<Plan> {
    let _lock = if apply {
        Some(lock(paths, manager)?)
    } else {
        None
    };
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, &manager.unit_root(paths.user_home))?;
    let current = read_unit(&unit)?;
    let receipt_file = receipt_file(paths, &unit)?;
    let (_, existing) = receipt::read_receipt(&receipt_file, &target(&unit))?;
    match unit_state(
        &current,
        existing.as_ref(),
        read_applied(&receipt_file)?.as_deref(),
    ) {
        UnitState::Enabled => {}
        UnitState::Foreign => return Err(foreign(&unit, &receipt_file, existing.is_some())),
        _ => {
            return Err(refuse(
                &unit,
                "was not enabled from this suite home; run asuite service enable --apply first",
            ));
        }
    }
    let probe = manager.probe();
    check_manager(&probe, &unit)?;
    if !probe.loaded_from(&unit) {
        return Err(refuse(
            &unit,
            "is not loaded by the service manager; run asuite service enable --apply",
        ));
    }
    let command = manager.restart();
    if apply {
        run_commands(std::slice::from_ref(&command))?;
    }
    Ok(Plan {
        action: "restart",
        manager,
        unit,
        change: "restart",
        text: None,
        commands: vec![command],
        applied: apply,
        warnings: Vec::new(),
    })
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub manager: Manager,
    pub unit: PathBuf,
    pub present: bool,
    /// The unit against this suite home's receipt.
    pub state: UnitState,
    /// Whether the unit on disk is what `enable` writes.
    pub matches: bool,
    /// Environment values the unit records that differ from what `enable`
    /// would write now (`PATH`, `AGENT_SUITE_HOME`, `AGENTHUB_HOME`).
    pub drift: Vec<String>,
    /// What the manager reports for the label.
    pub loaded: Probe,
    pub services: Vec<Service>,
}

const ENVIRONMENT: [&str; 3] = ["PATH", "AGENT_SUITE_HOME", "AGENTHUB_HOME"];

/// Name each captured environment value whose rendered line differs. A
/// systemd line carries `NAME=`; a launchd value follows its `<key>NAME</key>`.
fn environment_drift(current: &Image, expected: &Image) -> Vec<String> {
    let (Ok(Some(current)), Ok(Some(expected))) = (current.decode(), expected.decode()) else {
        return Vec::new();
    };
    let values = |bytes: &[u8]| -> Vec<(String, String)> {
        let text = String::from_utf8_lossy(bytes).into_owned();
        let lines: Vec<&str> = text.lines().collect();
        let mut found = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            for name in ENVIRONMENT {
                if line.contains(&format!("\"{name}="))
                    || line.contains(&format!("Environment={name}="))
                {
                    found.push((name.to_owned(), line.trim().to_owned()));
                } else if line.trim() == format!("<key>{name}</key>")
                    && let Some(value) = lines.get(index + 1)
                {
                    found.push((name.to_owned(), value.trim().to_owned()));
                }
            }
        }
        found
    };
    let before = values(&current);
    let after = values(&expected);
    ENVIRONMENT
        .iter()
        .filter(|name| {
            let pick = |set: &[(String, String)]| {
                set.iter()
                    .find(|(key, _)| key == *name)
                    .map(|(_, value)| value.clone())
            };
            pick(&before) != pick(&after)
        })
        .map(|name| (*name).to_owned())
        .collect()
}

/// Read-only service state.
pub fn status(paths: &Paths<'_>, manager: Manager, catalog: &Catalog) -> Result<Status> {
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, &manager.unit_root(paths.user_home))?;
    let current = read_unit(&unit)?;
    let expected = Image::new(
        manager.unit_text(paths.suite_home, paths.search_path, paths.hub_home),
        0o644,
    );
    let loaded = manager.probe();
    let drift = environment_drift(&current, &expected);
    let (_, record) = receipt::read_receipt(&receipt_file(paths, &unit)?, &target(&unit))?;
    Ok(Status {
        manager,
        state: unit_state(
            &current,
            record.as_ref(),
            read_applied(&receipt_file(paths, &unit)?)?.as_deref(),
        ),
        drift,
        present: current.bytes.is_some(),
        matches: current == expected,
        unit,
        loaded,
        services: load_config(paths.suite_home, catalog)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_state_follows_the_receipt() {
        let before = Image::new("old", 0o644);
        let after = Image::new("new", 0o644);
        let record = Receipt {
            version: 1,
            target: target(Path::new("/h/unit")),
            intent: "x".into(),
            before: before.clone(),
            after: after.clone(),
            owner: None,
            pending: None,
        };
        let absent = Image::absent();
        assert_eq!(unit_state(&absent, None, None), UnitState::NotEnabled);
        assert_eq!(unit_state(&after, None, None), UnitState::Foreign);
        assert_eq!(unit_state(&after, Some(&record), None), UnitState::Enabled);
        assert_eq!(
            unit_state(&before, Some(&record), None),
            UnitState::Interrupted
        );
        assert_eq!(
            unit_state(&absent, Some(&record), None),
            UnitState::Interrupted
        );
        assert_eq!(
            unit_state(&Image::new("edited", 0o644), Some(&record), None),
            UnitState::Foreign
        );
        // The image the manager last loaded is owned too.
        let applied = receipt::image_digest(&Image::new("loaded", 0o644)).unwrap();
        assert_eq!(
            unit_state(&Image::new("loaded", 0o644), Some(&record), Some(&applied)),
            UnitState::Interrupted
        );
    }

    #[test]
    fn units_name_the_stable_launcher() {
        let suite = Path::new("/h/.agenthub/suite");
        for manager in [Manager::Launchd, Manager::Systemd] {
            let text = manager.unit_text(suite, "/opt/bun/bin:/usr/bin", Some(Path::new("/h/hub")));
            assert!(text.contains("/opt/bun/bin:/usr/bin"), "{text}");
            assert!(
                text.contains("AGENTHUB_HOME") && text.contains("/h/hub"),
                "{text}"
            );
            assert!(text.contains("/h/.agenthub/suite/bin/asuite"), "{text}");
            assert!(!text.contains("pkgs/"), "{text}");
        }
        assert!(
            Manager::Systemd
                .unit_text(suite, "/usr/bin", None)
                .contains("Restart=always")
        );
        assert!(
            !Manager::Systemd
                .unit_text(suite, "/usr/bin", None)
                .contains("WorkingDirectory")
        );
        assert!(
            Manager::Launchd
                .unit_text(suite, "/usr/bin", None)
                .contains("<key>KeepAlive</key>")
        );
    }
}
