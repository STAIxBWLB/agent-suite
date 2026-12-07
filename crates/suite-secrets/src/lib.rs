//! Run-time credential store under `<suite home>/secrets`.
//!
//! Values live in plain `0600` files. Nothing in this crate puts a value or a
//! digest of one into an error, a receipt or a report: only [`Secrets::get`]
//! returns one, to its caller.

pub mod bundle;
mod credit;
pub use credit::{Credit, Provider, SetMetadata};
pub mod dotenv;
pub mod import;
mod transaction;

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Largest value `set`, `import` and `restore` accept.
pub const MAX_VALUE_BYTES: u64 = 1024 * 1024;
/// The bound on `index.toml` and `prev.toml`, so every store fits a bundle.
pub const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;

/// A validated secret id: one to four `/`-separated segments of `[a-z0-9][a-z0-9._-]*`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Id(String);

impl Id {
    pub fn parse(text: &str) -> Result<Self> {
        let segments = text.split('/').collect::<Vec<_>>();
        if (1..=4).contains(&segments.len())
            && segments.iter().all(|segment| valid_segment(segment))
        {
            return Ok(Self(text.to_owned()));
        }
        // The text is not echoed: a value typed where an id belongs must not be printed.
        Err(
            "invalid secret id: use one to four segments of [a-z0-9][a-z0-9._-]* separated by /"
                .into(),
        )
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Id {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn valid_segment(segment: &str) -> bool {
    let mut bytes = segment.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A dotenv file.
    Env,
    /// One value; a trailing newline is ignored.
    Value,
    /// Opaque bytes.
    File,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::Value => "value",
            Self::File => "file",
        }
    }
}

impl FromStr for Kind {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, String> {
        match text {
            "env" => Ok(Self::Env),
            "value" => Ok(Self::Value),
            "file" => Ok(Self::File),
            // The text is never echoed: it may be a value pasted into the wrong place.
            _ => Err("unknown kind: use env, value or file".to_owned()),
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Index metadata of one secret. It never holds the value or a digest of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<Credit>,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub created: String,
    pub updated: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
}

impl Entry {
    pub fn expired(&self) -> bool {
        self.expires
            .as_deref()
            .is_some_and(|date| today().as_str() > date)
    }
}

pub(crate) type Index = BTreeMap<String, Entry>;

/// One row of `list`.
#[derive(Debug, Serialize)]
pub struct Listing {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<Credit>,
    pub id: String,
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Bytes on disk, or none when the file is missing.
    pub size: Option<u64>,
    pub created: String,
    pub updated: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    /// `none`, `valid` or `expired`.
    pub expiry: &'static str,
}

/// What a write did, or would do without `apply`.
#[derive(Debug, Serialize)]
pub struct Change {
    /// `add`, `replace`, `remove` or `undo`.
    pub action: &'static str,
    pub id: String,
    pub size: u64,
    pub applied: bool,
}

/// A doctor finding with the command that repairs it.
#[derive(Debug, Serialize)]
pub struct Finding {
    pub code: &'static str,
    pub subject: String,
    pub detail: String,
    pub repair: String,
}

#[derive(Debug, Serialize)]
pub struct Health {
    pub recovered: bool,
    pub entries: usize,
    pub findings: Vec<Finding>,
}

pub struct Secrets {
    root: PathBuf,
}

impl Secrets {
    /// The store of the suite home `suite_home`; nothing is created until a write.
    pub fn new(suite_home: &Path) -> Result<Self> {
        Ok(Self {
            root: std::path::absolute(suite_home)?.join("secrets"),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn store_path(&self, id: &Id) -> PathBuf {
        self.root.join("store").join(id.as_str())
    }

    fn prev_path(&self, id: &Id) -> PathBuf {
        self.root.join("prev").join(id.as_str())
    }

    pub fn list(&self) -> Result<Vec<Listing>> {
        let _lock = self.read_lock()?;
        self.check_directories()?;
        let index = self.read_index("index.toml")?;
        index
            .into_iter()
            .map(|(id, entry)| {
                let path = self.store_path(&Id::parse(&id)?);
                self.check_tree(&path)?;
                let size = match fs::symlink_metadata(&path) {
                    Ok(metadata) => Some(metadata.len()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(path_error("inspect", &path, error)),
                };
                let expiry = match (&entry.expires, entry.expired()) {
                    (None, _) => "none",
                    (Some(_), false) => "valid",
                    (Some(_), true) => "expired",
                };
                Ok(Listing {
                    credit: entry.credit,
                    id,
                    kind: entry.kind,
                    description: entry.description,
                    size,
                    created: entry.created,
                    updated: entry.updated,
                    expires: entry.expires,
                    expiry,
                })
            })
            .collect()
    }

    /// The absolute path of a present secret, after the same checks as a read.
    pub fn path(&self, id: &Id) -> Result<PathBuf> {
        let _lock = self.read_lock()?;
        self.path_locked(id)
    }

    fn path_locked(&self, id: &Id) -> Result<PathBuf> {
        let path = self.store_path(id);
        self.check_tree(&path)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Err(format!(
                "secret {id} does not exist; list ids with `asuite secrets list`"
            )
            .into()),
            Err(error) => Err(path_error("inspect", &path, error)),
        }
    }

    /// The secret's kind and bytes.
    pub fn get(&self, id: &Id) -> Result<(Kind, Vec<u8>)> {
        // Writers hold the lock exclusively, so kind and bytes are one generation.
        let _lock = self.read_lock()?;
        let path = self.path_locked(id)?;
        let kind = self
            .read_index("index.toml")?
            .get(id.as_str())
            .map_or(Kind::File, |entry| entry.kind);
        Ok((kind, read_private(&path)?))
    }

    pub fn set(
        &self,
        id: &Id,
        kind: Kind,
        value: Vec<u8>,
        description: Option<String>,
        expires: Option<String>,
        apply: bool,
    ) -> Result<Change> {
        self.set_with_metadata(
            id,
            kind,
            value,
            SetMetadata {
                description,
                expires,
                credit: None,
            },
            apply,
        )
    }

    pub fn set_with_metadata(
        &self,
        id: &Id,
        kind: Kind,
        value: Vec<u8>,
        metadata: SetMetadata,
        apply: bool,
    ) -> Result<Change> {
        let SetMetadata {
            description,
            expires,
            credit,
        } = metadata;
        if let Some(credit) = &credit {
            credit.validate(kind)?;
        }
        validate_value(kind, &value).map_err(|error| format!("secret {id}: {error}"))?;
        if let Some(date) = &expires {
            validate_date(date)?;
        }
        let _lock = self.operation_lock(apply)?;
        let mut index = self.read_index("index.toml")?;
        self.preflight()?;
        self.check_writable(&[id])?;
        let previous = index.get(id.as_str()).cloned();
        let present = self.exists(id)?;
        let change = Change {
            action: if present { "replace" } else { "add" },
            id: id.to_string(),
            size: value.len() as u64,
            applied: apply,
        };
        if !apply {
            return Ok(change);
        }
        let now = now();
        index.insert(
            id.to_string(),
            Entry {
                credit,
                kind,
                // A new value keeps the description unless replaced; its expiry is unknown.
                description: description.or_else(|| {
                    previous
                        .as_ref()
                        .and_then(|entry| entry.description.clone())
                }),
                created: previous
                    .as_ref()
                    .map_or_else(|| now.clone(), |entry| entry.created.clone()),
                updated: now,
                expires,
            },
        );
        let retiring = if present {
            vec![(id, previous)]
        } else {
            Vec::new()
        };
        self.commit(
            "set",
            &index,
            &retiring,
            &[(id, &value)],
            &[],
            &[(id, change.size)],
        )?;
        Ok(change)
    }

    pub fn remove(&self, id: &Id, apply: bool) -> Result<Change> {
        let _lock = self.operation_lock(apply)?;
        let mut index = self.read_index("index.toml")?;
        self.preflight()?;
        // An id whose path became a directory of other secrets loses only its
        // index entry; the directory and its secrets stay.
        let shadowed =
            fs::symlink_metadata(self.store_path(id)).is_ok_and(|metadata| metadata.is_dir());
        let present = !shadowed && self.exists(id)?;
        if !present && !index.contains_key(id.as_str()) {
            return Err(
                format!("secret {id} does not exist; list ids with `asuite secrets list`").into(),
            );
        }
        let size = if present {
            fs::symlink_metadata(self.store_path(id))?.len()
        } else {
            0
        };
        let change = Change {
            action: "remove",
            id: id.to_string(),
            size,
            applied: apply,
        };
        if !apply {
            return Ok(change);
        }
        let entry = index.remove(id.as_str());
        let (retiring, removing) = if present {
            (vec![(id, entry)], vec![id])
        } else {
            (Vec::new(), Vec::new())
        };
        self.commit("rm", &index, &retiring, &[], &removing, &[(id, size)])?;
        Ok(change)
    }

    /// Swap the current and the previous generation of `id`.
    pub fn undo(&self, id: &Id, apply: bool) -> Result<Change> {
        let _lock = self.operation_lock(apply)?;
        let mut index = self.read_index("index.toml")?;
        let mut prev_index = self.read_index("prev.toml")?;
        self.preflight()?;
        let previous = self.prev_path(id);
        self.check_tree(&previous)?;
        let size = match fs::symlink_metadata(&previous) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(format!("secret {id} has no previous generation").into());
            }
            Err(error) => return Err(path_error("inspect", &previous, error)),
        };
        let present = self.exists(id)?;
        let change = Change {
            action: "undo",
            id: id.to_string(),
            size,
            applied: apply,
        };
        if !apply {
            return Ok(change);
        }
        let restored = prev_index.remove(id.as_str());
        let retired = index.remove(id.as_str());
        if let Some(entry) = restored {
            index.insert(id.to_string(), entry);
        }
        if let (true, Some(entry)) = (present, retired) {
            prev_index.insert(id.to_string(), entry);
        }
        let current = self.store_path(id);
        ensure_parent(&self.root, &current)?;
        let mut staged = vec![stage_link(&previous, &current)?];
        let mut removals = Vec::new();
        if present {
            staged.push(stage_link(&current, &previous)?);
        } else {
            // The previous file's parent must also permit the eventual unlink.
            let _probe = stage_link(&previous, &previous)?;
            removals.push(previous);
        }
        staged.push(self.stage_index("prev.toml", &prev_index)?);
        staged.push(self.stage_index("index.toml", &index)?);
        let receipt = self.stage_receipt("undo", &[(id, size)])?;
        transaction::publish(self, "undo", staged, &removals, receipt)?;
        Ok(change)
    }

    /// Modes, symlinks, index drift, expiry and unclassifiable files.
    pub fn doctor(&self) -> Result<Health> {
        let mut findings = Vec::new();
        // A refused root must never be traversed, including for leftovers.
        if let Err(finding) = inspect_private(&self.root, true, self.quarantine_parent())
            && finding.code != "missing"
        {
            return Ok(Health {
                entries: 0,
                recovered: false,
                findings: vec![finding],
            });
        }
        for name in ["store", "prev"] {
            if let Err(finding) =
                inspect_private(&self.root.join(name), true, self.quarantine_parent())
                && finding.code != "missing"
            {
                findings.push(finding);
            }
        }
        if !findings.is_empty() {
            self.report_generation_leftovers(None, &mut findings)?;
            return Ok(Health {
                entries: 0,
                recovered: false,
                findings,
            });
        }
        let (lock, recovered) = match self.read_lock_with_recovery() {
            Ok(lock) => lock,
            Err(error) if transaction::pending(self)? => {
                let pending = self.root.join(transaction::PENDING);
                findings.push(Finding {
                    code: "secrets-recovery",
                    subject: pending.display().to_string(),
                    detail: format!("cannot recover the pending secrets write: {error}"),
                    repair: format!(
                        "ls -ld -- {} {}  # restore the reported staging or permissions, then rerun asuite secrets doctor",
                        shell_quote(&pending),
                        shell_quote(&pending.join("intent.json"))
                    ),
                });
                self.report_generation_leftovers(None, &mut findings)?;
                return Ok(Health {
                    entries: 0,
                    recovered: false,
                    findings,
                });
            }
            Err(error) => return Err(error),
        };
        for name in ["index.toml", "prev.toml"] {
            if let Err(finding) = self.inspect_tree(&self.root.join(name)) {
                findings.push(finding);
            }
        }
        let indexes_safe = findings.is_empty();
        let inventory = (|| -> Result<_> {
            self.report_generation_leftovers(lock.as_ref(), &mut findings)?;
            if !indexes_safe {
                return Ok(None);
            }
            Ok(Some((self.read_index("index.toml")?, self.walk_store()?)))
        })();
        let (index, (files, unsafe_entries)) = match inventory {
            Ok(Some(inventory)) => inventory,
            Ok(None) => {
                return Ok(Health {
                    entries: 0,
                    recovered,
                    findings,
                });
            }
            Err(error) if recovered => {
                findings.push(Finding {
                    code: "secrets-unreadable",
                    subject: self.root.display().to_string(),
                    detail: error.to_string(),
                    repair: "asuite secrets doctor".into(),
                });
                return Ok(Health {
                    entries: 0,
                    recovered,
                    findings,
                });
            }
            Err(error) => return Err(error),
        };
        // An entry below a directory that was not read is not known to be missing.
        let unread = unsafe_entries
            .iter()
            .map(|finding| PathBuf::from(&finding.subject))
            .collect::<Vec<_>>();
        findings.extend(unsafe_entries);
        for (id, path) in &files {
            if let Err(finding) = self.inspect_tree(path) {
                if !findings
                    .iter()
                    .any(|known: &Finding| known.subject == finding.subject)
                {
                    findings.push(finding);
                }
                continue;
            }
            if !index.contains_key(id.as_str()) {
                let name = id.as_str().rsplit('/').next().unwrap_or_default();
                let valid = |kind| {
                    read_private(path).is_ok_and(|value| validate_value(kind, &value).is_ok())
                };
                findings.push(match import::classify(name) {
                    Some(kind) if !valid(kind) => Finding {
                        code: "secret-unindexed",
                        subject: id.to_string(),
                        detail: format!(
                            "{} has no index entry and is not a valid {kind} secret",
                            path.display()
                        ),
                        repair: format!(
                            "asuite secrets rm {id} --apply  # then set it again from corrected content"
                        ),
                    },
                    Some(kind) => Finding {
                        code: "secret-unindexed",
                        subject: id.to_string(),
                        detail: format!("{} has no index entry", path.display()),
                        repair: format!(
                            "asuite secrets set {id} --kind {kind} --apply < {}",
                            shell_quote(path)
                        ),
                    },
                    None => Finding {
                        code: "secret-unclassifiable",
                        subject: id.to_string(),
                        detail: format!(
                            "{} has no index entry and its name does not look like a credential",
                            path.display()
                        ),
                        repair: format!("asuite secrets rm {id} --apply"),
                    },
                });
            }
        }
        for (id, entry) in &index {
            let path = self.root.join("store").join(id);
            if unread.iter().any(|directory| path.starts_with(directory)) {
                continue;
            }
            if !files.iter().any(|(file, _)| file.as_str() == id) {
                findings.push(Finding {
                    code: "secret-missing",
                    subject: id.clone(),
                    detail: format!("index entry {id} has no file"),
                    repair: format!("asuite secrets rm {id} --apply"),
                });
            } else if entry.expired() {
                findings.push(Finding {
                    code: "secret-expired",
                    subject: id.clone(),
                    detail: format!(
                        "{id} expired on {}",
                        entry.expires.as_deref().unwrap_or_default()
                    ),
                    repair: format!("asuite secrets set {id} --kind {} --apply", entry.kind),
                });
            }
        }
        Ok(Health {
            entries: index.len(),
            recovered,
            findings,
        })
    }

    fn report_generation_leftovers(
        &self,
        lock: Option<&fs::File>,
        findings: &mut Vec<Finding>,
    ) -> Result<()> {
        // On the paths that do not already hold the read lock, take the
        // same lock as writers before looking at generation directories.
        let acquired;
        let _guard = if let Some(lock) = lock {
            lock
        } else {
            match inspect_private(&self.root, true, self.quarantine_parent()) {
                Ok(()) => {}
                Err(finding) if finding.code == "missing" => return Ok(()),
                Err(finding) => {
                    findings.push(finding);
                    return Ok(());
                }
            }
            let path = self.root.join(".lock");
            match self.open_lock_file().and_then(|file| {
                file.lock_shared()
                    .map_err(|error| path_error("lock", &path, error))?;
                Ok(file)
            }) {
                Ok(file) => {
                    acquired = file;
                    &acquired
                }
                Err(error) => {
                    findings.push(Finding {
                        code: "secrets-leftover-scan-skipped",
                        subject: path.display().to_string(),
                        detail: format!("leftover staging scan skipped because the store lock is unavailable: {error}"),
                        repair: "asuite secrets doctor".into(),
                    });
                    return Ok(());
                }
            }
        };
        #[cfg(test)]
        BEFORE_GENERATION_SCAN.with(|hook| {
            if let Some(check) = hook.take() {
                check(&self.root.join(".lock"));
            }
        });
        findings.extend(self.generation_leftovers()?);
        Ok(())
    }

    fn generation_leftovers(&self) -> Result<Vec<Finding>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(path_error("read", &self.root, error)),
        };
        let mut findings = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some((pid, serial)) = name
                .to_str()
                .and_then(|name| name.strip_prefix(".generation-"))
                .and_then(|suffix| suffix.split_once('-'))
            else {
                continue;
            };
            let numeric = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            if !numeric(pid) || !numeric(serial) || !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            findings.push(Finding {
                code: "secrets-generation-leftover",
                subject: path.display().to_string(),
                detail: format!("{} holds leftover secrets staging", path.display()),
                repair: format!("rm -r -- {}", shell_quote(&path)),
            });
        }
        findings.sort_by(|left, right| left.subject.cmp(&right.subject));
        Ok(findings)
    }

