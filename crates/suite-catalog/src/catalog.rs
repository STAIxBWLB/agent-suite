use crate::{
    Result,
    manifest::{ConsolePlugin, Manifest, Mcp, Requirement},
};
use semver::Version;
use serde::Deserialize;
use std::{collections::BTreeSet, fs, io, path::Path};

pub const DEFAULT_CATALOG: &str = include_str!("../../../catalog/v1.toml");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    version: u32,
    pub registry: Option<String>,
    pub tools: Vec<Tool>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Npm,
    Release,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tool {
    pub id: String,
    pub kind: Kind,
    pub source: String,
    /// Minimum version for implicit installs and updates.
    pub pin: Option<Version>,
    /// Include this tool in install --all and default sync of MCP entries and skills.
    #[serde(default = "default_true")]
    pub include_in_all: bool,
    /// Register the MCP entry in a default sync. When false, only a sync that
    /// names the tool adds it; bulk installs, skills and console are unaffected.
    #[serde(default = "default_true")]
    pub mcp_in_all: bool,
    pub binaries: Vec<String>,
    pub mcp: Option<Mcp>,
    /// Server name written by a previous catalog and reachable only for undo.
    pub mcp_undo_server: Option<String>,
    pub console_plugin: Option<ConsolePlugin>,
    pub console_api: Option<u32>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub skill_hosts_skip: Vec<String>,
    /// Owner command template, with one <host> placeholder.
    pub skill_handover: Option<String>,
    #[serde(default)]
    pub idle_stop: bool,
    #[serde(default = "default_true")]
    pub shim: bool,
    pub instruction_block: Option<String>,
    #[serde(default)]
    pub requires: Vec<Requirement>,
    /// Release assets that replace some npm binaries with compiled executables.
    pub compiled: Option<Compiled>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compiled {
    /// GitHub owner/repo whose release v<version> carries the assets.
    pub source: String,
    pub binaries: Vec<String>,
}

impl Tool {
    /// The MCP server works on one workspace, set in `[tools.<id>]` of the
    /// Suite configuration or taken from the host's launch directory.
    pub fn uses_workspace(&self) -> bool {
        matches!(
            (self.id.as_str(), self.source.as_str()),
            ("achan", "STAIxBWLB/agent-channels") | ("ajob", "STAIxBWLB/agent-jobs")
        )
    }

    pub fn mcp_for<'a>(&'a self, manifest: Option<&'a Manifest>) -> Option<&'a Mcp> {
        // The binary-only releases achan 0.1.0 and ajob 0.1.0 to 0.3.0 can
        // still be selected or rolled back to.
        manifest
            .and_then(|m| m.mcp.as_ref())
            .or_else(|| self.mcp.as_ref().filter(|_| !self.uses_workspace()))
    }

    /// The console slot of `plugin`, which its manifest, the catalog or the
    /// tool itself names.
    pub fn console_slot<'a>(&'a self, plugin: Option<&'a ConsolePlugin>) -> &'a str {
        plugin
            .and_then(|plugin| plugin.tool.as_deref())
            .or_else(|| self.console_plugin.as_ref()?.tool.as_deref())
            .unwrap_or(&self.id)
    }

    /// Earlier achan panels declare the same API but only read ACHAN_WORKSPACE.
    pub fn needs_achan_console_update(&self, version: &Version) -> bool {
        self.id == "achan"
            && self.uses_workspace()
            && version.cmp_precedence(&Version::new(0, 1, 12)).is_lt()
    }

    pub fn plugin_for<'a>(&'a self, manifest: Option<&'a Manifest>) -> Option<&'a ConsolePlugin> {
        manifest
            .filter(|m| !self.needs_achan_console_update(&m.version))
            .and_then(|m| m.console_plugin.as_ref())
            .or_else(|| {
                self.console_plugin
                    .as_ref()
                    .filter(|_| !self.uses_workspace())
            })
    }

    pub fn uses_mcp_shim(&self) -> bool {
        // An explicit ahub MCP entry in an older catalog override remains direct.
        // So does a workspace tool: named sync registers its own launcher.
        self.shim && self.id != "ahub" && !self.uses_workspace()
    }
}

const fn default_true() -> bool {
    true
}

impl Catalog {
    pub fn load(home: &Path) -> Result<Self> {
        let file = home.join("catalog.toml");
        match fs::read_to_string(&file) {
            Ok(text) => {
                Self::parse(&text).map_err(|err| format!("{}: {err}", file.display()).into())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::parse(DEFAULT_CATALOG),
            Err(error) => Err(format!("read {}: {error}", file.display()).into()),
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        let catalog: Self = toml::from_str(text)?;
        if catalog.version != 1 {
            return Err(format!("unsupported catalog version {}", catalog.version).into());
        }
        let mut ids = BTreeSet::new();
        let mut binaries = BTreeSet::new();
        for tool in &catalog.tools {
            let valid_source = match tool.kind {
                Kind::Npm => {
                    let source = tool.source.as_str();
                    if let Some(scoped) = source.strip_prefix('@') {
                        valid_pair(scoped)
                    } else {
                        valid_name(source)
                    }
                }
                Kind::Release => valid_pair(&tool.source),
            };
            if !valid_source {
                return Err(format!("invalid source {:?} for {}", tool.source, tool.id).into());
            }
            if !valid_name(&tool.id) || !ids.insert(&tool.id) {
                return Err(format!("invalid or duplicate tool id {:?}", tool.id).into());
            }
            if tool.binaries.is_empty()
                || tool
                    .binaries
                    .iter()
                    .any(|name| !valid_name(name) || !binaries.insert(name))
            {
                return Err(format!("invalid or duplicate binary in {}", tool.id).into());
            }
            if let Some(name) = tool
                .binaries
                .iter()
                .find(|name| name.eq_ignore_ascii_case("ast") && *name != "ast")
            {
                return Err(format!(
                    "binary {name} in {} differs from the asuite alias ast only in case. Rename it in the catalog override to the exact name the package installs, or remove the override.",
                    tool.id
                )
                .into());
            }
            if tool.id != "asuite" && tool.binaries.iter().any(|name| name == "asuite") {
                return Err(format!(
                    "binary asuite is reserved for the suite launcher, not {}",
                    tool.id
                )
                .into());
            }
            if let Some(server) = &tool.mcp_undo_server
                && !valid_name(server)
            {
                return Err(format!(
                    "invalid MCP undo server {server:?} for {}. Set mcp_undo_server to a name that starts with an ASCII letter or digit and contains only letters, digits, dots, underscores, or hyphens.",
                    tool.id
                )
                .into());
            }
            if let Some(command) = &tool.skill_handover
                && (command.trim() != command
                    || command.chars().any(char::is_control)
                    || command.matches("<host>").count() != 1)
            {
                return Err(format!(
                    "{} has an invalid skill_handover. Set a single-line owner command with one <host> placeholder.",
                    tool.id
                )
                .into());
            }
            if let Some(compiled) = &tool.compiled {
                let mut listed = BTreeSet::new();
                if tool.kind != Kind::Npm
                    || !valid_pair(&compiled.source)
                    || compiled.binaries.is_empty()
                    || compiled
                        .binaries
                        .iter()
                        .any(|name| !tool.binaries.contains(name) || !listed.insert(name))
                {
                    return Err(format!(
                        "{} has an invalid compiled entry. Use it only on an npm tool, with source = \"<owner>/<repo>\" and binaries naming some of the tool's binaries once each.",
                        tool.id
                    )
                    .into());
                }
            }
            crate::manifest::validate_metadata(
                &tool.skills,
                tool.console_plugin.as_ref(),
                &tool.requires,
                tool.instruction_block.as_deref(),
            )?;
        }
        Ok(catalog)
    }

    pub fn get(&self, id: &str) -> Option<&Tool> {
        self.tools.iter().find(|tool| tool.id == id)
    }
}

fn valid_pair(text: &str) -> bool {
    text.split_once('/')
        .is_some_and(|(left, right)| valid_name(left) && valid_name(right))
}

pub(crate) fn valid_name(text: &str) -> bool {
    text.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn achan_console_needs_a_supported_version_and_a_declared_panel() {
        let catalog = Catalog::parse(DEFAULT_CATALOG).unwrap();
        let tool = catalog.get("achan").unwrap();
        let mut manifest = Manifest::parse(include_bytes!(
            "../../../contracts/agent-channels-v0.1.5/manifest.json"
        ))
        .unwrap();
        assert!(tool.plugin_for(None).is_none());
        for (version, supported) in [
            ("0.1.11", false),
            ("0.1.12-rc.1", false),
            ("0.1.12", true),
            ("0.1.13", true),
        ] {
            manifest.version = version.parse().unwrap();
            assert_eq!(
                tool.plugin_for(Some(&manifest)).is_some(),
                supported,
                "{version}"
            );
        }
        manifest.console_plugin = None;
        assert!(tool.plugin_for(Some(&manifest)).is_none());
    }

    #[test]
    fn a_case_variant_of_the_asuite_alias_is_refused() {
        let catalog = |binary: &str| {
            Catalog::parse(&format!(
                "version = 1\n[[tools]]\nid = \"other\"\nkind = \"release\"\nsource = \"example/other\"\nbinaries = [\"{binary}\"]\n"
            ))
        };
        assert!(catalog("ast").is_ok());
        assert!(catalog("AST").is_err());
        assert!(catalog("Ast").is_err());
    }

    #[test]
    fn compiled_entries_are_checked() {
        let tool = |kind: &str, compiled: &str| {
            let source = if kind == "npm" {
                "@example/tool"
            } else {
                "example/tool"
            };
            format!(
                "version = 1\n[[tools]]\nid = \"tool\"\nkind = \"{kind}\"\nsource = \"{source}\"\nbinaries = [\"tool\", \"tool-alias\"]\ncompiled = {compiled}\n"
            )
        };
        let valid = r#"{ source = "example/tool", binaries = ["tool"] }"#;
        let parsed = Catalog::parse(&tool("npm", valid)).unwrap();
        assert_eq!(
            parsed.tools[0].compiled.as_ref().unwrap().binaries,
            ["tool"]
        );
        for (kind, compiled) in [
            ("release", valid),
            ("npm", r#"{ source = "example", binaries = ["tool"] }"#),
            ("npm", r#"{ source = "example/tool", binaries = [] }"#),
            (
                "npm",
                r#"{ source = "example/tool", binaries = ["other"] }"#,
            ),
            (
                "npm",
                r#"{ source = "example/tool", binaries = ["tool", "tool"] }"#,
            ),
        ] {
            let error = Catalog::parse(&tool(kind, compiled))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("tool has an invalid compiled entry"),
                "{error}"
            );
        }
        let bundled = Catalog::parse(DEFAULT_CATALOG).unwrap();
        let enrolled: Vec<_> = bundled
            .tools
            .iter()
            .filter(|tool| tool.compiled.is_some())
            .map(|tool| tool.id.as_str())
            .collect();
        assert_eq!(
            enrolled,
            ["ahub", "amem", "vmem", "ares", "arev", "adec", "askill"]
        );
        assert_eq!(
            bundled.get("ahub").unwrap().pin,
            Some(Version::new(0, 71, 0))
        );
        let amem = bundled.get("amem").unwrap();
        assert_eq!(amem.pin, Some(Version::new(0, 67, 0)));
        let compiled = amem.compiled.as_ref().unwrap();
        assert_eq!(compiled.source, "STAIxBWLB/agent-mem");
        assert_eq!(compiled.binaries, ["amem"]);
        let ares = bundled.get("ares").unwrap();
        assert_eq!(ares.pin, Some(Version::new(0, 11, 0)));
        let compiled = ares.compiled.as_ref().unwrap();
        assert_eq!(compiled.source, "STAIxBWLB/agent-research");
        assert_eq!(compiled.binaries, ["ares"]);
        let askill = bundled.get("askill").unwrap();
        assert_eq!(askill.pin, Some(Version::new(0, 3, 0)));
        let compiled = askill.compiled.as_ref().unwrap();
        assert_eq!(compiled.source, "STAIxBWLB/agent-skills");
        assert_eq!(compiled.binaries, ["askill"]);
        let adec = bundled.get("adec").unwrap();
        assert_eq!(adec.pin, Some(Version::new(0, 5, 0)));
        let compiled = adec.compiled.as_ref().unwrap();
        assert_eq!(compiled.source, "STAIxBWLB/agent-decide");
        assert_eq!(compiled.binaries, ["adec"]);
        assert_eq!(
            bundled.get("vmem").unwrap().pin,
            Some(Version::new(0, 26, 7))
        );
    }

    #[test]
    fn default_catalog_has_unique_tools_and_binaries() {
        let catalog = Catalog::parse(DEFAULT_CATALOG).unwrap();
        let ahub = catalog.get("ahub").unwrap();
        assert!(!ahub.uses_mcp_shim());
        assert!(ahub.mcp.is_none());
        assert_eq!(ahub.mcp_undo_server.as_deref(), Some("ahub"));
        assert_eq!(ahub.skill_hosts_skip, ["claude"]);
        assert!(catalog.get("amem").unwrap().shim);
        assert_eq!(catalog.get("ahub").unwrap().kind, Kind::Npm);
        assert_eq!(catalog.get("ahwp").unwrap().kind, Kind::Release);
        assert_eq!(catalog.get("acon").unwrap().console_api, Some(1));
        assert!(!catalog.get("ahub").unwrap().idle_stop);
        let with_idle_stop =
            DEFAULT_CATALOG.replace("id = \"ahub\"", "id = \"ahub\"\nidle_stop = true");
        assert!(
            Catalog::parse(&with_idle_stop)
                .unwrap()
                .get("ahub")
                .unwrap()
                .idle_stop
        );
    }

    #[test]
    fn invalid_sources_and_ids_are_rejected() {
        for input in [
            DEFAULT_CATALOG.replace("@staix/agent-hub", "--ignore-scripts=false"),
            DEFAULT_CATALOG.replace("id = \"ahub\"", "id = \"..\""),
        ] {
            assert!(Catalog::parse(&input).is_err());
        }
        assert!(Catalog::parse(
            "version = 1\n[[tools]]\nid = \"other\"\nkind = \"release\"\nsource = \"org/tool\"\nbinaries = [\"asuite\"]\n"
        )
        .is_err());
    }
}
