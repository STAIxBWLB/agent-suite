//! Admission for an explicitly requested API-credit launch.
use super::{Kind, Sources, collect};
use crate::{GovernError, Ledger, Mode, Policy, ToolKind, epoch_ms};
use rusqlite::params;
use std::{path::Path, time::SystemTime};

pub fn allows_overflow(
    home: &Path,
    tool: ToolKind,
    cwd: &Path,
    credit: &str,
    cap_usd: f64,
) -> Result<bool, GovernError> {
    let policy = Policy::load(home)?;
    if policy.disabled()
        || policy.overflow_mode != Mode::Enforce
        || !cap_usd.is_finite()
        || cap_usd <= 0.0
    {
        return Ok(false);
    }
    let Some(repo) = policy.repo(cwd)? else {
        return Ok(false);
    };
    let subscriptions: Vec<_> = policy
        .accounts
        .iter()
        .filter(|account| {
            account.tool == tool
                && (account.allow == ["*"] || account.allow.iter().any(|r| r == repo))
        })
        .collect();
    if subscriptions.is_empty() {
        return Ok(false);
    }

    let sources = Sources::load(home)?;
    policy.check_state_path(&home.join("govern/ledger.db"))?;
    collect(home, &sources)?;
    let mut ledger = Ledger::open_for_plan(home)?;
    let db = ledger.0.transaction()?;
    let now = epoch_ms(SystemTime::now());
    for subscription in subscriptions {
        // ahub-budget records the collector name as its tool. Bind that source
        // to both its configured account and the requested tool's budget key.
        let mut exhausted = false;
        for source in sources.source.iter().filter(|s| {
            s.account == subscription.label
                && match s.kind {
                    Kind::ClaudeQuota => tool == ToolKind::Claude,
                    Kind::AhubBudget => s.budget_key.as_deref() == Some(tool.id()),
                    _ => false,
                }
        }) {
            let full: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM quota JOIN source USING(key)
                 WHERE key=?1 AND account=?2 AND state='ok' AND at<=?3
                 AND reset>?3 AND at>=reset-duration AND used=1)",
                params![source.label, subscription.label, now],
                |r| r.get(0),
            )?;
            exhausted |= full;
        }
        if !exhausted {
            return Ok(false);
        }
    }

    // A healthy declared spend feed distinguishes zero calls from a missing feed.
    let mut metered = false;
    for source in sources.source.iter().filter(|s| {
        s.account == credit
            && matches!(
                s.kind,
                Kind::ClaudeTranscript
                    | Kind::ClaudeProjects
                    | Kind::CodexThreads
                    | Kind::CodexRollout
                    | Kind::KimiWire
                    | Kind::KimiSessions
                    | Kind::GatewayHistory
            )
    }) {
        let ok: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM source WHERE key=?1 AND state='ok')",
            [&source.label],
            |r| r.get(0),
        )?;
        if !ok {
            return Ok(false);
        }
        metered = true;
    }
    if !metered {
        return Ok(false);
    }

    // Include historical calls from retired sources. An unpriced call makes
    // the month's total unknown. A missing or ambiguous grant cannot pay.
    Ok(db.query_row(
        "WITH spend AS (
             SELECT coalesce(sum(cost),0) AS usd, count(*)=count(cost) AS priced
             FROM calls WHERE account=?1 AND at>=unixepoch(?2/1000,'unixepoch','start of month')*1000
             AND at<unixepoch(?2/1000,'unixepoch','start of month','+1 month')*1000
         ), grant_state AS (
             SELECT count(*) AS grants, min(balance) AS balance, min(cap) AS cap
             FROM credit JOIN source USING(key) WHERE account=?1 AND state='ok' AND expires>?2
         )
         SELECT coalesce(grants=1 AND balance>0 AND priced AND usd<?3 AND (cap IS NULL OR usd<cap),0)
         FROM spend, grant_state",
        params![credit, now, cap_usd], |r| r.get(0))?)
}
