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
) -> Result<(), GovernError> {
    let policy = Policy::load(home)?;
    if policy.disabled() {
        return Err(GovernError(
            "governor disabled: set disabled = false in govern/policy.toml to resume",
        ));
    }
    if policy.overflow_mode != Mode::Enforce {
        return Err(GovernError(
            "overflow disabled: set overflow_mode = \"enforce\" in govern/policy.toml to enable paid launches",
        ));
    }
    if !cap_usd.is_finite() || cap_usd <= 0.0 {
        return Err(GovernError(
            "no positive monthly cap: rerun secrets set with --monthly-cap-usd in USD",
        ));
    }
    let Some(repo) = policy.repo(cwd)? else {
        return Err(GovernError(
            "undeclared repository: add its path to a repo entry in govern/policy.toml",
        ));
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
        return Err(GovernError(
            "no allowed subscription account: allow this repository for a tool account in govern/policy.toml",
        ));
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
        let mut measured = false;
        let mut exhausted = false;
        for source in sources.source.iter().filter(|s| {
            s.account == subscription.label
                && match s.kind {
                    Kind::ClaudeQuota => tool == ToolKind::Claude,
                    Kind::AhubBudget => s.budget_key.as_deref() == Some(tool.id()),
                    _ => false,
                }
        }) {
            let full: Option<bool> = db.query_row(
                "SELECT max(used >= 1) FROM quota JOIN source USING(key)
                 WHERE key=?1 AND account=?2 AND state='ok' AND at<=?3
                 AND reset>?3 AND at>=reset-duration",
                params![source.label, subscription.label, now],
                |r| r.get(0),
            )?;
            measured |= full.is_some();
            exhausted |= full == Some(true);
        }
        if !measured {
            return Err(GovernError(
                "no current quota measurement: refresh the subscription quota source",
            ));
        }
        if !exhausted {
            return Err(GovernError(
                "subscription quota is not exhausted: launch with the subscription",
            ));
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
            return Err(GovernError(
                "spend source unavailable: repair the declared feed in govern/sources.toml and retry",
            ));
        }
        metered = true;
    }
    if !metered {
        return Err(GovernError(
            "no spend source: declare a spend feed for the credit account in govern/sources.toml",
        ));
    }

    // Include historical calls from retired sources. An unpriced call makes
    // the month's total unknown. A missing or ambiguous grant cannot pay.
    let (grants, active, balance, priced, below_cap): (usize, usize, bool, bool, bool) = db.query_row(
        "WITH spend AS (
             SELECT coalesce(sum(cost),0) AS usd, count(*)=count(cost) AS priced
             FROM calls WHERE account=?1 AND at>=unixepoch(?2/1000,'unixepoch','start of month')*1000
             AND at<unixepoch(?2/1000,'unixepoch','start of month','+1 month')*1000
         ), grant_state AS (
             SELECT count(*) AS grants, count(*) FILTER (WHERE expires>?2) AS active,
                    min(balance) FILTER (WHERE expires>?2) AS balance, min(cap) FILTER (WHERE expires>?2) AS cap
             FROM credit JOIN source USING(key) WHERE account=?1 AND state='ok'
         )
         SELECT grants, active, coalesce(balance>0,0), priced, usd<?3 AND (cap IS NULL OR usd<cap)
         FROM spend, grant_state",
        params![credit, now, cap_usd], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    match (grants, active, balance, priced, below_cap) {
        (0, ..) => Err(GovernError(
            "no current grant data: refresh the credits feed for this account",
        )),
        (_, 0, ..) => Err(GovernError(
            "grant expired: register an unexpired grant and refresh the credits feed",
        )),
        (_, 2.., ..) => Err(GovernError(
            "ambiguous grant: use a dedicated ledger account for each active grant",
        )),
        (_, _, false, ..) => Err(GovernError(
            "grant balance is zero: use local execution or another funded grant",
        )),
        (_, _, _, false, _) => Err(GovernError(
            "unpriced calls this UTC month: supply complete priced spend history before retrying",
        )),
        (_, _, _, _, false) => Err(GovernError(
            "spend this UTC month reached the cap: use local execution or wait for the next UTC month",
        )),
        _ => Ok(()),
    }
}
