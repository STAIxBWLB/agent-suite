use crate::{
    GovernError, Ledger, epoch_ms,
    sources::{SourceDiagnostics, SourceState},
};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::{collections::BTreeMap, fmt::Write, time::SystemTime};

#[derive(Serialize)]
struct Quota {
    tool: String,
    account: String,
    source: String,
    window: String,
    used: f64,
    reset_ms: Option<i64>,
    pace: Option<f64>,
    exhaustion_ms: Option<i64>,
}

#[derive(Serialize)]
struct Credit {
    account: String,
    balance: f64,
    cap: Option<f64>,
    expires_ms: i64,
}

#[derive(Serialize)]
struct Health {
    alias: String,
    reachable: bool,
    answers: Option<bool>,
}

#[derive(Serialize)]
pub struct Status {
    pub sources: Vec<SourceState>,
    quota: Vec<Quota>,
    credits: Vec<Credit>,
    health: Vec<Health>,
}

fn query<T>(
    db: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    db.prepare(sql)?.query_map(params, map)?.collect()
}

fn sources(db: &Connection) -> rusqlite::Result<Vec<SourceState>> {
    query(
        db,
        "SELECT label,kind,state,cause FROM source ORDER BY kind,label",
        [],
        |r| {
            Ok(SourceState {
                label: r.get(0)?,
                kind: r.get(1)?,
                state: r.get(2)?,
                cause: r.get(3)?,
                diagnostics: SourceDiagnostics::default(),
            })
        },
    )
}

pub fn status(ledger: &Ledger, now: SystemTime) -> Result<Status, GovernError> {
    let now = epoch_ms(now);
    let db = &ledger.0;
    let quota = query(
        db,
        "SELECT tool,account,key,window,used,NULLIF(reset,0),duration,at FROM quota
         JOIN source USING(key) WHERE state='ok' AND (reset=0 OR reset>?1) ORDER BY tool,account,window,key",
        [now],
        |r| {
            let used: f64 = r.get(4)?;
            let reset: Option<i64> = r.get(5)?;
            let duration: i64 = r.get(6)?;
            let observed: i64 = r.get(7)?;
            let pace = reset.and_then(|reset| {
                let elapsed = observed - (reset - duration);
                (elapsed > 0 && observed <= now && observed <= reset)
                    .then(|| used * duration as f64 / elapsed as f64)
            });
            let exhaustion = reset.zip(pace.filter(|pace| *pace >= 1.0))
                .map(|(reset, pace)| reset - duration + (duration as f64 / pace) as i64);
            Ok(Quota {
                tool: r.get(0)?,
                account: r.get(1)?,
                source: r.get(2)?,
                window: r.get(3)?,
                used,
                reset_ms: reset,
                pace,
                exhaustion_ms: exhaustion,
            })
        },
    )?;
    let credits = query(
        db,
        "SELECT account,balance,cap,expires FROM credit JOIN source USING(key)
         WHERE state='ok' AND expires>?1 ORDER BY account,expires",
        [now],
        |r| {
            Ok(Credit {
                account: r.get(0)?,
                balance: r.get(1)?,
                cap: r.get(2)?,
                expires_ms: r.get(3)?,
            })
        },
    )?;
    let health = query(
        db,
        "SELECT alias,reachable,answers FROM health JOIN source USING(key)
        WHERE state='ok' ORDER BY alias",
        [],
        |r| {
            Ok(Health {
                alias: r.get(0)?,
                reachable: r.get(1)?,
                answers: r.get(2)?,
            })
        },
    )?;
    let mut sources = sources(db)?;
    for source in &mut sources {
        source.diagnostics = SourceDiagnostics::load(db, &source.label)?;
        if source.state != "ok" {
            source.diagnostics.missing_rollouts = None;
        }
    }
    Ok(Status {
        sources,
        quota,
        credits,
        health,
    })
}

