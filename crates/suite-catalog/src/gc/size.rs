use super::VersionRef;
use crate::store::Store;
use rustix::fs::{AtFlags, Dev, Dir, FileType, Mode, OFlags, open, openat, statat};
use serde::Serialize;
use std::{collections::HashSet, io};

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
                (None, Some(error.to_string()))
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

// Return this version's size and its contribution to the deduplicated total.
// Open one component at a time so a directory replaced by a link between
// stat and descent cannot redirect the walk.
fn version_size(
    store: &Store,
    candidate: &VersionRef,
    seen: &mut HashSet<(Dev, u64)>,
) -> io::Result<(u64, u64)> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut root = open(store.home(), flags, Mode::empty())?;
    let version = candidate.version.to_string();
    for name in ["pkgs", candidate.id.as_str(), &version] {
        root = openat(&root, name, flags, Mode::empty())?;
    }

    let mut stack = vec![Dir::new(root)?];
    let mut local = HashSet::new();
    let mut bytes = 0_u64;
    let mut additional = 0_u64;
    while let Some(dir) = stack.last_mut() {
        let Some(entry) = dir.read() else {
            stack.pop();
            continue;
        };
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let parent = dir.fd()?;
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let child = openat(parent, name, flags, Mode::empty())?;
                stack.push(Dir::new(child)?);
            }
            FileType::RegularFile => {
                // Keep memory proportional to multiply linked files.
                let unique = stat.st_nlink == 1;
                let key = (stat.st_dev, stat.st_ino);
                if unique || local.insert(key) {
                    let len = u64::try_from(stat.st_size).map_err(io::Error::other)?;
                    bytes = bytes
                        .checked_add(len)
                        .ok_or_else(|| io::Error::other("size overflow"))?;
                    if unique || seen.insert(key) {
                        // A subset of the checked per-version total.
                        additional += len;
                    }
                }
            }
            _ => {}
        }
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
        let blocked = packages.join("1.0.0/blocked");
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
            assert!(!row["error"].as_str().unwrap().is_empty());
        }
        assert_eq!(rows[3]["logical_bytes"], 5);
        assert!(rows[3].get("error").is_none());
    }
}
