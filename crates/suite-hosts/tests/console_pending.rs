//! Spec #3 amendment 2026-12-02 (#10): an interrupted console apply can be
//! finished or rolled back after the intent changed.
use std::{fs, path::Path};
use suite_hosts::{
    console::{self, Plugin},
    receipt::{self, Image, Operation, Pending, Target},
};

fn plugin(module: &Path) -> Plugin {
    Plugin {
        api: 1,
        tool: "fixture".into(),
        module: module.into(),
        sha256: "0".repeat(64),
    }
}

/// Applies `first`, then leaves a journal for `second` as an interrupted
/// apply would, with the manifest at the journal's start (`finished` false)
/// or result (`finished` true).
fn interrupted(root: &Path, receipts: &Path, finished: bool) -> Vec<u8> {
    let original = b"{\"tool\":\"fixture\",\"custom\":true}\n".to_vec();
    fs::create_dir_all(root).unwrap();
    fs::write(root.join("fixture.json"), &original).unwrap();
    console::apply(console::plan(root, receipts, &plugin(Path::new("/pkg/1/a.js")), true).unwrap())
        .unwrap();
    let target = Target {
        host: "console".into(),
        file: root.join("fixture.json"),
        name: "fixture".into(),
    };
    let path = receipt::receipt_path(receipts, &target).unwrap();
    let (image, Some(mut stored)) = receipt::read_receipt(&path, &target).unwrap() else {
        panic!("missing receipt");
    };
    let start = fs::read(&target.file).unwrap();
    let result = String::from_utf8(start.clone())
        .unwrap()
        .replace("/pkg/1/a.js", "/pkg/2/a.js");
    let mode = stored.after.mode;
    stored.intent = "f".repeat(64);
    stored.after = Image::new(&result, mode);
    stored.pending = Some(Pending {
        kind: Operation::Apply,
        start: receipt::image_digest(&Image::new(&start, mode)).unwrap(),
        result: receipt::image_digest(&stored.after).unwrap(),
    });
    receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    if finished {
        fs::write(&target.file, result).unwrap();
    }
    original
}

#[test]
fn a_new_intent_finishes_an_interrupted_apply_and_undo_restores_the_original() {
    for finished in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let (root, receipts) = (base.join("plugins"), base.join("receipts"));
        let original = interrupted(&root, &receipts, finished);
        let plan = console::plan(&root, &receipts, &plugin(Path::new("/pkg/3/a.js")), false)
            .expect("plan over an interrupted apply");
        console::apply(plan).unwrap();
        let manifest = fs::read_to_string(root.join("fixture.json")).unwrap();
        assert!(manifest.contains("/pkg/3/a.js"), "{manifest}");
        assert_eq!(
            console::undo(&root, &receipts, "fixture").unwrap(),
            "restored"
        );
        assert_eq!(fs::read(root.join("fixture.json")).unwrap(), original);
    }
}

#[test]
fn undo_rolls_back_an_interrupted_apply_at_its_start_or_result() {
    for finished in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let (root, receipts) = (base.join("plugins"), base.join("receipts"));
        let original = interrupted(&root, &receipts, finished);
        assert_eq!(
            console::undo(&root, &receipts, "fixture").unwrap(),
            "restored"
        );
        assert_eq!(fs::read(root.join("fixture.json")).unwrap(), original);
    }
}

#[test]
fn a_foreign_edit_during_an_interrupted_apply_still_refuses() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let (root, receipts) = (base.join("plugins"), base.join("receipts"));
    interrupted(&root, &receipts, false);
    fs::write(
        root.join("fixture.json"),
        "{\"tool\":\"fixture\",\"edited\":1}\n",
    )
    .unwrap();
    for error in [
        console::plan(&root, &receipts, &plugin(Path::new("/pkg/3/a.js")), true)
            .err()
            .unwrap(),
        console::undo(&root, &receipts, "fixture").unwrap_err(),
    ] {
        assert!(error.to_string().contains("pending-operation"), "{error}");
    }
}

#[test]
fn undo_resumes_after_its_own_journal_over_an_interrupted_apply() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let (root, receipts) = (base.join("plugins"), base.join("receipts"));
    let original = interrupted(&root, &receipts, false);
    let target = Target {
        host: "console".into(),
        file: root.join("fixture.json"),
        name: "fixture".into(),
    };
    let path = receipt::receipt_path(&receipts, &target).unwrap();
    let (image, Some(mut stored)) = receipt::read_receipt(&path, &target).unwrap() else {
        panic!("missing receipt");
    };
    let live = Image::new(fs::read(&target.file).unwrap(), stored.after.mode);
    stored.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&live).unwrap(),
        result: receipt::image_digest(&stored.before).unwrap(),
    });
    receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    assert_eq!(
        console::undo(&root, &receipts, "fixture").unwrap(),
        "restored"
    );
    assert_eq!(fs::read(&target.file).unwrap(), original);
}

