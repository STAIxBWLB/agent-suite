use crate::{GovernError, sources::label};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum ToolKind {
    Claude,
    Codex,
    Kimi,
    Qwen,
    Pi,
}

impl ToolKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Kimi => "kimi",
            Self::Qwen => "qwen",
            Self::Pi => "pi",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Off,
    #[default]
    Shadow,
    Enforce,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub(crate) account_mode: Mode,
    pub(crate) overflow_mode: Mode,
    pub(crate) model_mode: Mode,
    pub(crate) context_mode: Mode,
    pub(crate) subagent_mode: Mode,
    pub(crate) profile_mode: Mode,
    pub(crate) output_mode: Mode,
    pub(crate) notice_mode: Mode,
    pub(crate) idle_mode: Mode,
    pub(crate) notice_tokens: Option<u64>,
    pub(crate) notice_calls: Option<u64>,
    pub(crate) idle_secs: Option<u64>,
    pub(crate) adec: bool,
    pub(crate) disabled: bool,
    #[serde(rename = "account")]
    pub(crate) accounts: Vec<Account>,
    #[serde(rename = "repo")]
    repos: Vec<Repo>,
    pub(crate) tool: BTreeMap<ToolKind, Defaults>,
    pub(crate) mcp: BTreeMap<String, toml::Table>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Account {
    pub label: String,
    pub tool: ToolKind,
    pub home: PathBuf,
    #[serde(default)]
    pub allow: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Repo {
    id: String,
    paths: Vec<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Defaults {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub compact_tokens: Option<u64>,
    pub subagent_model: Option<String>,
    pub mcp_profile: Option<String>,
    pub skill_profile: Option<String>,
}

impl Policy {
    pub fn load(home: &Path) -> Result<Self, GovernError> {
        match fs::read_to_string(home.join("govern/policy.toml")) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Self::parse(include_str!("../default-policy.toml"))
            }
            Err(_) => Err(GovernError("cannot read govern policy")),
        }
    }

    pub fn check_state_path(&self, path: &Path) -> Result<(), GovernError> {
        // The destination may not exist yet. Resolve the nearest existing
        // parent so a symlinked ancestor does not hide an account home.
        let resolved = path.ancestors().find_map(|parent| {
            parent
                .canonicalize()
                .ok()
                .map(|real| real.join(path.strip_prefix(parent).expect("ancestor prefix")))
        });
        if self.accounts.iter().any(|account| {
            path.starts_with(&account.home)
                || resolved.as_ref().is_some_and(|path| {
                    account
                        .home
                        .canonicalize()
                        .is_ok_and(|home| path.starts_with(home))
                })
        }) {
            return Err(GovernError(
                "govern state cannot be written inside an account home",
            ));
        }
        Ok(())
    }

    pub fn disabled(&self) -> bool {
        self.disabled
    }

    pub fn parse(text: &str) -> Result<Self, GovernError> {
        let policy: Self =
            toml::from_str(text).map_err(|_| GovernError("invalid govern policy"))?;
        for (index, account) in policy.accounts.iter().enumerate() {
            if !label(&account.label)
                || !account.home.is_absolute()
                || !(account.allow == ["*"] || account.allow.iter().all(|id| label(id)))
                || policy.accounts[..index]
                    .iter()
                    .any(|other| other.tool == account.tool && other.label == account.label)
            {
                return Err(GovernError("invalid govern account declaration"));
            }
        }
        for (index, repo) in policy.repos.iter().enumerate() {
            if !label(&repo.id)
                || repo.paths.iter().any(|path| !path.is_absolute())
                || policy.repos[..index]
                    .iter()
                    .any(|other| other.id == repo.id)
            {
                return Err(GovernError("invalid govern repository declaration"));
            }
        }
        if [policy.notice_tokens, policy.notice_calls, policy.idle_secs].contains(&Some(0)) {
            return Err(GovernError("invalid govern notice threshold"));
        }
        if policy.mcp.keys().any(|name| !setting(name)) {
            return Err(GovernError("invalid govern MCP profile label"));
        }
        for defaults in policy.tool.values() {
            if defaults.compact_tokens == Some(0)
                || [
                    &defaults.model,
                    &defaults.effort,
                    &defaults.subagent_model,
                    &defaults.mcp_profile,
                    &defaults.skill_profile,
                ]
                .into_iter()
                .flatten()
                .any(|value| !setting(value))
            {
                return Err(GovernError("invalid govern tool setting"));
            }
        }
        Ok(policy)
    }

    pub(crate) fn repo(&self, cwd: &Path) -> Result<Option<&str>, GovernError> {
        let cwd = cwd
            .canonicalize()
            .map_err(|_| GovernError("cannot resolve launch directory"))?;
        let mut best = None;
        let mut ambiguous = false;
        for repo in &self.repos {
            for root in &repo.paths {
                let Ok(root) = root.canonicalize() else {
                    continue;
                };
                let depth = root.components().count();
                if !cwd.starts_with(&root) {
                    continue;
                }
                match best {
                    Some((size, _)) if size > depth => continue,
                    Some((size, id)) if size == depth => ambiguous |= id != repo.id,
                    _ => {
                        best = Some((depth, repo.id.as_str()));
                        ambiguous = false;
                    }
                }
            }
        }
        if ambiguous {
            return Err(GovernError("ambiguous govern repository declaration"));
        }
        Ok(best.map(|(_, id)| id))
    }
}

fn setting(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}
