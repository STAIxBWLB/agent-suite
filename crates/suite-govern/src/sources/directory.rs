use super::{Kind, ReadResult, Source, SourceDiagnostics, digest, fs, ingest as ingest_file};
use rusqlite::{Connection, OptionalExtension, params};
use std::os::unix::fs::MetadataExt;

pub(super) fn ingest(
    ledger: &Connection,
    source: &Source,
    previous: &str,
    diagnostics: &mut SourceDiagnostics,
) -> ReadResult<(u64, String, usize)> {
    let metadata = fs::symlink_metadata(&source.path).map_err(|_| "unreadable source directory")?;
    if !metadata.is_dir() {
        return Err("source is not a directory");
    }
    let fingerprint = digest(&[
        &metadata.dev().to_le_bytes(),
        &metadata.ino().to_le_bytes(),
        source.kind.name().as_bytes(),
    ]);
    if !previous.is_empty() && previous != fingerprint {
        return Err("source directory replaced");
    }
    let mut dirs = vec![source.path.clone()];
    let mut added = 0;
    while let Some(directory) = dirs.pop() {
        for entry in fs::read_dir(directory).map_err(|_| "unreadable source directory")? {
            let entry = entry.map_err(|_| "unreadable source directory entry")?;
            let kind = entry
                .file_type()
                .map_err(|_| "unreadable source directory entry")?;
            let path = entry.path();
            if kind.is_dir() {
                dirs.push(path);
                continue;
            }
            let input = match source.kind {
                Kind::ClaudeProjects if path.extension().is_some_and(|ext| ext == "jsonl") => {
                    Kind::ClaudeTranscript
                }
                Kind::KimiSessions if entry.file_name() == "wire.jsonl" => Kind::KimiWire,
                _ => continue,
            };
            if !kind.is_file() {
                return Err("transcript is not a regular file");
            }
            let relative = path
                .strip_prefix(&source.path)
                .map_err(|_| "invalid source entry")?;
            let key = digest(&[relative.as_os_str().as_encoded_bytes()]);
            let session = if matches!(input, Kind::KimiWire) {
                let session = relative
                    .ancestors()
                    .nth(3)
                    .filter(|session| !session.as_os_str().is_empty())
                    .ok_or("unknown Kimi sessions layout")?;
                digest(&[session.as_os_str().as_encoded_bytes()])
            } else {
                key.clone()
            };
            let child = Source {
                kind: input,
                path,
                session: Some(session),
                wire_stream: matches!(input, Kind::KimiWire).then(|| key.clone()),
                ..source.clone()
            };
            added += read_child(ledger, &child, &key, diagnostics)?;
        }
    }
    Ok((0, fingerprint, added))
}

pub(super) fn read_child(
    ledger: &Connection,
    child: &Source,
    session: &str,
    diagnostics: &mut SourceDiagnostics,
) -> ReadResult<usize> {
    let (position, fingerprint): (i64, String) = ledger
        .query_row(
            "SELECT position,fingerprint FROM cursor WHERE source=?1 AND session=?2",
            params![child.label, session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| "ledger read failed")?
        .unwrap_or_default();
    let position = u64::try_from(position).map_err(|_| "invalid rollout offset")?;
    let (next, print, count) = ingest_file(ledger, child, position, &fingerprint, diagnostics)?;
    if next != position || print != fingerprint {
        ledger
            .execute(
                "INSERT INTO cursor VALUES (?1,?2,?3,?4)
                ON CONFLICT(source,session) DO UPDATE SET position=?3,fingerprint=?4",
                params![
                    child.label,
                    session,
                    i64::try_from(next).map_err(|_| "rollout offset too large")?,
                    print
                ],
            )
            .map_err(|_| "ledger write failed")?;
    }
    Ok(count)
}
