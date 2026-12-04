//! `import`: propose an id and kind for each file of a tree, classifying by
//! file name and extension only. The source is only ever read.

use crate::{Id, Kind, MAX_VALUE_BYTES, Result, Secrets, validate_value};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    ffi::CString,
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

/// Directory names whose files are skipped as archived copies.
const ARCHIVE_DIRECTORIES: &[&str] = &[
    "archive", "archives", "archived", "backup", "backups", "old",
];

#[derive(Debug, Serialize)]
pub struct Row {
    /// Path relative to the imported directory.
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    /// Why the file is skipped; none when it is taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

/// The kind a file name suggests, or none when it does not look like a credential.
pub fn classify(name: &str) -> Option<Kind> {
    let lower = name.to_ascii_lowercase();
    if lower == ".env" || lower.starts_with(".env.") || lower.ends_with(".env") {
        return Some(Kind::Env);
    }
    let (stem, extension) = match lower.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, extension),
        _ => (lower.as_str(), ""),
    };
    if matches!(
        extension,
        "pem" | "key" | "p12" | "pfx" | "der" | "jks" | "keystore" | "ppk"
    ) || matches!(stem, "id_rsa" | "id_ecdsa" | "id_ed25519") && extension.is_empty()
    {
        return Some(Kind::File);
    }
    let hinted = [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "api-key",
        "credential",
        "oauth",
        "service-account",
        "service_account",
    ]
    .iter()
    .any(|hint| stem.contains(hint));
    match extension {
        "json" if hinted || stem.contains("key") => Some(Kind::File),
        "" | "txt" if hinted => Some(Kind::Value),
        _ => None,
    }
}