    /// Every file under `store/` as (id, path), and a finding for each unsafe
    /// directory (never descended into) or entry whose path is not a valid id.
    pub(crate) fn walk_store(&self) -> Result<Walk> {
        let mut files = Vec::new();
        let mut findings = Vec::new();
        let store = self.root.join("store");
        let mut pending = vec![store.clone()];
        while let Some(directory) = pending.pop() {
            match self.inspect_tree_as(&directory, true) {
                Ok(()) => {}
                Err(finding) => {
                    findings.push(finding);
                    continue;
                }
            }
            let entries = match fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(path_error("read", &directory, error)),
            };
            for entry in entries {
                let path = entry?.path();
                let metadata = fs::symlink_metadata(&path)?;
                if metadata.is_dir() {
                    pending.push(path);
                    continue;
                }
                let relative = path.strip_prefix(&store)?.to_string_lossy().into_owned();
                match Id::parse(&relative) {
                    Ok(id) => files.push((id, path)),
                    Err(_) => findings.push(Finding {
                        code: "secret-unnamed",
                        subject: path.display().to_string(),
                        detail: format!("{} is not a valid secret id", path.display()),
                        // One destination per file, never overwritten.
                        repair: format!(
                            "mv -n {} {}",
                            shell_quote(&path),
                            shell_quote(
                                &self
                                    .root
                                    .join(format!(".aside-{}", relative.replace('/', "%")))
                            )
                        ),
                    }),
                }
            }
        }
        files.sort();
        Ok((files, findings))
    }

