use serde::Deserialize;
use std::{collections::BTreeMap, sync::LazyLock};

const DEFINITIONS: &str = include_str!("../../../vendor/agent-hosts/hosts.json");

#[derive(Deserialize)]
pub struct HostTable {
    pub hosts: BTreeMap<String, Host>,
    pub skills: BTreeMap<String, SkillHost>,
}

pub static TABLE: LazyLock<HostTable> =
    LazyLock::new(|| serde_json::from_str(DEFINITIONS).expect("tagged host definitions are valid"));

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    User,
    Project,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverrideRule {
    TrimPresence,
    EmptyMeansSet,
    ExpandTilde,
    AbsoluteOnly,
}

#[derive(Deserialize)]
pub struct HomeOverride {
    pub key: String,
    pub rule: OverrideRule,
    pub directory: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostFile {
    pub scope: Scope,
    pub path: String,
    #[serde(rename = "override")]
    pub home_override: Option<HomeOverride>,
    pub default_sibling_root: Option<String>,
    #[serde(default)]
    pub route_variables: Vec<String>,
    #[serde(default)]
    pub merged_files: Vec<String>,
    pub personal_source: Option<PersonalSource>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonalSource {
    pub profile: String,
    pub orca_home_variable: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Format {
    Json {
        key: String,
        #[serde(default)]
        aliases: Vec<String>,
    },
    Toml {
        table: Vec<String>,
    },
}

#[derive(Deserialize)]
pub struct Host {
    pub id: String,
    pub files: Vec<HostFile>,
    pub format: Format,
    pub entry: BTreeMap<String, String>,
    pub verified: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillHost {
    pub path: String,
    #[serde(rename = "override")]
    pub home_override: Option<HomeOverride>,
    pub project: Option<String>,
    pub preferred_override: Option<HomeOverride>,
    pub managed_profile: Option<String>,
    pub verified: Vec<String>,
}
