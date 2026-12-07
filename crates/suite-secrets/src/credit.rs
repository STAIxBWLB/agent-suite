use crate::{
    Change, Entry, Id, Index, Kind, Result, Secrets, now, read_private, trim_value, validate_date,
    validate_value,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Anthropic,
    Openai,
}

impl Provider {
    pub fn variable(self) -> &'static str {
        match self {
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Openai => "OPENAI_API_KEY",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Credit {
    pub provider: Provider,
    /// Ledger account dedicated to this grant.
    pub account: String,
    #[serde(default)]
    pub monthly_cap_usd: f64,
}

impl Credit {
    pub(crate) fn validate(&self, kind: Kind) -> Result<()> {
        if kind != Kind::Value || !self.monthly_cap_usd.is_finite() || self.monthly_cap_usd < 0.0 {
            return Err(
                "a credit needs a value secret and a finite non-negative monthly cap".into(),
            );
        }
        let account = self.account.as_bytes();
        if account.len() > 48
            || !account.first().is_some_and(u8::is_ascii_lowercase)
            || self.account.starts_with("org-")
            || !account
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        {
            return Err("invalid credit account label: use at most 48 lowercase letters, digits or hyphens, start with a letter and avoid the org- prefix".into());
        }
        Ok(())
    }
}

pub struct SetMetadata {
    pub description: Option<String>,
    pub expires: Option<String>,
    pub credit: Option<Credit>,
}

pub(super) fn validate_index(index: &Index) -> Result<()> {
    for entry in index.values() {
        if let Some(credit) = &entry.credit {
            credit.validate(entry.kind)?;
        }
    }
    Ok(())
}

impl Secrets {
    pub fn set_with_metadata(
        &self,
        id: &Id,
        kind: Kind,
        value: Vec<u8>,
        metadata: SetMetadata,
        apply: bool,
    ) -> Result<Change> {
        let SetMetadata {
            description,
            expires,
            credit,
        } = metadata;
        if let Some(credit) = &credit {
            credit.validate(kind)?;
        }
        validate_value(kind, &value).map_err(|error| format!("secret {id}: {error}"))?;
        if let Some(date) = &expires {
            validate_date(date)?;
        }
        let _lock = self.operation_lock(apply)?;
        let mut index = self.read_index("index.toml")?;
        self.preflight()?;
        self.check_writable(&[id])?;
        let previous = index.get(id.as_str()).cloned();
        let present = self.exists(id)?;
        let change = Change {
            action: if present { "replace" } else { "add" },
            id: id.to_string(),
            size: value.len() as u64,
            applied: apply,
        };
        if !apply {
            return Ok(change);
        }
        let now = now();
        index.insert(
            id.to_string(),
            Entry {
                credit,
                kind,
                // A new value keeps the description unless replaced; its expiry is unknown.
                description: description.or_else(|| {
                    previous
                        .as_ref()
                        .and_then(|entry| entry.description.clone())
                }),
                created: previous
                    .as_ref()
                    .map_or_else(|| now.clone(), |entry| entry.created.clone()),
                updated: now,
                expires,
            },
        );
        let retiring = if present {
            vec![(id, previous)]
        } else {
            Vec::new()
        };
        self.commit(
            "set",
            &index,
            &retiring,
            &[(id, &value)],
            &[],
            &[(id, change.size)],
        )?;
        Ok(change)
    }

    /// Decide from metadata, then read bytes under the same generation lock.
    pub fn overflow_value(
        &self,
        id: &Id,
        eligible: impl FnOnce(&Credit) -> Result<()>,
    ) -> Result<(&'static str, Vec<u8>)> {
        let _lock = self.read_lock()?;
        let index = self.read_index("index.toml")?;
        let entry = index
            .get(id.as_str())
            .ok_or("overflow credit is not registered: inspect asuite secrets list")?;
        let credit = entry
            .credit
            .as_ref()
            .ok_or("not an API credit: rerun secrets set with --provider and --credit-account")?;
        if entry.expired() {
            return Err("credential expired: renew it and rerun secrets set with --expires".into());
        }
        if credit.monthly_cap_usd == 0.0 {
            return Err(
                "no positive monthly cap: rerun secrets set with --monthly-cap-usd in USD".into(),
            );
        }
        eligible(credit)?;
        let bytes = read_private(&self.path_locked(id)?)?;
        let value = trim_value(&bytes);
        if value.is_empty() || value.contains(&0) {
            return Err(
                "invalid overflow credential: replace the key via secrets set on standard input"
                    .into(),
            );
        }
        Ok((credit.provider.variable(), value.to_vec()))
    }
}
