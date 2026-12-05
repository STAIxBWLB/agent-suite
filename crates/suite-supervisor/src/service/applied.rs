//! The applied record: which unit image the manager last loaded.

use super::{publish, read_unit, refuse};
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
    let current = read_unit(&file)?;
    applied_digest(&file, &current)
}

fn applied_digest(file: &Path, image: &Image) -> Result<Option<String>> {
    let Some(bytes) = image.decode()? else {
        return Ok(None);
    };
    let digest = bytes
        .strip_suffix(b"\n")
        .filter(|digest| {
            digest.len() == 64
                && digest
                    .iter()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
        })
        .and_then(|digest| std::str::from_utf8(digest).ok())
        .ok_or_else(|| {
            refuse(
                file,
                "is not a valid applied digest; move it aside, then retry",
            )
        })?;
    Ok(Some(digest.to_owned()))
}

pub(super) fn write_applied(receipt_file: &Path, image: &Image) -> Result<()> {
    let file = applied_file(receipt_file);
    let current = read_unit(&file)?;
    applied_digest(&file, &current)?;
    let desired = Image::new(format!("{}\n", receipt::image_digest(image)?), 0o600);
    publish(&file, &current, &desired)
}

pub(super) fn remove_applied(receipt_file: &Path) -> Result<()> {
    match fs::remove_file(applied_file(receipt_file)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn applied_record_refuses_a_symlink_and_preserves_its_target() {
        let root = tempfile::tempdir().unwrap();
        let receipt = root.path().join("service.json");
        let other = root.path().join("other");
        let image = Image::new("unit", 0o644);
        fs::write(
            &other,
            format!("{}\n", receipt::image_digest(&image).unwrap()),
        )
        .unwrap();
        let before = fs::read(&other).unwrap();
        symlink(&other, applied_file(&receipt)).unwrap();
        assert!(read_applied(&receipt).is_err());
        assert!(write_applied(&receipt, &image).is_err());
        assert_eq!(fs::read(other).unwrap(), before);
    }
}