    pub(crate) fn exists(&self, id: &Id) -> Result<bool> {
        let path = self.store_path(id);
        self.check_tree(&path)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(path_error("inspect", &path, error)),
        }
    }

    /// Refuse a write whose current index, or previous index after retiring
    /// `retiring`, would exceed the bound, before any file moves.
    pub(crate) fn check_index_room(
        &self,
        current: &Index,
        retiring: &[(&Id, Option<Entry>)],
    ) -> Result<Index> {
        let mut previous = self.read_index("prev.toml")?;
        for (id, entry) in retiring {
            previous.insert(id.to_string(), retired_entry(entry.clone()));
        }
        fits("index.toml", current)?;
        fits("prev.toml", &previous)?;
        Ok(previous)
    }

    /// Prepare every value, index and receipt before publishing the redo intent.
    pub(crate) fn commit(
        &self,
        command: &str,
        index: &Index,
        retiring: &[(&Id, Option<Entry>)],
        values: &[(&Id, &[u8])],
        removing: &[&Id],
        receipt: &[(&Id, u64)],
    ) -> Result<()> {
        let previous = self.check_index_room(index, retiring)?;
        let mut staged = Vec::new();
        for (id, _) in retiring {
            let previous = self.prev_path(id);
            self.check_tree(&previous)?;
            ensure_parent(&self.root, &previous)?;
            staged.push(stage_link(&self.store_path(id), &previous)?);
        }
        for (id, value) in values {
            staged.push(self.stage_secret(id, value)?);
        }
        let removals = removing
            .iter()
            .map(|id| self.store_path(id))
            .collect::<Vec<_>>();
        for path in &removals {
            // Check the destination directory before publishing the intent.
            let _probe = stage_link(path, path)?;
        }
        if !retiring.is_empty() {
            staged.push(self.stage_index("prev.toml", &previous)?);
        }
        staged.push(self.stage_index("index.toml", index)?);
        let receipt = self.stage_receipt(command, receipt)?;
        transaction::publish(self, command, staged, &removals, receipt)
    }

    fn stage_index(&self, name: &str, index: &Index) -> Result<Staged> {
        let path = self.root.join(name);
        self.check_tree(&path)?;
        stage_private(&self.root, &path, &fits(name, index)?)
    }

    /// Refuse an unsafe `secrets/`, `store/` or `prev/` whether or not an
    /// operation reaches a secret below it.
    pub(crate) fn check_directories(&self) -> Result<()> {
        for name in ["store", "prev"] {
            self.inspect_tree_as(&self.root.join(name), true)
                .map_err(|finding| format!("{}; {}", finding.detail, finding.repair))?;
        }
        Ok(())
    }

    /// Check every path a write of `ids` touches before anything moves.
    pub(crate) fn check_writable(&self, ids: &[&Id]) -> Result<()> {
        self.check_directories()?;
        let batch = ids.iter().map(|id| id.as_str()).collect::<BTreeSet<_>>();
        for id in ids {
            if let Some(conflict) = self.destination_conflict(id)? {
                return Err(conflict.into());
            }
            for (index, _) in id.as_str().match_indices('/') {
                let prefix = &id.as_str()[..index];
                if batch.contains(prefix) {
                    return Err(format!("{id} would sit under the secret {prefix}").into());
                }
            }
        }
        Ok(())
    }

    /// A valid file/namespace collision can be skipped. Unsafe paths cannot.
    pub(crate) fn destination_conflict(&self, id: &Id) -> Result<Option<String>> {
        let mut conflict = None;
        for base in [self.root.join("store"), self.root.join("prev")] {
            self.inspect_tree_as(&base, true).map_err(finding_error)?;
            let mut path = base.clone();
            let mut segments = id.as_str().split('/').peekable();
            while let Some(segment) = segments.next() {
                path.push(segment);
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    Err(error) => return Err(path_error("inspect", &path, error)),
                };
                inspect_private(&path, metadata.is_dir(), self.quarantine_parent())
                    .map_err(finding_error)?;
                let is_leaf = segments.peek().is_none();
                if metadata.is_file() && !is_leaf {
                    let prefix = path.strip_prefix(&base)?;
                    conflict.get_or_insert_with(|| {
                        format!("{id} would sit under the secret {}", prefix.display())
                    });
                    break;
                }
                if metadata.is_dir() && is_leaf {
                    conflict.get_or_insert_with(|| format!("{id} is a directory of other secrets"));
                }
            }
        }
        Ok(conflict)
    }

    fn quarantine_parent(&self) -> &Path {
        self.root.parent().expect("secrets root has a suite home")
    }

    /// The store root with symlinks resolved, through its nearest existing ancestor.
    pub(crate) fn resolved_root(&self) -> Result<PathBuf> {
        resolve(&self.root)
    }

    /// Read both indexes and check the receipt path, so a write that moves
    /// files cannot fail on them halfway.
    pub(crate) fn preflight(&self) -> Result<()> {
        self.check_directories()?;
        self.read_index("index.toml")?;
        self.read_index("prev.toml")?;
        self.check_receipt()
    }

    /// The receipt is appended last, so it must be appendable before anything moves.
    pub(crate) fn check_receipt(&self) -> Result<()> {
        let receipts = self.root.join("receipts.jsonl");
        self.check_tree(&receipts)?;
        match fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&receipts)
        {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                Err(path_error("open", &receipts, error))
            }
            _ => Ok(()),
        }
    }

    /// Stage a new value of `id`; the live value changes only on `publish`.
    pub(crate) fn stage_secret(&self, id: &Id, value: &[u8]) -> Result<Staged> {
        let path = self.store_path(id);
        self.check_tree(&path)?;
        stage_private(&self.root, &path, value)
    }

    pub(crate) fn read_index(&self, name: &str) -> Result<Index> {
        let path = self.root.join(name);
        self.check_tree(&path)?;
        match read_private(&path) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes)
                    .map_err(|_| format!("{} is not UTF-8", path.display()))?;
                let index =
                    parse_index(&text).map_err(|error| format!("{}: {error}", path.display()))?;
                for id in index.keys() {
                    Id::parse(id).map_err(|error| format!("{}: {error}", path.display()))?;
                }
                Ok(index)
            }
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(Index::new())
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn index_bytes(index: &Index) -> Result<Vec<u8>> {
        Ok(toml::to_string(index)?.into_bytes())
    }

    /// A kernel-released lock on `secrets/.lock`, held until the file is dropped.
    pub(crate) fn lock(&self) -> Result<fs::File> {
        self.lock_with_recovery().map(|(file, _)| file)
    }

    fn lock_with_recovery(&self) -> Result<(fs::File, bool)> {
        ensure_private_dir(&self.root, &self.root)?;
        let file = self.open_lock_file()?;
        let path = self.root.join(".lock");
        file.lock()
            .map_err(|error| path_error("lock", &path, error))?;
        let recovered = transaction::recover(self)?;
        Ok((file, recovered))
    }

    fn open_lock_file(&self) -> Result<fs::File> {
        let path = self.root.join(".lock");
        // Writers refuse the same lock file readers refuse.
        self.check_tree(&path)?;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| path_error("open lock", &path, error))
    }

    pub(crate) fn operation_lock(&self, apply: bool) -> Result<Option<fs::File>> {
        if apply {
            self.lock().map(Some)
        } else {
            self.read_lock()
        }
    }

    /// Upgrade by releasing the shared lock and taking the exclusive lock.
    /// Recheck under a fresh shared lock afterwards, since another writer
    /// can leave a new intent while the lock is released.
    pub(crate) fn read_lock(&self) -> Result<Option<fs::File>> {
        self.read_lock_with_recovery().map(|(file, _)| file)
    }

    fn read_lock_with_recovery(&self) -> Result<(Option<fs::File>, bool)> {
        let mut recovered = false;
        let path = self.root.join(".lock");
        loop {
            self.check_tree(&path)?;
            let file = match fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if !transaction::pending(self)? {
                        return Ok((None, recovered));
                    }
                    recovered |= self.lock_with_recovery()?.1;
                    continue;
                }
                Err(error) => return Err(path_error("open lock", &path, error)),
            };
            file.lock_shared()
                .map_err(|error| path_error("lock", &path, error))?;
            if !transaction::pending(self)? {
                return Ok((Some(file), recovered));
            }
            drop(file);
            recovered |= self.lock_with_recovery()?.1;
        }
    }

    fn stage_receipt(&self, command: &str, ids: &[(&Id, u64)]) -> Result<Staged> {
        self.check_receipt()?;
        let path = self.root.join("receipts.jsonl");
        let staged = stage_private(&self.root, &path, b"")?;
        let mut output = fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&staged.temporary)
            .map_err(|error| path_error("open staged receipt", &staged.temporary, error))?;
        match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(mut input) => {
                io::copy(&mut input, &mut output)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(path_error("read receipt", &path, error)),
        }
        writeln!(output, "{}", receipt_line(command, ids))?;
        output.sync_all()?;
        Ok(staged)
    }

    /// Append one receipt naming the command, the ids and their sizes.
    pub(crate) fn receipt(&self, command: &str, ids: &[(&Id, u64)]) -> Result<()> {
        let path = self.root.join("receipts.jsonl");
        self.check_tree(&path)?;
        let line = receipt_line(command, ids);
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| path_error("open", &path, error))?;
        writeln!(file, "{line}")?;
        file.sync_all()?;
        Ok(())
    }

    /// Refuse a symlink, a foreign owner or group or world access on every
    /// existing component from `secrets/` down to `path`.
    pub(crate) fn check_tree(&self, path: &Path) -> Result<()> {
        self.inspect_tree(path)
            .map_err(|finding| format!("{}; {}", finding.detail, finding.repair).into())
    }

    fn inspect_tree(&self, path: &Path) -> std::result::Result<(), Finding> {
        self.inspect_tree_as(path, false)
    }

    /// `directory` expects the last component to be a directory too.
    fn inspect_tree_as(&self, path: &Path, directory: bool) -> std::result::Result<(), Finding> {
        let relative = path.strip_prefix(&self.root).unwrap_or(Path::new(""));
        let mut current = self.root.clone();
        let mut components = vec![None];
        components.extend(relative.components().map(Some));
        let last = components.len() - 1;
        for (position, component) in components.into_iter().enumerate() {
            if let Some(component) = component {
                current.push(component);
            }
            match inspect_private(
                &current,
                directory || position < last,
                self.quarantine_parent(),
            ) {
                Ok(()) => {}
                Err(finding) if finding.code == "missing" => return Ok(()),
                Err(finding) => return Err(finding),
            }
        }
        Ok(())
    }
}

