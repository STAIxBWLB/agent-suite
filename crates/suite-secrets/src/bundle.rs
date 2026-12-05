//! `export` and `restore`: one age-encrypted tar of `store/` and `index.toml`,
//! to X25519 recipients only.

// age 0.13 deprecates classic X25519 in favor of post-quantum recipients. The
// spec (#78) fixes X25519 so bundles open with the existing bootstrap identity.
#![allow(deprecated)]

use crate::{
    Id, Index, MAX_INDEX_BYTES, MAX_VALUE_BYTES, Result, Secrets, parse_index, read_private,
    resolve, validate_date, validate_value,
};
use age::x25519;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    str::FromStr,
};

#[derive(Debug, Serialize)]
pub struct Exported {
    pub ids: usize,
    pub bytes: u64,
    pub verified: bool,
    pub applied: bool,
}

#[derive(Debug, Serialize)]
pub struct Restored {
    pub id: String,
    /// `added`, `replaced` or `unchanged`.
    pub state: &'static str,
    pub size: u64,
}

pub fn export(
    secrets: &Secrets,
    to: &Path,
    recipients: &[String],
    identity: Option<&Path>,
    apply: bool,
) -> Result<Exported> {
    // The text is never echoed: a pasted private identity would land in stderr.
    let recipients = recipients
        .iter()
        .enumerate()
        .map(|(position, recipient)| {
            x25519::Recipient::from_str(recipient).map_err(|_| {
                format!(
                    "--recipient {} is not an age1 X25519 public recipient",
                    position + 1
                )
            })
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if recipients.is_empty() {
        return Err("name at least one --recipient".into());
    }
    let identities = identity.map(read_identities).transpose()?;
    let actual = check_destination(secrets, to)?;
    // A case-insensitive volume can spell one file two ways; compare inodes too.
    let same_file = |identity: &Path| -> Result<bool> {
        use std::os::unix::fs::MetadataExt;
        Ok(resolve(identity)? == actual
            || match (fs::metadata(identity), fs::metadata(&actual)) {
                (Ok(left), Ok(right)) => left.dev() == right.dev() && left.ino() == right.ino(),
                _ => false,
            })
    };
    if let Some(identity) = identity
        && same_file(identity)?
    {
        return Err("--to names the --identity file; write the bundle elsewhere".into());
    }
    // Hold the lock so the bundle is one consistent generation and its receipt follows it.
    secrets.check_directories()?;
    let _lock = secrets.operation_lock(apply)?;
    let (archive, sizes) = {
        let index = secrets.read_index("index.toml")?;
        let mut files = BTreeMap::new();
        let (stored, unsafe_entries) = secrets.walk_store()?;
        if let Some(finding) = unsafe_entries.first() {
            return Err(format!(
                "{}; run `asuite secrets doctor` before exporting",
                finding.detail
            )
            .into());
        }
        for (id, path) in stored {
            secrets.check_tree(&path)?;
            files.insert(id.to_string(), read_private(&path)?);
        }
        if let Some(id) = index.keys().find(|id| !files.contains_key(*id)) {
            return Err(format!(
                "index entry {id} has no file; run `asuite secrets doctor` before exporting"
            )
            .into());
        }
        if let Some(id) = files.keys().find(|id| !index.contains_key(*id)) {
            return Err(format!(
                "{id} has no index entry; run `asuite secrets doctor` before exporting"
            )
            .into());
        }
        let archive = archive(&Secrets::index_bytes(&index)?, &files)?;
        // Publish only what restore accepts.
        unpack(&archive)
            .map_err(|error| format!("the store cannot be restored from a bundle: {error}"))?;
        let sizes = files
            .iter()
            .map(|(id, value)| Ok((Id::parse(id)?, value.len() as u64)))
            .collect::<Result<Vec<_>>>()?;
        (archive, sizes)
    };
    let encryptor = age::Encryptor::with_recipients(
        recipients
            .iter()
            .map(|recipient| recipient as &dyn age::Recipient),
    )?;
    let mut encrypted = Vec::new();
    let mut writer = encryptor.wrap_output(&mut encrypted)?;
    writer.write_all(&archive)?;
    writer.finish()?;
    if encrypted.is_empty() {
        return Err("encryption produced an empty bundle".into());
    }
    let verified = match &identities {
        Some(identities) => {
            if decrypt(&encrypted, identities)? != archive {
                return Err("the bundle did not decrypt to the exported store".into());
            }
            true
        }
        None => false,
    };
    if apply {
        secrets.check_receipt()?;
        write_bundle(to, &encrypted)?;
        let receipt = sizes
            .iter()
            .map(|(id, size)| (id, *size))
            .collect::<Vec<_>>();
        secrets.receipt("export", &receipt)?;
    }
    Ok(Exported {
        ids: sizes.len(),
        bytes: encrypted.len() as u64,
        verified,
        applied: apply,
    })
}

pub fn restore(
    secrets: &Secrets,
    file: &Path,
    identity: &Path,
    apply: bool,
) -> Result<Vec<Restored>> {
    let identities = read_identities(identity)?;
    let encrypted = fs::read(file).map_err(|error| format!("read {}: {error}", file.display()))?;
    if encrypted.is_empty() {
        return Err(format!("{} is empty", file.display()).into());
    }
    let (index, files) = unpack(&decrypt(&encrypted, &identities)?)?;
    secrets.check_directories()?;
    let _lock = secrets.operation_lock(apply)?;
    let mut current = secrets.read_index("index.toml")?;
    // The same read-only destination checks run for preview and apply.
    {
        secrets.preflight()?;
        let ids = files
            .keys()
            .map(|id| Id::parse(id))
            .collect::<Result<Vec<_>>>()?;
        secrets.check_writable(&ids.iter().collect::<Vec<_>>())?;
    }
    let mut rows = Vec::new();
    for (id, value) in &files {
        let parsed = Id::parse(id)?;
        let present = secrets.exists(&parsed)?;
        let state = if !present {
            "added"
        } else if current.get(id) == index.get(id)
            && read_private(&secrets.store_path(&parsed))? == *value
        {
            "unchanged"
        } else {
            "replaced"
        };
        rows.push(Restored {
            id: id.clone(),
            state,
            size: value.len() as u64,
        });
    }
    if !apply {
        return Ok(rows);
    }
    let ids = rows
        .iter()
        .map(|row| Id::parse(&row.id))
        .collect::<Result<Vec<_>>>()?;
    let mut retiring = Vec::new();
    let mut values = Vec::new();
    let mut receipt = Vec::new();
    for (row, id) in rows.iter().zip(&ids) {
        if row.state == "unchanged" {
            continue;
        }
        if row.state == "replaced" {
            retiring.push((id, current.get(id.as_str()).cloned()));
        }
        current.insert(id.to_string(), index[id.as_str()].clone());
        values.push((id, files[id.as_str()].as_slice()));
        receipt.push((id, row.size));
    }
    secrets.commit("restore", &current, &retiring, &values, &[], &receipt)?;
    Ok(rows)
}

/// Refuse a bundle path inside the secrets store, aliases included.
/// The rename replaces the directory entry itself, so resolve only the parent.
fn check_destination(secrets: &Secrets, to: &Path) -> Result<PathBuf> {
    if fs::symlink_metadata(to).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(format!("{} is a symlink; name a regular path", to.display()).into());
    }
    let name = to.file_name().ok_or("--to needs a file name")?;
    let parent = match to.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let actual = resolve(parent)?.join(name);
    if actual.starts_with(secrets.resolved_root()?) {
        return Err(format!(
            "{} is inside the secrets store; write the bundle elsewhere",
            to.display()
        )
        .into());
    }
    Ok(actual)
}

fn archive(index: &[u8], files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut append = |path: &str, bytes: &[u8]| -> Result<()> {
        let mut header = tar::Header::new_ustar();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        builder.append_data(&mut header, path, bytes)?;
        Ok(())
    };
    append("index.toml", index)?;
    for (id, value) in files {
        append(&format!("store/{id}"), value)?;
    }
    Ok(builder.into_inner()?)
}

/// Accept only regular `index.toml` and `store/<id>` entries, each once, and
/// an index that names exactly the bundled files.
fn unpack(archive: &[u8]) -> Result<(Index, BTreeMap<String, Vec<u8>>)> {
    let mut index = None;
    let mut files = BTreeMap::new();
    let mut end = 0;
    // Raw members: the default iterator would consume PAX and GNU link
    // records silently. Only a GNU long name for the next file is accepted,
    // which the exporter writes for a path over 100 bytes.
    let mut long_name = None;
    let mut ordinals = BTreeMap::new();
    for (position, entry) in tar::Archive::new(archive)
        .entries()
        .map_err(|_| "cannot read the bundle archive")?
        .raw(true)
        .enumerate()
    {
        let ordinal = position + 1;
        let reject = |reason: &str| format!("bundle member {ordinal}: {reason}");
        let mut entry = entry.map_err(|_| reject("invalid tar header"))?;
        end = entry
            .size()
            .div_ceil(512)
            .checked_mul(512)
            .and_then(|size| entry.raw_file_position().checked_add(size))
            .ok_or_else(|| reject("invalid tar member size"))?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::GNULongName && long_name.is_none() && entry.size() <= 4096 {
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .map_err(|_| reject("cannot read member contents"))?;
            while bytes.last() == Some(&0) {
                bytes.pop();
            }
            long_name = Some((
                String::from_utf8(bytes).map_err(|_| reject("name is not UTF-8"))?,
                ordinal,
            ));
            continue;
        }
        if kind != tar::EntryType::Regular {
            return Err(reject("entry is not a regular file").into());
        }
        let path = match long_name.take() {
            Some((path, _)) => path,
            None => entry
                .path()
                .map_err(|_| reject("invalid path encoding"))?
                .into_owned()
                .into_os_string()
                .into_string()
                .map_err(|_| reject("name is not UTF-8"))?,
        };
        let limit = if path == "index.toml" {
            MAX_INDEX_BYTES
        } else {
            MAX_VALUE_BYTES
        };
        if entry.size() > limit {
            return Err(reject(&format!("entry is larger than {limit} bytes")).into());
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|_| reject("cannot read member contents"))?;
        if path == "index.toml" && index.is_none() {
            let text = String::from_utf8(bytes).map_err(|_| reject("index is not UTF-8"))?;
            index = Some((
                parse_index(&text).map_err(|error| reject(&error.to_string()))?,
                ordinal,
                text,
            ));
        } else if let Some(id) = path.strip_prefix("store/")
            && Id::parse(id).is_ok()
            && !files.contains_key(id)
        {
            files.insert(id.to_owned(), bytes);
            ordinals.insert(id.to_owned(), ordinal);
        } else {
            return Err(reject("unexpected or duplicate archive path").into());
        }
    }
    if let Some((_, ordinal)) = long_name {
        return Err(format!("bundle member {ordinal}: name record has no file").into());
    }
    // The iterator also stops at a bare EOF; require the two zero end blocks.
    let rest = usize::try_from(end)
        .ok()
        .and_then(|end| archive.get(end..))
        .unwrap_or_default();
    if rest.len() < 1024 || rest.iter().any(|byte| *byte != 0) {
        return Err("the bundle archive has no end marker".into());
    }
    let (index, index_member, index_text) = index.ok_or("the bundle has no index.toml")?;
    if !index.keys().eq(files.keys()) {
        return Err("the bundle index and its files name different ids".into());
    }
    // An id and its descendant cannot both be files.
    if let Some(id) = files.keys().find(|id| {
        let segments = id.split('/').collect::<Vec<_>>();
        (1..segments.len()).any(|depth| files.contains_key(&segments[..depth].join("/")))
    }) {
        return Err(format!(
            "bundle member {}: file sits under another bundled secret",
            ordinals[id]
        )
        .into());
    }
    for (id, entry) in &index {
        let invalid = |error| format!("bundle member {}: {error}", ordinals[id]);
        if let Some(expires) = &entry.expires {
            validate_date(expires).map_err(|_| {
                let location = expiry_line(&index_text, id)
                    .map_or_else(String::new, |line| format!(", line {line}"));
                format!("bundle member {index_member} (index.toml{location}): invalid expires date; use YYYY-MM-DD")
            })?;
        }
        validate_value(entry.kind, &files[id]).map_err(invalid)?;
    }
    Ok((index, files))
}

fn expiry_line(index: &str, id: &str) -> Option<usize> {
    #[derive(serde::Deserialize)]
    struct IndexedExpiry {
        expires: Option<toml::Spanned<String>>,
    }

    let entries: BTreeMap<String, IndexedExpiry> = toml::from_str(index).ok()?;
    let start = entries.get(id)?.expires.as_ref()?.span().start;
    Some(
        index
            .as_bytes()
            .get(..start)?
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count()
            + 1,
    )
}

fn decrypt(encrypted: &[u8], identities: &[x25519::Identity]) -> Result<Vec<u8>> {
    let decryptor = age::Decryptor::new_buffered(encrypted)
        .map_err(|error| format!("cannot read the bundle: {error}"))?;
    let mut reader = decryptor
        .decrypt(
            identities
                .iter()
                .map(|identity| identity as &dyn age::Identity),
        )
        .map_err(|error| format!("cannot decrypt the bundle: {error}"))?;
    let mut plain = Vec::new();
    // A truncated bundle fails here: the final STREAM chunk is authenticated.
    reader
        .read_to_end(&mut plain)
        .map_err(|error| format!("cannot decrypt the bundle: {error}"))?;
    Ok(plain)
}

/// X25519 identities of an age identity file. Errors name the line number only.
fn read_identities(path: &Path) -> Result<Vec<x25519::Identity>> {
    let text = String::from_utf8(
        read_private(path).map_err(|error| format!("read identity {}: {error}", path.display()))?,
    )
    .map_err(|_| format!("identity file {} is not UTF-8", path.display()))?;
    let mut identities = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        identities.push(x25519::Identity::from_str(line).map_err(|_| {
            format!(
                "identity file {} line {}: not an X25519 age identity",
                path.display(),
                number + 1
            )
        })?);
    }
    if identities.is_empty() {
        return Err(format!("identity file {} holds no identity", path.display()).into());
    }
    Ok(identities)
}

