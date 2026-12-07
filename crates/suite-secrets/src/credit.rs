use crate::{Id, Kind, Result, Secrets, read_private, trim_value};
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
            return Err("invalid credit account label".into());
        }
        Ok(())
    }
}

pub struct SetMetadata {
    pub description: Option<String>,
    pub expires: Option<String>,
    pub credit: Option<Credit>,
}

impl Secrets {
    /// Decide from metadata, then read bytes under the same generation lock.
    pub fn overflow_value(
        &self,
        id: &Id,
        eligible: impl FnOnce(&Credit) -> Result<bool>,
    ) -> Result<(&'static str, Vec<u8>)> {
        let _lock = self.read_lock()?;
        let index = self.read_index("index.toml")?;
        let entry = index
            .get(id.as_str())
            .ok_or("overflow credit is not registered")?;
        let credit = entry.credit.as_ref().ok_or("not an API credit")?;
        if entry.expired() || credit.monthly_cap_usd <= 0.0 || !eligible(credit)? {
            return Err("overflow not authorized for this launch".into());
        }
        let bytes = read_private(&self.path_locked(id)?)?;
        let value = trim_value(&bytes);
        if value.is_empty() || value.contains(&0) {
            return Err("invalid overflow credential".into());
        }
        Ok((credit.provider.variable(), value.to_vec()))
    }
}
