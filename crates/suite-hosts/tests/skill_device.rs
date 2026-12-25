//! Spec #235: a volume can get a new device number at the next mount, so the
//! recorded one does not decide whether a skill link is owned.
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use suite_hosts::skills::{self, Target};

struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
    receipts: PathBuf,
}

impl Fixture {
    /// Installs the link to `one`, then changes only the recorded device.
    fn renumbered() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        for source in ["one", "two"] {
            fs::create_dir(base.join(source)).unwrap();
        }
        let fixture = Self {
            root: base.join("skills"),
            receipts: base.join("receipts"),
            _temp: temp,
            base,
        };
        assert_eq!(fixture.apply("one"), "add");
        fixture.edit(|receipt| renumber(&mut receipt["installed"]));
        fixture
    }

    fn target(&self) -> Target<'_> {
        Target {
            host: "codex",
            root: &self.root,
            name: "example",
            receipt_dir: &self.receipts,
        }
    }

    fn source(&self, name: &str) -> PathBuf {
        self.base.join(name)
    }

    fn link(&self) -> PathBuf {
        self.root.join("example")
    }

    fn receipt(&self) -> PathBuf {
        fs::read_dir(&self.receipts)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap()
    }

    fn edit(&self, change: impl FnOnce(&mut Value)) {
        let path = self.receipt();
        let mut value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        change(&mut value);
        fs::write(path, value.to_string()).unwrap();
    }

    fn change(&self, source: &str) -> &'static str {
        skills::plan(&self.target(), &self.source(source))
            .unwrap()
            .change
    }

    fn apply(&self, source: &str) -> &'static str {
        skills::apply(&skills::plan(&self.target(), &self.source(source)).unwrap()).unwrap()
    }

    fn refusal(&self) -> String {
        match skills::plan(&self.target(), &self.source("one")) {
            Ok(plan) => panic!("planned {}", plan.change),
            Err(error) => error.to_string(),
        }
    }
}

fn renumber(link: &mut Value) {
    let device: u64 = link["device"].as_str().unwrap().parse().unwrap();
    link["device"] = json!((device + 1).to_string());
}

fn points_to(link: &Path, source: &str) -> bool {
    fs::read_link(link).unwrap().ends_with(source)
}

#[test]
fn a_new_device_number_keeps_the_link_owned() {
    let fixture = Fixture::renumbered();
    assert_eq!(fixture.change("one"), "unchanged");
    assert!(skills::is_aligned(&fixture.target(), &fixture.source("one")).unwrap());
    assert_eq!(skills::undo(&fixture.target()).unwrap(), "removed");
    assert!(fs::symlink_metadata(fixture.link()).is_err());

    let fixture = Fixture::renumbered();
    assert_eq!(fixture.apply("two"), "replace");
    assert!(points_to(&fixture.link(), "two"));
}

#[test]
fn a_replaced_link_with_the_same_text_is_still_refused() {
    let fixture = Fixture::renumbered();
    // Both links exist at once, so the replacement has its own inode.
    let other = fixture.root.join("other");
    symlink(fs::read_link(fixture.link()).unwrap(), &other).unwrap();
    fs::rename(&other, fixture.link()).unwrap();
    let refusal = fixture.refusal();
    assert!(refusal.contains("managed-entry-changed"), "{refusal}");
    assert!(skills::undo(&fixture.target()).is_err());
    assert!(points_to(&fixture.link(), "one"));
}

#[test]
fn an_interrupted_publication_recovers_with_a_stale_device_number() {
    for renamed in [false, true] {
        let fixture = Fixture::renumbered();
        let path = fixture.receipt();
        let previous: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let kept = fixture.root.join("kept");
        fs::rename(fixture.link(), &kept).unwrap();
        assert_eq!(fixture.apply("two"), "add");
        let temporary = fixture.root.join(format!(
            ".agent-hosts-skill-{}.tmp",
            uuid::Uuid::from_u128(1)
        ));
        if !renamed {
            fs::rename(fixture.link(), &temporary).unwrap();
            fs::rename(&kept, fixture.link()).unwrap();
        }
        fixture.edit(|receipt| {
            renumber(&mut receipt["installed"]);
            let mut staged = receipt["installed"].clone();
            staged["targetPath"] = json!(temporary);
            receipt["pending"] = json!({"temporary": staged, "previous": previous["installed"]});
        });
        assert_eq!(fixture.apply("two"), "replace");
        assert!(points_to(&fixture.link(), "two"));
        assert!(fs::symlink_metadata(&temporary).is_err());
        assert_eq!(fixture.change("two"), "unchanged");
    }
}

#[test]
fn a_receipt_without_a_valid_device_is_refused() {
    let fixture = Fixture::renumbered();
    fixture.edit(|receipt| receipt["installed"]["device"] = json!("disk"));
    let refusal = fixture.refusal();
    assert!(refusal.contains("invalid-receipt"), "{refusal}");
}
