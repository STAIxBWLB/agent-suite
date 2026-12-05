//! A durable redo generation. Immutable staged sources stay available until
//! every destination, including the receipt, has been synced.

use super::{
    Id, Result, Secrets, Staged, inspect_private, path_error, read_private, stage_private,
    sync_directory, temporary_name,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

pub(super) const PENDING: &str = ".pending-write";
const INTENT: &str = "intent.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    generation: String,
    entries: Vec<Operation>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    target: PathBuf,
    staged: Option<usize>,
}

pub(super) fn pending(secrets: &Secrets) -> Result<bool> {
    let path = secrets.root.join(PENDING);
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(path_error("inspect pending secrets write", &path, error)),
    }
}

pub(super) fn publish(
    secrets: &Secrets,
    command: &str,
    staged: Vec<Staged>,
    removals: &[PathBuf],
    receipt: Staged,
) -> Result<()> {
    let generation = temporary_name("generation");
    let directory = secrets.root.join(&generation);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .map_err(|error| path_error("create recovery generation", &directory, error))?;
    let intent = (|| -> Result<Intent> {
        let mut entries = Vec::new();
        let keep = |stage: &Staged, entries: &mut Vec<Operation>| -> Result<()> {
            let index = entries.len();
            let file = directory.join(index.to_string());
            fs::hard_link(&stage.temporary, &file)
                .map_err(|error| path_error("retain staged file", &file, error))?;
            entries.push(Operation {
                target: stage.path.strip_prefix(&secrets.root)?.to_owned(),
                staged: Some(index),
            });
            Ok(())
        };
        for stage in &staged {
            keep(stage, &mut entries)?;
        }
        for path in removals {
            entries.push(Operation {
                target: path.strip_prefix(&secrets.root)?.to_owned(),
                staged: None,
            });
        }
        keep(&receipt, &mut entries)?;
        let intent = Intent {
            generation,
            entries,
        };
        stage_private(
            &secrets.root,
            &directory.join(INTENT),
            &serde_json::to_vec(&intent)?,
        )?
        .publish()?;
        sync_directory(&directory)?;
        Ok(intent)
    })();
    // The durable copies are now in the generation directory. No unnamed
    // staging files in store/ or prev/ survive a publication interruption.
    drop(staged);
    drop(receipt);
    let pending = secrets.root.join(PENDING);
    let publish_intent = intent.and_then(|intent| {
        fs::rename(&directory, &pending)
            .map_err(|error| path_error("publish recovery intent", &pending, error))?;
        Ok(intent)
    });
    let intent = match publish_intent {
        Ok(intent) => intent,
        Err(error) => {
            let _ = fs::remove_dir_all(&directory);
            return Err(error);
        }
    };
    // Once published, only finish may retire the generation. In particular,
    // a failed sync of the retirement must leave the staged bytes available.
    let result = (|| {
        sync_directory(&secrets.root)?;
        sync_directory(secrets.quarantine_parent())?;
        finish(secrets, &pending, &intent)
    })();
    match result {
        Err(error) => Err(format!(
            "secrets {command} write is pending: {error}. Run asuite secrets doctor to complete it. Do not rerun the original command."
        ).into()),
        Ok(Some(error)) => Err(format!(
            "secrets {command} write completed, but recovery cleanup failed: {error}. Run asuite secrets doctor to check for leftover staging. Do not rerun the original command."
        ).into()),
        Ok(None) => Ok(()),
    }
}

pub(super) fn recover(secrets: &Secrets) -> Result<bool> {
    if !pending(secrets)? {
        return Ok(false);
    }
    let directory = secrets.root.join(PENDING);
    secrets.check_directories()?;
    let path = directory.join(INTENT);
    secrets.check_tree(&path)?;
    let intent = serde_json::from_slice(&read_private(&path)?).map_err(
        |_| "invalid secrets recovery intent; inspect the pending transaction directory",
    )?;
    // Recovery completed even if cleanup failed. Doctor can now report
    // any remaining generation alongside the recovered flag.
    finish(secrets, &directory, &intent).map(|_| true)
}

