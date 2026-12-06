use crate::{
    GovernError, Ledger, epoch_ms,
    policy::{Account, Mode, Policy, ToolKind},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{path::Path, time::SystemTime};

#[derive(Debug, Serialize)]
pub struct LaunchPlan {
    pub tool: ToolKind,
    pub repo: Option<String>,
    pub account: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub compact_tokens: Option<u64>,
    pub subagent_model: Option<String>,
    pub mcp_profile: Option<String>,
    pub skill_profile: Option<String>,
    pub reason: String,
}

pub fn plan(
    kind: ToolKind,
    cwd: &Path,
    policy: &Policy,
    ledger: &Ledger,
) -> Result<LaunchPlan, GovernError> {
    plan_with_route(kind, cwd, policy, ledger, |_| None)
}

pub fn plan_with_route(
    kind: ToolKind,
    cwd: &Path,
    policy: &Policy,
    ledger: &Ledger,
    route: impl FnOnce(&Value) -> Option<Value>,
) -> Result<LaunchPlan, GovernError> {
    let repo = policy.repo(cwd)?;
    let now = epoch_ms(SystemTime::now());
    let settings = policy.tool.get(&kind);
    let mut missing = Vec::new();
    let mut eligible = Vec::new();
    if let Some(repo) = repo.filter(|_| policy.account_mode != Mode::Off && !policy.disabled()) {
        let mut quota = ledger.0.prepare(
            "SELECT used, CAST(at - (reset - duration) AS REAL) / duration AS elapsed, reset
             FROM quota JOIN source USING(key)
             WHERE state='ok' AND tool=?1 AND account=?2
               AND reset>?3 AND at<=?3 AND at>reset-duration
             ORDER BY used / elapsed DESC, window, key LIMIT 1",
        )?;
        use rusqlite::OptionalExtension;

        for account in &policy.accounts {
            if account.tool != kind
                || !(account.allow == ["*"] || account.allow.iter().any(|id| id == repo))
            {
                continue;
            }
            let measurement = quota
                .query_row((kind.id(), &account.label, now), |row| {
                    Ok((
                        row.get::<_, f64>(0)?,
                        row.get::<_, f64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .optional()?;
            let Some((used, elapsed, reset)) = measurement.filter(|(used, elapsed, _)| {
                (0.0..=1.0).contains(used)
                    && *elapsed > 0.0
                    && *elapsed <= 1.0
                    && account.home.is_dir()
            }) else {
                missing.push(account.label.as_str());
                continue;
            };
            eligible.push((used / elapsed, account.label.as_str(), used, elapsed, reset));
        }
    }
    eligible.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)));
    let best = eligible.first().map(|(_, label, ..)| *label);
    let routed = policy.adec.then_some(()).and_then(|()| {
        let settings = settings?;
        let repo = repo?;
        let alias = settings.model.as_ref()?;
        let effort = settings.effort.as_ref()?;
        if eligible.is_empty() {
            return None;
        }
        let candidates: Vec<_> = eligible
            .iter()
            .map(|(_, label, ..)| {
                json!({"account":label,"tool":kind,"alias":alias,"effort":effort,
                "contextPolicy":"default","onPrem":false,"allow":[repo]})
            })
            .collect();
        let accounts: Option<Vec<_>> = eligible
            .iter()
            .map(|(_, label, used, elapsed, reset)| {
                Some(json!({"label":label,"tool":kind,"usedFraction":used,
                "elapsedFraction":elapsed,"resetAt":timestamp(*reset)?}))
            })
            .collect();
        let request = json!({"tool":kind,"repoId":repo,
            "policy":{"policyId":"suite-govern","candidates":candidates},
            "ledger":{"at":timestamp(now)?,"accounts":accounts?}});
        let response = route(&request)?;
        if response["tool"] != kind.id() || response["repoId"] != repo {
            return None;
        }
        if response["abstain"] == true && response.get("account").is_some_and(Value::is_null) {
            return Some(None);
        }
        if response["abstain"] != false {
            return None;
        }
        let proposed = response["account"].as_str()?;
        eligible
            .iter()
            .find(|(_, label, ..)| *label == proposed)
            .map(|(_, label, ..)| Some(*label))
    });
    let selected = routed.unwrap_or(best);
    let mut reason = match (policy.account_mode, repo, routed, selected) {
        (Mode::Off, _, _, _) => "account lever off".to_owned(),
        (_, None, _, _) => "no declared repository".to_owned(),
        (_, _, Some(Some(label)), _) => format!("adec placement: {label}"),
        (_, _, Some(None), _) => "adec placement abstained".to_owned(),
        (_, _, _, Some(label)) => format!("lowest quota pace: {label}"),
        _ => "no eligible account".to_owned(),
    };
    if !missing.is_empty() {
        reason.push_str(&format!("; missing home or pace: {}", missing.join(", ")));
    }
    Ok(LaunchPlan {
        tool: kind,
        repo: repo.map(str::to_owned),
        account: selected.map(str::to_owned),
        model: settings
            .filter(|_| policy.model_mode != Mode::Off)
            .and_then(|s| s.model.clone()),
        effort: settings
            .filter(|_| policy.model_mode != Mode::Off)
            .and_then(|s| s.effort.clone()),
        compact_tokens: settings
            .filter(|_| policy.context_mode != Mode::Off)
            .and_then(|s| s.compact_tokens),
        subagent_model: settings
            .filter(|_| policy.subagent_mode != Mode::Off)
            .and_then(|s| s.subagent_model.clone()),
        mcp_profile: settings
            .filter(|_| policy.profile_mode != Mode::Off)
            .and_then(|s| s.mcp_profile.clone()),
        skill_profile: settings
            .filter(|_| policy.profile_mode != Mode::Off)
            .and_then(|s| s.skill_profile.clone()),
        reason,
    })
}

impl LaunchPlan {
    pub(crate) fn account<'a>(&self, policy: &'a Policy) -> Option<&'a Account> {
        let label = self.account.as_ref()?;
        policy
            .accounts
            .iter()
            .find(|account| account.tool == self.tool && &account.label == label)
    }
}

fn timestamp(ms: i64) -> Option<String> {
    let date = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).ok()?;
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second(),
        ms.rem_euclid(1000)
    ))
}
