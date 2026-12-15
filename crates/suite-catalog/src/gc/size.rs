use super::VersionRef;
use crate::store::Store;
use rustix::fs::{AtFlags, Dev, Dir, FileType, Mode, OFlags, open, openat, statat};
use serde::Serialize;
use std::{
    collections::HashSet,
    ffi::OsStr,
    fmt::Display,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

#[derive(Serialize)]
pub struct SizeEstimate {
    /// Count each regular file once across all candidates.
    pub logical_bytes: Option<u64>,
    pub candidates: Vec<CandidateSize>,
}

#[derive(Serialize)]
pub struct CandidateSize {
    #[serde(flatten)]
    pub version: VersionRef,
    /// Count each regular file once within this version.
    pub logical_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub(super) fn measure(store: &Store, candidates: &[VersionRef]) -> SizeEstimate {
    let mut seen = HashSet::new();
    let mut total = Some(0_u64);
    let mut sizes = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let (logical_bytes, error) = match version_size(store, candidate, &mut seen) {
            Ok((bytes, additional)) => {
                total = total.and_then(|sum| sum.checked_add(additional));
                (Some(bytes), None)
            }
            Err(error) => {
                // Never present a partial sum as the size of the whole set.
                total = None;
                (None, Some(error))
            }
        };
        sizes.push(CandidateSize {
            version: candidate.clone(),
            logical_bytes,
            error,
        });
    }
    SizeEstimate {
        logical_bytes: total,
        candidates: sizes,
    }
}

fn scan_error(operation: &str, path: &Path, cause: impl Display) -> String {
    format!(
        "Could not {operation} {path:?} ({cause}). Check permissions and retry `asuite gc --dry-run --estimate-size`."
    )
}

// Return this version's size and its contribution to the deduplicated total.
// Open one component at a time so a directory replaced by a link between
// stat and descent cannot redirect the walk.
fn version_size(
    store: &Store,
    candidate: &VersionRef,
    seen: &mut HashSet<(Dev, u64)>,
) -> Result<(u64, u64), String> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut root = open(store.home(), flags, Mode::empty())
        .map_err(|e| scan_error("open suite home", Path::new("../../.."), e))?;
    let version = candidate.version.to_string();
    for (name, relative) in [
        ("pkgs", "../.."),
        (candidate.id.as_str(), ".."),
        (&version, "."),
    ] {
        root = openat(&root, name, flags, Mode::empty())
            .map_err(|e| scan_error("open directory", Path::new(relative), e))?;
    }

    // The relative path is for diagnostics only. All lookups use directory descriptors.
    let mut relative = PathBuf::from(".");
    let mut stack = vec![Dir::new(root).map_err(|e| scan_error("read directory", &relative, e))?];
    let mut local = HashSet::new();
    let mut bytes = 0_u64;
    let mut additional = 0_u64;
    while let Some(dir) = stack.last_mut() {
        let Some(entry) = dir.read() else {
            stack.pop();
            relative.pop();
            continue;
        };
        let entry = entry.map_err(|e| scan_error("read directory", &relative, e))?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let parent = dir
            .fd()
            .map_err(|e| scan_error("access directory", &relative, e))?;
        relative.push(OsStr::from_bytes(name.to_bytes()));
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| scan_error("read metadata for", &relative, e))?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let child = openat(parent, name, flags, Mode::empty())
                    .map_err(|e| scan_error("open directory", &relative, e))?;
                stack
                    .push(Dir::new(child).map_err(|e| scan_error("read directory", &relative, e))?);
                continue;
            }
            FileType::RegularFile => {
                // Keep memory proportional to multiply linked files.
                let unique = stat.st_nlink == 1;
                let key = (stat.st_dev, stat.st_ino);
                if unique || local.insert(key) {
                    let len = u64::try_from(stat.st_size)
                        .map_err(|e| scan_error("read size of", &relative, e))?;
                    bytes = bytes
                        .checked_add(len)
                        .ok_or_else(|| scan_error("add size of", &relative, "size overflow"))?;
                    if unique || seen.insert(key) {
                        // A subset of the checked per-version total.
                        additional += len;
                    }
                }
            }
            _ => {}
        }
        relative.pop();
    }
    Ok((bytes, additional))
}

#[cfg(test)]
mod tests {
    use super::*;
    use semver::Version;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn incomplete_candidates_do_not_hide_known_sizes_or_report_partial_totals() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        let candidates: Vec<_> = (1..=4)
            .map(|major| VersionRef {
                id: "fixture".into(),
                version: Version::new(major, 0, 0),
            })
            .collect();
        let packages = store.package_dir("fixture");
        let blocked = packages.join("1.0.0/nested/blocked");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(packages.join("1.0.0/visible"), "partial").unwrap();
        fs::write(blocked.join("hidden"), "hidden").unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
        // The second candidate disappeared and the third became a symlink
        // between selection and measurement.
        symlink("4.0.0", packages.join("3.0.0")).unwrap();
        fs::create_dir(packages.join("4.0.0")).unwrap();
        fs::write(packages.join("4.0.0/data"), "known").unwrap();

        let estimate = measure(&store, &candidates);
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
        let result = serde_json::to_value(estimate).unwrap();
        assert_eq!(result.get("logical_bytes"), Some(&serde_json::Value::Null));
        let rows = result["candidates"].as_array().unwrap();
        for row in &rows[..3] {
            assert_eq!(row.get("logical_bytes"), Some(&serde_json::Value::Null));
            let error = row["error"].as_str().unwrap();
            assert!(
                error.contains("Check permissions and retry `asuite gc --dry-run --estimate-size`"),
                "{error}"
            );
            assert!(!error.contains(&*temp.path().to_string_lossy()), "{error}");
        }
        let error = rows[0]["error"].as_str().unwrap();
        assert!(
            error.contains(r#"open directory "./nested/blocked""#),
            "{error}"
        );
        assert!(
            error.contains(&std::io::Error::from_raw_os_error(libc::EACCES).to_string()),
            "{error}"
        );
        for row in &rows[1..3] {
            let error = row["error"].as_str().unwrap();
            assert!(error.contains(r#"open directory ".""#), "{error}");
        }
        assert_eq!(rows[3]["logical_bytes"], 5);
        assert!(rows[3].get("error").is_none());
    }
}