/// The inner error is cleanup-only: every destination and the receipt
/// have already been published and synced.
fn finish(
    secrets: &Secrets,
    directory: &Path,
    intent: &Intent,
) -> Result<Option<Box<dyn std::error::Error + Send + Sync>>> {
    let valid_target = |target: &Path| {
        ["index.toml", "prev.toml", "receipts.jsonl"]
            .iter()
            .any(|name| target.as_os_str() == *name)
            || ["store", "prev"].iter().any(|tree| {
                target
                    .strip_prefix(tree)
                    .ok()
                    .and_then(Path::to_str)
                    .is_some_and(|id| Id::parse(id).is_ok())
            })
    };
    let mut seen = BTreeSet::new();
    let valid_generation = intent
        .generation
        .strip_prefix(".generation-")
        .is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'-')
        });
    if !valid_generation
        || !intent.entries.last().is_some_and(|entry| {
            entry.target.as_os_str() == "receipts.jsonl" && entry.staged.is_some()
        })
        || intent.entries.iter().enumerate().any(|(position, entry)| {
            !valid_target(&entry.target)
                || !seen.insert(entry.target.as_path())
                || match entry.staged {
                    Some(index) => index != position,
                    None => !entry.target.starts_with("store") && !entry.target.starts_with("prev"),
                }
        })
    {
        return Err(
            "invalid secrets recovery intent; inspect the pending transaction directory".into(),
        );
    }

    // Verify every source and destination before publishing any of this replay.
    for entry in &intent.entries {
        secrets.check_tree(&secrets.root.join(&entry.target))?;
        if let Some(index) = entry.staged {
            let staged = directory.join(index.to_string());
            inspect_private(&staged, false, secrets.quarantine_parent()).map_err(|finding| {
                if finding.code == "missing" {
                    format!("staged file {index} is missing; restore it before retrying recovery")
                } else {
                    format!(
                        "staged file {index} is unsafe; inspect the pending transaction directory"
                    )
                }
            })?;
        }
    }
    for entry in &intent.entries {
        let target = secrets.root.join(&entry.target);
        let parent = target.parent().expect("relative target has a parent");
        if let Some(index) = entry.staged {
            super::ensure_parent(&secrets.root, &target)?;
            let staged = directory.join(index.to_string());
            publish_file(&staged, &target, &intent.generation, index)?;
        } else {
            match fs::remove_file(&target) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(path_error("remove", &target, error)),
            }
            sync_directory(parent)?;
        }
        for ancestor in parent
            .ancestors()
            .skip(1)
            .take_while(|path| path.starts_with(&secrets.root))
        {
            sync_directory(ancestor)?;
        }
        #[cfg(test)]
        interrupt_after_publish()?;
    }

    // Do not delete staged files while the intent is still discoverable.
    let retired = secrets.root.join(&intent.generation);
    fs::rename(directory, &retired)
        .map_err(|error| path_error("retire recovery generation", directory, error))?;
    Ok((|| -> Result<()> {
        #[cfg(test)]
        interrupt_after_publish()?;
        sync_directory(&secrets.root)?;
        fs::remove_dir_all(&retired)
            .map_err(|error| path_error("remove retired recovery generation", &retired, error))?;
        #[cfg(test)]
        interrupt_after_publish()?;
        sync_directory(&secrets.root)
    })()
    .err())
}

