mod size;

use crate::{
    Result, activate,
    process::{self, Inspection, VersionRoot},
    store::Store,
};
use semver::Version;
use serde::Serialize;
pub use size::{CandidateSize, SizeEstimate};
use std::{collections::BTreeMap, fs};

#[derive(Clone, Serialize)]
pub struct VersionRef {
    pub id: String,
    pub version: Version,
}

#[derive(Serialize)]
pub struct KeptVersion {
    #[serde(flatten)]
    pub version: VersionRef,
    pub current: bool,
    pub previous: bool,
    pub pids: Vec<u32>,
}

#[derive(Serialize)]
pub struct GcReport {
    pub dry_run: bool,
    pub inspected_uid: u32,
    pub permission_denied_pids: Vec<u32>,
    pub kept: Vec<KeptVersion>,
    pub removed: Vec<VersionRef>,
    pub would_remove: Vec<VersionRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_estimate: Option<SizeEstimate>,
}

pub fn collect(store: &Store, dry_run: bool) -> Result<GcReport> {
    collect_with(store, dry_run, process::inspect_roots)
}

/// Measure only the candidates from a successful, non-deleting GC preview.
pub fn preview_with_sizes(store: &Store) -> Result<GcReport> {
    let mut report = collect(store, true)?;
    report.size_estimate = Some(size::measure(store, &report.would_remove));
    Ok(report)
}

