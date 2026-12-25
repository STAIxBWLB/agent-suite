use crate::{
    Result, fs_safe,
    hosts::TABLE,
    receipt::{self, Image},
    refuse,
};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::unix::fs::{MetadataExt, symlink},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

const LIMIT: usize = 64 * 1024;
const MARKERS: &[&str] = &[
    ".ahub-skill.json",
    ".vmem-skill.json",
    ".amem-skill.json",
    ".arev-skill.json",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Link {
    target_path: PathBuf,
    link: PathBuf,
    device: String,
    inode: String,
    birth: String,
}

impl Link {
    /// Leaves out `device`: a volume can get a new number at the next mount.
    fn same_as(&self, other: &Self) -> bool {
        self.target_path == other.target_path
            && self.link == other.link
            && self.inode == other.inode
            && self.birth == other.birth
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Pending {
    temporary: Link,
    previous: Option<Link>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Receipt {
    version: u32,
    host: String,
    name: String,
    installed: Link,
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
}

pub struct Target<'a> {
    pub host: &'a str,
    pub root: &'a Path,
    pub name: &'a str,
    pub receipt_dir: &'a Path,
}

pub struct Plan {
    pub file: PathBuf,
    pub change: &'static str,
    receipt_path: PathBuf,
    host: String,
    name: String,
    link: PathBuf,
    source: PathBuf,
    physical_source: PathBuf,
    journal: Image,
    existing: Option<Receipt>,
}

fn plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|text| text.len() <= 4096 && !text.contains(char::from(0)))
        && path
            .components()
            .all(|part| !matches!(part, Component::ParentDir))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

fn target_paths(target: &Target<'_>) -> Result<(PathBuf, PathBuf)> {
    let valid = target.name.len() <= 128
        && target
            .name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && target
            .name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
    if !TABLE.skills.contains_key(target.host) || !(valid || target.name == ".system") {
        return Err(refuse(
            "invalid-target",
            target.root,
            "supply a supported skill host and a single skill name",
        ));
    }
    if !plain_absolute(target.root) || !plain_absolute(target.receipt_dir) {
        return Err(refuse(
            "unsafe-path",
            target.root,
            "use absolute physical skill and receipt directories",
        ));
    }
    let key = receipt::digest(&(target.host, target.name))?;
    Ok((
        target.root.join(target.name),
        target.receipt_dir.join(format!("skill-{key}.json")),
    ))
}

fn read(path: &Path, host: &str, name: &str) -> Result<(Image, Option<Receipt>)> {
    let image = fs_safe::read_image(path, LIMIT)?;
    let Some(content) = image.decode()? else {
        return Ok((image, None));
    };
    let invalid = || refuse("invalid-receipt", path, "receipt does not match this skill");
    let receipt: Receipt = serde_json::from_slice(&content).map_err(|_| invalid())?;
    if receipt.version != 1
        || receipt.host != host
        || receipt.name != name
        || !valid_link(&receipt.installed)
        || receipt.installed.target_path.file_name() != Some(name.as_ref())
    {
        return Err(invalid());
    }
    if let Some(pending) = &receipt.pending {
        let name_matches = pending
            .temporary
            .target_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.strip_prefix(".agent-hosts-skill-")
                    .and_then(|name| name.strip_suffix(".tmp"))
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            });
        if !valid_link(&pending.temporary)
            || !name_matches
            || pending.temporary.target_path.parent() != receipt.installed.target_path.parent()
            || !(Link {
                target_path: receipt.installed.target_path.clone(),
                ..pending.temporary.clone()
            })
            .same_as(&receipt.installed)
            || pending.previous.as_ref().is_some_and(|link| {
                !valid_link(link) || link.target_path.file_name() != Some(name.as_ref())
            })
        {
            return Err(invalid());
        }
    }
    Ok((image, Some(receipt)))
}

fn valid_link(link: &Link) -> bool {
    plain_absolute(&link.target_path)
        && !link.link.is_absolute()
        && link.link.to_str().is_some_and(|text| {
            !text.is_empty() && text.len() <= 4096 && !text.contains(char::from(0))
        })
        && [link.device.as_str(), link.inode.as_str()]
            .into_iter()
            .all(|text| text.parse::<u64>().is_ok())
        && link
            .birth
            .parse::<f64>()
            .is_ok_and(|value| value.is_finite() && value >= 0.0)
}