/// Write through a synced temporary file in the target directory, then rename.
fn write_bundle(to: &Path, bytes: &[u8]) -> Result<()> {
    let directory = match to.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let name = to.file_name().ok_or("--to needs a file name")?;
    let temporary = directory.join(format!(
        ".{}.tmp-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    // A name create_new refused belongs to someone else and is never removed.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .map_err(|error| format!("create {}: {error}", temporary.display()))?;
    let staged = (|| -> Result<()> {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, to).map_err(|error| format!("write {}: {error}", to.display()))?;
        Ok(())
    })();
    if staged.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    staged?;
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpack_diagnostics_never_include_a_member_name() {
        const MARKER: &str = "fixture-credential-name";
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(1);
        header.set_entry_type(tar::EntryType::Regular);
        builder.append_data(&mut header, MARKER, &b"x"[..]).unwrap();
        let error = unpack(&builder.into_inner().unwrap())
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "bundle member 1: unexpected or duplicate archive path"
        );
        assert!(!error.contains(MARKER));

        // Even a syntactically valid secret ID is untrusted until validation ends.
        let files = BTreeMap::from([(MARKER.to_owned(), Vec::new())]);
        let index = format!("[{MARKER}]\nkind = \"value\"\ncreated = \"x\"\nupdated = \"x\"\n");
        let error = unpack(&archive(index.as_bytes(), &files).unwrap())
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("bundle member 2: "));
        assert!(!error.contains(MARKER));
    }

    #[test]
    fn restore_refuses_invalid_expiry_before_creating_the_store() {
        use age::secrecy::ExposeSecret;

        let fixture = tempfile::tempdir().unwrap();
        let secrets = Secrets::new(&fixture.path().join("suite")).unwrap();
        let identity = x25519::Identity::generate();
        let identity_path = fixture.path().join("identity.txt");
        fs::write(&identity_path, identity.to_string().expose_secret()).unwrap();
        fs::set_permissions(&identity_path, fs::Permissions::from_mode(0o600)).unwrap();
        let bundle = fixture.path().join("bundle.age");
        let files = BTreeMap::from([
            ("z-credential".to_owned(), b"fixture value".to_vec()),
            ("a-credential".to_owned(), b"other fixture value".to_vec()),
        ]);
        // File order differs from BTreeMap order, and the name stays private.
        let index = b"[z-credential]\nkind = \"value\"\ncreated = \"x\"\nupdated = \"x\"\nexpires = \"2026-02-30\"\n[a-credential]\nkind = \"value\"\ncreated = \"x\"\nupdated = \"x\"\n";
        let plain = archive(index, &files).unwrap();
        let recipient = identity.to_public();
        let encryptor =
            age::Encryptor::with_recipients([&recipient as &dyn age::Recipient].into_iter())
                .unwrap();
        let mut writer = encryptor
            .wrap_output(fs::File::create(&bundle).unwrap())
            .unwrap();
        writer.write_all(&plain).unwrap();
        writer.finish().unwrap();

        for apply in [false, true] {
            let error = restore(&secrets, &bundle, &identity_path, apply)
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                "bundle member 1 (index.toml, line 5): invalid expires date; use YYYY-MM-DD"
            );
            assert!(!secrets.root().exists());
        }
    }

    #[test]
    fn unpack_refuses_unexpected_entries() {
        let files = BTreeMap::from([("a/b".to_owned(), b"v".to_vec())]);
        let index = b"[\"a/b\"]\nkind = \"value\"\ncreated = \"x\"\nupdated = \"x\"\n";
        unpack(&archive(index, &files).unwrap()).unwrap();
        let extra = BTreeMap::from([("a/c".to_owned(), b"v".to_vec())]);
        assert!(unpack(&archive(index, &extra).unwrap()).is_err());
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(1);
        header.set_entry_type(tar::EntryType::Regular);
        builder
            .append_data(&mut header, "../escape", &b"x"[..])
            .unwrap_or(());
        assert!(unpack(&builder.into_inner().unwrap()).is_err());
    }

    #[test]
    fn unpack_reads_long_names_and_refuses_other_records() {
        let id = format!("a/{}", "b".repeat(200));
        let files = BTreeMap::from([(id.clone(), b"v".to_vec())]);
        let index = format!("[\"{id}\"]\nkind = \"value\"\ncreated = \"x\"\nupdated = \"x\"\n");
        let (_, unpacked) = unpack(&archive(index.as_bytes(), &files).unwrap()).unwrap();
        assert!(unpacked.contains_key(&id));
        // A PAX record before a valid member is refused.
        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append_pax_extensions([("comment", &b"x"[..])])
            .unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_size(index.len() as u64);
        header.set_entry_type(tar::EntryType::Regular);
        builder
            .append_data(&mut header, "index.toml", index.as_bytes())
            .unwrap();
        let error = unpack(&builder.into_inner().unwrap()).unwrap_err();
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }

    #[test]
    fn unpack_refuses_a_missing_end_marker_and_invalid_values() {
        let files = BTreeMap::from([("a/b".to_owned(), b"v".to_vec())]);
        let index = b"[\"a/b\"]\nkind = \"value\"\ncreated = \"x\"\nupdated = \"x\"\n";
        let whole = archive(index, &files).unwrap();
        let error = unpack(&whole[..whole.len() - 1024]).unwrap_err();
        assert_eq!(error.to_string(), "the bundle archive has no end marker");
        let empty = BTreeMap::from([("a/b".to_owned(), Vec::new())]);
        let error = unpack(&archive(index, &empty).unwrap()).unwrap_err();
        assert!(
            error.to_string().starts_with("bundle member 2: "),
            "{error}"
        );
    }
}
