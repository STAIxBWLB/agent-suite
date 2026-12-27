//! Set package permissions before the tree digest makes them immutable.
use crate::{Result, process::invoking_uid};
use rustix::{
    fd::OwnedFd,
    fs::{AtFlags, Dir, FileType, Mode, OFlags, fchmod, fstat, mkdirat, open, openat, statat},
    io::Errno,
};
use std::{
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const DIRECTORY: OFlags = READ.union(OFlags::DIRECTORY);

/// Run under the store lock, before even looking up an installed version.
/// Resolve one component at a time so neither parent can redirect a chmod.
pub(super) fn prepare_package(home: &Path, id: &str) -> Result<()> {
    package_directories(home, id, true)
}

/// Repair checks the same boundary without changing either parent.
pub(super) fn check_package(home: &Path, id: &str) -> Result<()> {
    package_directories(home, id, false)
}

fn package_directories(home: &Path, id: &str, install: bool) -> Result<()> {
    if !crate::catalog::valid_name(id) {
        return Err(format!("invalid package directory name {id:?}").into());
    }
    let mut parent = open(home, DIRECTORY, Mode::empty())?;
    let mut path = home.to_owned();
    for name in ["pkgs", id] {
        path.push(name);
        let created = install
            && match mkdirat(&parent, name, Mode::RWXU) {
                Ok(()) => true,
                Err(Errno::EXIST) => false,
                Err(error) => return Err(format!("create {}: {error}", path.display()).into()),
            };
        parent = match openat(&parent, name, DIRECTORY, Mode::empty()) {
            Ok(directory) => directory,
            Err(error) => {
                // A foreign 0700 directory can deny the open itself. Only
                // diagnose by name here. The write check below uses the fd.
                if let Ok(info) = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)
                    && FileType::from_raw_mode(info.st_mode) == FileType::Directory
                {
                    require_owner(&path, info.st_uid)?;
                }
                return Err(format!(
                    "cannot open {} as a directory without following links: {error}. Use a real directory there or select another AGENT_SUITE_HOME",
                    path.display()
                ).into());
            }
        };
        let stat = fstat(&parent)?;
        require_owner(&path, stat.st_uid)?;
        if !install {
            continue;
        }
        let mode = Mode::from_raw_mode(stat.st_mode);
        let wanted = if created {
            Mode::RWXU
        } else {
            Mode::from_raw_mode(stat.st_mode & !0o022)
        };
        if mode != wanted {
            fchmod(&parent, wanted)?;
        }
    }
    Ok(())
}

fn require_owner(path: &Path, owner: u32) -> Result<()> {
    let user = invoking_uid();
    if owner != user {
        return Err(format!(
            "{} belongs to UID {owner}. Have its ownership corrected to UID {user} before retrying",
            path.display()
        )
        .into());
    }
    Ok(())
}

fn loose_entry(owner: u32, mode: u32, symlink: bool) -> bool {
    ![invoking_uid(), 0].contains(&owner) || (!symlink && mode & 0o022 != 0)
}

/// Include the version root and receipt, even though neither mode is hashed.
/// Only the link owner matters here. The target is checked at its own path.
pub fn first_loose_path(path: &Path) -> io::Result<Option<PathBuf>> {
    let meta = fs::symlink_metadata(path)?;
    if loose_entry(meta.uid(), meta.mode(), meta.is_symlink()) {
        return Ok(Some(path.to_owned()));
    }
    if meta.is_dir() {
        for child in super::sorted_entries(path)? {
            if let Some(part) = first_loose_path(&child)? {
                return Ok(Some(part));
            }
        }
    }
    Ok(None)
}

pub(super) fn tighten_staging(root: &Path) -> Result<()> {
    tighten_directory(open(root, DIRECTORY, Mode::empty())?, root)
}

fn tighten_directory(directory: OwnedFd, path: &Path) -> Result<()> {
    tighten(&directory, path)?;
    let mut entries = Dir::new(directory)?;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let parent = entries.fd()?;
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let child = || path.join(OsStr::from_bytes(name.to_bytes()));
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                tighten_directory(openat(parent, name, DIRECTORY, Mode::empty())?, &child())?;
            }
            FileType::RegularFile if stat.st_mode & 0o022 != 0 => {
                if stat.st_nlink != 1 {
                    return Err(hard_link(&child()).into());
                }
                let file = openat(parent, name, READ | OFlags::NONBLOCK, Mode::empty())?;
                tighten(&file, &child())?;
            }
            // The digest walk checks symlink destinations and rejects special files.
            _ => {}
        }
    }
    Ok(())
}

fn hard_link(path: &Path) -> String {
    format!(
        "cannot change permissions of hard-linked staged file {}. Stage an independent copy instead and retry the install",
        path.display()
    )
}

fn tighten(fd: &OwnedFd, path: &Path) -> Result<()> {
    let stat = fstat(fd)?;
    if stat.st_mode & 0o022 != 0 {
        if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink != 1 {
            return Err(hard_link(path).into());
        }
        fchmod(fd, Mode::from_raw_mode(stat.st_mode & !0o022))?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn package_entries_check_ownership_even_for_symlinks() {
    let user = invoking_uid();
    let other = if user == 1 { 2 } else { 1 };
    for owner in [user, 0] {
        assert!(!loose_entry(owner, 0o644, false));
        assert!(loose_entry(owner, 0o664, false));
        assert!(!loose_entry(owner, 0o777, true));
    }
    assert!(loose_entry(other, 0o644, false));
    assert!(loose_entry(other, 0o755, false));
    assert!(loose_entry(other, 0o777, true));
}

#[cfg(test)]
#[test]
fn wrong_owner_names_the_directory_and_the_required_owner() {
    let user = invoking_uid();
    let other = user.wrapping_add(1);
    let error = require_owner(Path::new("pkgs/fixture"), other)
        .unwrap_err()
        .to_string();
    assert!(error.contains("pkgs/fixture") && error.contains(&format!("UID {other}")));
    assert!(error.contains(&format!("corrected to UID {user}")));
}
