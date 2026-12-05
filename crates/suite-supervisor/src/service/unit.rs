//! The service manager, the unit path guards and the lock.

use super::Paths;
use crate::{launchd, systemd};
use serde::Serialize;
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use suite_catalog::Result;
use suite_hosts::receipt::{self, Image, Target};

use super::LABEL;

/// The service manager of this platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Manager {
    Launchd,
    Systemd,
}

impl Manager {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else {
            Self::Systemd
        }
    }

    /// The directory below which every component of the unit path must be
    /// a real directory: the user home, or an absolute `XDG_CONFIG_HOME`.
    pub fn unit_root(self, user_home: &Path) -> PathBuf {
        match self {
            Self::Launchd => user_home.to_path_buf(),
            Self::Systemd => systemd::guard_root(user_home),
        }
    }

    pub fn unit_path(self, user_home: &Path) -> Result<PathBuf> {
        match self {
            Self::Launchd => Ok(launchd::unit_path(user_home)),
            Self::Systemd => systemd::unit_path(user_home),
        }
    }

    /// The unit runs the stable launcher, never a versioned path.
    /// `search_path` becomes the service's `PATH`, so tool launchers find
    /// the runtimes they found in the shell that ran `enable`.
    /// `hub_home` carries a non-default `AGENTHUB_HOME` to the services.
    pub fn unit_text(
        self,
        suite_home: &Path,
        search_path: &str,
        hub_home: Option<&Path>,
    ) -> String {
        let launcher = suite_home.join("bin/asuite");
        match self {
            Self::Launchd => launchd::unit_text(&launcher, suite_home, search_path, hub_home),
            Self::Systemd => systemd::unit_text(&launcher, suite_home, search_path, hub_home),
        }
    }

    pub(super) fn load(self, unit: &Path) -> Vec<Vec<String>> {
        match self {
            Self::Launchd => launchd::load(unit, uid()),
            Self::Systemd => systemd::load(),
        }
    }

    pub(super) fn unload(self) -> Vec<Vec<String>> {
        match self {
            Self::Launchd => launchd::unload(uid()),
            Self::Systemd => systemd::unload(),
        }
    }

    pub fn restart(self) -> Vec<String> {
        match self {
            Self::Launchd => launchd::restart(uid()),
            Self::Systemd => systemd::restart(),
        }
    }

    /// Ask the manager whether the label is loaded and from which file.
    pub fn probe(self) -> Probe {
        let command = match self {
            Self::Launchd => launchd::loaded(uid()),
            Self::Systemd => systemd::loaded(),
        };
        let Ok(output) = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .output()
        else {
            return Probe::Unknown;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let field = |key: &str| {
            stdout.lines().find_map(|line| {
                line.trim()
                    .strip_prefix(key)
                    .map(|value| value.trim().to_owned())
            })
        };
        match self {
            Self::Launchd if output.status.success() => Probe::Loaded(
                field("path = ")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from),
            ),
            Self::Launchd if stderr.contains("Could not find service") => Probe::Absent,
            Self::Launchd => Probe::Unknown,
            Self::Systemd if !output.status.success() => Probe::Unknown,
            // Any named fragment counts, whatever its load state, so a
            // foreign unit that failed to load is still recognised.
            Self::Systemd => {
                let fragment = field("FragmentPath=")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from);
                match (
                    field("LoadState=").as_deref(),
                    fragment,
                    field("ActiveState=").as_deref(),
                ) {
                    (_, Some(path), _) => Probe::Loaded(Some(path)),
                    (Some("not-found"), None, Some("inactive" | "failed")) => Probe::Absent,
                    (Some("loaded"), None, _) => Probe::Loaded(None),
                    _ => Probe::Unknown,
                }
            }
        }
    }

    /// Whether the manager reports the job running: launchd `state =
    /// running`, systemd `ActiveState` active or reloading.
    pub(super) fn active(self) -> bool {
        let command = match self {
            Self::Launchd => launchd::loaded(uid()),
            Self::Systemd => systemd::active_state(),
        };
        Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .is_some_and(|output| {
                String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                    matches!(
                        line.trim(),
                        "state = running" | "ActiveState=active" | "ActiveState=reloading"
                    )
                })
            })
    }
}

/// What the service manager reports for the label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "state", content = "source")]
pub enum Probe {
    /// The manager could not be asked or its answer was not recognised.
    Unknown,
    Absent,
    /// Loaded, from the named file when the manager reports one.
    Loaded(Option<PathBuf>),
}

impl Probe {
    pub(super) fn loaded_from(&self, unit: &Path) -> bool {
        matches!(self, Self::Loaded(Some(path)) if path == unit)
    }
}