/// One row per file under `directory`, sorted by source path.
pub fn plan(directory: &Path, take: &[String], skip: &[String]) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    let mut taken: BTreeMap<String, String> = BTreeMap::new();
    let mut pending = vec![(directory.to_path_buf(), false)];
    let mut files = Vec::new();
    while let Some((current, archived)) = pending.pop() {
        let entries = fs::read_dir(&current)
            .map_err(|error| format!("read {}: {error}", current.display()))?;
        for entry in entries {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if metadata.is_dir() {
                let archive = ARCHIVE_DIRECTORIES.contains(&name.to_ascii_lowercase().as_str());
                pending.push((path, archived || archive));
            } else {
                files.push((path, metadata, archived));
            }
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    for (path, metadata, archived) in files {
        let relative = path.strip_prefix(directory)?;
        let source = relative.to_string_lossy().into_owned();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let forced = take.iter().any(|pattern| glob(pattern, &source));
        // apply reopens `source`, so a name it cannot spell exactly is skipped.
        let outcome = if relative.to_str().is_none() {
            Err("name is not UTF-8".to_owned())
        } else if metadata.file_type().is_symlink() {
            Err("symlink".to_owned())
        } else if !metadata.is_file() {
            Err("not a regular file".to_owned())
        } else if metadata.len() > MAX_VALUE_BYTES {
            Err("larger than 1 MiB".to_owned())
        } else if skip.iter().any(|pattern| glob(pattern, &source)) {
            Err("matched --skip".to_owned())
        } else if archived && !forced {
            Err("under an archive directory".to_owned())
        } else {
            match (classify(&name), forced) {
                (Some(kind), _) => Ok(kind),
                (None, true) => Ok(Kind::File),
                (None, false) => Err("not classifiable as a credential".to_owned()),
            }
        };
        let row = match outcome.and_then(|kind| {
            let id = proposed_id(&source)?;
            if let Some(other) = taken.get(&id) {
                return Err(format!("id {id} is already proposed for {other}"));
            }
            taken.insert(id.clone(), source.clone());
            Ok((id, kind))
        }) {
            Ok((id, kind)) => Row {
                source,
                id: Some(id),
                kind: Some(kind),
                skipped: None,
            },
            Err(reason) => Row {
                source,
                id: None,
                kind: None,
                skipped: Some(reason),
            },
        };
        rows.push(row);
    }
    // An id under another taken id would be refused at --apply; say so now.
    let ids = rows
        .iter()
        .filter_map(|row| row.id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    for row in &mut rows {
        let Some(id) = &row.id else { continue };
        let segments = id.split('/').collect::<Vec<_>>();
        if let Some(prefix) = (1..segments.len())
            .map(|depth| segments[..depth].join("/"))
            .find(|prefix| ids.contains(prefix))
        {
            row.skipped = Some(format!("id {id} would sit under the taken id {prefix}"));
            row.id = None;
            row.kind = None;
        }
    }
    Ok(rows)
}

/// Skip, in the preview, each taken row whose destination the store refuses
/// (an existing secret above it or secrets below it); apply checks again
/// under the lock.
pub fn mark_destination_conflicts(secrets: &Secrets, rows: &mut [Row]) -> Result<()> {
    for row in rows.iter_mut() {
        let Some(id) = &row.id else { continue };
        if let Err(error) = secrets.check_writable(&[&Id::parse(id)?]) {
            row.skipped = Some(error.to_string());
            row.id = None;
            row.kind = None;
        }
    }
    Ok(())
}

/// Lowercase each path segment, map other characters to `-` and drop leading
/// characters an id segment cannot start with.
fn proposed_id(source: &str) -> std::result::Result<String, String> {
    let segments = source
        .split('/')
        .map(|segment| {
            let mapped = segment
                .to_ascii_lowercase()
                .chars()
                .map(|character| match character {
                    'a'..='z' | '0'..='9' | '.' | '_' | '-' => character,
                    _ => '-',
                })
                .collect::<String>();
            mapped
                .trim_start_matches(|character: char| !character.is_ascii_alphanumeric())
                .to_owned()
        })
        .collect::<Vec<_>>();
    if segments.len() > 4 {
        return Err("deeper than four path segments".to_owned());
    }
    let id = segments.join("/");
    Id::parse(&id)
        .map(|_| id)
        .map_err(|_| "no valid id can be derived from the path".to_owned())
}

/// Refuse a source that holds the store or lies inside it, aliases included,
/// so an import never writes into the tree it reads.
pub fn check_source(secrets: &Secrets, directory: &Path) -> Result<()> {
    secrets.check_directories()?;
    if fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(format!(
            "{} is a symlink; import its target directory by name",
            directory.display()
        )
        .into());
    }
    let source = fs::canonicalize(directory)
        .map_err(|error| format!("read {}: {error}", directory.display()))?;
    let root = secrets.resolved_root()?;
    if source.starts_with(&root) || root.starts_with(&source) {
        return Err(format!(
            "{} overlaps the secrets store {}; import from a directory outside it",
            directory.display(),
            root.display()
        )
        .into());
    }
    Ok(())
}

/// Copy the taken files of `rows` into the store. Every file is read and
/// checked before anything is written.
pub fn apply(secrets: &Secrets, directory: &Path, rows: &[Row]) -> Result<usize> {
    check_source(secrets, directory)?;
    // Every source is opened below this one descriptor, never by a path.
    let root = open_at(None, directory.as_os_str().as_bytes(), libc::O_DIRECTORY)
        .map_err(|error| format!("read {}: {error}", directory.display()))?;
    let mut values = Vec::new();
    for row in rows {
        let (Some(id), Some(kind)) = (&row.id, row.kind) else {
            continue;
        };
        let path = directory.join(&row.source);
        let value = read_source(&root, &row.source)
            .map_err(|error| format!("read {}: {error}", path.display()))?;
        validate_value(kind, &value).map_err(|error| format!("{}: {error}", path.display()))?;
        values.push((Id::parse(id)?, kind, value));
    }
    let _lock = secrets.lock()?;
    let mut index = secrets.read_index("index.toml")?;
    secrets.preflight()?;
    secrets.check_writable(&values.iter().map(|(id, _, _)| id).collect::<Vec<_>>())?;
    let now = crate::now();
    let mut retiring = Vec::new();
    for (id, kind, _) in &values {
        let previous = index.get(id.as_str()).cloned();
        if secrets.exists(id)? {
            retiring.push((id, previous.clone()));
        }
        index.insert(
            id.to_string(),
            crate::Entry {
                kind: *kind,
                description: previous
                    .as_ref()
                    .and_then(|entry| entry.description.clone()),
                created: previous.map_or_else(|| now.clone(), |entry| entry.created),
                updated: now.clone(),
                expires: None,
            },
        );
    }
    let writes = values
        .iter()
        .map(|(id, _, value)| (id, value.as_slice()))
        .collect::<Vec<_>>();
    let receipt = values
        .iter()
        .map(|(id, _, value)| (id, value.len() as u64))
        .collect::<Vec<_>>();
    secrets.commit("import", &index, &retiring, &writes, &[], &receipt)?;
    Ok(values.len())
}

/// Open `name` below `directory` (the process directory when none), never
/// following a symlink at the final component.
fn open_at(directory: Option<&OwnedFd>, name: &[u8], flags: libc::c_int) -> io::Result<OwnedFd> {
    let name = CString::new(name).map_err(|_| io::Error::other("a path holds NUL"))?;
    let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated and the descriptor, when given, is open.
    let descriptor = unsafe {
        match directory {
            Some(directory) => libc::openat(directory.as_raw_fd(), name.as_ptr(), flags),
            None => libc::open(name.as_ptr(), flags),
        }
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `descriptor` was just opened and is owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

/// Read `relative` below the pinned `root`, refusing a symlink at any
/// component and anything that is not a regular file (opened non-blocking,
/// so a FIFO cannot hang the read).
fn read_source(root: &OwnedFd, relative: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let segments = relative.split('/').collect::<Vec<_>>();
    let (name, parents) = segments.split_last().ok_or("an empty source path")?;
    let mut directory = None;
    for parent in parents {
        let next = open_at(
            Some(directory.as_ref().unwrap_or(root)),
            parent.as_bytes(),
            libc::O_DIRECTORY,
        )?;
        directory = Some(next);
    }
    let file = fs::File::from(open_at(
        Some(directory.as_ref().unwrap_or(root)),
        name.as_bytes(),
        libc::O_NONBLOCK,
    )?);
    if !file.metadata()?.is_file() {
        return Err("not a regular file".into());
    }
    let mut value = Vec::new();
    file.take(MAX_VALUE_BYTES + 1).read_to_end(&mut value)?;
    if value.len() as u64 > MAX_VALUE_BYTES {
        return Err("grew past 1 MiB".into());
    }
    Ok(value)
}

/// `*` and `?` match within one path segment, `**` across segments.
pub fn glob(pattern: &str, path: &str) -> bool {
    fn matches(pattern: &[u8], path: &[u8]) -> bool {
        match pattern {
            [] => path.is_empty(),
            [b'*', b'*', b'/', rest @ ..] => {
                matches(rest, path)
                    || path
                        .iter()
                        .enumerate()
                        .any(|(index, byte)| *byte == b'/' && matches(rest, &path[index + 1..]))
            }
            [b'*', b'*', rest @ ..] => (0..=path.len()).any(|index| matches(rest, &path[index..])),
            [b'*', rest @ ..] => (0..=path.len())
                .take_while(|index| *index == 0 || path[index - 1] != b'/')
                .any(|index| matches(rest, &path[index..])),
            [b'?', rest @ ..] => {
                path.first().is_some_and(|byte| *byte != b'/') && matches(rest, &path[1..])
            }
            [byte, rest @ ..] => path.first() == Some(byte) && matches(rest, &path[1..]),
        }
    }
    matches(pattern.as_bytes(), path.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_uses_names_only() {
        assert_eq!(classify("cloudflare.env"), Some(Kind::Env));
        assert_eq!(classify(".env.production"), Some(Kind::Env));
        assert_eq!(classify("deploy.pem"), Some(Kind::File));
        assert_eq!(classify("id_ed25519"), Some(Kind::File));
        assert_eq!(classify("service-account.json"), Some(Kind::File));
        assert_eq!(classify("bot-token"), Some(Kind::Value));
        assert_eq!(classify("api_key.txt"), Some(Kind::Value));
        for other in [
            "rotate-token.sh",
            "run.log",
            "roster.csv",
            "notes.md",
            "config.json",
        ] {
            assert_eq!(classify(other), None, "{other}");
        }
    }

    #[test]
    fn globs_respect_segments() {
        assert!(glob("*.env", "a.env"));
        assert!(!glob("*.env", "x/a.env"));
        assert!(glob("**/*.env", "x/y/a.env"));
        assert!(glob("**/*.env", "a.env"));
        assert!(glob("x/**", "x/y/z"));
        assert!(glob("a?c", "abc"));
        assert!(!glob("a?c", "a/c"));
    }

    #[test]
    fn sources_are_read_below_the_pinned_root_only() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path();
        fs::create_dir(base.join("real")).unwrap();
        fs::write(base.join("real/a.env"), "A=1\n").unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(base.join("pipe"))
            .status()
            .unwrap();
        assert!(status.success());
        let root = open_at(None, base.as_os_str().as_bytes(), libc::O_DIRECTORY).unwrap();
        assert_eq!(read_source(&root, "real/a.env").unwrap(), b"A=1\n");
        assert!(read_source(&root, "link/a.env").is_err());
        let error = read_source(&root, "pipe").unwrap_err();
        assert_eq!(error.to_string(), "not a regular file");
    }

    #[test]
    fn ids_come_from_paths() {
        assert_eq!(
            proposed_id("Services/CloudFlare.env").unwrap(),
            "services/cloudflare.env"
        );
        assert_eq!(
            proposed_id("sites/portal/.env").unwrap(),
            "sites/portal/env"
        );
        assert!(proposed_id("a/b/c/d/e").is_err());
    }
}
