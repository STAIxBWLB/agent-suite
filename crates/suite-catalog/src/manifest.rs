use crate::{Result, catalog::valid_name};
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Manifest {
    pub version: Version,
    pub name: Option<String>,
    pub mcp: Option<Mcp>,
    #[serde(alias = "console_plugin", rename = "consolePlugin")]
    pub console_plugin: Option<ConsolePlugin>,
    #[serde(alias = "console_api", rename = "consoleApi")]
    pub console_api: Option<u32>,
    #[serde(default, deserialize_with = "deserialize_skill_paths")]
    pub skills: Option<Vec<String>>,
    #[serde(alias = "instruction_block", rename = "instructionBlock")]
    pub instruction_block: Option<String>,
    pub requires: Option<Vec<Requirement>>,
}

#[derive(Deserialize)]
#[serde(untagged, expecting = "expected a path string or {name, path}")]
enum SkillPath {
    Path(String),
    Named {
        #[serde(rename = "name")]
        _name: String,
        path: String,
    },
}

fn deserialize_skill_paths<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    Option::<Vec<SkillPath>>::deserialize(deserializer)
        .map_err(|error| serde::de::Error::custom(format!("skills: {error}")))
        .map(|skills| {
            skills.map(|skills| {
                skills
                    .into_iter()
                    .map(|skill| match skill {
                        SkillPath::Path(path) | SkillPath::Named { path, .. } => path,
                    })
                    .collect()
            })
        })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Mcp {
    pub server: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<McpTool>,
    /// amem reports MCP skill serving (`amem mcp --skills`) as `mcp.skills: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum McpTool {
    Name(String),
    Detail {
        name: String,
        #[serde(rename = "readOnly", skip_serializing_if = "Option::is_none")]
        read_only: Option<bool>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ConsolePlugin {
    #[serde(default)]
    pub priority: i32,
    pub path: String,
    pub tool: Option<String>,
    pub api: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Requirement {
    pub tool: String,
    pub version: VersionReq,
}

impl Manifest {
    pub fn parse(input: &[u8]) -> Result<Self> {
        let manifest: Self = serde_json::from_slice(input)?;
        validate_metadata(
            manifest.skills.as_deref().unwrap_or_default(),
            manifest.console_plugin.as_ref(),
            manifest.requires.as_deref().unwrap_or_default(),
            manifest.instruction_block.as_deref(),
        )?;
        Ok(manifest)
    }
}

pub(crate) fn validate_metadata(
    skills: &[String],
    plugin: Option<&ConsolePlugin>,
    requirements: &[Requirement],
    instruction_block: Option<&str>,
) -> Result<()> {
    let paths = skills
        .iter()
        .map(|path| ("skills", path.as_str()))
        .chain(plugin.map(|plugin| ("consolePlugin.path", plugin.path.as_str())))
        .chain(instruction_block.map(|path| ("instructionBlock", path)));
    for (field, path) in paths {
        if path.is_empty()
            || path.chars().any(char::is_control)
            || path
                .split('/')
                .any(|part| part.is_empty() || part == "." || part == "..")
            || !Path::new(path)
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(format!("{field}: expected a relative package path, got {path:?}").into());
        }
    }
    if let Some(name) = plugin.and_then(|plugin| plugin.tool.as_deref())
        && (!(2..=16).contains(&name.len())
            || !name.as_bytes()[0].is_ascii_lowercase()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'))
    {
        return Err(format!("consolePlugin.tool: invalid console plugin tool {name:?}").into());
    }
    for requirement in requirements {
        if !valid_name(&requirement.tool) {
            return Err(format!(
                "requires.tool: invalid requirement tool {:?}",
                requirement.tool
            )
            .into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> jsonschema::Validator {
        let schema = serde_json::from_str(include_str!(
            "../../../contracts/tool-manifest-v1.schema.json"
        ))
        .unwrap();
        jsonschema::validator_for(&schema).unwrap()
    }

    #[test]
    fn installed_manifest_shapes_parse() {
        let catalog =
            crate::catalog::Catalog::parse(include_str!("../../../catalog/v1.toml")).unwrap();
        for (name, instruction_block, data) in [
            (
                "amem",
                Some("instructions/amem-agents.md"),
                include_bytes!("../../../contracts/fixtures/amem.manifest.json").as_slice(),
            ),
            (
                "vmem",
                Some("vault-instructions.md"),
                include_bytes!("../../../contracts/fixtures/vmem.manifest.json").as_slice(),
            ),
            (
                "ares",
                Some("src/instructions.md"),
                include_bytes!("../../../contracts/fixtures/ares.manifest.json").as_slice(),
            ),
            (
                "arev",
                None,
                include_bytes!("../../../contracts/fixtures/arev.manifest.json").as_slice(),
            ),
        ] {
            schema()
                .validate(&serde_json::from_slice(data).unwrap())
                .unwrap();
            let manifest = Manifest::parse(data).unwrap();
            let tool = catalog.get(name).unwrap();
            assert_eq!(tool.pin.as_ref(), Some(&manifest.version), "{name}");
            assert_eq!(
                manifest.instruction_block.as_deref(),
                instruction_block,
                "{name}"
            );
            let mcp = manifest.mcp.unwrap();
            assert_eq!(mcp.server, name);
            assert!(!mcp.tools.is_empty());
            assert_eq!(mcp.skills, (name == "amem").then_some(true), "{name}");
        }
    }

    #[test]
    fn shared_mcp_is_opt_in_and_preserves_the_environment_allowlist() {
        let legacy = br#"{"version":"1.0.0","mcp":{"server":"fixture"}}"#;
        let manifest = Manifest::parse(legacy).unwrap();
        let mcp = manifest.mcp.unwrap();
        assert!(!mcp.shared);
        assert!(mcp.env.is_empty());
        assert!(serde_json::to_value(mcp).unwrap().get("shared").is_none());

        let shared =
            br#"{"version":"1.0.0","mcp":{"server":"fixture","shared":true,"env":["FIXTURE"]}}"#;
        assert!(schema().is_valid(&serde_json::from_slice(shared).unwrap()));
        let mcp = Manifest::parse(shared).unwrap().mcp.unwrap();
        assert!(mcp.shared);
        assert_eq!(mcp.env, ["FIXTURE"]);

        let malformed =
            br#"{"version":"1.0.0","mcp":{"server":"fixture","shared":"true","env":[1]}}"#;
        assert!(!schema().is_valid(&serde_json::from_slice(malformed).unwrap()));
        assert!(Manifest::parse(malformed).is_err());
    }

    #[test]
    fn skill_entries_normalize_to_path_strings() {
        use serde_json::json;
        let schema = schema();
        let expected = json!(["skills/one", "skills/two"]);
        for skills in [
            expected.clone(),
            json!([{"name": "ignored", "path": "skills/one", "extra": true}, {"name": "two", "path": "skills/two"}]),
            json!(["skills/one", {"name": "two", "path": "skills/two"}]),
        ] {
            let input = json!({"version": "1.0.0", "skills": skills});
            schema.validate(&input).unwrap();
            let manifest = Manifest::parse(&serde_json::to_vec(&input).unwrap()).unwrap();
            assert_eq!(
                manifest.skills.as_deref().unwrap(),
                ["skills/one", "skills/two"]
            );
            assert_eq!(serde_json::to_value(manifest).unwrap()["skills"], expected);
        }
    }

    #[test]
    fn skill_object_paths_use_the_existing_metadata_validation() {
        use serde_json::json;
        let schema = schema();
        for path in ["../outside", "/absolute", "skills//empty"] {
            let error_for = |skill| {
                let input = json!({"version": "1.0.0", "skills": [skill]});
                assert!(!schema.is_valid(&input), "{input}");
                Manifest::parse(&serde_json::to_vec(&input).unwrap())
                    .unwrap_err()
                    .to_string()
            };
            let string_error = error_for(json!(path));
            assert!(string_error.contains("expected a relative package path"));
            assert_eq!(
                error_for(json!({"name": "skill", "path": path})),
                string_error
            );
        }
    }

    #[test]
    fn rejects_manifest_without_version() {
        let input = br#"{"name":"sample"}"#;
        assert!(!schema().is_valid(&serde_json::from_slice(input).unwrap()));
        let err = Manifest::parse(input).unwrap_err();
        assert!(err.to_string().contains("missing field `version`"));
    }
}
