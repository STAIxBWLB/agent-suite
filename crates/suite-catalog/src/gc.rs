use crate::{
    Result, activate,
    process::{self, LiveProcess, VersionRoot},
    store::Store,
};
use semver::Version;
use serde::Serialize;
use std::{collections::BTreeMap, fs};

#[derive(Serialize)]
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
    pub kept: Vec<KeptVersion>,
    pub removed: Vec<VersionRef>,
    pub would_remove: Vec<VersionRef>,
}

pub fn collect(store: &Store, dry_run: bool) -> Result<GcReport> {
    collect_with(store, dry_run, process::inspect_roots)
}

fn collect_with(
    store: &Store,
    dry_run: bool,
    inspect: impl FnOnce(&Store, &[VersionRoot]) -> Result<Vec<LiveProcess>>,
) -> Result<GcReport> {
    let _lock = if dry_run || !store.home().exists() {
        None
    } else {
        Some(store.lock()?)
    };
    let roots = process::roots(store)?;
    let live = inspect(store, &roots)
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
        kept: Vec::new(),
        removed: Vec::new(),
        would_remove: Vec::new(),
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
        let locked = store.lock().unwrap();
        for version in &versions {
            locked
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
        drop(locked);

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
            Err("fixture scanner denied fd inspection".into())
        })
        .err()
        .unwrap()
        .to_string();
        assert!(
            failure.contains("fixture scanner denied fd inspection"),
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
                process::inspect_test_child(roots, pid)
            }
            #[cfg(not(target_os = "linux"))]
            {
                Ok(process::inspect_roots(_store, roots)?
                    .into_iter()
                    .filter(|entry| entry.pid == pid)
                    .collect())
            }
        };

        let preview = collect_with(&store, true, inspect_child).unwrap();
        assert_eq!(preview.would_remove[0].version, versions[1]);
        assert!(store.version_dir("fixture", &versions[1]).is_dir());
        let report = collect_with(&store, false, inspect_child).unwrap();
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