#[test]
fn an_interrupted_undo_at_its_result_is_never_reapplied() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let (root, receipts) = (base.join("plugins"), base.join("receipts"));
    fs::create_dir_all(&root).unwrap();
    let module = Path::new("/pkg/1/a.js");
    console::apply(console::plan(&root, &receipts, &plugin(module), true).unwrap()).unwrap();
    let target = Target {
        host: "console".into(),
        file: root.join("fixture.json"),
        name: "fixture".into(),
    };
    let path = receipt::receipt_path(&receipts, &target).unwrap();
    let (image, Some(mut stored)) = receipt::read_receipt(&path, &target).unwrap() else {
        panic!("missing receipt");
    };
    stored.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&stored.after).unwrap(),
        result: receipt::image_digest(&stored.before).unwrap(),
    });
    receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    fs::remove_file(&target.file).unwrap();

    assert!(!console::owned_by_package(&root, &receipts, "fixture", Path::new("/pkg")).unwrap());
    for repair in [false, true] {
        let error = console::plan(&root, &receipts, &plugin(module), repair)
            .err()
            .unwrap();
        assert!(error.to_string().contains("pending-operation"), "{error}");
    }
    assert!(!target.file.exists());
    assert_eq!(
        console::undo(&root, &receipts, "fixture").unwrap(),
        "removed"
    );
    assert!(receipt::read_receipt(&path, &target).unwrap().1.is_none());
    assert!(!target.file.exists());
}

/// Leaves a journaled undo whose manifest is still at the undo's start.
fn undo_journaled(root: &Path, receipts: &Path) -> (Target, Vec<u8>) {
    fs::create_dir_all(root).unwrap();
    console::apply(console::plan(root, receipts, &plugin(Path::new("/pkg/1/a.js")), true).unwrap())
        .unwrap();
    let target = Target {
        host: "console".into(),
        file: root.join("fixture.json"),
        name: "fixture".into(),
    };
    let path = receipt::receipt_path(receipts, &target).unwrap();
    let (image, Some(mut stored)) = receipt::read_receipt(&path, &target).unwrap() else {
        panic!("missing receipt");
    };
    stored.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&stored.after).unwrap(),
        result: receipt::image_digest(&stored.before).unwrap(),
    });
    receipt::write_receipt(&path, &image, Some(&stored)).unwrap();
    let live = fs::read(&target.file).unwrap();
    (target, live)
}

#[test]
fn a_foreign_edit_during_an_interrupted_undo_is_not_reported_as_restored() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let (root, receipts) = (base.join("plugins"), base.join("receipts"));
    let (target, _) = undo_journaled(&root, &receipts);
    fs::write(&target.file, "{\"tool\":\"fixture\",\"edited\":1}\n").unwrap();
    assert!(console::pending_undo(&root, &receipts, "fixture").unwrap());
    assert!(!console::undo_at_result(&root, &receipts, "fixture").unwrap());
    let error = console::plan(&root, &receipts, &plugin(Path::new("/pkg/2/a.js")), true)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("pending-operation"), "{error}");
    assert!(!error.contains("already restored"), "{error}");
    // The refusal names the receipt and a restore step that lets the
    // interrupted operation finish.
    assert!(error.contains(receipts.to_str().unwrap()), "{error}");
    assert!(error.contains("before image"), "{error}");
    assert!(console::undo(&root, &receipts, "fixture").is_err());
}

#[test]
fn an_explicit_apply_plans_over_an_undo_still_at_its_start() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let (root, receipts) = (base.join("plugins"), base.join("receipts"));
    let (target, _) = undo_journaled(&root, &receipts);
    assert!(!console::undo_at_result(&root, &receipts, "fixture").unwrap());
    assert!(!console::owned_by_package(&root, &receipts, "fixture", Path::new("/pkg")).unwrap());
    console::apply(
        console::plan(&root, &receipts, &plugin(Path::new("/pkg/2/a.js")), true).unwrap(),
    )
    .unwrap();
    assert!(
        fs::read_to_string(&target.file)
            .unwrap()
            .contains("/pkg/2/a.js")
    );
    assert!(!console::pending_undo(&root, &receipts, "fixture").unwrap());
    assert_eq!(
        console::undo(&root, &receipts, "fixture").unwrap(),
        "removed"
    );
    assert!(!target.file.exists());
}
