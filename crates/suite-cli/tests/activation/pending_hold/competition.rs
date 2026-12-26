//! Older releases could journal more than one operation from the same bytes.
use super::*;

fn undo(f: &Fixture, id: &str) -> Value {
    sync(f, &["--hosts", "claude", "--tools", id, "--undo"])
}

fn read(f: &Fixture, target: &Target) -> (Image, Receipt) {
    let (image, stored) = receipt::read_receipt(&path(f, target), target).unwrap();
    (image, stored.unwrap())
}

// Get the result through the CLI, then rewind the file and receipt so
// the second operation can be interrupted at exactly the same start.
fn undo_journal(f: &Fixture, id: &str) -> Receipt {
    let target = claude(f, id);
    let (_, mut stored) = read(f, &target);
    let start = fs::read(&target.file).unwrap();
    undo(f, id);
    let result = fs::read(&target.file).unwrap();
    fs::write(&target.file, &start).unwrap();
    receipt::write_receipt(&path(f, &target), &Image::absent(), Some(&stored)).unwrap();
    let mode = stored.after.mode;
    stored.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&Image::new(start, mode)).unwrap(),
        result: receipt::image_digest(&Image::new(result, mode)).unwrap(),
    });
    stored
}

fn interrupt_undo(f: &Fixture, journal: &Receipt) {
    let target = &journal.target;
    let (image, _) = read(f, target);
    receipt::write_receipt(&path(f, target), &image, Some(journal)).unwrap();
}

fn command(id: &str) -> String {
    format!("asuite sync --hosts claude --tools {id} --undo")
}

