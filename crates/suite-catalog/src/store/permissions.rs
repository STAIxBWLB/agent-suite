//! Set package permissions before the tree digest makes them immutable.
use crate::{Result, process::invoking_uid};
use rustix::{
    fd::OwnedFd,
    fs::{AtFlags, Dir, FileType, Mode, OFlags, fchmod, fstat, mkdirat, open, openat, statat},
    io::Errno,
};
use std::path::Path;

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const DIRECTORY: OFlags = READ.union(OFlags::DIRECTORY);

/// Run under the store lock, before even looking up an installed version.
/// Resolve one component at a time so neither parent can redirect a chmod.
pub(super) fn prepare_package(home: &Path, id: &str) -> Result<()> {
    if !crate::catalog::valid_name(id) {
        return Err(format!("invalid package directory name {id:?}").into());
    }
    let mut parent = open(home, DIRECTORY, Mode::empty())?;
    let mut path = home.to_owned();
    for name in ["pkgs", id] {
        path.push(name);
        let created = match mkdirat(&parent, name, Mode::RWXU) {
            Ok(()) => true,
            Err(Errno::EXIST) => false,
            Err(error) => return Err(format!("create {}: {error}", path.display()).into()),
        };
        parent = openat(&parent, name, DIRECTORY, Mode::empty()).map_err(|error| {
            format!(
                "cannot open {} as a directory without following links: {error}",
                path.display()
            )
        })?;
        let stat = fstat(&parent)?;
        if stat.st_uid != invoking_uid() {
            return Err(format!("{} must belong to the installing user", path.display()).into());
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

pub(super) fn tighten_staging(root: &Path) -> Result<()> {
    tighten_directory(open(root, DIRECTORY, Mode::empty())?)
}

fn tighten_directory(directory: OwnedFd) -> Result<()> {
    tighten(&directory)?;
    let mut entries = Dir::new(directory)?;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let parent = entries.fd()?;
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                tighten_directory(openat(parent, name, DIRECTORY, Mode::empty())?)?;
            }
            FileType::RegularFile if stat.st_mode & 0o022 != 0 => {
                let file = openat(parent, name, READ | OFlags::NONBLOCK, Mode::empty())?;
                tighten(&file)?;
            }
            // The digest walk checks symlink destinations and rejects special files.
            _ => {}
        }
    }
    Ok(())
}

fn tighten(fd: &OwnedFd) -> Result<()> {
    let stat = fstat(fd)?;
    if stat.st_mode & 0o022 != 0 {
        if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink != 1 {
            return Err("cannot change permissions of a hard-linked staged file".into());
        }
        fchmod(fd, Mode::from_raw_mode(stat.st_mode & !0o022))?;
    }
    Ok(())
}