fn publish_file(staged: &Path, target: &Path, generation: &str, index: usize) -> Result<()> {
    let source =
        fs::metadata(staged).map_err(|error| path_error("inspect staged file", staged, error))?;
    let same_inode = |file: &fs::Metadata| file.dev() == source.dev() && file.ino() == source.ino();
    // Unlike a process-local temporary name, this one can be found after a
    // crash between hard_link and rename.
    let temporary = target.with_file_name(format!("{generation}-{index}"));
    let existing = match fs::symlink_metadata(&temporary) {
        Ok(file) if same_inode(&file) => true,
        Ok(_) => {
            return Err(
                "unexpected file at a recovery staging path; inspect the pending write".into(),
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(path_error(
                "inspect recovery staging path",
                &temporary,
                error,
            ));
        }
    };
    if fs::symlink_metadata(target).is_ok_and(|file| same_inode(&file)) {
        if existing {
            fs::remove_file(&temporary)?;
        }
    } else {
        if !existing {
            fs::hard_link(staged, &temporary)
                .map_err(|error| path_error("link staged file", &temporary, error))?;
        }
        fs::rename(&temporary, target).map_err(|error| path_error("replace", target, error))?;
    }
    sync_directory(target.parent().expect("relative target has a parent"))
}

#[cfg(test)]
thread_local! {
    pub(super) static INTERRUPT_AFTER: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn interrupt_after_publish() -> Result<()> {
    INTERRUPT_AFTER.with(|step| match step.get() {
        Some(1) => {
            step.set(None);
            Err("fixture interruption after publishing a destination".into())
        }
        Some(remaining) => {
            step.set(Some(remaining - 1));
            Ok(())
        }
        None => Ok(()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Kind;

    const OLD: &[u8] = b"fixture-old-generation";
    const NEW: &[u8] = b"fixture-new-generation";

    fn fixture() -> (tempfile::TempDir, Secrets, Id) {
        let temp = tempfile::tempdir().unwrap();
        let suite = temp.path().canonicalize().unwrap().join("suite");
        let secrets = Secrets::new(&suite).unwrap();
        let id = Id::parse("io/transaction.env").unwrap();
        secrets
            .set(&id, Kind::Value, OLD.to_vec(), None, None, true)
            .unwrap();
        (temp, secrets, id)
    }

    fn receipts(secrets: &Secrets) -> String {
        fs::read_to_string(secrets.root.join("receipts.jsonl")).unwrap()
    }

    #[test]
    fn recovery_finishes_each_interrupted_publish_exactly_once() {
        // Previous value, current value, previous index, current index,
        // receipt. Interrupt after each, including the completed receipt.
        for step in 1..=5 {
            let (_temp, secrets, id) = fixture();
            assert!(!pending(&secrets).unwrap());
            let before = receipts(&secrets);
            INTERRUPT_AFTER.set(Some(step));
            let result = secrets.set(
                &id,
                Kind::File,
                NEW.to_vec(),
                None,
                Some("2028-02-29".to_owned()),
                true,
            );
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("secrets set write is pending"),
                "step {step}"
            );
            assert!(error.contains(
                "Run asuite secrets doctor to complete it. Do not rerun the original command."
            ));
            let intent = fs::read(secrets.root.join(PENDING).join(INTENT)).unwrap();
            let intent = std::str::from_utf8(&intent).unwrap();
            assert!(intent.contains(id.as_str()));
            for value in [OLD, NEW] {
                assert!(!intent.contains(std::str::from_utf8(value).unwrap()));
            }

            // Exercise all three recovery entry points without modifying the
            // completed generation afterwards.
            match step % 3 {
                0 => drop(secrets.lock().unwrap()),
                1 => assert!(secrets.doctor().unwrap().findings.is_empty()),
                _ => assert!(secrets.get(&id).is_ok()),
            }
            assert!(!pending(&secrets).unwrap(), "step {step}");
            let (kind, value) = secrets.get(&id).unwrap();
            assert_eq!(kind, Kind::File);
            assert_eq!(value, NEW);
            let index = secrets.read_index("index.toml").unwrap();
            assert_eq!(index[id.as_str()].expires.as_deref(), Some("2028-02-29"));
            assert_eq!(read_private(&secrets.prev_path(&id)).unwrap(), OLD);
            let previous = secrets.read_index("prev.toml").unwrap();
            assert_eq!(previous[id.as_str()].kind, Kind::Value);
            let after = receipts(&secrets);
            assert!(after.starts_with(&before));
            assert_eq!(after.lines().count(), before.lines().count() + 1);
            assert!(!after.contains(std::str::from_utf8(NEW).unwrap()));
        }
    }

    #[test]
    fn recovery_finishes_removals_and_undo_even_after_a_value_moves() {
        for step in 1..=5 {
            let (_temp, secrets, id) = fixture();
            INTERRUPT_AFTER.set(Some(step));
            let error = secrets.remove(&id, true).unwrap_err().to_string();
            assert!(error.contains("secrets rm write is pending"));
            assert!(error.contains(
                "Run asuite secrets doctor to complete it. Do not rerun the original command."
            ));
            assert!(secrets.get(&id).is_err()); // recovery removes the entry
            assert!(!pending(&secrets).unwrap());
            assert!(secrets.read_index("index.toml").unwrap().is_empty());

            INTERRUPT_AFTER.set(Some(step));
            let error = secrets.undo(&id, true).unwrap_err().to_string();
            assert!(error.contains("secrets undo write is pending"));
            assert!(error.contains(
                "Run asuite secrets doctor to complete it. Do not rerun the original command."
            ));
            let (kind, value) = secrets.get(&id).unwrap();
            assert_eq!(kind, Kind::Value);
            assert_eq!(value, OLD);
            assert!(!pending(&secrets).unwrap());
            assert!(!secrets.prev_path(&id).exists());
            assert_eq!(receipts(&secrets).lines().count(), 3);
        }
    }

    #[test]
    fn recovery_reuses_the_link_left_before_a_publish_rename() {
        let (_temp, secrets, id) = fixture();
        INTERRUPT_AFTER.set(Some(1));
        assert!(
            secrets
                .set(&id, Kind::File, NEW.to_vec(), None, None, true)
                .is_err()
        );
        let directory = secrets.root.join(PENDING);
        let intent: Intent =
            serde_json::from_slice(&fs::read(directory.join(INTENT)).unwrap()).unwrap();
        let index = 1;
        let target = secrets.root.join(&intent.entries[index].target);
        let staging = target.with_file_name(format!("{}-{index}", intent.generation));
        fs::hard_link(directory.join(index.to_string()), &staging).unwrap();
        assert_eq!(secrets.get(&id).unwrap().1, NEW);
        assert!(!staging.exists());
        assert!(!pending(&secrets).unwrap());
        assert!(secrets.walk_store().unwrap().1.is_empty());
    }

    #[test]
    fn late_cleanup_failures_report_a_completed_write() {
        for step in [6, 7] {
            let (_temp, secrets, id) = fixture();
            INTERRUPT_AFTER.set(Some(step));
            let error = secrets
                .set(&id, Kind::File, NEW.to_vec(), None, None, true)
                .unwrap_err()
                .to_string();
            assert!(error.contains("secrets set write completed, but recovery cleanup failed"));
            assert!(error.contains("asuite secrets doctor to check for leftover staging"));
            assert!(!pending(&secrets).unwrap());
            assert_eq!(secrets.get(&id).unwrap().1, NEW);
            assert_eq!(receipts(&secrets).lines().count(), 2);
            let health = secrets.doctor().unwrap();
            assert_eq!(
                health
                    .findings
                    .iter()
                    .any(|finding| finding.code == "secrets-generation-leftover"),
                step == 6
            );
        }
    }

    #[test]
    fn doctor_reports_recovery_even_when_late_cleanup_fails() {
        for step in [6, 7] {
            let (_temp, secrets, id) = fixture();
            INTERRUPT_AFTER.set(Some(1));
            assert!(
                secrets
                    .set(&id, Kind::File, NEW.to_vec(), None, None, true)
                    .is_err()
            );
            INTERRUPT_AFTER.set(Some(step));
            let health = secrets.doctor().unwrap();
            assert!(health.recovered);
            assert_eq!(
                health
                    .findings
                    .iter()
                    .any(|finding| finding.code == "secrets-generation-leftover"),
                step == 6
            );
            assert!(!pending(&secrets).unwrap());
            assert_eq!(secrets.get(&id).unwrap().1, NEW);
            assert_eq!(receipts(&secrets).lines().count(), 2);
        }
    }

    #[test]
    fn doctor_refuses_to_guess_a_generation_with_missing_staging() {
        let (_temp, secrets, id) = fixture();
        INTERRUPT_AFTER.set(Some(1));
        assert!(
            secrets
                .set(&id, Kind::File, NEW.to_vec(), None, None, true)
                .is_err()
        );
        let directory = secrets.root.join(PENDING);
        fs::remove_file(directory.join("1")).unwrap();

        let health = secrets.doctor().unwrap();
        assert_eq!(health.entries, 0);
        assert_eq!(health.findings[0].code, "secrets-recovery");
        assert!(
            health.findings[0]
                .detail
                .contains("staged file 1 is missing")
        );
        assert!(health.findings[0].repair.starts_with("ls -ld -- "));
        assert!(health.findings[0].repair.contains("asuite secrets doctor"));
        let report = serde_json::to_string(&health).unwrap();
        assert!(!report.contains(std::str::from_utf8(NEW).unwrap()));
        assert!(pending(&secrets).unwrap());
        assert!(secrets.get(&id).is_err());
        assert_eq!(read_private(&secrets.store_path(&id)).unwrap(), OLD);
    }
}
