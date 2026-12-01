use crate::{
    Result,
    catalog::valid_name,
    store::{LockedStore, Store, open_lock},
};
use semver::Version;
use serde::Serialize;
use std::{
    fs::{self, File, TryLockError},
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq, Ord, PartialOrd, Serialize)]
pub struct LiveProcess {
    pub id: String,
    pub version: Version,
    pub pid: u32,
}

pub fn lease(store: &LockedStore<'_>, id: &str, version: &Version) -> Result<File> {
    let directory = store
        .store()
        .home()
        .join("leases")
        .join(id)
        .join(version.to_string());
    fs::create_dir_all(&directory)?;
    let pid = std::process::id();
    let file = open_lock(&directory.join(pid.to_string()))?;
    let file = match file.try_lock() {
        Ok(()) => file,
        Err(TryLockError::WouldBlock) => {
            // A descendant can still hold an inherited lease after the PID is reused.
            let (unique, _) = tempfile::Builder::new()
                .prefix(&format!("{pid}-"))
                .tempfile_in(&directory)?
                .keep()?;
            unique.lock()?;
            unique
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    };

    // The lock must survive exec. The replacement process now owns this descriptor.
    let fd = file.as_raw_fd();
    // SAFETY: fd is held by file throughout both fcntl calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: flags came from F_GETFD for this live descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(file)
}

pub fn leases(store: &Store) -> Result<Vec<LiveProcess>> {
    let directory = store.home().join("leases");
    let mut processes = Vec::new();
    for tool in optional_directory(&directory)? {
        let id = tool
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 lease tool")?;
        if !valid_name(&id) || !tool.file_type()?.is_dir() {
            return Err(format!("invalid lease tool at {}", tool.path().display()).into());
        }
        for version in fs::read_dir(tool.path())? {
            let version = version?;
            let name = version
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 lease version")?;
            let number = Version::parse(&name)?;
            if !version.file_type()?.is_dir() {
                return Err(
                    format!("invalid lease version at {}", version.path().display()).into(),
                );
            }
            for entry in fs::read_dir(version.path())? {
                let entry = entry?;
                let path = entry.path();
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| "non-UTF-8 lease PID")?;
                let pid = name
                    .split('-')
                    .next()
                    .ok_or("missing lease PID")?
                    .parse::<u32>()?;
                if !entry.file_type()?.is_file() {
                    return Err(format!("invalid lease file at {}", path.display()).into());
                }
                let lease = File::open(&path)
                    .map_err(|err| format!("read lease {}: {err}", path.display()))?;
                match lease.try_lock_shared() {
                    Ok(()) => {}
                    Err(TryLockError::WouldBlock) => processes.push(LiveProcess {
                        id: id.clone(),
                        version: number.clone(),
                        pid,
                    }),
                    Err(TryLockError::Error(error)) => {
                        return Err(format!("inspect lease {}: {error}", path.display()).into());
                    }
                }
            }
        }
    }
    processes.sort_unstable();
    Ok(processes)
}