/// The bytes of `index` when they fit the index bound.
fn fits(name: &str, index: &Index) -> Result<Vec<u8>> {
    let bytes = Secrets::index_bytes(index)?;
    if bytes.len() as u64 > MAX_INDEX_BYTES {
        return Err(format!(
            "{name} would exceed {MAX_INDEX_BYTES} bytes; remove unused secrets or shorten descriptions"
        )
        .into());
    }
    Ok(bytes)
}

/// The previous-generation entry of a value that had none in the index.
fn retired_entry(entry: Option<Entry>) -> Entry {
    entry.unwrap_or_else(|| {
        let now = now();
        Entry {
            credit: None,
            kind: Kind::File,
            description: None,
            created: now.clone(),
            updated: now,
            expires: None,
        }
    })
}

/// Parse an index; an error names the line only, since the parser's own
/// message quotes the offending text.
pub(crate) fn parse_index(text: &str) -> Result<Index> {
    let index: Index =
        toml::from_str(text).map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
            let line = error
                .span()
                .map(|span| text[..span.start.min(text.len())].matches('\n').count() + 1);
            match line {
                Some(line) => format!("invalid index at line {line}").into(),
                None => "invalid index".into(),
            }
        })?;
    for entry in index.values() {
        if let Some(credit) = &entry.credit {
            credit.validate(entry.kind)?;
        }
    }
    Ok(index)
}

