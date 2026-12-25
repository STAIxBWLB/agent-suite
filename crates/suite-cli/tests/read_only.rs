use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use suite_catalog::store::file_digest;
use tempfile::TempDir;

const SAVED: &str = "synthetic-saved-canary";
const STAGED: &str = "synthetic-staged-canary";

#[derive(Debug, Eq, PartialEq)]
struct Node {
    mode: u32,
    inode: u64,
    changed: (i64, i64),
    digest: Option<String>,
    target: Option<PathBuf>,
}

// Include the home, hub, suite and symlink destinations inside this fixture.
// Checking directory change times also detects transient lock files.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Node> {
    let mut result = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
        result.insert(
            path.strip_prefix(root).unwrap().to_owned(),
            Node {
                mode: meta.mode(),
                inode: meta.ino(),
                changed: (meta.ctime(), meta.ctime_nsec()),
                digest: meta.is_file().then(|| file_digest(&path).unwrap()),
                target: meta.is_symlink().then(|| fs::read_link(&path).unwrap()),
            },
        );
    }
    result
}

fn directory(path: &Path) {
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn private_file(path: &Path, value: &str) {
    fs::write(path, value).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn check_output(out: &Output) {
    for stream in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(stream);
        assert!(
            !text.contains(SAVED) && !text.contains(STAGED),
            "secret disclosed"
        );
    }
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    secrets: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        directory(&root.join("home"));
        directory(&root.join("tmp"));
        Self {
            _temp: temp,
            secrets: root.join("suite/secrets"),
            root,
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_asuite"));
        cmd.env_clear()
            .current_dir(&self.root)
            .env("HOME", self.root.join("home"))
            .env("AGENTHUB_HOME", self.root.join("hub"))
            .env("AGENT_SUITE_HOME", self.root.join("suite"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("PATH", "/usr/bin:/bin");
        cmd
    }

    fn seed(&self) {
        directory(&self.root.join("suite"));
        let mut child = self
            .command()
            .args(["secrets", "set", "token", "--kind", "value", "--apply"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(SAVED.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        check_output(&out);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn interrupted(&self) {
        let pending = self.secrets.join(".pending-write");
        directory(&pending);
        private_file(&pending.join("0"), STAGED);
        private_file(&pending.join("1"), "{}\n");
        let intent = json!({
            "generation": ".generation-123-4",
            "entries": [
                {"target":"store/token", "staged":0},
                {"target":"receipts.jsonl", "staged":1}
            ]
        });
        private_file(&pending.join("intent.json"), &intent.to_string());
    }

    fn inspect(&self, name: &str, json: bool) -> Output {
        let mut cmd = self.command();
        cmd.args([name, "--read-only"]);
        if json {
            cmd.arg("--json");
        }
        let before = snapshot(&self.root);
        let out = cmd.output().unwrap();
        check_output(&out);
        assert_eq!(before, snapshot(&self.root), "{name} json={json}");
        out
    }

    fn check(&self, pending: bool, entries: usize, finding: Option<&str>) {
        for name in ["status", "doctor"] {
            let out = self.inspect(name, true);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            let health = &report["secrets"];
            assert_eq!(health["recovered"], false);
            assert_eq!(health["pending_recovery"], pending);
            assert_eq!(health["entries"], entries);
            if name == "doctor" {
                let findings = health["findings"].as_array().unwrap();
                let has = |code: &str| findings.iter().any(|f| f["code"] == code);
                assert_eq!(has("secrets-recovery-pending"), pending);
                if let Some(code) = finding {
                    assert!(has(code), "{findings:?}");
                } else if !pending {
                    assert!(findings.is_empty(), "{findings:?}");
                }
            } else {
                assert_eq!(
                    health["findings"].as_u64().unwrap() > 0,
                    pending || finding.is_some()
                );
            }
            let out = self.inspect(name, false);
            assert!(out.status.success());
            let text = String::from_utf8(out.stdout).unwrap();
            assert_eq!(text.contains("Secrets recovery pending"), pending);
            assert!(!text.contains("Completed a pending secrets write"));
        }
    }
}

#[test]
fn read_only_diagnostics() {
    let f = Fixture::new();
    f.check(false, 0, None);
    assert!(!f.root.join("suite").exists());
    assert!(!f.root.join("hub").exists());
    directory(&f.root.join("suite"));
    directory(&f.secrets);
    f.check(false, 0, None);
    // Without the writer lock this could be active staging. Do not suggest removal.
    directory(&f.secrets.join(".generation-123-4"));
    f.check(false, 0, None);
    assert!(!f.secrets.join(".lock").exists());

    let f = Fixture::new();
    f.seed();
    f.check(false, 1, None);
    fs::remove_file(f.secrets.join(".lock")).unwrap();
    f.check(false, 1, None);
    fs::set_permissions(f.secrets.join("store"), fs::Permissions::from_mode(0o755)).unwrap();
    f.check(false, 0, Some("secrets-mode"));
}

#[test]
fn pending_is_observed_until_default_diagnostics_replay_it() {
    for name in ["status", "doctor"] {
        let f = Fixture::new();
        f.seed();
        if name == "doctor" {
            fs::remove_file(f.secrets.join(".lock")).unwrap();
        }
        f.interrupted();
        f.check(true, 0, None);
        let out = f.command().args([name, "--json"]).output().unwrap();
        check_output(&out);
        assert!(out.status.success());
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["secrets"]["recovered"], true);
        assert!(report["secrets"].get("pending_recovery").is_none());
        assert!(!f.secrets.join(".pending-write").exists());
        assert!(fs::read(f.secrets.join("store/token")).unwrap() == STAGED.as_bytes());
    }
}

#[test]
fn read_only_does_not_wait_for_the_secrets_lock() {
    let f = Fixture::new();
    f.seed();
    let lock = File::open(f.secrets.join(".lock")).unwrap();
    lock.lock().unwrap();
    // The holder's timeout only prevents a deadlock on regression. All eight
    // invocations must finish well before it releases the lock.
    let (tx, rx) = mpsc::channel();
    let started = Instant::now();
    let holder = thread::spawn(move || {
        let result = rx.recv_timeout(Duration::from_secs(20));
        drop(lock);
        result
    });
    f.check(false, 1, None);
    f.interrupted();
    f.check(true, 0, None);
    let elapsed = started.elapsed();
    let _ = tx.send(());
    let released = holder.join().unwrap();
    assert!(
        elapsed < Duration::from_secs(8),
        "read-only diagnostics took {elapsed:?} with the secrets lock held"
    );
    released.expect("holder released the secrets lock before the checks finished");
}

#[test]
fn malformed_index_and_intent_do_not_disclose_contents_or_recover() {
    let f = Fixture::new();
    f.seed();
    fs::remove_file(f.secrets.join(".lock")).unwrap();
    private_file(&f.secrets.join("index.toml"), &format!("[{SAVED}"));
    for json in [false, true] {
        let status = f.inspect("status", json);
        assert!(status.status.success());
        assert!(String::from_utf8_lossy(&status.stdout).contains("invalid index"));
        let doctor = f.inspect("doctor", json);
        assert!(!doctor.status.success());
        assert!(String::from_utf8_lossy(&doctor.stderr).contains("invalid index"));
    }
    f.interrupted();
    private_file(&f.secrets.join(".pending-write/intent.json"), STAGED);
    f.check(true, 0, None);
}

#[test]
fn read_only_leaves_symlinks_and_their_targets_intact() {
    for name in [
        "secrets",
        "secrets/store",
        "secrets/index.toml",
        "secrets/.lock",
        "secrets/.pending-write",
    ] {
        let f = Fixture::new();
        f.seed();
        f.interrupted();
        let path = f.root.join("suite").join(name);
        let other = f.root.join("other");
        fs::rename(&path, &other).unwrap();
        symlink(&other, &path).unwrap();
        f.check(name != "secrets", 0, Some("secrets-symlink"));
    }

    let f = Fixture::new();
    f.seed();
    let target = f.root.join("other");
    let token = f.secrets.join("store/token");
    fs::rename(&token, &target).unwrap();
    symlink(&target, &token).unwrap();
    f.check(false, 1, Some("secrets-symlink"));
}

#[test]
fn status_summary_never_locks_or_recovers() {
    let f = Fixture::new();
    f.seed();
    f.interrupted();
    let store_lock = f.root.join("suite/.lock");
    private_file(&store_lock, "");
    // An exited process leaves its lease file behind, unlocked.
    let lease = f.root.join("suite/leases/ahub/9.9.9");
    fs::create_dir_all(&lease).unwrap();
    private_file(&lease.join("1"), "");
    let locks = [f.secrets.join(".lock"), store_lock].map(|path| {
        let lock = File::open(path).unwrap();
        lock.lock().unwrap();
        lock
    });
    // The holder's timeout only prevents a deadlock on regression.
    let (tx, rx) = mpsc::channel();
    let holder = thread::spawn(move || {
        let result = rx.recv_timeout(Duration::from_secs(20));
        drop(locks);
        result
    });
    let before = snapshot(&f.root);
    for args in [
        &["status", "--summary"][..],
        &["status", "--summary", "--json"],
    ] {
        let out = f.command().args(args).output().unwrap();
        check_output(&out);
        assert!(out.status.success(), "{args:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(!text.to_lowercase().contains("secrets"), "{text}");
        assert!(!text.contains(f.root.to_str().unwrap()), "{text}");
        assert!(!text.contains("9.9.9"), "{text}");
        assert_eq!(before, snapshot(&f.root), "{args:?}");
    }
    assert!(f.secrets.join(".pending-write").exists());
    let _ = tx.send(());
    holder
        .join()
        .unwrap()
        .expect("holder released the locks before the summaries finished");
}
