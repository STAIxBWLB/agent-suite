//! Interrupted console writes of `ajob_console.rs` and what settles them.
use super::*;
use suite_hosts::receipt::{self, Image, Operation, Pending, Target};

/// Rewrites the receipt of `file` as an operation leaves it that stopped before
/// or after it published `result`.
fn interrupt(f: &Fixture, file: PathBuf, kind: Operation, published: bool) {
    let target = Target {
        host: "console".into(),
        file,
        name: "ajob".into(),
    };
    let path = receipt::receipt_path(&f.store.home().join("receipts"), &target).unwrap();
    let (image, stored) = receipt::read_receipt(&path, &target).unwrap();
    let mut stored = stored.unwrap();
    let written = stored.after.clone();
    let apply = kind == Operation::Apply;
    let (start, result) = match kind {
        Operation::Apply => (Image::absent(), written),
        Operation::Undo => (written, Image::absent()),
    };
    stored.pending = Some(Pending {
        kind,
        start: receipt::image_digest(&start).unwrap(),
        result: receipt::image_digest(&result).unwrap(),
    });
    receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    if apply != published {
        fs::remove_file(&target.file).unwrap();
    }
    // A killed writer of an earlier version also leaves its lock file.
    fs::write(target.file.with_extension("json.agent-hosts.lock"), "").unwrap();
}

#[test]
fn an_interrupted_workspace_write_is_finished_or_undone() {
    for apply in [true, false] {
        for published in [true, false] {
            for undo in [true, false] {
                let f = with_plugin();
                set(&f, "first");
                sync(&f, &APPLY);
                let kind = if apply {
                    Operation::Apply
                } else {
                    Operation::Undo
                };
                interrupt(&f, workspace(&f), kind, published);
                assert!(skew(&f).is_some());
                if undo {
                    sync(&f, &UNDO);
                    assert!(!workspace(&f).exists() && !registration(&f).exists());
                    assert_eq!(changes(&sync(&f, &UNDO)), []);
                } else {
                    // The setting may change before the retry.
                    let second = set(&f, "second");
                    sync(&f, &APPLY);
                    assert_workspace(&f, &second);
                    assert_eq!(
                        changes(&sync(&f, &APPLY)),
                        expect(&f, "unchanged", "unchanged")
                    );
                }
                assert_eq!(skew(&f), None);
            }
        }
    }
}

#[test]
fn an_interrupted_registration_is_finished_or_undone() {
    for kind in [Operation::Apply, Operation::Undo] {
        for published in [true, false] {
            for args in [&APPLY, &UNDO] {
                let f = with_plugin();
                let directory = set(&f, "jobs");
                sync(&f, &APPLY);
                interrupt(&f, registration(&f), kind.clone(), published);
                // An interrupted undo is finished before the next apply.
                if kind == Operation::Undo && args == &APPLY {
                    sync(&f, &UNDO);
                }
                sync(&f, args);
                if args == &APPLY {
                    assert!(registration(&f).is_file());
                    assert_workspace(&f, &directory);
                } else {
                    assert!(!workspace(&f).exists() && !registration(&f).exists());
                }
                assert_eq!(skew(&f), None);
            }
        }
    }
}

/// However far an undo got, and whatever the setting and the active release are
/// by then, the only advice is to finish it.
#[test]
fn an_interrupted_undo_asks_for_nothing_but_an_undo() {
    let undo = "asuite sync --hosts console --tools ajob --undo";
    // The registration, then the workspace file: `None` before its journal.
    for (registration_published, file_published, rollback) in [
        (false, None, true),
        (true, None, false),
        (true, Some(false), true),
        (true, Some(true), false),
    ] {
        let f = with_plugin();
        set(&f, "first");
        sync(&f, &APPLY);
        let pending = |state: &str| {
            assert_eq!(
                repairs(&f),
                [("console-undo-pending".into(), undo.into())],
                "{registration_published} {file_published:?} {state}"
            );
        };
        interrupt(
            &f,
            registration(&f),
            Operation::Undo,
            registration_published,
        );
        if let Some(published) = file_published {
            interrupt(&f, workspace(&f), Operation::Undo, published);
        }
        pending("as it was");
        set(&f, "second");
        pending("another setting");
        if rollback {
            assert!(f.run(&["rollback", "ajob"]).status.success());
            pending("a release without a plugin");
        } else {
            unset(&f);
            pending("no setting");
        }
        sync(&f, &["--hosts", "console", "--tools", "ajob", "--undo"]);
        assert!(!workspace(&f).exists() && !registration(&f).exists());
        assert_eq!(repairs(&f), []);
    }
}

#[test]
fn an_undo_that_cannot_remove_the_workspace_file_stays_pending() {
    let f = with_plugin();
    set(&f, "jobs");
    sync(&f, &APPLY);
    fs::write(workspace(&f), "{}\n").unwrap();
    assert_eq!(
        changes(&refused(&f, &UNDO)),
        [
            (registration(&f), "removed".into()),
            (workspace(&f), "refused".into())
        ]
    );
    assert_eq!(repairs(&f)[0].0, "console-undo-pending");
    // The advice in the refusal: delete the file, then rerun.
    fs::remove_file(workspace(&f)).unwrap();
    sync(&f, &UNDO);
    assert_eq!(repairs(&f), []);
    assert_eq!(changes(&sync(&f, &UNDO)), []);
}
