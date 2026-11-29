use crate::{Result, catalog::Catalog, manifest::Manifest, store::Store};
use semver::Version;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Compatible,
    Incompatible,
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
pub struct Compatibility {
    pub tool: String,
    pub required_tool: String,
    pub state: State,
    pub detail: String,
}

struct Active<'a> {
    version: &'a Version,
    tool: &'a crate::catalog::Tool,
    manifest: Option<Manifest>,
}

pub fn evaluate(
    store: &Store,
    catalog: &Catalog,
    versions: &BTreeMap<String, Version>,
) -> Result<Vec<Compatibility>> {
    let active = versions
        .iter()
        .map(|(id, version)| {
            let tool = catalog
                .get(id)
                .ok_or_else(|| format!("current tool {id} is missing from the catalog"))?;
            let manifest = store.read_receipt(id, version)?.manifest;
            Ok((
                id.as_str(),
                Active {
                    version,
                    tool,
                    manifest,
                },
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;

    let mut results = Vec::new();
    for (&id, entry) in &active {
        let requirements = entry
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.requires.as_deref())
            .unwrap_or(&entry.tool.requires);
        for require in requirements {
            let status = match active.get(require.tool.as_str()) {
                Some(other) if require.version.matches(other.version) => {
                    (State::Compatible, other.version.to_string())
                }
                Some(other) => (State::Incompatible, other.version.to_string()),
                None => (State::Unknown, "unknown".into()),
            };
            results.push(Compatibility {
                tool: id.to_owned(),
                required_tool: require.tool.clone(),
                state: status.0,
                detail: format!(
                    "{id} {} requires {} {}, selected {}",
                    entry.version, require.tool, require.version, status.1
                ),
            });
        }

        let plugin = entry
            .manifest
            .as_ref()
            .and_then(|manifest| manifest.console_plugin.as_ref())
            .or(entry.tool.console_plugin.as_ref());
        if let Some(plugin) = plugin {
            let console = active.get("acon");
            let api = console.and_then(|entry| {
                entry
                    .manifest
                    .as_ref()
                    .and_then(|manifest| manifest.console_api)
                    .or(entry.tool.console_api)
            });
            let state = match (plugin.api, api) {
                (Some(plugin), Some(console)) if plugin == console => State::Compatible,
                (Some(_), Some(_)) => State::Incompatible,
                _ => State::Unknown,
            };
            let numeric = |value: Option<u32>| {
                value.map_or_else(|| "unknown".into(), |value| value.to_string())
            };
            let selected =
                console.map_or_else(|| "unknown".into(), |entry| entry.version.to_string());
            results.push(Compatibility {
                tool: id.to_owned(),
                required_tool: "acon".into(),
                state,
                detail: format!(
                    "{id} {} plugin API {}, acon {selected} API {}",
                    entry.version,
                    numeric(plugin.api),
                    numeric(api)
                ),
            });
        }
    }
    Ok(results)
}