fn stat(file: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(file) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn identify(path: &Path, metadata: &fs::Metadata) -> Result<Link> {
    let link = fs::read_link(path)?;
    if !stat(path)?.is_some_and(|other| {
        other.is_symlink()
            && other.ino() == metadata.ino()
            && other.dev() == metadata.dev()
            && (other.ctime(), other.ctime_nsec()) == (metadata.ctime(), metadata.ctime_nsec())
    }) {
        return Err(refuse(
            "file-changed",
            path,
            "skill link changed during inspection",
        ));
    }
    let birth = metadata
        .created()
        .ok()
        .and_then(|created| created.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |time| {
            time.as_secs() as f64 * 1000.0 + f64::from(time.subsec_nanos()) / 1_000_000.0
        });
    Ok(Link {
        target_path: path.to_owned(),
        link,
        device: metadata.dev().to_string(),
        inode: metadata.ino().to_string(),
        birth: birth.to_string(),
    })
}

fn inspect(path: &Path, owned: Option<&Link>) -> Result<Option<Link>> {
    inspect_for_plan(path, owned, None)
}

fn inspect_for_plan(
    path: &Path,
    owned: Option<&Link>,
    handover: Option<(&str, &str)>,
) -> Result<Option<Link>> {
    if path.file_name().is_some_and(|name| name == ".system") {
        return Err(refuse(
            "system-reserved-skill",
            path,
            "name is reserved for host skills",
        ));
    }
    fs_safe::check_path(path.parent().ok_or("skill has no parent")?, true)?;
    let Some(metadata) = stat(path)? else {
        return Ok(None);
    };
    if metadata.is_symlink() {
        let actual = identify(path, &metadata)?;
        if owned.is_some_and(|owned| owned.same_as(&actual)) {
            return Ok(Some(actual));
        }
        let code = if owned.is_some() {
            "managed-entry-changed"
        } else {
            "foreign-skill-link"
        };
        return Err(refuse(
            code,
            path,
            "skill link is outside this receipt's ownership",
        ));
    }
    if metadata.is_dir() {
        fs_safe::check_path(path, true)?;
        for marker in MARKERS {
            if stat(&path.join(marker))?.is_some() {
                let owner = marker
                    .strip_prefix('.')
                    .and_then(|name| name.strip_suffix("-skill.json"))
                    .unwrap_or(marker);
                let reason = match handover {
                    Some((tool, instructions)) if tool == owner => {
                        format!("{owner} installed this skill; to hand it over, {instructions}")
                    }
                    _ => format!(
                        "{owner} installed this skill; to hand it over, remove it with {owner}'s own undo, then rerun asuite sync"
                    ),
                };
                return Err(refuse("skill-tool-marker", path, reason));
            }
        }
    }
    Err(refuse(
        "unmanaged-skill-target",
        path,
        "entry already exists; choose another name or move it aside",
    ))
}

fn relative(from: &Path, to: &Path) -> PathBuf {
    let common = from
        .components()
        .zip(to.components())
        .take_while(|(left, right)| left == right)
        .count();
    std::iter::repeat_n(Component::ParentDir, from.components().count() - common)
        .chain(to.components().skip(common))
        .collect()
}

/// Check an owned link without planning a write or touching a marker directory.
pub fn is_aligned(target: &Target<'_>, source: &Path) -> Result<bool> {
    let (file, receipt_path) = target_paths(target)?;
    let (_, receipt) = read(&receipt_path, target.host, target.name)?;
    let Some(receipt) = receipt.filter(|receipt| receipt.pending.is_none()) else {
        return Ok(false);
    };
    if receipt.installed.target_path != file
        || receipt.installed.link != relative(target.root, source)
    {
        return Ok(false);
    }
    Ok(inspect(&file, Some(&receipt.installed))?.is_some())
}

pub fn plan(target: &Target<'_>, source: &Path) -> Result<Plan> {
    plan_link(target, source, source)
}

pub fn plan_link(target: &Target<'_>, source: &Path, physical_source: &Path) -> Result<Plan> {
    plan_link_with_handover(target, source, physical_source, None)
}

/// Supply rendered handover guidance for the matching tool's marker only.
pub fn plan_link_with_handover(
    target: &Target<'_>,
    source: &Path,
    physical_source: &Path,
    handover: Option<(&str, &str)>,
) -> Result<Plan> {
    let (file, receipt_path) = target_paths(target)?;
    let (journal, existing) = read(&receipt_path, target.host, target.name)?;
    if !plain_absolute(source)
        || !plain_absolute(physical_source)
        || fs_safe::check_path(physical_source, true)?.is_none()
        || source.canonicalize()? != physical_source
        || file.starts_with(physical_source)
        || physical_source.starts_with(&file)
        || file.starts_with(source)
        || source.starts_with(&file)
    {
        return Err(refuse(
            "invalid-entry",
            source,
            "supply a physical source directory separate from the skill destination",
        ));
    }
    let link = relative(target.root, source);
    let previous = existing
        .as_ref()
        .and_then(|receipt| match &receipt.pending {
            Some(pending) => pending.previous.as_ref(),
            None => Some(&receipt.installed),
        });
    if previous.is_some_and(|link| link.target_path != file) {
        return Err(refuse(
            "profile-root-changed",
            &file,
            "use the recorded skill root before moving this link",
        ));
    }
    let change = if let Some(receipt) = existing
        .as_ref()
        .filter(|receipt| receipt.pending.is_some())
    {
        if receipt.installed.target_path != file || receipt.installed.link != link {
            return Err(refuse(
                "pending-operation",
                &file,
                "retry the interrupted skill publication",
            ));
        }
        if previous.is_some() { "replace" } else { "add" }
    } else {
        match inspect_for_plan(&file, previous, handover)? {
            None => "add",
            Some(prior) if prior.link == link => "unchanged",
            Some(_) => "replace",
        }
    };
    Ok(Plan {
        file,
        change,
        receipt_path,
        host: target.host.into(),
        name: target.name.into(),
        link,
        source: source.to_owned(),
        physical_source: physical_source.to_owned(),
        journal,
        existing,
    })
}

fn receipt_image(receipt: &Receipt) -> Result<Image> {
    Ok(Image::new(
        format!("{}\n", serde_json::to_string(receipt)?),
        0o600,
    ))
}

fn remove_owned(link: &Link) -> Result<bool> {
    if inspect(&link.target_path, Some(link))?.is_none() {
        return Ok(false);
    }
    fs::remove_file(&link.target_path)?;
    Ok(true)
}

fn recover(path: &Path, image: &Image, receipt: &Receipt) -> Result<bool> {
    let Some(pending) = &receipt.pending else {
        return Ok(false);
    };
    let installed = inspect(&receipt.installed.target_path, Some(&receipt.installed));
    if installed.as_ref().is_ok_and(|value| value.is_some()) {
        remove_owned(&pending.temporary)?;
        let complete = Receipt {
            pending: None,
            ..receipt.clone()
        };
        fs_safe::publish(path, LIMIT, image, &receipt_image(&complete)?)?;
        return Ok(true);
    }
    let old = pending.previous.as_ref();
    inspect(&receipt.installed.target_path, old)?;
    remove_owned(&pending.temporary)?;
    let restored = old.map_or_else(
        || Ok(Image::absent()),
        |link| {
            receipt_image(&Receipt {
                installed: link.clone(),
                pending: None,
                ..receipt.clone()
            })
        },
    )?;
    fs_safe::publish(path, LIMIT, image, &restored)?;
    Ok(false)
}

pub fn apply(plan: &Plan) -> Result<&'static str> {
    let root = plan.file.parent().ok_or("skill path has no parent")?;
    let directory = plan
        .receipt_path
        .parent()
        .ok_or("receipt directory has no parent")?;
    let target = Target {
        host: &plan.host,
        name: &plan.name,
        root,
        receipt_dir: directory,
    };
    fs_safe::with_config_lock(&plan.receipt_path, || {
        let (image, existing) = read(&plan.receipt_path, &plan.host, &plan.name)?;
        if image != plan.journal {
            return Err(refuse(
                "changed-since-preview",
                &plan.file,
                "skill receipt changed since preview",
            ));
        }
        if let Some(existing) = &existing
            && recover(&plan.receipt_path, &image, existing)?
        {
            return Ok(plan.change);
        }
        let source = plan.source.canonicalize()?;
        if source != plan.physical_source {
            return Err(refuse(
                "changed-since-preview",
                &plan.file,
                "packaged skill source changed since preview",
            ));
        }
        let latest = plan_link(&target, &plan.source, &source)?;
        if plan
            .existing
            .as_ref()
            .is_none_or(|receipt| receipt.pending.is_none())
            && latest.change != plan.change
        {
            return Err(refuse(
                "changed-since-preview",
                &plan.file,
                "skill changed since preview",
            ));
        }
        if latest.change == "unchanged" {
            return Ok("unchanged");
        }
        fs_safe::ensure_directory(root)?;
        let before = fs_safe::check_path(root, true)?.ok_or("skill directory vanished")?;
        let temporary = root.join(format!(".agent-hosts-skill-{}.tmp", uuid::Uuid::new_v4()));
        symlink(&latest.link, &temporary)?;
        let created = identify(&temporary, &fs::symlink_metadata(&temporary)?)?;
        let previous = latest
            .existing
            .as_ref()
            .map(|receipt| receipt.installed.clone());
        let pending = Receipt {
            version: 1,
            host: plan.host.clone(),
            name: plan.name.clone(),
            installed: Link {
                target_path: plan.file.clone(),
                ..created.clone()
            },
            pending: Some(Pending {
                temporary: created.clone(),
                previous: previous.clone(),
            }),
        };
        let journal = receipt_image(&pending)?;
        if let Err(error) = fs_safe::publish(&plan.receipt_path, LIMIT, &latest.journal, &journal) {
            remove_owned(&created)?;
            return Err(error);
        }
        let publish_link = || -> Result<()> {
            let after = fs_safe::check_path(root, true)?.ok_or("skill directory vanished")?;
            if before.ino() != after.ino()
                || before.dev() != after.dev()
                || inspect(&temporary, Some(&created))?.is_none()
            {
                return Err(refuse(
                    "file-changed",
                    &plan.file,
                    "destination or staged skill link changed",
                ));
            }
            let present = inspect(&plan.file, previous.as_ref())?.is_some();
            if present != (latest.change == "replace") {
                return Err(refuse(
                    "changed-since-preview",
                    &plan.file,
                    "skill destination changed after staging",
                ));
            }
            if present {
                fs::rename(&temporary, &plan.file)?;
            } else {
                fs::hard_link(&temporary, &plan.file)?;
                fs::remove_file(&temporary)?;
            }
            Ok(())
        };
        if let Err(error) = publish_link() {
            recover(&plan.receipt_path, &journal, &pending)?;
            return Err(error);
        }
        if !recover(&plan.receipt_path, &journal, &pending)? {
            return Err(refuse(
                "file-changed",
                &plan.file,
                "could not confirm the published skill link",
            ));
        }
        Ok(latest.change)
    })
}

pub fn undo(target: &Target<'_>) -> Result<&'static str> {
    let (file, path) = target_paths(target)?;
    if read(&path, target.host, target.name)?.1.is_none() {
        return Ok("unchanged");
    }
    fs_safe::with_config_lock(&path, || {
        let (image, existing) = read(&path, target.host, target.name)?;
        if let Some(existing) = &existing {
            if existing.installed.target_path != file {
                return Err(refuse(
                    "profile-root-changed",
                    &file,
                    "use the recorded skill root to undo this link",
                ));
            }
            recover(&path, &image, existing)?;
        }
        let (image, existing) = read(&path, target.host, target.name)?;
        let Some(existing) = existing else {
            return Ok("unchanged");
        };
        let removed = remove_owned(&existing.installed)?;
        fs_safe::publish(&path, LIMIT, &image, &Image::absent())?;
        Ok(if removed { "removed" } else { "unchanged" })
    })
}
