use crate::{
    Result, fs_safe,
    receipt::{self, CONFIG_LIMIT, Image, Target},
    refuse,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

pub(crate) enum Legacy {
    Memory {
        path: PathBuf,
        before: Image,
        after: Image,
    },
    Entry {
        path: PathBuf,
        key_existed: bool,
        existed: bool,
        prior: Option<Value>,
        prior_toml: Option<String>,
        installed: Value,
    },
}

impl Legacy {
    pub fn path(&self) -> &Path {
        match self {
            Self::Memory { path, .. } | Self::Entry { path, .. } => path,
        }
    }
}

pub(crate) fn find(directory: &Path, target: &Target, paths: &[PathBuf]) -> Result<Option<Legacy>> {
    let candidates = std::iter::once(&target.file)
        .chain(paths)
        .collect::<BTreeSet<_>>();
    match target.name.as_str() {
        "amem" => {
            let path = if target.host == "agy" {
                let workspace = target
                    .file
                    .parent()
                    .and_then(Path::parent)
                    .ok_or("missing workspace")?;
                directory.join(format!("agy-{}.json", receipt::digest(&workspace)?))
            } else {
                directory.join(format!("{}.json", target.host))
            };
            let Some(raw) = read(&path, 12 * CONFIG_LIMIT)? else {
                return Ok(None);
            };
            let matched = if target.host == "agy" {
                BTreeSet::from([&target.file])
            } else {
                candidates
            };
            Ok(Some(memory(path, target, &matched, &raw)?))
        }
        "vmem" | "ares" => {
            let limit = if target.name == "vmem" {
                4 * 1024 * 1024
            } else {
                CONFIG_LIMIT
            };
            let mut found = None;
            for file in candidates {
                let name = file.to_str().ok_or("configuration path must be UTF-8")?;
                let hash = format!("{:x}", Sha256::digest(name.as_bytes()));
                let path = directory.join(format!("{}-{}.json", target.host, &hash[..16]));
                if let Some(raw) = read(&path, limit)? {
                    if found.is_some() {
                        return Err(invalid(
                            &path,
                            "multiple legacy receipts match this host file",
                        ));
                    }
                    found = Some(entry(path, target, name, &raw)?);
                }
            }
            Ok(found)
        }
        _ => Ok(None),
    }
}

fn invalid(path: &Path, text: &str) -> Box<dyn std::error::Error + Send + Sync> {
    refuse(
        "invalid-receipt",
        path,
        format!("{text}; inspect the original receipt"),
    )
}

fn read(path: &Path, limit: usize) -> Result<Option<Value>> {
    fs_safe::read_image(path, limit)?
        .decode()?
        .map(|data| {
            serde_json::from_slice(&data).map_err(|_| invalid(path, "invalid legacy receipt JSON"))
        })
        .transpose()
}

fn memory(
    path: PathBuf,
    target: &Target,
    candidates: &BTreeSet<&PathBuf>,
    value: &Value,
) -> Result<Legacy> {
    let bad = || invalid(&path, "invalid or foreign agent-mem receipt");
    if !matches!(value["version"].as_u64(), Some(1 | 2))
        || value["target"].as_str() != Some(target.host.as_str())
        || value["phase"] != "applied"
        || !value["intent"].as_str().is_some_and(receipt::valid_digest)
    {
        return Err(bad());
    }
    let first = value["changes"]
        .as_array()
        .and_then(|values| values.first())
        .ok_or_else(bad)?;
    let config = first["path"].as_str().ok_or_else(bad)?;
    if first["key"] != format!("{}:0", target.host)
        || !candidates
            .iter()
            .any(|file| file.as_path() == Path::new(config))
    {
        return Err(bad());
    }
    let image = |key: &str| -> Result<Image> {
        let image: Image = serde_json::from_value(first[key].clone()).map_err(|_| bad())?;
        if !image.valid() {
            return Err(bad());
        }
        Ok(image)
    };
    if first.get("start").is_some() {
        image("start")?;
    }
    let before = image("before")?;
    let after = image("after")?;
    if after.bytes.is_none() {
        return Err(bad());
    }
    Ok(Legacy::Memory {
        path,
        before,
        after,
    })
}

fn entry(path: PathBuf, target: &Target, file: &str, value: &Value) -> Result<Legacy> {
    let bad = || invalid(&path, "invalid or foreign setup receipt");
    let vault = target.name == "vmem";
    let version = if vault { "version" } else { "v" };
    let existed = value["existed"].as_bool().ok_or_else(bad)?;
    let key_existed = match value.get("keyExisted") {
        Some(key) => key.as_bool().ok_or_else(bad)?,
        None if vault => false,
        None => return Err(bad()),
    };
    let installed = &value["installed"];
    if value[version] != 1
        || value["target"].as_str() != Some(target.host.as_str())
        || value["file"].as_str() != Some(file)
        || !installed["command"].is_string()
        || !installed["args"]
            .as_array()
            .is_some_and(|args| args.iter().all(Value::is_string))
    {
        return Err(bad());
    }
    let prior = if vault {
        value.get("prior").filter(|prior| !prior.is_null()).cloned()
    } else if value["priorPresent"].as_bool().ok_or_else(bad)? {
        Some(value.get("prior").ok_or_else(bad)?.clone())
    } else {
        None
    };
    let prior_toml = match value.get("priorToml") {
        None => None,
        Some(toml) if target.host == "codex" && prior.is_some() => {
            let text = if vault {
                toml.as_array()
                    .ok_or_else(bad)?
                    .iter()
                    .map(|line| line.as_str().ok_or_else(bad))
                    .collect::<Result<Vec<_>>>()?
                    .join("\n")
                    + "\n"
            } else {
                toml.as_str().ok_or_else(bad)?.to_owned()
            };
            if text.len() > CONFIG_LIMIT {
                return Err(bad());
            }
            Some(text)
        }
        _ => return Err(bad()),
    };
    Ok(Legacy::Entry {
        path,
        key_existed,
        existed,
        prior,
        prior_toml,
        installed: installed.clone(),
    })
}
