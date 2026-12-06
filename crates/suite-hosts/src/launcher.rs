use crate::{Result, fs_safe, receipt::Image, refuse};
use std::{
    fs::{self, Metadata},
    io,
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
};

pub const RECEIPT_LIMIT: usize = 64 * 1024;

pub fn check_directory(directory: &Path) -> Result<()> {
    fs_safe::check_path(directory, true)?;
    Ok(())
}

pub fn read_receipt(file: &Path) -> Result<Image> {
    fs_safe::read_image(file, RECEIPT_LIMIT)
}

pub fn write_receipt(file: &Path, before: &Image, after: &Image) -> Result<()> {
    fs_safe::publish(file, RECEIPT_LIMIT, before, after)
}

/// Check whether the launcher slot is absent or contains the expected link.
pub fn linked(file: &Path, shim: &Path) -> Result<bool> {
    Ok(inspect(file, shim)?.is_some())
}

fn inspect(file: &Path, shim: &Path) -> Result<Option<Metadata>> {
    fs_safe::check_path(file.parent().ok_or("launcher has no parent")?, true)?;
    let metadata = match fs::symlink_metadata(file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_symlink() || fs::read_link(file)? != shim {
        return Err(refuse(
            "managed-entry-changed",
            file,
            "launcher slot contains an unowned file or link",
        ));
    }
    Ok(Some(metadata))
}

pub fn install(file: &Path, shim: &Path) -> Result<()> {
    if !linked(file, shim)? {
        fs_safe::ensure_directory(file.parent().ok_or("launcher has no parent")?)?;
        symlink(shim, file)?;
    }
    Ok(())
}

pub fn undo(file: &Path, shim: &Path) -> Result<()> {
    if let Some(first) = inspect(file, shim)? {
        let second = inspect(file, shim)?;
        if second.is_none_or(|second| first.dev() != second.dev() || first.ino() != second.ino()) {
            return Err(refuse("file-changed", file, "launcher changed during undo"));
        }
        fs::remove_file(file)?;
    }
    Ok(())
}