pub(crate) fn optional_directory(path: &Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(path) {
        Ok(entries) => entries.collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

#[derive(Clone)]
pub struct VersionRoot {
    pub id: String,
    pub version: Version,
    pub path: std::path::PathBuf,
}

pub fn roots(store: &Store) -> Result<Vec<VersionRoot>> {
    let mut roots = Vec::new();
    for tool in optional_directory(&store.home().join("pkgs"))? {
        let id = tool
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 tool directory")?;
        if !tool.file_type()?.is_dir() || !valid_name(&id) {
            return Err(format!("invalid package directory {}", tool.path().display()).into());
        }
        for version in crate::activate::installed_versions(store, &id)? {
            let path = store.version_dir(&id, &version);
            roots.push(VersionRoot {
                id: id.clone(),
                version,
                path: path.canonicalize()?,
            });
        }
    }
    roots.sort_unstable_by(|left, right| {
        (&left.id, &left.version).cmp(&(&right.id, &right.version))
    });
    Ok(roots)
}

pub fn inspect(store: &Store) -> Result<Vec<LiveProcess>> {
    let inspection = inspect_roots(store, &roots(store)?)?;
    if !inspection.denied_pids.is_empty() {
        return Err(format!(
            "permission denied inspecting PIDs {:?}",
            inspection.denied_pids
        )
        .into());
    }
    Ok(inspection.live)
}

pub fn invoking_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and reads the calling process identity.
    unsafe { libc::geteuid() }
}

pub struct Inspection {
    pub live: Vec<LiveProcess>,
    pub denied_pids: Vec<u32>,
}

pub fn inspect_with_permissions(store: &Store) -> Result<Inspection> {
    inspect_roots(store, &roots(store)?)
}

pub(crate) fn inspect_roots(store: &Store, roots: &[VersionRoot]) -> Result<Inspection> {
    let mut live =
        leases(store).map_err(|error| format!("launcher lease inspection failed: {error}"))?;
    let denied_pids = if roots.is_empty() {
        Vec::new()
    } else {
        platform::inspect(store, roots, &mut live)?
    };
    live.sort_unstable();
    live.dedup();
    Ok(Inspection { live, denied_pids })
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn inspect_test_child(roots: &[VersionRoot], pid: u32) -> Result<Vec<LiveProcess>> {
    let mut live = Vec::new();
    platform::inspect_pid(
        &Path::new("/proc").join(pid.to_string()),
        roots,
        pid,
        &mut live,
    )?;
    live.sort_unstable();
    live.dedup();
    Ok(live)
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) use platform::inspect_scope;

fn match_path(path: &Path, roots: &[VersionRoot], pid: u32, out: &mut Vec<LiveProcess>) {
    for root in roots {
        if path.starts_with(&root.path) {
            out.push(LiveProcess {
                id: root.id.clone(),
                version: root.version.clone(),
                pid,
            });
        }
    }
}

fn match_text(value: &[u8], roots: &[VersionRoot], pid: u32, out: &mut Vec<LiveProcess>) {
    use std::os::unix::ffi::OsStrExt;

    for root in roots {
        let path = root.path.as_os_str().as_bytes();
        let matches = value.windows(path.len()).enumerate().any(|(index, bytes)| {
            bytes == path
                && value.get(index + path.len()).is_none_or(|byte| {
                    byte.is_ascii_whitespace() || matches!(byte, b'/' | b'\0' | b'\'' | b'"')
                })
        });
        if matches {
            out.push(LiveProcess {
                id: root.id.clone(),
                version: root.version.clone(),
                pid,
            });
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    pub(super) fn inspect(
        _: &Store,
        roots: &[VersionRoot],
        out: &mut Vec<LiveProcess>,
    ) -> Result<Vec<u32>> {
        let entries =
            fs::read_dir("/proc").map_err(|error| format!("read /proc process list: {error}"))?;
        let processes = entries.filter_map(|entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => return Some(Err(error.into())),
            };
            let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
            let path = entry.path().join("status");
            match fs::read_to_string(&path) {
                Ok(status) => {
                    Some(effective_uid(&status).map(|uid| (pid, uid)).ok_or_else(|| {
                        format!("missing effective UID in {}", path.display()).into()
                    }))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => Some(Err(format!("read {}: {error}", path.display()).into())),
            }
        });
        inspect_scope(invoking_uid(), processes, |pid| {
            inspect_pid(&Path::new("/proc").join(pid.to_string()), roots, pid, out)
        })
    }

    fn effective_uid(status: &str) -> Option<u32> {
        status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }

    pub(crate) fn inspect_scope(
        uid: u32,
        processes: impl IntoIterator<Item = Result<(u32, u32)>>,
        mut inspect: impl FnMut(u32) -> Result<()>,
    ) -> Result<Vec<u32>> {
        let mut denied = Vec::new();
        for process in processes {
            let (pid, owner) = process?;
            if owner == 0 || owner != uid {
                continue;
            }
            if let Err(error) = inspect(pid) {
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
                {
                    denied.push(pid);
                } else {
                    return Err(error);
                }
            }
        }
        denied.sort_unstable();
        Ok(denied)
    }

    pub(super) fn inspect_pid(
        directory: &Path,
        roots: &[VersionRoot],
        pid: u32,
        out: &mut Vec<LiveProcess>,
    ) -> Result<()> {
        for name in ["exe", "cwd", "root"] {
            inspect_link(&directory.join(name), roots, pid, out)?;
        }
        for name in ["cmdline", "maps"] {
            let path = directory.join(name);
            match fs::read(&path) {
                Ok(bytes) => match_text(&bytes, roots, pid, out),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!("read {}: {error}", path.display()),
                    )
                    .into());
                }
            }
        }
        let fds = directory.join("fd");
        let entries = match fs::read_dir(&fds) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(());
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("inspect {}: {error}", fds.display()),
                )
                .into());
            }
        };
        for entry in entries {
            match entry {
                Ok(entry) => inspect_link(&entry.path(), roots, pid, out)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(());
                }
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!("read {}: {error}", fds.display()),
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    fn inspect_link(
        link: &Path,
        roots: &[VersionRoot],
        pid: u32,
        out: &mut Vec<LiveProcess>,
    ) -> Result<()> {
        match fs::read_link(link) {
            Ok(path) => match_path(&path, roots, pid, out),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("inspect {}: {error}", link.display()),
                )
                .into());
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Command};

    pub(super) fn inspect(
        store: &Store,
        roots: &[VersionRoot],
        out: &mut Vec<LiveProcess>,
    ) -> Result<Vec<u32>> {
        let root = store.home().join("pkgs").canonicalize()?;
        let output = Command::new("/usr/sbin/lsof")
            .args([
                "-nP",
                "-F0pfn",
                "-a",
                "-u",
                &invoking_uid().to_string(),
                "+D",
            ])
            .arg(&root)
            .output()
            .map_err(|error| format!("run lsof for {}: {error}", root.display()))?;
        // lsof exits 1 when a selected name has no open files, even alongside hits.
        if !matches!(output.status.code(), Some(0 | 1)) || !output.stderr.is_empty() {
            return Err(format!(
                "lsof inspection failed for {} ({}): {}",
                root.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .into());
        }
        let mut pid = None;
        for field in output.stdout.split(|byte| *byte == 0) {
            let field = field.strip_prefix(b"\n").unwrap_or(field);
            let Some((tag, data)) = field.split_first() else {
                continue;
            };
            match tag {
                b'p' => pid = Some(std::str::from_utf8(data)?.parse::<u32>()?),
                b'n' => {
                    let pid = pid.ok_or("lsof returned a path without its process ID")?;
                    match_path(Path::new(OsStr::from_bytes(data)), roots, pid, out);
                }
                b'f' => {}
                _ => return Err("lsof returned an unexpected field".into()),
            }
        }

        let output = Command::new("/bin/ps")
            .args([
                "-xww",
                "-u",
                &invoking_uid().to_string(),
                "-o",
                "pid=",
                "-o",
                "command=",
            ])
            .output()
            .map_err(|error| format!("run ps for process arguments: {error}"))?;
        if !output.status.success() || !output.stderr.is_empty() {
            return Err(format!(
                "ps argument inspection failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .into());
        }
        // ps can show the system's /var alias for a version under /private/var.
        let aliases: Vec<_> = roots
            .iter()
            .filter_map(|root| {
                let alternate = crate::process::macos_private_path_alias(&root.path)?;
                Some(VersionRoot {
                    path: alternate,
                    ..root.clone()
                })
            })
            .collect();
        for line in output.stdout.split(|byte| *byte == b'\n') {
            let first = line.iter().position(|byte| !byte.is_ascii_whitespace());
            let Some(first) = first else { continue };
            let (id, command) = line[first..].split_at(
                line[first..]
                    .iter()
                    .position(u8::is_ascii_whitespace)
                    .unwrap_or(line.len() - first),
            );
            let pid = std::str::from_utf8(id)?.parse::<u32>()?;
            match_text(command, roots, pid, out);
            match_text(command, &aliases, pid, out);
        }
        Ok(Vec::new())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;

    pub(super) fn inspect(
        _: &Store,
        _: &[VersionRoot],
        _: &mut Vec<LiveProcess>,
    ) -> Result<Vec<u32>> {
        Err("process inspection is unavailable on this platform".into())
    }
}

/// Alternate spelling macOS ps can use for a canonical path under /private.
pub fn macos_private_path_alias(path: &Path) -> Option<PathBuf> {
    path.strip_prefix("/private")
        .ok()
        .map(|path| Path::new("/").join(path))
}
