use super::{Kind, ReadResult, Source, SourceDiagnostics, digest, open, parse};
use rusqlite::{Connection, OpenFlags};
use std::{
    io::ErrorKind,
    path::{Component, Path},
};

pub(super) fn ingest(
    ledger: &Connection,
    source: &Source,
    position: u64,
    previous: &str,
    diagnostics: &mut SourceDiagnostics,
) -> ReadResult<(u64, String, usize)> {
    use std::os::unix::fs::MetadataExt;
    let file = open(&source.path).map_err(|_| "unreadable database")?;
    let metadata = file.metadata().map_err(|_| "unreadable database")?;
    let fingerprint = digest(&[
        &metadata.dev().to_le_bytes(),
        &metadata.ino().to_le_bytes(),
        source.kind.name().as_bytes(),
    ]);
    if !previous.is_empty() && previous != fingerprint {
        return Err("source database replaced");
    }
    let parent = source.path.parent().ok_or("unreadable database")?;
    let file_name = source.path.file_name().ok_or("unreadable database")?;
    let path = parent
        .canonicalize()
        .map_err(|_| "unreadable database")?
        .join(file_name);
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| "unreadable database")?;
    db.execute_batch("PRAGMA trusted_schema=OFF; BEGIN;")
        .map_err(|_| "unreadable database")?;
    let (position, added) = match source.kind {
        Kind::CodexThreads => (0, threads(ledger, source, &db, diagnostics)?),
        Kind::GatewayHistory => gateway(ledger, source, &db, position)?,
        _ => unreachable!(),
    };
    Ok((position, fingerprint, added))
}

fn threads(
    ledger: &Connection,
    source: &Source,
    db: &Connection,
    diagnostics: &mut SourceDiagnostics,
) -> ReadResult<usize> {
    let parent = source
        .path
        .parent()
        .ok_or("invalid Codex home")?
        .canonicalize()
        .map_err(|_| "invalid Codex home")?;
    let mut statement = db
        .prepare("SELECT id,rollout_path FROM threads ORDER BY id")
        .map_err(|_| "unknown thread database shape")?;
    let mut rows = statement
        .query([])
        .map_err(|_| "unreadable thread database")?;
    let mut added = 0;
    let mut missing = 0_i64;
    while let Some(row) = rows.next().map_err(|_| "unreadable thread database")? {
        let id: String = row.get(0).map_err(|_| "unknown thread database shape")?;
        let path: String = row.get(1).map_err(|_| "unknown thread database shape")?;
        let path = Path::new(&path);
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                check_missing_rollout(path, &parent)?;
                missing = missing.saturating_add(1);
                continue;
            }
            Err(_) => return Err("unreadable rollout"),
        };
        if !path.starts_with(&parent) || path.extension().is_none_or(|ext| ext != "jsonl") {
            return Err("rollout outside Codex home");
        }
        let session = digest(&[id.as_bytes()]);
        let child = Source {
            kind: Kind::CodexRollout,
            path,
            session: Some(session.clone()),
            ..source.clone()
        };
        added += super::directory::read_child(ledger, &child, &session, diagnostics)?;
    }
    diagnostics.missing_rollouts = Some(missing);
    Ok(added)
}

fn check_missing_rollout(path: &Path, home: &Path) -> ReadResult<()> {
    if !path.is_absolute() || path.extension().is_none_or(|ext| ext != "jsonl") {
        return Err("rollout outside Codex home");
    }
    // Check the last existing ancestor before counting a missing file. A
    // symlink or traversal can escape the home even when the target is absent.
    for ancestor in path.ancestors() {
        match ancestor.symlink_metadata() {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(_) => return Err("unreadable rollout"),
            Ok(_) => {
                let resolved = ancestor.canonicalize().map_err(|_| "unreadable rollout")?;
                let rest = path
                    .strip_prefix(ancestor)
                    .map_err(|_| "unreadable rollout")?;
                if !resolved.starts_with(home)
                    || rest
                        .components()
                        .any(|component| !matches!(component, Component::Normal(_)))
                {
                    return Err("rollout outside Codex home");
                }
                return Ok(());
            }
        }
    }
    Err("unreadable rollout")
}

fn gateway(
    ledger: &Connection,
    source: &Source,
    db: &Connection,
    position: u64,
) -> ReadResult<(u64, usize)> {
    let mut statement = db
        .prepare(
            "SELECT id,timestamp,tokens_input,tokens_cache_read,tokens_cache_creation,tokens_output
         FROM usage_history WHERE id>?1 ORDER BY id",
        )
        .map_err(|_| "unknown gateway database shape")?;
    let mut position = i64::try_from(position).map_err(|_| "invalid gateway offset")?;
    let mut rows = statement
        .query([position])
        .map_err(|_| "unreadable gateway database")?;
    let mut added = 0;
    while let Some(row) = rows.next().map_err(|_| "unreadable gateway database")? {
        position = row.get(0).map_err(|_| "unknown gateway record")?;
        let timestamp: String = row.get(1).map_err(|_| "unknown gateway record")?;
        let mut tokens = [0; 4];
        for (index, token) in tokens.iter_mut().enumerate() {
            *token = row.get(index + 2).map_err(|_| "unknown gateway record")?;
            if !(0..=1_000_000_000_000_000).contains(token) {
                return Err("unknown gateway record");
            }
        }
        added += parse::Call {
            at: parse::date(&timestamp.into())?,
            tokens,
            cost: None,
        }
        .insert(ledger, source, &position.to_string(), &source.label)?;
    }
    Ok((
        u64::try_from(position).map_err(|_| "invalid gateway offset")?,
        added,
    ))
}