fn cancel_competitor(f: &Fixture, waiting: &str, cancel: &str) -> Value {
    let actions = blocked(f, "claude", "achan,ajob");
    let before = snapshot(f);
    let refused = refused(f, &["--hosts", "claude", "--tools", waiting, "--undo"]);
    assert_eq!(snapshot(f), before);
    let out = f.run(&[
        "sync", "--hosts", "claude", "--tools", cancel, "--undo", "--json",
    ]);
    assert!(
        out.status.success(),
        "{refused} vs {}",
        String::from_utf8_lossy(&out.stdout)
    );
    for row in [
        find(&actions, "claude", waiting),
        find(&actions, "claude", cancel),
        find(&refused, "claude", waiting),
    ] {
        let advice = reason(row);
        assert!(advice.contains(&command(cancel)), "{advice}");
    }
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn two_unwritten_undos_leave_a_way_to_remove_both_entries() {
    for order in ["achan,ajob", "ajob,achan"] {
        let f = pair();
        let file = f.home.join(".claude.json");
        let original = fs::read(&file).unwrap();
        for id in order.split(',') {
            apply(&f, id);
        }
        let installed = fs::read(&file).unwrap();
        let first = undo_journal(&f, "achan");
        let second = undo_journal(&f, "ajob");
        interrupt_undo(&f, &first);
        interrupt_undo(&f, &second);
        let waiting = read(&f, &second.target).0;
        let actions = cancel_competitor(&f, "ajob", "achan");
        let row = find(&actions, "claude", "achan");
        assert_eq!(row["code"], "undo-cancelled", "{row}");
        assert!(row["reason"].as_str().unwrap().contains("ajob"), "{row}");
        assert_eq!(fs::read(&file).unwrap(), installed);
        assert_eq!(read(&f, &second.target).0, waiting);
        assert_eq!(
            read(&f, &first.target).1,
            Receipt {
                pending: None,
                ..first
            }
        );
        undo(&f, "ajob");
        undo(&f, "achan");
        assert_eq!(fs::read(&file).unwrap(), original);
        for id in ["achan", "ajob"] {
            assert!(!path(&f, &claude(&f, id)).exists());
        }
    }
}

#[test]
fn a_mixed_pair_always_names_the_apply_to_cancel() {
    for (remove, add) in [("achan", "ajob"), ("ajob", "achan")] {
        let f = pair();
        let file = f.home.join(".claude.json");
        let original = fs::read(&file).unwrap();
        apply(&f, remove);
        let journal = undo_journal(&f, remove);
        pending_apply(&f, add);
        interrupt_undo(&f, &journal);
        let installed = fs::read(&file).unwrap();
        cancel_competitor(&f, remove, add);
        assert_eq!(fs::read(&file).unwrap(), installed);
        assert_eq!(read(&f, &journal.target).1, journal);
        undo(&f, remove);
        assert_eq!(fs::read(&file).unwrap(), original);
        apply(&f, add);
        assert!(read(&f, &claude(&f, add)).1.pending.is_none());
    }
}

#[test]
fn a_written_shim_apply_can_finish_its_receipt_before_a_competing_undo() {
    let f = pair();
    let file = f.home.join(".claude.json");
    let original = fs::read(&file).unwrap();
    apply(&f, "achan");
    let start = fs::read(&file).unwrap();
    super::super::workspace_advice::register_shim(&f);
    let journal = undo_journal(&f, "achan");
    interrupt(&f, "ajob", &start, Operation::Apply);
    interrupt_undo(&f, &journal);
    let before = fs::read(&file).unwrap();
    let waiting = read(&f, &journal.target).0;
    let actions = undo(&f, "ajob");
    let row = find(&actions, "claude", "ajob");
    assert_eq!(row["code"], "apply-completed", "{row}");
    assert_eq!(row["change"], "skipped");
    assert!(row["reason"].as_str().unwrap().contains(&command("achan")));
    assert_eq!(fs::read(&file).unwrap(), before);
    assert_eq!(read(&f, &journal.target).0, waiting);
    assert!(read(&f, &claude(&f, "ajob")).1.pending.is_none());
    undo(&f, "achan");
    undo(&f, "ajob");
    let config: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(config, serde_json::from_slice::<Value>(&original).unwrap());
}

#[test]
fn cancelling_a_replacement_reports_the_retained_registration() {
    let f = pair();
    apply(&f, "achan,ajob");
    let target = claude(&f, "achan");
    let previous = read(&f, &target).1;
    let file = fs::read(&target.file).unwrap();
    let journal = undo_journal(&f, "ajob");
    fs::write(
        f.store.home().join("config.toml"),
        format!(
            "[tools.achan]\nworkspace = {}\n",
            super::super::json!(f.home)
        ),
    )
    .unwrap();
    pending_apply(&f, "achan");
    let pending = read(&f, &target).1.pending.unwrap();
    let suffix = receipt::digest(&(&pending.start, &pending.result)).unwrap();
    let backup = PathBuf::from(format!("{}.previous-{suffix}", path(&f, &target).display()));
    receipt::write_receipt(&backup, &Image::absent(), Some(&previous)).unwrap();
    interrupt_undo(&f, &journal);
    let out = f.run(&["sync", "--hosts", "claude", "--tools", "achan", "--undo"]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("apply-cancelled")
            && text.contains("still registered")
            && text.contains("rerun"),
        "{text}"
    );
    assert_eq!(fs::read(&target.file).unwrap(), file);
    assert_eq!(read(&f, &target).1, previous);
    assert!(!backup.exists());
    undo(&f, "ajob");
    undo(&f, "achan");
    assert!(!path(&f, &target).exists());
}

#[test]
fn agy_advice_includes_the_quoted_project_directory() {
    let f = pair();
    let workspace = f.home.join("team's work");
    fs::create_dir(&workspace).unwrap();
    let file = workspace.join(".agents/mcp_config.json");
    fs::create_dir(file.parent().unwrap()).unwrap();
    fs::write(&file, b"{}").unwrap();
    let args = [
        "--hosts",
        "agy",
        "--workspace",
        workspace.to_str().unwrap(),
        "--tools",
    ];
    let mut journals = vec![];
    for id in ["achan", "ajob"] {
        sync(&f, &[&args[..], &[id, "--apply"]].concat());
        let target = Target {
            host: "agy".into(),
            file: file.clone(),
            name: id.into(),
        };
        let (_, mut stored) = read(&f, &target);
        stored.pending = Some(applying(&stored.before, &stored.after));
        fs::remove_file(path(&f, &target)).unwrap();
        fs::write(&file, b"{}").unwrap();
        journals.push(stored);
    }
    for stored in journals {
        receipt::write_receipt(&path(&f, &stored.target), &Image::absent(), Some(&stored)).unwrap();
    }
    let actions = sync(&f, &[&args[..], &["achan,ajob"]].concat());
    let advice = reason(find(&actions, "agy", "ajob"));
    let expected = format!(
        r"asuite sync --hosts agy --tools achan --undo --workspace '{}/team'\''s work'",
        f.home.display()
    );
    assert!(advice.contains(&expected), "{advice}");
    sync(&f, &[&args[..], &["achan", "--undo"]].concat());
    sync(&f, &[&args[..], &["achan,ajob", "--apply"]].concat());
}