/// `path` with symlinks resolved; a missing tail is appended to its nearest
/// existing ancestor.
pub(crate) fn resolve(path: &Path) -> Result<PathBuf> {
    let mut tail = Vec::new();
    let mut current = std::path::absolute(path)?;
    loop {
        match fs::canonicalize(&current) {
            Ok(mut resolved) => {
                resolved.extend(tail.iter().rev());
                return Ok(resolved);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let name = current
                    .file_name()
                    .ok_or_else(|| path_error("resolve", path, error))?
                    .to_owned();
                tail.push(name);
                current.pop();
            }
            Err(error) => return Err(path_error("resolve", path, error)),
        }
    }
}

/// `walk_store`'s files as (id, path) and its findings.
pub(crate) type Walk = (Vec<(Id, PathBuf)>, Vec<Finding>);

fn receipt_line(command: &str, ids: &[(&Id, u64)]) -> serde_json::Value {
    serde_json::json!({
        "at": now(),
        "command": command,
        "ids": ids
            .iter()
            .map(|(id, size)| serde_json::json!({"id": id.as_str(), "size": size}))
            .collect::<Vec<_>>(),
    })
}

fn finding_error(finding: Finding) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{}; {}", finding.detail, finding.repair).into()
}

/// Check one path: `directory` expects a `0700` directory, otherwise a `0600` file.
fn inspect_private(
    path: &Path,
    directory: bool,
    quarantine_parent: &Path,
) -> std::result::Result<(), Finding> {
    let finding = |code, detail: String, repair: String| Finding {
        code,
        subject: path.display().to_string(),
        detail,
        repair,
    };
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(finding("missing", String::new(), String::new()));
        }
        Err(error) => {
            return Err(finding(
                "secrets-unreadable",
                format!("cannot inspect {}: {error}", path.display()),
                format!("ls -ld {}", shell_quote(path)),
            ));
        }
    };
    let quoted = shell_quote(path);
    if metadata.file_type().is_symlink() {
        return Err(finding(
            "secrets-symlink",
            format!("{} is a symlink", path.display()),
            format!("rm {quoted}  # then set the secret again with asuite secrets set"),
        ));
    }
    if if directory {
        !metadata.is_dir()
    } else {
        !metadata.is_file()
    } {
        return Err(finding(
            "secrets-type",
            format!(
                "{} is not a {}",
                path.display(),
                if directory {
                    "directory"
                } else {
                    "regular file"
                }
            ),
            format!(
                "quarantine=\"$(mktemp -d {})\" && mv -n {quoted} \"$quarantine/item\"",
                shell_quote(&quarantine_parent.join(".secrets-quarantine.XXXXXXXX"))
            ),
        ));
    }
    // SAFETY: geteuid has no preconditions.
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(finding(
            "secrets-owner",
            format!("{} is owned by another user", path.display()),
            format!("chown \"$(id -u)\" {quoted}"),
        ));
    }
    let mode = metadata.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        let wanted = if directory { "700" } else { "600" };
        return Err(finding(
            "secrets-mode",
            format!(
                "{} is group or world accessible (mode {mode:o})",
                path.display()
            ),
            format!("chmod {wanted} {quoted}"),
        ));
    }
    match acl_grants_access(path) {
        Ok(false) => Ok(()),
        Ok(true) => Err(finding(
            "secrets-acl",
            format!(
                "{} has an access control list that grants access",
                path.display()
            ),
            ACL_REPAIR.replace("{}", &quoted),
        )),
        Err(error) => Err(finding(
            "secrets-acl",
            format!(
                "cannot read the access control list of {}: {error}",
                path.display()
            ),
            format!("ls -led {quoted}"),
        )),
    }
}

