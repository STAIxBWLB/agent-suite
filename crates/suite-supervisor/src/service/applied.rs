//! The applied record: which unit image the manager last loaded.

use super::refuse;
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use suite_catalog::Result;
use suite_hosts::receipt::{self, Image};

/// `applied` sits beside the receipt: the digest of the unit image the
/// manager last loaded through a successful enable sequence.
fn applied_file(receipt_file: &Path) -> PathBuf {
    receipt_file.with_extension("applied")
}

pub(super) fn read_applied(receipt_file: &Path) -> Result<Option<String>> {
    let file = applied_file(receipt_file);
    match fs::read_to_string(&file) {
        Ok(text) => Ok(Some(text.trim().to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(refuse(&file, &format!("cannot be read: {error}"))),
    }
}

pub(super) fn write_applied(receipt_file: &Path, image: &Image) -> Result<()> {
    let file = applied_file(receipt_file);
    let temporary = file.with_extension(format!("applied.{}.tmp", std::process::id()));
    fs::write(&temporary, format!("{}\n", receipt::image_digest(image)?))?;
    fs::rename(&temporary, &file)?;
    Ok(())
}

pub(super) fn remove_applied(receipt_file: &Path) -> Result<()> {
    match fs::remove_file(applied_file(receipt_file)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}
