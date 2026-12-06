use super::{Kind, ReadResult, Source, digest, label};
use rusqlite::{Connection, params};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const SHAPE: &str = "unknown record shape";
const WRITE: &str = "ledger write failed";

fn integer(value: &Value) -> ReadResult<i64> {
    value
        .as_i64()
        .filter(|value| (0..=1_000_000_000_000_000).contains(value))
        .ok_or(SHAPE)
}

fn number(value: &Value) -> ReadResult<f64> {
    value
        .as_f64()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .ok_or(SHAPE)
}

fn text(value: &Value) -> ReadResult<&str> {
    value.as_str().filter(|text| !text.is_empty()).ok_or(SHAPE)
}

pub(super) fn date(value: &Value) -> ReadResult<i64> {
    let millis = OffsetDateTime::parse(text(value)?, &Rfc3339)
        .map_err(|_| SHAPE)?
        .unix_timestamp_nanos()
        / 1_000_000;
    i64::try_from(millis).map_err(|_| SHAPE)
}

pub(super) struct Call {
    pub at: i64,
    pub tokens: [i64; 4],
    pub cost: Option<f64>,
}

impl Call {
    fn price(&self, rates: [f64; 4]) -> f64 {
        self.tokens
            .iter()
            .zip(rates)
            .map(|(count, rate)| *count as f64 * rate / 1_000_000.0)
            .sum()
    }

    fn price_model(mut self, source: &Source, model: Option<&str>) -> Self {
        if self.cost.is_none()
            && let Some(rates) = model.and_then(|name| source.model_usd_per_million.get(name))
        {
            self.cost = Some(self.price(*rates));
        }
        self
    }

    pub(super) fn insert(
        self,
        db: &Connection,
        source: &Source,
        event: &str,
        session: &str,
    ) -> ReadResult<usize> {
        let [input, read, write, output] = self.tokens;
        let cost = self
            .cost
            .or_else(|| source.usd_per_million.map(|rates| self.price(rates)));
        let session = digest(&[session.as_bytes()]);
        let event = digest(&[session.as_bytes(), event.as_bytes()]);
        db.execute(
            "INSERT INTO calls VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
             ON CONFLICT(key,event) DO NOTHING",
            params![
                source.label,
                event,
                self.at,
                source.kind.tool(),
                source.account,
                source.repo,
                session,
                input,
                read,
                write,
                output,
                input + read + write,
                cost
            ],
        )
        .map_err(|_| WRITE)
    }
}

fn optional_count(value: &Value, field: &str) -> ReadResult<i64> {
    value
        .get(field)
        .map(integer)
        .transpose()
        .map(Option::unwrap_or_default)
}

pub(super) fn line(
    db: &Connection,
    source: &Source,
    offset: u64,
    bytes: &[u8],
) -> ReadResult<usize> {
    let row: Value = serde_json::from_slice(bytes).map_err(|_| "invalid JSON record")?;
    let kind = text(&row["type"])?;
    let call = match source.kind {
        Kind::ClaudeTranscript => {
            if kind != "assistant" {
                return if matches!(
                    kind,
                    "user"
                        | "system"
                        | "summary"
                        | "queue-operation"
                        | "file-history-snapshot"
                        | "progress"
                        | "attachment"
                        | "custom-title"
                        | "agent-name"
                        | "last-prompt"
                        | "pr-link"
                ) {
                    Ok(0)
                } else {
                    Err(SHAPE)
                };
            }
            let message = &row["message"];
            // The transcript can contain several streaming rows for one message.
            if message["model"] == "<synthetic>"
                || message["stop_reason"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
            {
                return Ok(0);
            }
            let usage = &message["usage"];
            let cost = row.get("costUSD").map(number).transpose()?;
            Call {
                at: date(&row["timestamp"])?,
                tokens: [
                    integer(&usage["input_tokens"])?,
                    optional_count(usage, "cache_read_input_tokens")?,
                    optional_count(usage, "cache_creation_input_tokens")?,
                    integer(&usage["output_tokens"])?,
                ],
                cost,
            }
            .price_model(source, message["model"].as_str())
            .insert(db, source, text(&message["id"])?, text(&row["sessionId"])?)?
        }
        Kind::CodexRollout => {
            if kind != "event_msg" {
                return if matches!(
                    kind,
                    "session_meta" | "response_item" | "turn_context" | "compacted"
                ) {
                    Ok(0)
                } else {
                    Err(SHAPE)
                };
            }
            let payload = &row["payload"];
            if text(&payload["type"])? != "token_count" || payload["info"].is_null() {
                return Ok(0);
            }
            let usage = &payload["info"]["last_token_usage"];
            let totals = &payload["info"]["total_token_usage"];
            let input = integer(&usage["input_tokens"])?;
            let read = integer(&usage["cached_input_tokens"])?;
            let event = format!(
                "{}:{}",
                integer(&totals["input_tokens"])?,
                integer(&totals["output_tokens"])?
            );
            Call {
                at: date(&row["timestamp"])?,
                tokens: [
                    input.checked_sub(read).filter(|v| *v >= 0).ok_or(SHAPE)?,
                    read,
                    0,
                    integer(&usage["output_tokens"])?,
                ],
                cost: None,
            }
            .insert(
                db,
                source,
                &event,
                source.session.as_deref().unwrap_or(&source.label),
            )?
        }
        Kind::KimiWire => {
            if offset == 0 {
                return if kind == "metadata" && row["protocol_version"] == "1.5" {
                    Ok(0)
                } else {
                    Err("unsupported wire protocol")
                };
            }
            if kind != "usage.record" {
                return Ok(0);
            }
            let usage = &row["usage"];
            let at = integer(&row["time"])?;
            if at == 0 || !matches!(row["usageScope"].as_str(), Some("turn" | "session")) {
                return Err(SHAPE);
            }
            let agent = text(&row["agentId"])?;
            let position = offset.to_le_bytes();
            let event = match &source.wire_stream {
                Some(stream) => digest(&[stream.as_bytes(), agent.as_bytes(), &position]),
                None => digest(&[agent.as_bytes(), &position]),
            };
            Call {
                at,
                tokens: [
                    integer(&usage["inputOther"])?,
                    integer(&usage["inputCacheRead"])?,
                    integer(&usage["inputCacheCreation"])?,
                    integer(&usage["output"])?,
                ],
                cost: None,
            }
            .insert(
                db,
                source,
                &event,
                source.session.as_deref().unwrap_or(&source.label),
            )?
        }
        _ => return Err(SHAPE),
    };
    Ok(call)
}

fn window(
    db: &Connection,
    source: &Source,
    id: &str,
    at: i64,
    reset: i64,
    duration: i64,
    used: f64,
) -> ReadResult<()> {
    if !(0.0..=1.0).contains(&used) || duration == 0 {
        return Err(SHAPE);
    }
    db.execute(
        "INSERT INTO quota VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            source.label,
            source.kind.tool(),
            source.account,
            id,
            at,
            reset,
            duration,
            used
        ],
    )
    .map_err(|_| WRITE)?;
    Ok(())
}