#[cfg(target_os = "macos")]
const ACL_REPAIR: &str = "chmod -N {}";
#[cfg(not(target_os = "macos"))]
const ACL_REPAIR: &str = "setfacl -b {}";

/// Whether an extended ACL may grant access beyond the mode bits. macOS: any
/// allow entry (deny-only lists are fine). Linux: any POSIX access ACL.
/// Anything that cannot be read fails closed.
#[cfg(target_os = "macos")]
fn acl_grants_access(path: &Path) -> io::Result<bool> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    unsafe extern "C" {
        fn acl_get_link_np(path: *const libc::c_char, kind: libc::c_int) -> *mut libc::c_void;
        fn acl_to_text(acl: *mut libc::c_void, length: *mut libc::ssize_t) -> *mut libc::c_char;
        fn acl_free(object: *mut libc::c_void) -> libc::c_int;
    }
    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    let name = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: `name` is NUL-terminated; every non-null result is freed once.
    unsafe {
        let acl = acl_get_link_np(name.as_ptr(), ACL_TYPE_EXTENDED);
        if acl.is_null() {
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ENOENT) | Some(libc::EOPNOTSUPP) => Ok(false),
                _ => Err(error),
            };
        }
        let text = acl_to_text(acl, std::ptr::null_mut());
        acl_free(acl);
        if text.is_null() {
            return Err(io::Error::last_os_error());
        }
        let grants = std::ffi::CStr::from_ptr(text)
            .to_string_lossy()
            .lines()
            .any(|line| line.contains(":allow"));
        acl_free(text.cast());
        Ok(grants)
    }
}