fn collect_with(
    store: &Store,
    dry_run: bool,
    inspect: impl FnOnce(&Store, &[VersionRoot]) -> Result<Inspection>,
) -> Result<GcReport> {
    let inspected_uid = process::invoking_uid();
    if inspected_uid == 0 {
        return Err("GC does not inspect root processes; run it as the suite owner".into());
    }
    let _lock = if dry_run || !store.home().exists() {
        None
    } else {
        Some(store.lock()?)
    };
    let roots = process::roots(store)?;
    if !roots.is_empty() {
        store.validate_home()?;
    }
    let Inspection { live, denied_pids } = inspect(store, &roots)
        .map_err(|error| format!("process inspection failed; no versions deleted: {error}"))?;
    let mut pointers = BTreeMap::new();
    for root in &roots {
        store.read_receipt(&root.id, &root.version)?;
        if let std::collections::btree_map::Entry::Vacant(entry) = pointers.entry(root.id.as_str())
        {
            entry.insert((
                activate::pointer(store, &root.id, "current")?,
                activate::pointer(store, &root.id, "previous")?,
            ));
        }
    }

    let mut report = GcReport {
        dry_run,
        inspected_uid,
        permission_denied_pids: denied_pids,
        kept: Vec::new(),
        removed: Vec::new(),
        would_remove: Vec::new(),
        size_estimate: None,
    };
    for root in &roots {
        let (current, previous) = &pointers[root.id.as_str()];
        let current = current.as_ref() == Some(&root.version);
        let previous = previous.as_ref() == Some(&root.version);
        let pids = live
            .iter()
            .filter(|process| process.id == root.id && process.version == root.version)
            .map(|process| process.pid)
            .collect::<Vec<_>>();
        let version = VersionRef {
            id: root.id.clone(),
            version: root.version.clone(),
        };
        if current || previous || !pids.is_empty() {
            report.kept.push(KeptVersion {
                version,
                current,
                previous,
                pids,
            });
        } else if dry_run {
            report.would_remove.push(version);
        } else {
            // The store lock remains held from discovery through deletion.
            fs::remove_dir_all(&root.path)
                .map_err(|error| format!("remove {} {}: {error}", root.id, root.version))?;
            report.removed.push(version);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog::Catalog, store::StagedPackage};
    use std::{
        io::{BufRead, BufReader},
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
        process::{Child, Command, Stdio},
    };

    struct Running(Child);

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn gc_keeps_pointers_and_live_holders_and_refuses_failed_inspection() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("store"));
        let catalog = Catalog::parse(
            r#"version = 1
[[tools]]
id = "fixture"
kind = "release"
source = "example/fixture"
binaries = ["fixture"]
"#,
        )
        .unwrap();
        let tool = catalog.get("fixture").unwrap();
        let versions: Vec<_> = (1..=4).map(|major| Version::new(major, 0, 0)).collect();
        for version in &versions {
            store
                .install_staged(tool, version, |root| {
                    let file = root.join("fixture");
                    fs::write(&file, "#!/bin/sh\nexit 0\n")?;
                    fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
                    Ok(StagedPackage {
                        binaries: [("fixture".into(), PathBuf::from("fixture"))].into(),
                        ..StagedPackage::default()
                    })
                })
                .unwrap();
        }
        symlink("4.0.0", store.package_dir("fixture").join("current")).unwrap();
        symlink("3.0.0", store.package_dir("fixture").join("previous")).unwrap();

        let held = store.version_dir("fixture", &versions[0]).join("fixture");
        let mut child = Running(
            Command::new("/bin/sh")
                .args([
                    "-c",
                    "exec 9<\"$1\"; printf 'ready\\n'; exec sleep 30",
                    "fixture",
                ])
                .arg(&held)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut ready = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");

        let failure = collect_with(&store, false, |_, _| {
            #[cfg(target_os = "linux")]
            process::inspect_scope(
                process::invoking_uid(),
                [Err("fixture process listing failed".into())],
                |_| panic!("listing failed before inspection"),
            )?;
            Err("fixture process listing failed".into())
        })
        .err()
        .unwrap()
        .to_string();
        assert!(failure.contains("no versions deleted"), "{failure}");
        assert!(
            failure.contains("fixture process listing failed"),
            "{failure}"
        );
        assert!(
            versions
                .iter()
                .all(|version| store.version_dir("fixture", version).is_dir())
        );

        let pid = child.0.id();
        let inspect_child = |_store: &Store, roots: &[VersionRoot]| {
            #[cfg(target_os = "linux")]
            {
                let uid = process::invoking_uid();
                let mut live = Vec::new();
                let own_denied = if pid == 12 { 13 } else { 12 };
                let denied_pids = process::inspect_scope(
                    uid,
                    [
                        Ok((10, 0)),
                        Ok((11, uid + 1)),
                        Ok((own_denied, uid)),
                        Ok((pid, uid)),
                    ],
                    |candidate| {
                        if candidate != pid {
                            return Err(std::io::Error::from_raw_os_error(libc::EACCES).into());
                        }
                        live = process::inspect_test_child(roots, pid)?;
                        Ok(())
                    },
                )?;
                Ok(Inspection { live, denied_pids })
            }
            #[cfg(not(target_os = "linux"))]
            {
                let mut inspection = process::inspect_roots(_store, roots)?;
                inspection.live.retain(|entry| entry.pid == pid);
                Ok(inspection)
            }
        };

        let preview = collect_with(&store, true, inspect_child).unwrap();
        assert_eq!(preview.would_remove[0].version, versions[1]);
        assert!(store.version_dir("fixture", &versions[1]).is_dir());
        let report = collect_with(&store, false, inspect_child).unwrap();
        assert_eq!(report.inspected_uid, process::invoking_uid());
        #[cfg(target_os = "linux")]
        assert_eq!(
            report.permission_denied_pids,
            [if pid == 12 { 13 } else { 12 }]
        );
        assert_eq!(report.removed.len(), 1);
        assert_eq!(report.removed[0].version, versions[1]);
        assert!(report.kept.iter().any(
            |entry| entry.version.version == versions[0] && entry.pids.contains(&child.0.id())
        ));
        assert!(child.0.try_wait().unwrap().is_none());
        drop(child);

        let report = collect_with(&store, false, inspect_child).unwrap();
        assert_eq!(report.removed.len(), 1);
        assert_eq!(report.removed[0].version, versions[0]);
        assert_eq!(report.kept.len(), 2);
        assert!(store.version_dir("fixture", &versions[2]).is_dir());
        assert!(store.version_dir("fixture", &versions[3]).is_dir());
    }
}