pub(super) fn snapshot(db: &Connection, source: &Source, bytes: &[u8]) -> ReadResult<usize> {
    let row: Value = serde_json::from_slice(bytes).map_err(|_| "invalid JSON snapshot")?;
    match source.kind {
        Kind::ClaudeQuota | Kind::AhubBudget => {
            db.execute("DELETE FROM quota WHERE key=?1", [&source.label])
                .map_err(|_| WRITE)?;
            match source.kind {
                Kind::ClaudeQuota => {
                    let at = integer(&row["at"])?;
                    let limits = row["rate_limits"].as_object().ok_or(SHAPE)?;
                    for (key, value) in limits {
                        let (id, hours) = match key.as_str() {
                            "five_hour" => ("5h", 5),
                            "seven_day" => ("week", 168),
                            _ => return Err(SHAPE),
                        };
                        window(
                            db,
                            source,
                            id,
                            at,
                            optional_count(value, "resets_at")?
                                .checked_mul(1000)
                                .ok_or(SHAPE)?,
                            hours * 3_600_000,
                            number(&value["used_percentage"])? / 100.0,
                        )?;
                    }
                }
                Kind::AhubBudget => {
                    let key = source.budget_key.as_deref().ok_or("budget key required")?;
                    let windows = row["budget"][key]["windows"].as_array().ok_or(SHAPE)?;
                    for value in windows {
                        if value["stale"] == true || value["superseded"] == true {
                            continue;
                        }
                        let (id, minutes) = match text(&value["id"])? {
                            "5h" => ("5h", 300),
                            "week" => ("week", 10_080),
                            "tokens" => continue,
                            _ => return Err(SHAPE),
                        };
                        window(
                            db,
                            source,
                            id,
                            integer(&value["at"])?,
                            // Zero represents an unknown reset in the ledger.
                            value.get("resetsAt").map(integer).transpose()?.unwrap_or(0),
                            value
                                .get("windowMins")
                                .map(integer)
                                .transpose()?
                                .unwrap_or(minutes)
                                .checked_mul(60_000)
                                .ok_or(SHAPE)?,
                            number(&value["used"])?,
                        )?;
                    }
                }
                _ => unreachable!(),
            }
        }
        Kind::Credits => {
            db.execute("DELETE FROM credit WHERE key=?1", [&source.label])
                .map_err(|_| WRITE)?;
            for value in row.as_array().ok_or(SHAPE)? {
                db.execute(
                    "INSERT INTO credit VALUES (?1,?2,?3,?4,?5)",
                    params![
                        source.label,
                        source.account,
                        number(&value["balance"])?,
                        value.get("cap").map(number).transpose()?,
                        date(&value["expires"])?
                    ],
                )
                .map_err(|_| WRITE)?;
            }
        }
        Kind::Health => {
            db.execute("DELETE FROM health WHERE key=?1", [&source.label])
                .map_err(|_| WRITE)?;
            for value in row.as_array().ok_or(SHAPE)? {
                let alias = text(&value["alias"])?;
                if !label(alias) {
                    return Err(SHAPE);
                }
                db.execute(
                    "INSERT INTO health VALUES (?1,?2,?3,?4)",
                    params![
                        source.label,
                        alias,
                        value["reachable"].as_bool().ok_or(SHAPE)?,
                        value
                            .get("answers")
                            .map(|v| v.as_bool().ok_or(SHAPE))
                            .transpose()?
                    ],
                )
                .map_err(|_| WRITE)?;
            }
        }
        _ => return Err(SHAPE),
    }
    Ok(0)
}
