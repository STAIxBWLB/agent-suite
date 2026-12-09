mod overflow;
pub use overflow::allows_overflow;
mod diagnostics;
pub(crate) use diagnostics::SourceDiagnostics;
mod directory;
mod parse;
mod sqlite;

use crate::{GovernError, Ledger};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_LINE: u64 = 32 * 1024 * 1024;
type ReadResult<T> = Result<T, &'static str>;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Kind {
    ClaudeTranscript,
    ClaudeProjects,
    CodexRollout,
    CodexThreads,
    KimiWire,
    KimiSessions,
    GatewayHistory,
    ClaudeQuota,
    AhubBudget,
    Credits,
    Health,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::ClaudeTranscript => "claude-transcript",
            Self::ClaudeProjects => "claude-projects",
            Self::CodexRollout => "codex-rollout",
            Self::CodexThreads => "codex-threads",
            Self::KimiWire => "kimi-wire",
            Self::KimiSessions => "kimi-sessions",
            Self::GatewayHistory => "gateway-history",
            Self::ClaudeQuota => "claude-quota",
            Self::AhubBudget => "ahub-budget",
            Self::Credits => "credits",
            Self::Health => "health",
        }
    }

    fn tool(self) -> &'static str {
        match self {
            Self::ClaudeTranscript | Self::ClaudeProjects | Self::ClaudeQuota => "claude",
            Self::CodexRollout | Self::CodexThreads => "codex",
            Self::KimiWire | Self::KimiSessions => "kimi",
            Self::GatewayHistory | Self::Health => "gateway",
            Self::AhubBudget => "ahub",
            Self::Credits => "credits",
        }
    }

    fn append_only(self) -> bool {
        matches!(
            self,
            Self::ClaudeTranscript | Self::CodexRollout | Self::KimiWire
        )
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    kind: Kind,
    path: PathBuf,
    label: String,
    #[serde(default = "default_label")]
    account: String,
    #[serde(default = "default_label")]
    repo: String,
    #[serde(default)]
    budget_key: Option<String>,
    #[serde(default)]
    usd_per_million: Option<[f64; 4]>,
    #[serde(default)]
    model_usd_per_million: BTreeMap<String, [f64; 4]>,
    #[serde(skip)]
    session: Option<String>,
    #[serde(skip)]
    wire_stream: Option<String>,
}

fn default_label() -> String {
    "default".to_owned()
}

pub(crate) fn label(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 48
        && text.as_bytes()[0].is_ascii_alphabetic()
        && !text.starts_with("org-")
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sources {
    #[serde(default)]
    source: Vec<Source>,
}

impl Sources {
    pub fn load(home: &Path) -> Result<Self, GovernError> {
        let path = home.join("govern/sources.toml");
        match open(&path) {
            Ok(mut file) => {
                let mut input = String::new();
                (&mut file)
                    .take(1024 * 1024 + 1)
                    .read_to_string(&mut input)
                    .map_err(|_| GovernError("cannot read govern sources"))?;
                Self::parse(&input)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(_) => Err(GovernError("cannot read govern sources")),
        }
    }

    pub fn parse(input: &str) -> Result<Self, GovernError> {
        if input.len() > 1024 * 1024 {
            return Err(GovernError("govern sources exceeds size limit"));
        }
        let sources: Self =
            toml::from_str(input).map_err(|_| GovernError("invalid govern sources"))?;
        let mut labels = std::collections::HashSet::new();
        for source in &sources.source {
            if !source.path.is_absolute()
                || !label(&source.label)
                || !label(&source.account)
                || !label(&source.repo)
                || !labels.insert(&source.label)
                || source
                    .usd_per_million
                    .iter()
                    .chain(source.model_usd_per_million.values())
                    .flatten()
                    .any(|rate| !rate.is_finite() || !(0.0..=1_000_000.0).contains(rate))
            {
                return Err(GovernError(
                    "invalid or duplicate govern source label or path",
                ));
            }
        }
        Ok(sources)
    }
}

fn open(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("regular file required"));
    }
    Ok(file)
}

