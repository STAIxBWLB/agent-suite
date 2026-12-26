use crate::{
    Result, fs_safe,
    hosts::{Format, TABLE},
    refuse,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};
use unicode_general_category::{GeneralCategory, get_general_category};

pub const CONFIG_LIMIT: usize = 8 * 1024 * 1024;
pub const RECEIPT_LIMIT: usize = 2 * CONFIG_LIMIT.div_ceil(3) * 4 + 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub bytes: Option<String>,
    pub mode: u32,
}

impl Image {
    pub fn new(bytes: impl AsRef<[u8]>, mode: u32) -> Self {
        Self {
            bytes: Some(STANDARD.encode(bytes)),
            mode,
        }
    }

    pub fn absent() -> Self {
        Self {
            bytes: None,
            mode: 0o600,
        }
    }

    pub fn decode(&self) -> Result<Option<Vec<u8>>> {
        self.bytes
            .as_ref()
            .map(|bytes| Ok(STANDARD.decode(bytes)?))
            .transpose()
    }

    pub(crate) fn text(&self, absent: &str) -> Result<String> {
        self.decode()?.map_or_else(
            || Ok(absent.to_owned()),
            |data| Ok(String::from_utf8(data)?),
        )
    }

    pub(crate) fn valid(&self) -> bool {
        self.mode <= 0o7777
            && self.decode().is_ok_and(|value| {
                value.is_none_or(|bytes| {
                    bytes.len() <= CONFIG_LIMIT
                        && self.bytes.as_ref() == Some(&STANDARD.encode(bytes))
                })
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub host: String,
    pub file: PathBuf,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Apply,
    Undo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub kind: Operation,
    pub start: String,
    pub result: String,
}

/// The file before Suite's first registration in it. The before image of a
/// replacement holds what other tools registered since, so it cannot tell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub file: bool,
    pub container: bool,
    /// Only alias-aware hosts need the spelling from the first registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
    /// Digest of the image's bytes, without the mode.
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub version: u32,
    #[serde(flatten)]
    pub target: Target,
    pub intent: String,
    pub before: Image,
    pub after: Image,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Absent in receipts written before 0.1.47 and by other writers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
}

pub fn digest(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

pub fn image_digest(image: &Image) -> Result<String> {
    digest(&(&image.bytes, image.bytes.as_ref().map(|_| image.mode)))
}

pub fn receipt_path(directory: &Path, target: &Target) -> Result<PathBuf> {
    let clean: PathBuf = directory.components().collect();
    if !directory.is_absolute()
        || clean.as_os_str() != directory.as_os_str()
        || directory
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(refuse(
            "unsafe-path",
            directory,
            "supply an absolute receipt directory without parent segments",
        ));
    }
    Ok(directory.join(format!(
        "entry-{}.json",
        digest(&(&target.file, &target.name))?
    )))
}

pub(crate) fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.chars().any(|character| {
            matches!(
                get_general_category(character),
                GeneralCategory::Control | GeneralCategory::Format
            )
        })
}

pub(crate) fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn valid_origin(target: &Target, origin: &Origin) -> Result<bool> {
    let present = origin.digest != digest(&Image::absent().bytes)?;
    if !valid_digest(&origin.digest) || origin.file != present || (!origin.file && origin.container)
    {
        return Ok(false);
    }
    let Some(name) = &origin.container_name else {
        return Ok(true);
    };
    Ok(origin.container
        && matches!(
            TABLE.hosts.get(&target.host).map(|host| &host.format),
            Some(Format::Json { key, aliases }) if !aliases.is_empty() && (name == key || aliases.contains(name))
        ))
}

pub fn read_receipt(path: &Path, target: &Target) -> Result<(Image, Option<Receipt>)> {
    let image = fs_safe::read_image(path, RECEIPT_LIMIT)?;
    let Some(content) = image.decode()? else {
        return Ok((image, None));
    };
    let invalid = || refuse("invalid-receipt", path, "invalid or unsupported receipt");
    let raw: serde_json::Value = serde_json::from_slice(&content).map_err(|_| invalid())?;
    if raw.get("owner").is_some_and(serde_json::Value::is_null)
        || raw.get("origin").is_some_and(serde_json::Value::is_null)
        || raw["origin"]
            .get("container_name")
            .is_some_and(serde_json::Value::is_null)
        || raw.get("pending").is_some_and(serde_json::Value::is_null)
        || raw["before"].get("bytes").is_none()
        || raw["after"].get("bytes").is_none()
    {
        return Err(invalid());
    }
    let receipt: Receipt = serde_json::from_value(raw).map_err(|_| invalid())?;
    if receipt.version != 1
        || receipt.target != *target
        || receipt
            .owner
            .as_deref()
            .is_some_and(|owner| !valid_name(owner))
        || !valid_digest(&receipt.intent)
        || !receipt.before.valid()
        || !receipt.after.valid()
    {
        return Err(invalid());
    }
    if let Some(origin) = &receipt.origin
        && !valid_origin(target, origin)?
    {
        // The receipt is untrusted. Give conditional advice without opening
        // the host path it names.
        if target.host == "jcode" {
            return Err(refuse(
                "invalid-receipt",
                path,
                "invalid Jcode receipt origin. Restore a valid receipt first. If the configuration contains both servers and mcpServers, keep the entries in one object, remove the other and rerun the command",
            ));
        }
        return Err(invalid());
    }
    if let Some(pending) = &receipt.pending
        && (!valid_digest(&pending.start)
            || !valid_digest(&pending.result)
            || (pending.kind == Operation::Apply
                && pending.result != image_digest(&receipt.after)?))
    {
        return Err(invalid());
    }
    Ok((image, Some(receipt)))
}

pub fn write_receipt(path: &Path, expected: &Image, receipt: Option<&Receipt>) -> Result<Image> {
    let next = receipt.map_or_else(
        || Ok(Image::absent()),
        |receipt| -> Result<_> { Ok(Image::new(serde_json::to_vec(receipt)?, 0o600)) },
    )?;
    fs_safe::publish(path, RECEIPT_LIMIT, expected, &next)?;
    Ok(next)
}