#[cfg(target_os = "linux")]
fn acl_grants_access(path: &Path) -> io::Result<bool> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let name = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // SAFETY: both strings are NUL-terminated; a null buffer asks for the size.
    let size = unsafe {
        libc::lgetxattr(
            name.as_ptr(),
            c"system.posix_acl_access".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    if size >= 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENODATA) | Some(libc::EOPNOTSUPP) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn acl_grants_access(_: &Path) -> io::Result<bool> {
    Ok(false)
}

fn validate_value(kind: Kind, value: &[u8]) -> Result<()> {
    if value.is_empty() {
        return Err("the value is empty; pass it on standard input".into());
    }
    if value.len() as u64 > MAX_VALUE_BYTES {
        return Err(format!("the value is larger than {MAX_VALUE_BYTES} bytes").into());
    }
    match kind {
        Kind::Env => dotenv::parse(value).map(|_| ()),
        Kind::Value if value.contains(&0) => Err("a value secret cannot contain NUL".into()),
        Kind::Value | Kind::File => Ok(()),
    }
}

/// The value of a `value` secret without its trailing newline.
pub fn trim_value(value: &[u8]) -> &[u8] {
    let value = value.strip_suffix(b"\n").unwrap_or(value);
    value.strip_suffix(b"\r").unwrap_or(value)
}

pub(crate) fn validate_date(date: &str) -> Result<()> {
    let bytes = date.as_bytes();
    let valid = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(position, byte)| matches!(position, 4 | 7) || byte.is_ascii_digit())
        && {
            let year = date[..4].parse::<u32>().unwrap_or(0);
            let month = date[5..7].parse::<u32>().unwrap_or(0);
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let days = match month {
                1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                4 | 6 | 9 | 11 => 30,
                2 if leap => 29,
                2 => 28,
                _ => 0,
            };
            (1..=days).contains(&date[8..10].parse::<u32>().unwrap_or(0))
        };
    if valid {
        Ok(())
    } else {
        // The text is never echoed: it may be a value pasted into the wrong place.
        Err("invalid --expires date: use YYYY-MM-DD".into())
    }
}

/// Read a private file without following a final symlink.
pub(crate) fn read_private(path: &Path) -> Result<Vec<u8>> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
            if error.kind() == io::ErrorKind::NotFound {
                Box::new(error)
            } else {
                path_error("read", path, error)
            }
        })?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A short temporary basename, unique in this process, whatever the length
/// of the destination's own name.
fn temporary_name(purpose: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(".{purpose}-{}-{serial}", std::process::id())
}

/// A hard link to `source` under a temporary name beside `path`, removed
/// unless published.
fn stage_link(source: &Path, path: &Path) -> Result<Staged> {
    let temporary = path.with_file_name(temporary_name("link"));
    fs::hard_link(source, &temporary).map_err(|error| path_error("link", &temporary, error))?;
    Ok(Staged {
        temporary,
        path: path.to_path_buf(),
        published: false,
    })
}

/// A synced temporary file beside its destination, removed unless published.
pub(crate) struct Staged {
    temporary: PathBuf,
    path: PathBuf,
    published: bool,
}