#[derive(Serialize)]
pub struct SourceState {
    pub label: String,
    pub kind: String,
    pub state: String,
    pub cause: Option<String>,
    #[serde(flatten)]
    pub(crate) diagnostics: SourceDiagnostics,
}

#[derive(Default, Serialize)]
pub struct CollectReport {
    pub added_calls: usize,
    pub sources: Vec<SourceState>,
}

/// Load `govern/sources.toml` and collect it. When the file fails to load or
/// validate, every stored source is marked unknown with the load error as its
/// cause, so status and report stop showing its last readings as current.
pub fn load_and_collect(home: &Path) -> Result<CollectReport, GovernError> {
    match Sources::load(home) {
        Ok(sources) => collect(home, &sources),
        Err(error) => {
            let ledger = Ledger::open(home)?;
            ledger.0.execute(
                "UPDATE source SET state='unknown',cause=?1
                 WHERE state!='unknown' OR cause IS NOT ?1",
                [error.0],
            )?;
            Err(error)
        }
    }
}

pub fn collect(home: &Path, sources: &Sources) -> Result<CollectReport, GovernError> {
    let mut ledger = Ledger::open(home)?;
    let mut report = CollectReport::default();
    for source in &sources.source {
        let mut transaction = ledger
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = &source.label;
        let (offset, fingerprint, stored_kind): (i64, String, Option<String>) = transaction
            .query_row(
                "SELECT position, fingerprint, kind FROM source WHERE key = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?, Some(row.get(2)?))),
            )
            .optional()?
            .unwrap_or_default();
        // A label that never collected (no pass reached ok, so its fingerprint
        // is still empty) takes the newly declared kind. Once it collected, a
        // kind change is refused until the label is renamed.
        let kind_changed =
            !fingerprint.is_empty() && stored_kind.is_some_and(|kind| kind != source.kind.name());
        let (state, cause, added) = if kind_changed {
            ("unknown", Some("source kind changed"), 0)
        } else {
            let savepoint = transaction.savepoint()?;
            let mut diagnostics = SourceDiagnostics::load(&savepoint, key)?;
            match ingest(
                &savepoint,
                source,
                u64::try_from(offset).map_err(|_| GovernError("invalid source offset"))?,
                &fingerprint,
                &mut diagnostics,
            ) {
                Ok((offset, fingerprint, added)) => {
                    savepoint.execute(
                        "INSERT INTO source VALUES (?1,?2,?1,'ok',NULL,?3,?4)
                         ON CONFLICT(key) DO UPDATE SET kind=?2,state='ok',cause=NULL,position=?3,fingerprint=?4
                         WHERE kind!=?2 OR state!='ok' OR position!=?3 OR fingerprint!=?4",
                        params![key, source.kind.name(), i64::try_from(offset).map_err(|_| GovernError("source offset too large"))?, fingerprint],
                    )?;
                    diagnostics.save(&savepoint, key)?;
                    savepoint.commit()?;
                    ("ok", None, added)
                }
                Err(error) => ("unknown", Some(error), 0),
            }
        };
        if let Some(error) = cause {
            transaction.execute(
                "INSERT INTO source VALUES (?1,?2,?1,'unknown',?3,0,'')
                 ON CONFLICT(key) DO UPDATE SET state='unknown',cause=?3,
                     kind=CASE WHEN fingerprint='' THEN ?2 ELSE kind END
                 WHERE state!='unknown' OR cause!=?3 OR (fingerprint='' AND kind!=?2)",
                params![key, source.kind.name(), error],
            )?;
        }
        transaction.commit()?;
        report.added_calls += added;
        report.sources.push(SourceState {
            label: key.clone(),
            kind: source.kind.name().to_owned(),
            state: state.to_owned(),
            cause: cause.map(str::to_owned),
            diagnostics: SourceDiagnostics::default(),
        });
    }
    let declared: std::collections::HashSet<&str> =
        sources.source.iter().map(|s| s.label.as_str()).collect();
    let stored = {
        let mut statement = ledger
            .0
            .prepare("SELECT key FROM source WHERE state!='unknown' OR cause IS NOT ?1")?;
        statement
            .query_map([UNDECLARED], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for key in stored.iter().filter(|key| !declared.contains(key.as_str())) {
        ledger.0.execute(
            "UPDATE source SET state='unknown',cause=?2 WHERE key=?1",
            params![key, UNDECLARED],
        )?;
    }
    Ok(report)
}

const UNDECLARED: &str = "source no longer declared";

fn digest(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.len().to_le_bytes());
        hasher.update(part);
    }
    format!("{:x}", hasher.finalize())
}