impl Status {
    pub fn markdown(&self) -> String {
        let mut output = source_table(&self.sources);
        output.push_str("\n| Tool | Account | Source | Window | Used | Pace | Reset (epoch ms) | Exhaustion (epoch ms) |\n| --- | --- | --- | --- | ---: | ---: | ---: | ---: |\n");
        for q in &self.quota {
            let _ = writeln!(
                output,
                "| {} | {} | {} | {} | {:.1}% | {} | {} | {} |",
                q.tool,
                q.account,
                q.source,
                q.window,
                q.used * 100.0,
                display(q.pace),
                display(q.reset_ms),
                display(q.exhaustion_ms)
            );
        }
        output.push_str("\n| Account | Credit balance | Cap | Expiry (epoch ms) |\n| --- | ---: | ---: | ---: |\n");
        for credit in &self.credits {
            let _ = writeln!(
                output,
                "| {} | {} | {} | {} |",
                credit.account,
                credit.balance,
                display(credit.cap),
                credit.expires_ms
            );
        }
        output.push_str("\n| Alias | Gateway reachable | Alias answers |\n| --- | --- | --- |\n");
        for health in &self.health {
            let _ = writeln!(
                output,
                "| {} | {} | {} |",
                health.alias,
                health.reachable,
                display(health.answers)
            );
        }
        output
    }
}