impl Staged {
    /// Rename the staged file over its destination.
    pub(crate) fn publish(mut self) -> Result<()> {
        fs::rename(&self.temporary, &self.path)
            .map_err(|error| path_error("replace", &self.path, error))?;
        self.published = true;
        sync_directory(self.path.parent().ok_or("a secret path has no parent")?)
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

/// Write `bytes` to a temporary file beside `path`, creating private
/// directories from `root` down; nothing visible changes until `publish`.
pub(crate) fn stage_private(root: &Path, path: &Path, bytes: &[u8]) -> Result<Staged> {
    let parent = path.parent().ok_or("a secret path has no parent")?;
    ensure_private_dir(root, parent)?;
    let temporary = parent.join(temporary_name("tmp"));
    // A name create_new refused belongs to someone else and is never removed.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .map_err(|error| path_error("create", &temporary, error))?;
    let staged = Staged {
        temporary,
        path: path.to_path_buf(),
        published: false,
    };
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(staged)
}

fn ensure_parent(root: &Path, path: &Path) -> Result<()> {
    ensure_private_dir(root, path.parent().ok_or("a secret path has no parent")?)
}

/// Create every directory from `root` down to `directory` with mode `0700`,
/// refusing an existing one that is a symlink or not private.
pub(crate) fn ensure_private_dir(root: &Path, directory: &Path) -> Result<()> {
    if let Some(home) = root.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(home)
            .map_err(|error| path_error("create", home, error))?;
    }
    let relative = directory.strip_prefix(root).unwrap_or(Path::new(""));
    let mut current = root.to_path_buf();
    let mut steps = vec![current.clone()];
    for component in relative.components() {
        current.push(component);
        steps.push(current.clone());
    }
    for step in steps {
        match fs::DirBuilder::new().mode(0o700).create(&step) {
            Ok(()) => fs::set_permissions(&step, fs::Permissions::from_mode(0o700))?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(path_error("create", &step, error)),
        }
        if let Err(finding) = inspect_private(&step, true, root.parent().unwrap_or(root)) {
            return Err(format!("{}; {}", finding.detail, finding.repair).into());
        }
    }
    Ok(())
}

fn sync_directory(path: &Path) -> Result<()> {
    fs::File::open(path)?.sync_all()?;
    Ok(())
}

fn path_error(
    operation: &str,
    path: &Path,
    error: io::Error,
) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{operation} {}: {error}", path.display()).into()
}

pub fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// The current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
pub(crate) fn now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    let rest = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// Today's UTC date as `YYYY-MM-DD`.
pub(crate) fn today() -> String {
    now()[..10].to_owned()
}

/// Days since 1970-01-01 to a proleptic Gregorian date (H. Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
thread_local! {
    static BEFORE_GENERATION_SCAN: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_blocks_a_first_writer_while_scanning_generations() {
        let home = tempfile::tempdir().unwrap();
        let secrets = Secrets::new(&home.path().canonicalize().unwrap()).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&secrets.root)
            .unwrap();
        let orphan = secrets.root.join(".generation-123-4");
        fs::DirBuilder::new().mode(0o700).create(orphan).unwrap();
        assert!(!secrets.root.join(".lock").exists());

        BEFORE_GENERATION_SCAN.set(Some(|path| {
            let writer = fs::OpenOptions::new().write(true).open(path).unwrap();
            assert!(matches!(
                writer.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }));
        let health = secrets.doctor().unwrap();
        assert!(BEFORE_GENERATION_SCAN.take().is_none());
        assert!(
            health
                .findings
                .iter()
                .any(|item| item.code == "secrets-generation-leftover")
        );
        let writer = fs::OpenOptions::new()
            .write(true)
            .open(secrets.root.join(".lock"))
            .unwrap();
        // A child forked by a concurrent test shares doctor's lock descriptor
        // until it execs, so allow a short wait before calling the lock held (#106).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match writer.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => assert!(
                    std::time::Instant::now() < deadline,
                    "doctor still holds the store lock"
                ),
                Err(error) => panic!("{error}"),
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn expiry_dates_must_exist() {
        validate_date("2028-02-29").unwrap();
        for date in [
            "2026-02-29",
            "2026-02-30",
            "2026-04-31",
            "2026-13-01",
            "2026-00-10",
        ] {
            assert!(validate_date(date).is_err(), "{date}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_allow_acl_is_refused_and_a_deny_only_acl_is_not() {
        use std::process::Command;
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("secret");
        fs::write(&file, "v").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        inspect_private(&file, false, directory.path()).unwrap();
        let acl = |entry: &str| {
            let status = Command::new("chmod")
                .args(["+a", entry])
                .arg(&file)
                .status()
                .unwrap();
            assert!(status.success());
        };
        acl("everyone deny delete");
        inspect_private(&file, false, directory.path()).unwrap();
        acl("everyone allow read");
        let finding = inspect_private(&file, false, directory.path()).unwrap_err();
        assert_eq!(finding.code, "secrets-acl");
        assert!(
            finding.repair.starts_with("chmod -N "),
            "{}",
            finding.repair
        );
    }

    #[test]
    fn index_room_is_checked_for_both_indexes() {
        let home = tempfile::tempdir().unwrap();
        let secrets = Secrets::new(home.path()).unwrap();
        let id = Id::parse("a/b").unwrap();
        let entry = |description: Option<String>| Entry {
            credit: None,
            kind: Kind::Value,
            description,
            created: "x".into(),
            updated: "x".into(),
            expires: None,
        };
        let large = Some("d".repeat(MAX_INDEX_BYTES as usize));
        let small = Index::from([(id.to_string(), entry(None))]);
        secrets.check_index_room(&small, &[(&id, None)]).unwrap();
        let big = Index::from([(id.to_string(), entry(large.clone()))]);
        assert!(secrets.check_index_room(&big, &[]).is_err());
        let error = secrets
            .check_index_room(&small, &[(&id, Some(entry(large)))])
            .unwrap_err();
        assert!(
            error.to_string().starts_with("prev.toml would exceed"),
            "{error}"
        );
    }

    #[test]
    fn ids_follow_the_spec() {
        for valid in [
            "a",
            "services/cloudflare.env",
            "sites/portal/prod.env",
            "a/b/c/d",
        ] {
            Id::parse(valid).unwrap();
        }
        for invalid in [
            "",
            "A",
            "a/b/c/d/e",
            "../x",
            "a//b",
            "/a",
            "a/",
            ".env",
            "a b",
            "-x",
        ] {
            assert!(Id::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn civil_dates_match_known_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(20_513), (2026, 3, 1));
        validate_date("2026-12-04").unwrap();
        assert!(validate_date("2026-13-01").is_err());
    }
}