fn fingerprint(file: &mut File, offset: u64, source: &Source) -> ReadResult<String> {
    let metadata = file.metadata().map_err(|_| "unreadable")?;
    let mut tail = [0; 256];
    let size = offset.min(tail.len() as u64);
    file.seek(SeekFrom::Start(offset - size))
        .map_err(|_| "unreadable")?;
    file.read_exact(&mut tail[..size as usize])
        .map_err(|_| "source truncated")?;
    // The first record (a header line such as Kimi wire metadata) is hashed as
    // well, so an in-place edit before the tail is detected. fingerprint() runs
    // before and after ingest, so each append-only file (every file of a
    // directory source) reads its first line twice per pass, bounded by
    // MAX_LINE.
    file.seek(SeekFrom::Start(0)).map_err(|_| "unreadable")?;
    let mut first = Vec::new();
    BufReader::new((&mut *file).take(offset.min(MAX_LINE)))
        .read_until(b'\n', &mut first)
        .map_err(|_| "unreadable")?;
    Ok(digest(&[
        &metadata.dev().to_le_bytes(),
        &metadata.ino().to_le_bytes(),
        source.kind.name().as_bytes(),
        &offset.to_le_bytes(),
        &first,
        &tail[..size as usize],
    ]))
}

fn ingest(
    db: &rusqlite::Connection,
    source: &Source,
    mut offset: u64,
    previous: &str,
    diagnostics: &mut SourceDiagnostics,
) -> ReadResult<(u64, String, usize)> {
    if matches!(source.kind, Kind::ClaudeProjects | Kind::KimiSessions) {
        return directory::ingest(db, source, previous, diagnostics);
    }
    if matches!(source.kind, Kind::CodexThreads | Kind::GatewayHistory) {
        return sqlite::ingest(db, source, offset, previous, diagnostics);
    }
    let mut file = open(&source.path).map_err(|_| "unreadable")?;
    if !source.kind.append_only() {
        let mut bytes = Vec::new();
        file.take(MAX_LINE + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "unreadable")?;
        if bytes.len() as u64 > MAX_LINE {
            return Err("snapshot too large");
        }
        let fingerprint = digest(&[
            source.kind.name().as_bytes(),
            source.account.as_bytes(),
            source.repo.as_bytes(),
            source.budget_key.as_deref().unwrap_or_default().as_bytes(),
            &bytes,
        ]);
        if fingerprint == previous {
            return Ok((bytes.len() as u64, fingerprint, 0));
        }
        let added = parse::snapshot(db, source, &bytes)?;
        return Ok((bytes.len() as u64, fingerprint, added));
    }
    if offset != 0 && fingerprint(&mut file, offset, source)? != previous {
        return Err("source replaced or modified before cursor");
    }
    let end = file.metadata().map_err(|_| "unreadable")?.len();
    let mut added = 0;
    let mut bytes = Vec::new();
    let length = end.checked_sub(offset).ok_or("source truncated")?;
    if end == 0 && matches!(source.kind, Kind::KimiWire) {
        return Err("missing wire metadata");
    }
    // Read from the cursor explicitly: fingerprint() moves the file position.
    file.seek(SeekFrom::Start(offset))
        .map_err(|_| "unreadable")?;
    let mut reader = BufReader::new((&mut file).take(length));
    while offset < end {
        bytes.clear();
        let count = (&mut reader)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut bytes)
            .map_err(|_| "unreadable")? as u64;
        if count > MAX_LINE {
            return Err("record too large");
        }
        if bytes.last() != Some(&b'\n') {
            return Err("incomplete record");
        }
        added += parse::line(db, source, offset, &bytes, diagnostics)?;
        offset += count;
    }
    Ok((offset, fingerprint(&mut file, offset, source)?, added))
}
