use super::{HookResult, active, log, policy, private_directory};
use crate::{Mode, epoch_ms};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::OpenOptions,
    io::{BufRead, BufReader, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;
const CONTEXT: &str = "Context is large. Consider /compact or starting a fresh session.";
const IDLE: &str = "After this idle period, a fresh session with a brief would be cheaper.";

#[derive(Deserialize)]
struct Prompt {
    hook_event_name: String,
    session_id: String,
    transcript_path: PathBuf,
}

#[derive(Default)]
struct Reading {
    boundary: String,
    tokens: u64,
    calls: u64,
    activity: i64,
}

pub(super) fn run(home: &Path, input: &[u8], now: SystemTime) -> HookResult<Vec<u8>> {
    let policy = policy(home)?;
    if !active(policy.notice_mode) && !active(policy.idle_mode) {
        return Ok(Vec::new());
    }
    let prompt: Prompt = serde_json::from_slice(input).map_err(drop)?;
    if prompt.hook_event_name != "UserPromptSubmit"
        || prompt.session_id.is_empty()
        || !prompt.transcript_path.is_absolute()
    {
        return Err(());
    }
    let reading = read_transcript(&prompt)?;
    let above = reading.tokens >= policy.notice_tokens.unwrap_or(200_000)
        || reading.calls >= policy.notice_calls.unwrap_or(300);
    let now_ms = epoch_ms(now);
    let idle_ms = policy.idle_secs.unwrap_or(3600).saturating_mul(1000);
    let key = format!("{:x}", Sha256::digest(prompt.session_id.as_bytes()));

    let directory = private_directory(home, "hooks")?
        .canonicalize()
        .map_err(drop)?;
    let database = directory.join("notices.db");
    let state = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&database)
        .map_err(drop)?;
    let meta = state.metadata().map_err(drop)?;
    if !meta.is_file() || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
        return Err(());
    }
    let mut db = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(drop)?;
    db.busy_timeout(Duration::from_millis(100)).map_err(drop)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(drop)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS notice (
            session TEXT PRIMARY KEY,
            boundary TEXT NOT NULL,
            above INTEGER NOT NULL,
            prompt INTEGER NOT NULL
         );",
    )
    .map_err(drop)?;
    let previous: Option<(String, bool, i64)> = tx
        .query_row(
            "SELECT boundary, above, prompt FROM notice WHERE session = ?1",
            [&key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(drop)?;
    let (was_above, previous_prompt) = previous
        .map(|(boundary, above, prompt)| (above && boundary == reading.boundary, prompt))
        .unwrap_or_default();
    let activity = reading.activity.max(previous_prompt);
    let idle = activity > 0 && now_ms.saturating_sub(activity).max(0) as u64 > idle_ms;
    tx.execute(
        "INSERT INTO notice VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(session) DO UPDATE SET boundary=excluded.boundary,
             above=excluded.above, prompt=MAX(notice.prompt, excluded.prompt)",
        params![key, reading.boundary, above, now_ms],
    )
    .map_err(drop)?;
    tx.commit().map_err(drop)?;

    let mut messages = Vec::new();
    for (triggered, mode, event, message) in [
        (
            above && !was_above,
            policy.notice_mode,
            "context_notice",
            CONTEXT,
        ),
        (above && idle, policy.idle_mode, "idle_notice", IDLE),
    ] {
        if triggered {
            match mode {
                Mode::Off => {}
                Mode::Shadow => log(
                    home,
                    json!({
                        "event": event, "tokens": reading.tokens, "calls": reading.calls,
                    }),
                    now,
                ),
                Mode::Enforce => messages.push(message),
            }
        }
    }
    if messages.is_empty() {
        Ok(Vec::new())
    } else {
        serde_json::to_vec(&json!({"systemMessage": messages.join("\n")})).map_err(drop)
    }
}

fn read_transcript(prompt: &Prompt) -> HookResult<Reading> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&prompt.transcript_path)
        .map_err(drop)?;
    let meta = file.metadata().map_err(drop)?;
    if !meta.is_file() || meta.len() > MAX_TRANSCRIPT_BYTES {
        return Err(());
    }
    let mut reading = Reading::default();
    let mut ids = HashSet::new();
    let mut reader = BufReader::new(file.take(meta.len()));
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line).map_err(drop)? != 0 {
        let parsed = serde_json::from_slice::<Value>(&line);
        let complete = line.ends_with(b"\n");
        line.clear();
        if !complete {
            break;
        }
        let Ok(row) = parsed else { continue };
        if row["sessionId"] != prompt.session_id || row["isSidechain"] == true {
            continue;
        }
        let message = &row["message"];
        let activity = row["type"] == "assistant"
            || (row["type"] == "user"
                && message["content"].as_array().is_some_and(|content| {
                    content.iter().any(|block| block["type"] == "tool_result")
                }));
        if activity
            && let Some(timestamp) = row["timestamp"].as_str()
            && let Ok(timestamp) = OffsetDateTime::parse(timestamp, &Rfc3339)
            && let Ok(ms) = i64::try_from(timestamp.unix_timestamp_nanos() / 1_000_000)
        {
            reading.activity = reading.activity.max(ms);
        }
        if row["type"] == "system" && row["subtype"] == "compact_boundary" {
            let boundary = row["uuid"].as_str().ok_or(())?;
            reading.boundary = format!("{:x}", Sha256::digest(boundary.as_bytes()));
            reading.tokens = 0;
            ids.clear();
        }
        if row["type"] != "assistant"
            || message["model"] == "<synthetic>"
            || message["stop_reason"].as_str().is_none_or(str::is_empty)
        {
            continue;
        }
        if let Some(id) = message["id"].as_str()
            && let Some(input) = message["usage"]["input_tokens"].as_u64()
        {
            ids.insert(id.to_owned());
            reading.tokens = [
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
                "output_tokens",
            ]
            .into_iter()
            .filter_map(|field| message["usage"][field].as_u64())
            .fold(input, u64::saturating_add);
        }
    }
    reading.calls = ids.len() as u64;
    Ok(reading)
}