fn display<T: ToString>(value: Option<T>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn source_table(sources: &[SourceState]) -> String {
    let mut output =
        String::from("| Source | Kind | Status | Cause |\n| --- | --- | --- | --- |\n");
    if sources.is_empty() {
        output.push_str("| — | — | unknown | no sources configured or collected |\n");
    }
    for s in sources {
        let _ = writeln!(
            output,
            "| {} | {} | {} | {} |",
            s.label,
            s.kind,
            s.state,
            s.cause.as_deref().unwrap_or("")
        );
    }
    for source in sources {
        let diagnostics = &source.diagnostics;
        if !diagnostics.ignored_types.is_empty() {
            let ignored = diagnostics
                .ignored_types
                .iter()
                .map(|(name, count)| format!("`{name}` ({count})"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(output, "\n{} ignored record types: {ignored}", source.label);
        }
        if let Some(count) = diagnostics.missing_rollouts {
            let _ = writeln!(output, "\n{} Missing rollouts: {count}", source.label);
        }
    }
    output
}

#[derive(Default, Serialize)]
struct Totals {
    calls: i64,
    input: i64,
    cache_read: i64,
    cache_write: i64,
    output: i64,
    priced_calls: i64,
    observed_cost: f64,
}

#[derive(Serialize)]
struct Usage {
    tool: String,
    account: String,
    repo: String,
    bucket: String,
    after_200: bool,
    /// False when the calls come from a source whose current state is not `ok`
    /// (unknown, undeclared or failing): stored history, not fresh collection.
    source_ok: bool,
    totals: Totals,
}

#[derive(Serialize)]
pub struct Report {
    since_ms: Option<i64>,
    sources: Vec<SourceState>,
    usage: Vec<Usage>,
    tools: BTreeMap<String, Totals>,
    headline: Headline,
}

#[derive(Default, Serialize)]
struct Headline {
    claude_context_above_200k_call_share: Option<f64>,
    claude_context_above_200k_cost_share: Option<f64>,
    claude_after_200_cost_share: Option<f64>,
    codex_context_above_400k_input_share: Option<f64>,
}

fn fraction(numerator: f64, denominator: f64) -> Option<f64> {
    (denominator > 0.0).then(|| numerator / denominator)
}

fn headlines(usage: &[Usage], tools: &BTreeMap<String, Totals>) -> Headline {
    let mut summary = Headline::default();
    if let Some(total) = tools.get("claude") {
        let large = usage
            .iter()
            .filter(|u| u.tool == "claude" && u.bucket.starts_with('>'));
        summary.claude_context_above_200k_call_share = fraction(
            large.clone().map(|u| u.totals.calls as f64).sum(),
            total.calls as f64,
        );
        if total.priced_calls == total.calls {
            summary.claude_context_above_200k_cost_share = fraction(
                large.map(|u| u.totals.observed_cost).sum(),
                total.observed_cost,
            );
            summary.claude_after_200_cost_share = fraction(
                usage
                    .iter()
                    .filter(|u| u.tool == "claude" && u.after_200)
                    .map(|u| u.totals.observed_cost)
                    .sum(),
                total.observed_cost,
            );
        }
    }
    if let Some(total) = tools.get("codex") {
        let large = usage
            .iter()
            .filter(|u| u.tool == "codex" && u.bucket == ">400K");
        let input = |totals: &Totals| (totals.input + totals.cache_read) as f64;
        summary.codex_context_above_400k_input_share =
            fraction(large.map(|u| input(&u.totals)).sum(), input(total));
    }
    summary
}

pub fn report(ledger: &Ledger, since: Option<SystemTime>) -> Result<Report, GovernError> {
    let since = since.map(epoch_ms);
    let db = &ledger.0;
    let usage = query(
        db,
        "WITH ranked AS (
          SELECT calls.*,row_number() OVER (
              PARTITION BY tool,account,session ORDER BY at,key,event
          ) AS depth,coalesce(source.state='ok',0) AS source_ok
          FROM calls LEFT JOIN source USING(key)
        )
        SELECT tool,account,repo,CASE WHEN context>400000 THEN '>400K'
               WHEN context>200000 THEN '>200K–400K' ELSE '0–200K' END AS bucket,
               depth>200 AS deep,source_ok,count(*),sum(input),sum(cache_read),sum(cache_write),sum(output),
               count(cost),coalesce(sum(cost),0)
        FROM ranked WHERE (?1 IS NULL OR at>=?1)
        GROUP BY tool,account,repo,bucket,deep,source_ok
        ORDER BY tool,account,repo,bucket,deep,source_ok DESC",
        params![since],
        |r| {
            Ok(Usage {
                tool: r.get(0)?,
                account: r.get(1)?,
                repo: r.get(2)?,
                bucket: r.get(3)?,
                after_200: r.get(4)?,
                source_ok: r.get(5)?,
                totals: Totals {
                    calls: r.get(6)?,
                    input: r.get(7)?,
                    cache_read: r.get(8)?,
                    cache_write: r.get(9)?,
                    output: r.get(10)?,
                    priced_calls: r.get(11)?,
                    observed_cost: r.get(12)?,
                },
            })
        },
    )?;
    let mut tools: BTreeMap<String, Totals> = BTreeMap::new();
    for row in &usage {
        let sum = tools.entry(row.tool.clone()).or_default();
        let t = &row.totals;
        sum.calls += t.calls;
        sum.input += t.input;
        sum.cache_read += t.cache_read;
        sum.cache_write += t.cache_write;
        sum.output += t.output;
        sum.priced_calls += t.priced_calls;
        sum.observed_cost += t.observed_cost;
    }
    let headline = headlines(&usage, &tools);
    Ok(Report {
        since_ms: since,
        sources: sources(db)?,
        usage,
        tools,
        headline,
    })
}

impl Report {
    pub fn markdown(&self) -> String {
        let mut output = source_table(&self.sources);
        let headline = &self.headline;
        output.push_str("\n| Metric | Share |\n| --- | ---: |\n");
        for (name, share) in [
            (
                "Claude calls above 200K context",
                headline.claude_context_above_200k_call_share,
            ),
            (
                "Claude cost above 200K context",
                headline.claude_context_above_200k_cost_share,
            ),
            (
                "Claude cost after session call 200",
                headline.claude_after_200_cost_share,
            ),
            (
                "Codex input above 400K context",
                headline.codex_context_above_400k_input_share,
            ),
        ] {
            let percent = share.map(|value| format!("{:.1}%", value * 100.0));
            let _ = writeln!(output, "| {name} | {} |", display(percent));
        }
        output.push_str(
            "\n| Tool | Calls | Priced calls | Observed cost |\n| --- | ---: | ---: | ---: |\n",
        );
        for (tool, t) in &self.tools {
            let _ = writeln!(
                output,
                "| {} | {} | {} | {:.6} |",
                tool, t.calls, t.priced_calls, t.observed_cost
            );
        }
        output.push_str("\n| Tool | Account | Repo | Context | After call 200 | Source ok | Calls | Input | Cache read | Cache write | Output | Priced calls | Cost |\n| --- | --- | --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
        for row in &self.usage {
            let t = &row.totals;
            let _ = writeln!(
                output,
                "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.6} |",
                row.tool,
                row.account,
                row.repo,
                row.bucket,
                row.after_200,
                row.source_ok,
                t.calls,
                t.input,
                t.cache_read,
                t.cache_write,
                t.output,
                t.priced_calls,
                t.observed_cost
            );
        }
        output
    }
}

pub fn parse_date(input: &str) -> Result<SystemTime, GovernError> {
    let date = if input.len() == 10 {
        format!("{input}T00:00:00Z")
    } else {
        input.to_owned()
    };
    let time = time::OffsetDateTime::parse(&date, &time::format_description::well_known::Rfc3339)
        .map_err(|_| GovernError("invalid --since date"))?;
    Ok(time.into())
}