/// Refuse to act on a label the manager has loaded from another file.
pub(super) fn check_manager(probe: &Probe, unit: &Path) -> Result<()> {
    match probe {
        Probe::Loaded(Some(path)) if path != unit => Err(refuse(
            unit,
            &format!(
                "the service manager has this label loaded from {}; unload that job by hand, then retry",
                path.display()
            ),
        )),
        Probe::Loaded(None) => Err(refuse(
            unit,
            "the service manager has this label loaded but does not name its file; unload it by hand, then retry",
        )),
        _ => Ok(()),
    }
}

/// An exclusive lock released by the kernel when the descriptor closes.
pub(super) struct Lock(#[allow(dead_code)] fs::File);

/// Lock `.agent-suite.lock` beside the unit, so every suite home serializes
/// its applied `enable`, `disable` and `restart` on the same file.
pub(super) fn lock(paths: &Paths<'_>, manager: Manager) -> Result<Lock> {
    use std::os::fd::AsRawFd;
    let unit = manager.unit_path(paths.user_home)?;
    let root = manager.unit_root(paths.user_home);
    check_path(&unit, &root)?;
    fs::create_dir_all(unit.parent().ok_or("unit path has no parent")?)?;
    check_path(&unit, &root)?;
    let path = unit.with_file_name(".agent-suite.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|error| refuse(&path, &format!("cannot be opened as a lock: {error}")))?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!(
            "{}: another asuite service command holds this lock; wait for it to finish, then retry",
            path.display()
        )
        .into());
    }
    Ok(Lock(file))
}

pub(super) fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// What `enable`, `disable` or `restart` would do, or did with `--apply`.
#[derive(Debug, Serialize)]
pub struct Plan {
    pub action: &'static str,
    pub manager: Manager,
    pub unit: PathBuf,
    pub change: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub commands: Vec<Vec<String>>,
    pub applied: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub(super) fn refuse(unit: &Path, detail: &str) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{}: {detail}", unit.display()).into()
}

/// Refuse a unit path that is, or sits under, a symlink below `root`. A
/// configuration root other than the user home (an absolute
/// `XDG_CONFIG_HOME`) must itself be a real directory.
pub(super) fn check_path(unit: &Path, root: &Path) -> Result<()> {
    if systemd::xdg_config_home().is_some_and(|value| value == root)
        && fs::symlink_metadata(root).is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(refuse(
            root,
            "is a symlink; point XDG_CONFIG_HOME at the real directory, then retry",
        ));
    }
    if !unit.starts_with(root) {
        return Err(refuse(unit, "is outside its configuration root"));
    }
    let mut path = unit;
    while path != root {
        if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(refuse(
                path,
                "is a symlink; replace it with a plain file or directory, then retry",
            ));
        }
        path = path.parent().ok_or("unit path has no parent")?;
    }
    Ok(())
}

/// Replace `expected` with `image`: a temporary file in the unit directory
/// renamed over the unit, or a removal when `image` is absent.
pub(super) fn publish(unit: &Path, expected: &Image, image: &Image) -> Result<()> {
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

pub(super) fn read_unit(unit: &Path) -> Result<Image> {
    use std::io::Read;
    // Open without following a link or blocking on a FIFO, then check the
    // type and size on the open descriptor.
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(unit)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Image::absent()),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(refuse(
                unit,
                "is not a regular file; move it aside, then retry",
            ));
        }
        Err(error) => return Err(refuse(unit, &format!("cannot be read: {error}"))),
    };
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(refuse(
            unit,
            "is not a regular file; move it aside, then retry",
        ));
    }
    let too_large = || {
        refuse(
            unit,
            "is larger than a receipt can restore; move it aside, then retry",
        )
    };
    if metadata.len() > receipt::CONFIG_LIMIT as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(receipt::CONFIG_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > receipt::CONFIG_LIMIT {
        return Err(too_large());
    }
    Ok(Image::new(bytes, metadata.mode() & 0o7777))
}

pub(super) fn target(unit: &Path) -> Target {
    Target {
        host: "service".into(),
        file: unit.to_path_buf(),
        name: LABEL.into(),
    }
}

/// Run each command; the first failure stops the sequence.
pub(super) fn run_commands(commands: &[Vec<String>]) -> Result<()> {
    for command in commands {
        // Manager output goes to stderr so stdout stays one JSON document.
        let status = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::from(io::stderr()))
            .status()
            .map_err(|error| format!("{} could not start: {error}; check PATH", command[0]))?;
        if !status.success() {
            return Err(format!(
                "`{}` failed ({status}); run it by hand to see why",
                command.join(" ")
            )
            .into());
        }
    }
    Ok(())
}
