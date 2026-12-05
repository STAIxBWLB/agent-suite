//! The one user service: declared services, the unit that runs them, and
//! the runner that restarts a declared service when it exits.

use crate::{launchd, systemd};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use suite_catalog::{Result, catalog::Catalog};
use suite_hosts::receipt::{self, Image, Operation, Pending, Receipt, Target};

/// The launchd label; the systemd unit is `agent-suite.service`.
pub const LABEL: &str = "ai.staix.agent-suite";
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const STABLE_UPTIME: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    version: u32,
    #[serde(default)]
    services: Vec<RawService>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawService {
    name: String,
    tool: String,
    #[serde(default)]
    args: Vec<String>,
    address: Option<String>,
}

/// A declared service, resolved to the stable launcher it runs.
#[derive(Clone, Debug, Serialize)]
pub struct Service {
    pub name: String,
    pub tool: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

fn config_error(
    file: &Path,
    detail: impl std::fmt::Display,
) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{}: {detail}; correct the file and retry", file.display()).into()
}

fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

/// Read `<suite home>/config.toml`. A missing file declares no services.
pub fn load_config(suite_home: &Path, catalog: &Catalog) -> Result<Vec<Service>> {
    let file = suite_home.join("config.toml");
    // A non-blocking open, then a file-type check on the descriptor, so a
    // FIFO at the path cannot stall the read.
    let opened = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&file);
    let mut handle = match opened {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(config_error(&file, error)),
    };
    let text = (|| -> io::Result<String> {
        if !handle.metadata()?.file_type().is_file() {
            return Err(io::Error::other("is not a regular file"));
        }
        let mut text = String::new();
        io::Read::read_to_string(&mut handle, &mut text)?;
        Ok(text)
    })()
    .map_err(|error| config_error(&file, error))?;
    parse_config(&file, &text, suite_home, catalog)
}

fn parse_config(
    file: &Path,
    text: &str,
    suite_home: &Path,
    catalog: &Catalog,
) -> Result<Vec<Service>> {
    let raw: RawConfig = toml::from_str(text).map_err(|error| config_error(file, error))?;
    if raw.version != 1 {
        return Err(config_error(
            file,
            format!("unsupported version {}; use version = 1", raw.version),
        ));
    }
    let mut names = BTreeSet::new();
    let mut addresses = BTreeSet::new();
    let mut services = Vec::new();
    for service in raw.services {
        let key = format!("services.{}", service.name);
        if !valid_name(&service.name) {
            return Err(config_error(
                file,
                format!(
                    "service name {:?} must match [a-z0-9][a-z0-9-]{{0,31}}",
                    service.name
                ),
            ));
        }
        if !names.insert(service.name.clone()) {
            return Err(config_error(file, format!("{key} is declared twice")));
        }
        let Some(tool) = catalog.get(&service.tool) else {
            return Err(config_error(
                file,
                format!("{key}.tool {} is not a catalog tool", service.tool),
            ));
        };
        // The runner itself would start another runner that rereads these
        // declarations, without bound.
        if service.tool == "asuite" {
            return Err(config_error(
                file,
                format!(
                    "{key}.tool asuite would run the service runner recursively; name another tool"
                ),
            ));
        }
        if !tool.binaries.contains(&service.tool) {
            return Err(config_error(
                file,
                format!(
                    "{key}.tool {} exports no launcher of that name; name a tool whose launcher matches its id",
                    service.tool
                ),
            ));
        }
        if let Some(address) = &service.address {
            if address.contains('%') {
                return Err(config_error(
                    file,
                    format!("{key}.address {address} must not carry an IPv6 scope"),
                ));
            }
            let parsed: SocketAddr = address.parse().map_err(|_| {
                config_error(
                    file,
                    format!("{key}.address {address} is not an IP:port literal"),
                )
            })?;
            if !parsed.ip().is_loopback()
                || parsed.port() == 0
                || matches!(parsed, SocketAddr::V6(v6) if v6.scope_id() != 0)
            {
                return Err(config_error(
                    file,
                    format!(
                        "{key}.address {address} must be an unscoped loopback address with a non-zero port"
                    ),
                ));
            }
            if !addresses.insert(parsed) {
                return Err(config_error(
                    file,
                    format!("{key}.address {address} is already declared"),
                ));
            }
        }
        let placeholders = ["{address}", "{host}", "{port}"];
        if service.args.iter().any(|arg| arg.contains('\0')) {
            return Err(config_error(
                file,
                format!(
                    "{key}.args contains a NUL character, which a program argument cannot carry"
                ),
            ));
        }
        let uses_address = service
            .args
            .iter()
            .any(|arg| placeholders.iter().any(|name| arg.contains(name)));
        if uses_address && service.address.is_none() {
            return Err(config_error(
                file,
                format!(
                    "{key}.args uses {{address}}, {{host}} or {{port}} but {key}.address is not set"
                ),
            ));
        }
        let parsed = service
            .address
            .as_deref()
            .and_then(|address| address.parse::<SocketAddr>().ok());
        let args = service
            .args
            .iter()
            .map(|arg| match (&service.address, parsed) {
                (Some(address), Some(parsed)) => arg
                    .replace("{address}", address)
                    .replace("{host}", &parsed.ip().to_string())
                    .replace("{port}", &parsed.port().to_string()),
                _ => arg.clone(),
            })
            .collect();
        services.push(Service {
            program: suite_home.join("bin").join(&service.tool),
            name: service.name,
            tool: service.tool,
            args,
            address: service.address,
        });
    }
    Ok(services)
}

/// The service manager of this platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Manager {
    Launchd,
    Systemd,
}

impl Manager {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else {
            Self::Systemd
        }
    }

    /// The directory below which every component of the unit path must be
    /// a real directory: the user home, or an absolute `XDG_CONFIG_HOME`.
    pub fn unit_root(self, user_home: &Path) -> PathBuf {
        match self {
            Self::Launchd => user_home.to_path_buf(),
            Self::Systemd => systemd::guard_root(user_home),
        }
    }

    pub fn unit_path(self, user_home: &Path) -> PathBuf {
        match self {
            Self::Launchd => launchd::unit_path(user_home),
            Self::Systemd => systemd::unit_path(user_home),
        }
    }

    /// The unit runs the stable launcher, never a versioned path.
    /// `search_path` becomes the service's `PATH`, so tool launchers find
    /// the runtimes they found in the shell that ran `enable`.
    /// `hub_home` carries a non-default `AGENTHUB_HOME` to the services.
    pub fn unit_text(
        self,
        suite_home: &Path,
        search_path: &str,
        hub_home: Option<&Path>,
    ) -> String {
        let launcher = suite_home.join("bin/asuite");
        match self {
            Self::Launchd => launchd::unit_text(&launcher, suite_home, search_path, hub_home),
            Self::Systemd => systemd::unit_text(&launcher, suite_home, search_path, hub_home),
        }
    }

    fn load(self, unit: &Path) -> Vec<Vec<String>> {
        match self {
            Self::Launchd => launchd::load(unit, uid()),
            Self::Systemd => systemd::load(),
        }
    }

    fn unload(self) -> Vec<Vec<String>> {
        match self {
            Self::Launchd => launchd::unload(uid()),
            Self::Systemd => systemd::unload(),
        }
    }

    pub fn restart(self) -> Vec<String> {
        match self {
            Self::Launchd => launchd::restart(uid()),
            Self::Systemd => systemd::restart(),
        }
    }

    /// Ask the manager whether the label is loaded and from which file.
    pub fn probe(self) -> Probe {
        let command = match self {
            Self::Launchd => launchd::loaded(uid()),
            Self::Systemd => systemd::loaded(),
        };
        let Ok(output) = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .output()
        else {
            return Probe::Unknown;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let field = |key: &str| {
            stdout.lines().find_map(|line| {
                line.trim()
                    .strip_prefix(key)
                    .map(|value| value.trim().to_owned())
            })
        };
        match self {
            Self::Launchd if output.status.success() => Probe::Loaded(
                field("path = ")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from),
            ),
            Self::Launchd if stderr.contains("Could not find service") => Probe::Absent,
            Self::Launchd => Probe::Unknown,
            Self::Systemd if !output.status.success() => Probe::Unknown,
            // Any named fragment counts, whatever its load state, so a
            // foreign unit that failed to load is still recognised.
            Self::Systemd => {
                let fragment = field("FragmentPath=")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from);
                match (field("LoadState=").as_deref(), fragment) {
                    (_, Some(path)) => Probe::Loaded(Some(path)),
                    // A missing fragment is an absent job only while nothing
                    // runs under the label.
                    (Some("not-found"), None)
                        if field("ActiveState=").as_deref() == Some("inactive") =>
                    {
                        Probe::Absent
                    }
                    (Some("loaded"), None) => Probe::Loaded(None),
                    _ => Probe::Unknown,
                }
            }
        }
    }
}

/// What the service manager reports for the label.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "state", content = "source")]
pub enum Probe {
    /// The manager could not be asked or its answer was not recognised.
    Unknown,
    Absent,
    /// Loaded, from the named file when the manager reports one.
    Loaded(Option<PathBuf>),
}

impl Probe {
    fn loaded_from(&self, unit: &Path) -> bool {
        matches!(self, Self::Loaded(Some(path)) if path == unit)
    }
}

/// Refuse to act on a label the manager has loaded from another file.
/// Before a reload, the label must be confirmed loaded from the unit or
/// confirmed absent; an unanswered query is refused.
fn confirm_source(manager: Manager, unit: &Path) -> Result<()> {
    let probe = manager.probe();
    check_manager(&probe, unit)?;
    if probe == Probe::Absent || probe.loaded_from(unit) {
        Ok(())
    } else {
        Err(refuse(
            unit,
            "the service manager could not confirm which file this label is loaded from; check that it runs, then retry",
        ))
    }
}

fn check_manager(probe: &Probe, unit: &Path) -> Result<()> {
    match probe {
        Probe::Loaded(Some(path)) if path != unit => Err(refuse(
            unit,
            &format!(
                "the service manager has this label loaded from {}; unload that job by hand, then retry",
                path.display()
            ),
        )),
        Probe::Loaded(None) => Err(refuse(
            unit,
            "the service manager has this label loaded but does not name its file; unload it by hand, then retry",
        )),
        _ => Ok(()),
    }
}

/// An exclusive lock on the service receipts, released by the kernel when
/// the descriptor closes.
struct Lock(#[allow(dead_code)] fs::File, (u64, u64));

/// Lock the unit itself, so every suite home serializes on the same file:
/// `.agent-suite.lock` beside the unit.
fn lock(paths: &Paths<'_>, manager: Manager) -> Result<Lock> {
    let root = manager.unit_root(paths.user_home);
    let unit = manager.unit_path(paths.user_home);
    let directory = unit.parent().ok_or("unit path has no parent")?;
    check_path(&unit, &root)?;
    fs::create_dir_all(directory)?;
    check_path(&unit, &root)?;
    let path = directory.join(".agent-suite.lock");
    use std::os::fd::{AsRawFd, FromRawFd};
    // The lock file is opened relative to a descriptor of the directory, so
    // the identity recorded is the directory the lock lives in.
    let held = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(directory)
        .map_err(|error| refuse(directory, &format!("cannot be opened: {error}")))?;
    let held_metadata = held.metadata()?;
    let held_identity = (held_metadata.dev(), held_metadata.ino());
    // SAFETY: openat on a valid directory descriptor and a static name.
    let fd = unsafe {
        libc::openat(
            held.as_raw_fd(),
            c".agent-suite.lock".as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(refuse(
            &path,
            &format!("cannot be opened as a lock: {error}"),
        ));
    }
    // SAFETY: fd was just returned by openat and is owned here.
    let file = unsafe { fs::File::from_raw_fd(fd) };
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(format!(
            "{}: another asuite service command holds this lock; wait for it to finish, then retry",
            path.display()
        )
        .into());
    }
    // The directory must still be the one locked once the lock is held.
    if directory_identity(directory)? != held_identity {
        return Err(refuse(
            directory,
            "was replaced while the lock was taken; retry",
        ));
    }
    Ok(Lock(file, held_identity))
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// What `enable` or `disable` would do, or did with `--apply`.
#[derive(Debug, Serialize)]
pub struct Plan {
    pub action: &'static str,
    pub manager: Manager,
    pub unit: PathBuf,
    pub change: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub commands: Vec<Vec<String>>,
    pub applied: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn refuse(unit: &Path, detail: &str) -> Box<dyn std::error::Error + Send + Sync> {
    format!("{}: {detail}", unit.display()).into()
}

/// Refuse a unit path that is, or sits under, a symlink below `root`. A
/// configuration root other than the user home (an absolute
/// `XDG_CONFIG_HOME`) must itself be a real directory.
fn check_path(unit: &Path, root: &Path) -> Result<()> {
    if systemd::xdg_config_home().is_some_and(|value| value == root)
        && fs::symlink_metadata(root).is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(refuse(
            root,
            "is a symlink; point XDG_CONFIG_HOME at the real directory, then retry",
        ));
    }
    if !unit.starts_with(root) {
        return Err(refuse(unit, "is outside its configuration root"));
    }
    let mut path = unit;
    while path != root {
        if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            return Err(refuse(
                path,
                "is a symlink; replace it with a plain file or directory, then retry",
            ));
        }
        path = path.parent().ok_or("unit path has no parent")?;
    }
    Ok(())
}

fn read_unit(unit: &Path) -> Result<Image> {
    use std::io::Read;
    // Open without following a link or blocking on a FIFO, then check the
    // type and size on the open descriptor.
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(unit)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Image::absent()),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(refuse(
                unit,
                "is not a regular file; move it aside, then retry",
            ));
        }
        Err(error) => return Err(refuse(unit, &format!("cannot be read: {error}"))),
    };
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(refuse(
            unit,
            "is not a regular file; move it aside, then retry",
        ));
    }
    let too_large = || {
        refuse(
            unit,
            "is larger than a receipt can restore; move it aside, then retry",
        )
    };
    if metadata.len() > receipt::CONFIG_LIMIT as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(receipt::CONFIG_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > receipt::CONFIG_LIMIT {
        return Err(too_large());
    }
    Ok(Image::new(bytes, metadata.mode() & 0o7777))
}

fn target(unit: &Path) -> Target {
    Target {
        host: "service".into(),
        file: unit.to_path_buf(),
        name: LABEL.into(),
    }
}

/// Run each command; the first failure stops the sequence.
fn run_commands(commands: &[Vec<String>]) -> Result<()> {
    for command in commands {
        // Manager output goes to stderr so stdout stays one JSON document.
        let status = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::from(io::stderr()))
            .status()
            .map_err(|error| format!("{} could not start: {error}; check PATH", command[0]))?;
        if !status.success() {
            return Err(format!(
                "`{}` failed ({status}); run it by hand to see why",
                command.join(" ")
            )
            .into());
        }
    }
    Ok(())
}

pub struct Paths<'a> {
    pub user_home: &'a Path,
    pub suite_home: &'a Path,
    /// The `PATH` written into the unit.
    pub search_path: &'a str,
    /// `AGENTHUB_HOME` when the enabling shell set it.
    pub hub_home: Option<&'a Path>,
}

const CHANGED: &str = "changed since asuite wrote it; move it aside or restore it, then retry";

/// Whether `current` is a state asuite left: the recorded unit, or either
/// end of an interrupted transition.
fn owned(current: &Image, record: &Receipt) -> Result<bool> {
    if *current == record.after {
        return Ok(true);
    }
    let Some(pending) = &record.pending else {
        return Ok(false);
    };
    let digest = receipt::image_digest(current)?;
    Ok(digest == pending.start || digest == pending.result)
}

/// A staging entry an interrupted enable left: asuite's private name and a
/// raw target naming the unit.
fn is_staged(path: &Path, unit: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(".agent-suite.service.") && name.ends_with(".tmp"))
        && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
        && fs::read_link(path).is_ok_and(|target| target == unit)
}

/// Remove staging entries an interrupted enable left in the wants
/// directory; only entries `is_staged` recognises are touched.
fn recover_staged(unit: &Path) -> Result<()> {
    let link = systemd::install_link(unit);
    let wants = link.parent().ok_or("install link has no parent")?;
    let entries = match fs::read_dir(wants) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(refuse(wants, &format!("cannot be read: {error}"))),
    };
    for entry in entries {
        let path = entry?.path();
        if is_staged(&path, unit) {
            fs::remove_file(&path)
                .map_err(|error| refuse(&path, &format!("cannot be removed: {error}")))?;
        }
    }
    Ok(())
}

/// An install link naming the unit must carry the proof enable recorded.
fn check_link_proof(unit: &Path) -> Result<()> {
    let link = systemd::install_link(unit);
    match fs::symlink_metadata(&link) {
        Ok(_) if read_link_proof(&link_proof_path(unit)?)? != Some(link_identity_of(&link)?) => {
            Err(refuse(
                &link,
                "was not created by asuite; remove it by hand, then retry",
            ))
        }
        Ok(_) => Ok(()),
        // A surviving proof with no link must still be an asuite record,
        // so a later removal is refused here rather than after a stop.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            read_link_proof(&link_proof_path(unit)?).map(|_| ())
        }
        Err(error) => Err(refuse(&link, &format!("could not be inspected: {error}"))),
    }
}

/// Where enable records the identity of the install link it created.
fn link_proof_path(unit: &Path) -> Result<PathBuf> {
    Ok(unit
        .parent()
        .ok_or("unit path has no parent")?
        .join(".agent-suite.link"))
}

fn link_identity_of(link: &Path) -> Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(link)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn read_link_proof(proof: &Path) -> Result<Option<(u64, u64)>> {
    // No link following, no blocking on a FIFO, a regular file only, and a
    // bounded read.
    let opened = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(proof);
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(refuse(proof, &format!("cannot be read: {error}"))),
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(refuse(
            proof,
            "is not a regular file; remove it by hand, then retry",
        ));
    }
    let mut text = String::new();
    io::Read::read_to_string(&mut io::Read::take(file, 65), &mut text)
        .map_err(|error| refuse(proof, &format!("cannot be read: {error}")))?;
    // Only the exact record enable writes is trusted: "<dev> <ino>\n",
    // well under the read limit, so any oversized or padded file is refused.
    let mut parts = text
        .trim_end_matches('\n')
        .split(' ')
        .map(str::parse::<u64>);
    match (parts.next(), parts.next(), parts.next()) {
        (Some(Ok(dev)), Some(Ok(ino)), None) if text == format!("{dev} {ino}\n") => {
            Ok(Some((dev, ino)))
        }
        _ => Err(refuse(proof, "is not an asuite install-link record")),
    }
}

fn write_link_proof(proof: &Path, identity: (u64, u64)) -> Result<()> {
    // An existing entry is replaced only when it is an asuite record;
    // read_link_proof refuses anything else.
    read_link_proof(proof)?;
    let temporary = proof.with_extension(format!("link.{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|error| refuse(&temporary, &format!("cannot be created: {error}")))?;
    let written = (|| -> io::Result<()> {
        io::Write::write_all(
            &mut file,
            format!("{} {}\n", identity.0, identity.1).as_bytes(),
        )?;
        file.sync_all()?;
        fs::rename(&temporary, proof)
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

fn directory_identity(directory: &Path) -> Result<(u64, u64)> {
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.file_type().is_dir() {
        return Err(refuse(
            directory,
            "is no longer a directory; restore it, then retry",
        ));
    }
    Ok((metadata.dev(), metadata.ino()))
}

/// Replace the unit's `expected` image with `image`. The path is checked
/// before the temporary file is written and again, with the directory's
/// identity and the unit's image, immediately before the final rename or
/// removal, so a concurrent replacement is refused rather than overwritten.
/// `identity` is the directory identity taken under the lock.
fn publish(
    unit: &Path,
    root: &Path,
    identity: (u64, u64),
    expected: &Image,
    image: &Image,
) -> Result<()> {
    recheck(unit, root, Some(identity), expected)?;
    if expected == image {
        return Ok(());
    }
    let directory = unit.parent().ok_or("unit path has no parent")?;
    if read_unit(unit)? != *expected {
        return Err(refuse(unit, CHANGED));
    }
    let final_check = || -> Result<()> {
        check_path(unit, root)?;
        if directory_identity(directory)? != identity {
            return Err(refuse(directory, "was replaced during the update; retry"));
        }
        if read_unit(unit)? != *expected {
            return Err(refuse(unit, CHANGED));
        }
        Ok(())
    };
    let Some(bytes) = image.decode()? else {
        final_check()?;
        return match fs::remove_file(unit) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    };
    let temporary = directory.join(format!(
        ".{}.asuite-{}-{}",
        unit.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unit"),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos())
    ));
    // Only a staging file this invocation created is ever removed.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(image.mode)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .map_err(|error| refuse(&temporary, &format!("cannot be created: {error}; remove it if no asuite command is running, then retry")))?;
    let written = (|| -> Result<()> {
        file.set_permissions(fs::Permissions::from_mode(image.mode))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        final_check()?;
        if expected.bytes.is_none() {
            // An absent destination is published without replacing, so a
            // file another writer created meanwhile is kept.
            fs::hard_link(&temporary, unit).map_err(|error| {
                refuse(
                    unit,
                    &format!("appeared during the update ({error}); check it, then retry"),
                )
            })?;
            let _ = fs::remove_file(&temporary);
        } else {
            fs::rename(&temporary, unit)?;
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Confirm the user manager reports the job active after it was started.
fn check_active(unit: &Path) -> Result<()> {
    let command = systemd::active_state();
    let output = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{} could not start: {error}; check PATH", command[0]))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let state = text.trim().trim_start_matches("ActiveState=");
    if output.status.success() && matches!(state, "active" | "reloading") {
        return Ok(());
    }
    Err(refuse(
        unit,
        &format!(
            "was enabled but the job is {state:?}, not active; read `journalctl --user -u {}` and retry enable",
            systemd::UNIT
        ),
    ))
}

/// Refuse when the user manager applies drop-ins to the unit: they could
/// change the runner the unit declares.
fn check_drop_ins(unit: &Path) -> Result<()> {
    let command = systemd::drop_ins();
    let output = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{} could not start: {error}; check PATH", command[0]))?;
    if !output.status.success() {
        return Err(refuse(
            unit,
            "the user manager did not report the unit's drop-ins; check that it runs, then retry",
        ));
    }
    let paths = String::from_utf8_lossy(&output.stdout);
    let paths = paths.trim();
    let paths = paths.strip_prefix("DropInPaths=").unwrap_or(paths).trim();
    if !paths.is_empty() {
        return Err(refuse(
            unit,
            &format!("has drop-ins ({paths}) that can change its runner; remove them, then retry"),
        ));
    }
    Ok(())
}

/// `default.target.wants` must be a real directory or absent, or systemctl
/// would create the install link elsewhere.
fn check_install_directory(link: &Path) -> Result<()> {
    let Some(directory) = link.parent() else {
        return Ok(());
    };
    match fs::symlink_metadata(directory) {
        Ok(metadata) if !metadata.file_type().is_dir() => Err(refuse(
            directory,
            "is not a real directory; replace it with a plain directory, then retry",
        )),
        _ => Ok(()),
    }
}

/// The identity of the directory the held lock lives in, confirmed against
/// the unit's directory path.
fn identity_of(unit: &Path, lock: Option<&Lock>) -> Result<Option<(u64, u64)>> {
    let Some(lock) = lock else {
        return Ok(None);
    };
    let directory = unit.parent().ok_or("unit path has no parent")?;
    if directory_identity(directory)? != lock.1 {
        return Err(refuse(
            directory,
            "is not the directory whose lock this command holds; retry",
        ));
    }
    Ok(Some(lock.1))
}

/// Recheck the guarded path, the directory identity and the unit image
/// after the manager may have read the unit and before it acts on it.
fn recheck(unit: &Path, root: &Path, identity: Option<(u64, u64)>, expected: &Image) -> Result<()> {
    check_path(unit, root)?;
    if let Some(identity) = identity {
        let directory = unit.parent().ok_or("unit path has no parent")?;
        if directory_identity(directory)? != identity {
            return Err(refuse(directory, "was replaced during the update; retry"));
        }
    }
    if read_unit(unit)? != *expected {
        return Err(refuse(unit, CHANGED));
    }
    Ok(())
}

/// Run the manager commands of an enable. On systemd, the label's source is
/// confirmed after `daemon-reload` and before any command that starts or
/// restarts the job.
fn activate(
    manager: Manager,
    unit: &Path,
    root: &Path,
    identity: Option<(u64, u64)>,
    expected: &Image,
    commands: &[Vec<String>],
) -> Result<()> {
    let reload = systemd::reload();
    match commands.split_first() {
        Some((first, rest)) if manager == Manager::Systemd && *first == reload => {
            // asuite writes the one install link itself, before the reload so
            // the manager loads the default.target dependency, instead of
            // running a systemctl unit-file operation that could touch another
            // tree.
            recheck(unit, root, identity, expected)?;
            let link = systemd::install_link(unit);
            check_install_directory(&link)?;
            if fs::symlink_metadata(&link).is_ok() && !systemd::points_at(&link, unit, true) {
                return Err(refuse(
                    &link,
                    "does not point at the asuite unit; remove it by hand, then retry",
                ));
            }
            let created = fs::symlink_metadata(&link).is_err();
            let wants = link.parent().ok_or("install link has no parent")?;
            let proof = link_proof_path(unit)?;
            // The identity this enable trusts: the existing link's, once its
            // proof matches, or the staged link's below.
            let mut proven = None;
            if !created {
                let existing_identity = link_identity_of(&link)?;
                if read_link_proof(&proof)? != Some(existing_identity) {
                    return Err(refuse(
                        &link,
                        "was not created by asuite; remove it by hand, then retry",
                    ));
                }
                proven = Some(existing_identity);
            }
            if created {
                fs::create_dir_all(wants)?;
                check_install_directory(&link)?;
            }
            // The identity of the directory this attempt writes into, taken
            // before the link is created and confirmed after it.
            let wants_identity = directory_identity(wants)?;
            if created {
                // Stage the link under a private name, record its identity,
                // then rename it into place, so a published link always has
                // its proof and a retry or disable can recognise it.
                let staged = wants.join(format!(".agent-suite.service.{}.tmp", std::process::id()));
                std::os::unix::fs::symlink(unit, &staged)?;
                let staged_identity = link_identity_of(&staged)?;
                proven = Some(staged_identity);
                let published = (|| -> Result<()> {
                    write_link_proof(&proof, staged_identity)?;
                    if directory_identity(wants)? != wants_identity
                        || fs::symlink_metadata(&link).is_ok()
                    {
                        return Err(refuse(
                            wants,
                            "changed while the install link was staged; check it, then retry",
                        ));
                    }
                    // Publish without replacing: a hard link of the staged
                    // symlink fails if the destination is taken.
                    use std::os::unix::ffi::OsStrExt;
                    let from = std::ffi::CString::new(staged.as_os_str().as_bytes())
                        .map_err(|_| "staged path contains NUL")?;
                    let to = std::ffi::CString::new(link.as_os_str().as_bytes())
                        .map_err(|_| "install link path contains NUL")?;
                    // SAFETY: linkat with valid NUL-terminated paths; flags 0
                    // links the symlink itself.
                    if unsafe {
                        libc::linkat(
                            libc::AT_FDCWD,
                            from.as_ptr(),
                            libc::AT_FDCWD,
                            to.as_ptr(),
                            0,
                        )
                    } != 0
                    {
                        return Err(refuse(
                            &link,
                            &format!("could not be published: {}", io::Error::last_os_error()),
                        ));
                    }
                    // The link is published; a leftover staging name is
                    // recovered by the next enable or disable, so its removal
                    // failure must not skip the rollback below.
                    let _ = fs::remove_file(&staged);
                    Ok(())
                })();
                if let Err(error) = published {
                    if link_identity_of(&staged).ok() == Some(staged_identity) {
                        let _ = fs::remove_file(&staged);
                    }
                    return Err(error);
                }
            }
            // The proven identity (staged, or recorded by an earlier enable)
            // is carried forward; the published destination must match it.
            let link_identity = proven;
            if link_identity.is_none()
                || read_link_proof(&proof)? != link_identity
                || Some(link_identity_of(&link)?) != link_identity
            {
                return Err(refuse(
                    &link,
                    "is not the link this enable published; remove it by hand, then retry",
                ));
            }
            // A refusal before start removes the link this attempt created,
            // so a rejected enable leaves no startup dependency behind.
            let checked = (|| -> Result<()> {
                run_commands(std::slice::from_ref(first))?;
                let probe = manager.probe();
                if !probe.loaded_from(unit) {
                    check_manager(&probe, unit)?;
                    return Err(refuse(
                        unit,
                        "is not what the user manager loaded after daemon-reload; check that its unit search path includes this directory",
                    ));
                }
                check_drop_ins(unit)?;
                recheck(unit, root, identity, expected)?;
                check_install_directory(&link)?;
                if !systemd::points_at(&link, unit, true)
                    || directory_identity(wants)? != wants_identity
                    || Some(link_identity_of(&link)?) != link_identity
                {
                    return Err(refuse(
                        &link,
                        "changed during daemon-reload; restore it, then retry",
                    ));
                }
                Ok(())
            })();
            if let Err(error) = checked {
                // A refused start also withdraws a proven link an earlier,
                // interrupted enable published, so no boot dependency
                // remains on a configuration asuite refused.

                // Remove only the link this attempt created, and only while
                // both directories are still the ones it wrote into.
                let unit_identity = identity.ok_or("an applied enable holds the lock")?;
                let ours = directory_identity(unit.parent().ok_or("unit path has no parent")?)
                    .is_ok_and(|current| current == unit_identity)
                    && directory_identity(wants).is_ok_and(|current| current == wants_identity)
                    && fs::symlink_metadata(&link).is_ok_and(|metadata| {
                        metadata.file_type().is_symlink()
                            && Some((metadata.dev(), metadata.ino())) == link_identity
                    })
                    && fs::read_link(&link).is_ok_and(|target| target == unit);
                let cleanup = if ours {
                    fs::remove_file(&link)
                        .and_then(|()| match fs::remove_file(&proof) {
                            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
                            _ => Ok(()),
                        })
                        .map_err(|cause| format!("{}: {cause}", link.display()))
                        .and_then(|()| {
                            run_commands(std::slice::from_ref(first))
                                .map_err(|cause| cause.to_string())
                        })
                } else {
                    Err(format!(
                        "{} could not be removed safely because its directory changed",
                        link.display()
                    ))
                };
                return Err(match cleanup {
                    Ok(()) => error,
                    Err(cause) => format!(
                        "{error}; removing the install link this enable created also failed ({cause}), remove it by hand"
                    )
                    .into(),
                });
            }
            run_commands(rest)?;
            // `start` can exit zero after a failed start job.
            check_active(unit)
        }
        // launchd reads the plist at bootstrap: recheck immediately before
        // each bootstrap, after any bootout that ran first.
        _ => {
            for command in commands {
                if command.get(1).map(String::as_str) == Some("bootstrap") {
                    // bootout can return while launchd still releases the
                    // label; wait, bounded, until it is gone.
                    let deadline = std::time::Instant::now() + Duration::from_secs(10);
                    while manager.probe() != Probe::Absent {
                        if std::time::Instant::now() >= deadline {
                            return Err(refuse(
                                unit,
                                "launchd still holds the label after bootout; retry enable",
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    recheck(unit, root, identity, expected)?;
                }
                run_commands(std::slice::from_ref(command))?;
            }
            Ok(())
        }
    }
}

/// Confirm the job is stopped before the unit and receipt go.
fn check_stopped(manager: Manager, unit: &Path) -> Result<()> {
    let stopped = match manager {
        Manager::Launchd => manager.probe() == Probe::Absent,
        Manager::Systemd => {
            let command = systemd::active_state();
            Command::new(&command[0])
                .args(&command[1..])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|output| output.status.success())
                .is_some_and(|output| {
                    let text = String::from_utf8_lossy(&output.stdout);
                    matches!(
                        text.trim().trim_start_matches("ActiveState="),
                        "inactive" | "failed"
                    )
                })
        }
    };
    if stopped {
        Ok(())
    } else {
        Err(refuse(
            unit,
            "the service manager still runs this job after the unload; the unit and its receipt were kept, stop it and retry disable",
        ))
    }
}

/// Preview or apply `enable`.
pub fn enable(paths: &Paths<'_>, manager: Manager, apply: bool) -> Result<Plan> {
    let _lock = if apply {
        Some(lock(paths, manager)?)
    } else {
        None
    };
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, &manager.unit_root(paths.user_home))?;
    let identity = identity_of(&unit, _lock.as_ref())?;
    // A line break would end a unit directive early.
    for (what, value) in [
        (
            "the suite home",
            paths.suite_home.to_string_lossy().into_owned(),
        ),
        ("PATH", paths.search_path.to_owned()),
        (
            "AGENTHUB_HOME",
            paths
                .hub_home
                .map(|home| home.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ),
    ] {
        if value.chars().any(char::is_control) {
            return Err(format!(
                "{what} contains a control character, which a unit file cannot carry; remove it, then retry"
            )
            .into());
        }
    }
    let text = manager.unit_text(paths.suite_home, paths.search_path, paths.hub_home);
    let after = Image::new(&text, 0o644);
    let current = read_unit(&unit)?;
    let receipts = paths.suite_home.join("receipts");
    let receipt_file = receipt::receipt_path(&receipts, &target(&unit))?;
    let (receipt_image, existing) = receipt::read_receipt(&receipt_file, &target(&unit))?;
    match &existing {
        Some(existing) if !owned(&current, existing)? => return Err(refuse(&unit, CHANGED)),
        // The manager state of a unit asuite did not write (enablement
        // links, aliases) cannot be restored from a file image.
        None if current.bytes.is_some() => {
            return Err(refuse(
                &unit,
                "exists and was not written by asuite service enable; disable and move it aside, then retry",
            ));
        }
        // An install link that predates the first enable is not asuite's,
        // and disable would remove it.
        None if manager == Manager::Systemd
            && fs::symlink_metadata(systemd::install_link(&unit)).is_ok() =>
        {
            return Err(refuse(
                &systemd::install_link(&unit),
                "exists before asuite service enable; remove it by hand, then retry",
            ));
        }
        _ => {}
    }
    if manager == Manager::Systemd {
        // Checked on every enable: `enable --now` writes this link.
        let own = systemd::install_link(&unit);
        check_install_directory(&own)?;
        if existing.is_some()
            && fs::symlink_metadata(&own).is_ok()
            && !systemd::points_at(&own, &unit, true)
        {
            return Err(refuse(
                &own,
                "does not point at the asuite unit; enable would replace it, so remove it by hand, then retry",
            ));
        }
        // Read-only, so a preview reports the same refusal as --apply.
        check_link_proof(&unit)?;
        if apply {
            recover_staged(&unit)?;
        }
    }
    let probe = manager.probe();
    check_manager(&probe, &unit)?;
    if probe == Probe::Unknown && apply {
        return Err(refuse(
            &unit,
            "the service manager could not be asked whether this label is loaded; check that it runs, then retry",
        ));
    }
    // Without a receipt, a loaded job is not asuite's, even from this path.
    if existing.is_none() && matches!(probe, Probe::Loaded(_)) {
        return Err(refuse(
            &unit,
            "the service manager has this label loaded but asuite has no receipt for it; unload it by hand, then retry",
        ));
    }
    let loaded = probe.loaded_from(&unit);
    let change = if current == after {
        "unchanged"
    } else if current.bytes.is_none() {
        "add"
    } else {
        "replace"
    };
    // A pending transition means an earlier enable did not finish reloading.
    let stale = current != after
        || existing
            .as_ref()
            .is_some_and(|record| record.pending.is_some());
    // A loaded job keeps its old definition until the manager reloads it.
    let commands = match (manager, loaded) {
        (_, false) => manager.load(&unit),
        (Manager::Launchd, true) if !stale => Vec::new(),
        (Manager::Launchd, true) => [manager.unload(), manager.load(&unit)].concat(),
        (Manager::Systemd, true) if !stale => manager.load(&unit),
        // One restart after the reload covers an active and an inactive job.
        (Manager::Systemd, true) => vec![systemd::reload(), manager.restart()],
    };
    let mut plan = Plan {
        action: "enable",
        manager,
        unit: unit.clone(),
        change,
        text: Some(text),
        commands,
        applied: false,
        warnings: if probe == Probe::Unknown {
            vec!["the service manager could not be asked; --apply refuses until it answers".into()]
        } else {
            Vec::new()
        },
    };
    if !apply {
        return Ok(plan);
    }
    let launcher = paths.suite_home.join("bin/asuite");
    let executable = {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::CString::new(launcher.as_os_str().as_bytes()).is_ok_and(|path| {
            // SAFETY: access reads a NUL-terminated path and has no other effect.
            fs::metadata(&launcher).is_ok_and(|metadata| metadata.is_file())
                && unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0
        })
    };
    if !executable {
        return Err(format!(
            "{}: the stable launcher the unit runs is missing or not executable; install asuite into this suite home, then retry",
            launcher.display()
        )
        .into());
    }
    // The runner refuses a logs directory it cannot open safely; refuse it
    // here too, before the unit is published.
    open_log(paths.suite_home, "service.log").map_err(|error| {
        refuse(
            &paths.suite_home.join("logs"),
            &format!("cannot hold service logs ({error}); make it a real directory, then retry"),
        )
    })?;
    // Checked before the receipt changes, so a refusal leaves it settled.
    let identity = identity.ok_or("an applied enable holds the lock")?;
    // The receipt keeps the first before image across re-enables. It is
    // published with a pending transition first, so an interrupted write
    // is recognised and completed by the next enable or disable.
    let before = existing.map_or(current.clone(), |receipt| receipt.before);
    let mut record = Receipt {
        version: 1,
        target: target(&unit),
        intent: receipt::digest(&("asuite-service-enable", &after))?,
        before,
        after: after.clone(),
        owner: Some("asuite".into()),
        pending: Some(Pending {
            kind: Operation::Apply,
            start: receipt::image_digest(&current)?,
            result: receipt::image_digest(&after)?,
        }),
    };
    let written = receipt::write_receipt(&receipt_file, &receipt_image, Some(&record))?;
    publish(
        &unit,
        &manager.unit_root(paths.user_home),
        identity,
        &current,
        &after,
    )?;
    // The transition stays pending until the manager has the new job, so a
    // retry reloads it again.
    let identity = Some(identity);
    activate(
        manager,
        &unit,
        &manager.unit_root(paths.user_home),
        identity,
        &after,
        &plan.commands,
    )
    .map_err(|error| format!("{error}; the unit was written, retry enable to reload it"))?;
    record.pending = None;
    receipt::write_receipt(&receipt_file, &written, Some(&record))?;
    plan.applied = true;
    Ok(plan)
}

/// Preview or apply `disable`.
pub fn disable(paths: &Paths<'_>, manager: Manager, apply: bool) -> Result<Plan> {
    let _lock = if apply {
        Some(lock(paths, manager)?)
    } else {
        None
    };
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, &manager.unit_root(paths.user_home))?;
    let identity = identity_of(&unit, _lock.as_ref())?;
    let current = read_unit(&unit)?;
    let receipt_file = receipt::receipt_path(&paths.suite_home.join("receipts"), &target(&unit))?;
    let (receipt_image, existing) = receipt::read_receipt(&receipt_file, &target(&unit))?;
    // systemd: reload, unload, reload. launchd: unload.
    let systemd_reload = || {
        if manager == Manager::Systemd {
            vec![systemd::reload()]
        } else {
            Vec::new()
        }
    };
    let unload = manager.unload();
    let resumed = existing.as_ref().is_some_and(|record| {
        record
            .pending
            .as_ref()
            .is_some_and(|pending| pending.kind == Operation::Undo)
            && current == record.before
    });
    // A disable that already unloaded and restored the unit only has its
    // reload left; repeating the unload could fail on the missing unit.
    let commands = if resumed {
        [systemd_reload(), systemd_reload()].concat()
    } else {
        [systemd_reload(), unload.clone(), systemd_reload()].concat()
    };
    let mut plan = Plan {
        action: "disable",
        manager,
        unit: unit.clone(),
        change: "unchanged",
        text: None,
        commands,
        applied: false,
        warnings: Vec::new(),
    };
    let Some(mut existing) = existing else {
        if current.bytes.is_some() {
            return Err(refuse(
                &unit,
                "was not written by asuite service enable; remove or unload it by hand",
            ));
        }
        plan.commands.clear();
        // Nothing to undo here, but the label may still run from another
        // configuration tree: an applied no-op needs a confirmed absence.
        if apply && manager.probe() != Probe::Absent {
            return Err(refuse(
                &unit,
                "is absent, but the service manager still has this label or did not answer; unload it by hand, then retry",
            ));
        }
        plan.applied = apply;
        return Ok(plan);
    };
    if !owned(&current, &existing)? {
        return Err(refuse(&unit, CHANGED));
    }
    // The receipt proves the file; the manager must also confirm it loaded
    // the label from that file, or that the label is absent. systemd answers
    // from its cache until daemon-reload, and `disable` reads the on-disk
    // install configuration, so an applied disable reloads first and then
    // refuses drop-ins (an `[Install] Also=` there would disable other units).
    if apply && manager == Manager::Systemd {
        // A running job from a foreign fragment must be refused before a
        // reload could switch the label to the asuite file under it.
        confirm_source(manager, &unit)?;
        run_commands(&[systemd::reload()])?;
        recheck(
            &unit,
            &manager.unit_root(paths.user_home),
            identity,
            &current,
        )?;
    }
    let probe = manager.probe();
    check_manager(&probe, &unit)?;
    if probe == Probe::Unknown {
        return Err(refuse(
            &unit,
            "the service manager could not confirm which file this label is loaded from; check that it runs, then retry",
        ));
    }
    if manager == Manager::Systemd && probe != Probe::Absent {
        check_drop_ins(&unit)?;
    }
    if manager == Manager::Systemd {
        let local = unit.with_file_name(format!("{}.d", systemd::UNIT));
        if fs::symlink_metadata(&local).is_ok() {
            return Err(refuse(
                &local,
                "holds drop-ins that systemctl disable would follow; remove it, then retry",
            ));
        }
    }
    if manager == Manager::Systemd {
        let own = systemd::install_link(&unit);
        check_install_directory(&own)?;
        if fs::symlink_metadata(&own).is_ok() && !systemd::points_at(&own, &unit, true) {
            return Err(refuse(
                &own,
                "does not point at the asuite unit; disable would remove it, so remove it by hand, then retry",
            ));
        }
        check_link_proof(&unit)?;
        if apply {
            recover_staged(&unit)?;
        }
        let foreign: Vec<_> = systemd::foreign_links(&unit)?
            .into_iter()
            .filter(|link| !is_staged(link, &unit))
            .collect();
        if let Some(link) = foreign.first() {
            return Err(refuse(
                link,
                "links to the asuite unit but was not created by enable; disable would remove it, so remove it by hand, then retry",
            ));
        }
    }
    plan.change = if existing.before.bytes.is_none() {
        "remove"
    } else {
        "restore"
    };
    if !apply {
        return Ok(plan);
    }
    let root = manager.unit_root(paths.user_home);
    // After the final reload the unit must be what this disable left.
    let settle = |written: &Image| -> Result<()> {
        run_commands(&systemd_reload()).map_err(|error| {
            format!("{error}; the unit was removed and its receipt kept, retry disable")
        })?;
        recheck(&unit, &root, identity, &existing.before)?;
        receipt::write_receipt(&receipt_file, written, None)?;
        Ok(())
    };
    if resumed {
        settle(&receipt_image)?;
        plan.applied = true;
        return Ok(plan);
    }
    // The unit must still be the owned image when the unload reads it.
    recheck(&unit, &root, identity, &current)?;
    // Identities of the install link and its directory before the stop;
    // only that link is removed afterwards.
    let install_before = if manager == Manager::Systemd {
        let link = systemd::install_link(&unit);
        let wants = link.parent().ok_or("install link has no parent")?;
        match fs::symlink_metadata(&link) {
            Ok(metadata) => {
                // Ownership is proven before the stop, so a foreign link
                // never costs the running service.
                let identity = (metadata.dev(), metadata.ino());
                if read_link_proof(&link_proof_path(&unit)?)? != Some(identity) {
                    return Err(refuse(
                        &link,
                        "was not created by asuite; the service was left running and the unit and its receipt were kept, remove the link by hand, then retry",
                    ));
                }
                Some((directory_identity(wants)?, identity))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(refuse(
                    &link,
                    &format!(
                        "could not be inspected ({error}); the unit and its receipt were kept, check it, then retry"
                    ),
                ));
            }
        }
    } else {
        None
    };
    // The undo is recorded before anything changes, so an interruption at
    // any later step leaves a pending disable that restart refuses and a
    // retried disable completes (each step tolerates being done already).
    existing.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&current)?,
        result: receipt::image_digest(&existing.before)?,
    });
    let written = receipt::write_receipt(&receipt_file, &receipt_image, Some(&existing))?;
    // Unload first. A failed unload is accepted only when the manager then
    // reports the label absent; otherwise the unit and receipt stay.
    if let Err(error) = run_commands(&unload)
        && manager.probe() != Probe::Absent
    {
        return Err(format!(
            "{error}; the unit and its receipt were kept, retry disable once the service manager answers"
        )
        .into());
    }
    // The unload can exit zero with the job still running.
    check_stopped(manager, &unit)?;
    // Remove only the install link asuite wrote; systemctl disable is never
    // used, so no other link or directory is touched.
    if manager == Manager::Systemd {
        // The stop ran in between: recheck the locked directory and image.
        recheck(&unit, &root, identity, &current)?;
        let link = systemd::install_link(&unit);
        check_install_directory(&link)?;
        let wants = link.parent().ok_or("install link has no parent")?;
        match fs::symlink_metadata(&link) {
            Ok(metadata)
                if metadata.file_type().is_symlink()
                    && systemd::points_at(&link, &unit, true)
                    && install_before
                        == Some((directory_identity(wants)?, (metadata.dev(), metadata.ino())))
                    && read_link_proof(&link_proof_path(&unit)?)?
                        == Some((metadata.dev(), metadata.ino())) =>
            {
                fs::remove_file(&link)?;
                fs::remove_file(link_proof_path(&unit)?)?;
            }
            Ok(_) => {
                return Err(refuse(
                    &link,
                    "changed during the stop and is not the asuite install link; the unit and its receipt were kept, remove it by hand, then retry",
                ));
            }
            // The link is gone (an earlier disable may have stopped between
            // the two removals): drop the proof too, so nothing is left.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let proof = link_proof_path(&unit)?;
                read_link_proof(&proof)?;
                match fs::remove_file(&proof) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        return Err(refuse(&proof, &format!("cannot be removed: {error}")));
                    }
                    _ => {}
                }
            }
            Err(error) => {
                return Err(refuse(
                    &link,
                    &format!(
                        "could not be inspected ({error}); the unit and its receipt were kept, check it, then retry"
                    ),
                ));
            }
        }
    }
    publish(
        &unit,
        &root,
        identity.ok_or("an applied disable holds the lock")?,
        &current,
        &existing.before,
    )?;
    // Reload before the receipt goes, so an interrupted disable is retried
    // through the pending transition.
    settle(&written)?;
    plan.applied = true;
    Ok(plan)
}

/// Preview or apply `restart`. Only a unit this suite home enabled, that is
/// unchanged since and that the manager loaded from it, is restarted.
pub fn restart(paths: &Paths<'_>, manager: Manager, apply: bool) -> Result<Plan> {
    let _lock = if apply {
        Some(lock(paths, manager)?)
    } else {
        None
    };
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, &manager.unit_root(paths.user_home))?;
    let identity = identity_of(&unit, _lock.as_ref())?;
    let current = read_unit(&unit)?;
    let receipt_file = receipt::receipt_path(&paths.suite_home.join("receipts"), &target(&unit))?;
    match receipt::read_receipt(&receipt_file, &target(&unit))?.1 {
        Some(existing) if existing.pending.is_some() => {
            let undo = existing
                .pending
                .as_ref()
                .is_some_and(|pending| pending.kind == Operation::Undo);
            return Err(refuse(
                &unit,
                if undo {
                    "has an unfinished disable; run asuite service disable --apply to finish it"
                } else {
                    "has an unfinished enable; run asuite service enable --apply to finish it, then retry"
                },
            ));
        }
        Some(existing) if current == existing.after => {}
        Some(_) => return Err(refuse(&unit, CHANGED)),
        None => {
            return Err(refuse(
                &unit,
                "was not enabled from this suite home; run asuite service enable --apply first",
            ));
        }
    }
    // systemd answers from its cached definition until daemon-reload, so an
    // applied restart reloads before checking the source and drop-ins.
    if apply && manager == Manager::Systemd {
        // A running job from a foreign fragment must be refused before a
        // reload could switch the label to the asuite file under it.
        confirm_source(manager, &unit)?;
        run_commands(&[systemd::reload()])?;
        recheck(
            &unit,
            &manager.unit_root(paths.user_home),
            identity,
            &current,
        )?;
    }
    let probe = manager.probe();
    check_manager(&probe, &unit)?;
    if !probe.loaded_from(&unit) {
        return Err(refuse(
            &unit,
            "is not loaded by the service manager; run asuite service enable --apply",
        ));
    }
    if manager == Manager::Systemd {
        check_drop_ins(&unit)?;
    }
    let command = manager.restart();
    if apply {
        // The probes ran in between: recheck right before dispatch.
        recheck(
            &unit,
            &manager.unit_root(paths.user_home),
            identity,
            &current,
        )?;
        run_commands(std::slice::from_ref(&command))?;
    }
    Ok(Plan {
        action: "restart",
        manager,
        unit,
        change: "restart",
        text: None,
        commands: if manager == Manager::Systemd {
            vec![systemd::reload(), command]
        } else {
            vec![command]
        },
        applied: apply,
        warnings: Vec::new(),
    })
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub manager: Manager,
    pub unit: PathBuf,
    pub present: bool,
    /// Whether the unit on disk is what `enable` writes.
    pub matches: bool,
    /// What the manager reports for the label.
    pub loaded: Probe,
    pub services: Vec<Service>,
}

/// Read-only service state.
pub fn status(paths: &Paths<'_>, manager: Manager, catalog: &Catalog) -> Result<Status> {
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, &manager.unit_root(paths.user_home))?;
    let current = read_unit(&unit)?;
    let expected = Image::new(
        manager.unit_text(paths.suite_home, paths.search_path, paths.hub_home),
        0o644,
    );
    let loaded = manager.probe();
    Ok(Status {
        manager,
        present: current.bytes.is_some(),
        matches: current == expected,
        unit,
        loaded,
        services: load_config(paths.suite_home, catalog)?,
    })
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

struct Slot {
    service: Service,
    child: Option<Child>,
    started: Instant,
    next_start: Instant,
    backoff: Duration,
}

/// Open `<suite home>/logs/<name>` for append without following a link or
/// blocking on a FIFO, and accept only a regular file.
fn open_log(suite_home: &Path, name: &str) -> io::Result<fs::File> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    let logs = suite_home.join("logs");
    match fs::create_dir(&logs) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    // Open the logs directory without following a link, then the file
    // relative to that descriptor, so neither component can be redirected.
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&logs)?;
    let file =
        CString::new(name.as_bytes()).map_err(|_| io::Error::other("log name contains NUL"))?;
    // SAFETY: openat on a valid directory descriptor and NUL-terminated name.
    let fd = unsafe {
        libc::openat(
            std::os::fd::AsRawFd::as_raw_fd(&directory),
            file.as_ptr(),
            libc::O_WRONLY
                | libc::O_APPEND
                | libc::O_CREAT
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd was just returned by openat and is owned here.
    let log = unsafe { fs::File::from_raw_fd(fd) };
    if !log.metadata()?.file_type().is_file() {
        return Err(io::Error::other(format!(
            "the log {name} is not a regular file"
        )));
    }
    Ok(log)
}

fn spawn(service: &Service, suite_home: &Path) -> io::Result<Child> {
    let log = open_log(suite_home, &format!("service-{}.log", service.name))?;
    Command::new(&service.program)
        .args(&service.args)
        .current_dir(suite_home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
}

/// Start every declared service and restart one that exits, until SIGTERM
/// or SIGINT. Backoff starts at 1 s, doubles up to 60 s, and
/// resets after 60 s of uptime.
pub fn run(services: Vec<Service>, suite_home: &Path) -> Result<()> {
    // launchd is given no log path; the runner opens its own log with the
    // same guards as a child log. systemd keeps the journal.
    if cfg!(target_os = "macos")
        && let Ok(log) = open_log(suite_home, "service.log")
    {
        use std::os::fd::AsRawFd;
        // SAFETY: dup2 onto the standard descriptors of this process.
        unsafe {
            libc::dup2(log.as_raw_fd(), 1);
            libc::dup2(log.as_raw_fd(), 2);
        }
    }
    let first_backoff = Duration::from_secs(1);
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let now = Instant::now();
    let mut slots: Vec<Slot> = services
        .into_iter()
        .map(|service| Slot {
            service,
            child: None,
            started: now,
            next_start: now,
            backoff: first_backoff,
        })
        .collect();
    eprintln!("asuite service: running {} declared services", slots.len());
    while !STOP.load(Ordering::SeqCst) {
        let now = Instant::now();
        for slot in &mut slots {
            if let Some(child) = slot.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                slot.child = None;
                if slot.started.elapsed() >= STABLE_UPTIME {
                    slot.backoff = first_backoff;
                }
                slot.next_start = now + slot.backoff;
                eprintln!(
                    "asuite service: {} exited ({status}); restarting in {:?}",
                    slot.service.name, slot.backoff
                );
                slot.backoff = (slot.backoff * 2).min(MAX_BACKOFF);
            }
            if slot.child.is_none() && now >= slot.next_start {
                match spawn(&slot.service, suite_home) {
                    Ok(child) => {
                        slot.started = now;
                        slot.child = Some(child);
                    }
                    Err(error) => {
                        eprintln!(
                            "asuite service: {} could not start {}: {error}; retrying in {:?}",
                            slot.service.name,
                            slot.service.program.display(),
                            slot.backoff
                        );
                        slot.next_start = now + slot.backoff;
                        slot.backoff = (slot.backoff * 2).min(MAX_BACKOFF);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for slot in &mut slots {
        if let Some(child) = slot.child.as_mut() {
            // SAFETY: signalling our own child by its pid.
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    for slot in &mut slots {
        if let Some(child) = slot.child.as_mut() {
            while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    eprintln!("asuite service: stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recover_staged_removes_only_asuite_staging_links() {
        let root = std::env::temp_dir().join(format!("asuite-staged-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let unit = root.join("systemd/user").join(systemd::UNIT);
        let wants = systemd::install_link(&unit).parent().unwrap().to_path_buf();
        fs::create_dir_all(&wants).unwrap();
        let staged = wants.join(".agent-suite.service.42.tmp");
        let other = wants.join("other.tmp");
        let elsewhere = wants.join(".agent-suite.service.43.tmp");
        std::os::unix::fs::symlink(&unit, &staged).unwrap();
        std::os::unix::fs::symlink(&unit, &other).unwrap();
        std::os::unix::fs::symlink(root.join("x"), &elsewhere).unwrap();
        assert!(is_staged(&staged, &unit));
        recover_staged(&unit).unwrap();
        assert!(fs::symlink_metadata(&staged).is_err());
        assert!(fs::symlink_metadata(&other).is_ok());
        assert!(fs::symlink_metadata(&elsewhere).is_ok());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn log_open_refuses_a_symlinked_logs_directory() {
        let root = std::env::temp_dir().join(format!("asuite-logs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let suite = root.join("suite");
        let outside = root.join("outside");
        fs::create_dir_all(&suite).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, suite.join("logs")).unwrap();
        assert!(open_log(&suite, "service.log").is_err());
        assert!(!outside.join("service.log").exists());
        fs::remove_file(suite.join("logs")).unwrap();
        assert!(open_log(&suite, "service.log").is_ok());
        fs::remove_dir_all(&root).unwrap();
    }

    fn catalog() -> Catalog {
        Catalog::parse(
            r#"version = 1
[[tools]]
id = "acon"
kind = "release"
source = "example/acon"
binaries = ["acon"]
[[tools]]
id = "asuite"
kind = "release"
source = "example/asuite"
binaries = ["asuite"]
"#,
        )
        .unwrap()
    }

    fn parse(text: &str) -> Result<Vec<Service>> {
        parse_config(
            Path::new("/s/config.toml"),
            text,
            Path::new("/s"),
            &catalog(),
        )
    }

    #[test]
    fn declared_address_is_substituted_and_kept() {
        let services = parse(
            r#"version = 1
[[services]]
name = "console"
tool = "acon"
args = ["serve", "--host", "{host}", "--port", "{port}", "--origin", "http://{address}"]
address = "127.0.0.1:4317"
"#,
        )
        .unwrap();
        assert_eq!(services[0].program, Path::new("/s/bin/acon"));
        assert_eq!(
            services[0].args,
            [
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "4317",
                "--origin",
                "http://127.0.0.1:4317"
            ]
        );
        assert_eq!(services[0].address.as_deref(), Some("127.0.0.1:4317"));
    }

    #[test]
    fn invalid_declarations_are_refused() {
        for (text, needle) in [
            (
                "version = 1\n[[services]]\nname = \"x\"\ntool = \"asuite\"",
                "recursively",
            ),
            ("version = 2", "unsupported version"),
            ("version = 1\nextra = 1", "unknown field"),
            (
                "version = 1\n[[services]]\nname = \"x\"\ntool = \"nope\"",
                "not a catalog tool",
            ),
            (
                "version = 1\n[[services]]\nname = \"Bad\"\ntool = \"acon\"",
                "must match",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\n[[services]]\nname = \"a\"\ntool = \"acon\"",
                "declared twice",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\naddress = \"0.0.0.0:80\"",
                "loopback",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\naddress = \"127.0.0.1:0\"",
                "non-zero port",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\naddress = \"127.0.0.1:1\"\n[[services]]\nname = \"b\"\ntool = \"acon\"\naddress = \"127.0.0.1:1\"",
                "already declared",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\nargs = [\"a\\u0000b\"]",
                "NUL character",
            ),
            (
                "version = 1\n[[services]]\nname = \"a\"\ntool = \"acon\"\nargs = [\"{address}\"]",
                "address is not set",
            ),
        ] {
            let error = parse(text).unwrap_err().to_string();
            assert!(error.contains(needle), "{text}: {error}");
            assert!(error.starts_with("/s/config.toml: "), "{error}");
        }
    }

    #[test]
    fn interrupted_enable_is_recognised_at_either_end() {
        let before = Image::new("old", 0o644);
        let after = Image::new("new", 0o644);
        let mut record = Receipt {
            version: 1,
            target: target(Path::new("/h/unit")),
            intent: "x".into(),
            before: before.clone(),
            after: after.clone(),
            owner: None,
            pending: None,
        };
        assert!(!owned(&before, &record).unwrap());
        record.pending = Some(Pending {
            kind: Operation::Apply,
            start: receipt::image_digest(&before).unwrap(),
            result: receipt::image_digest(&after).unwrap(),
        });
        assert!(owned(&before, &record).unwrap());
        assert!(owned(&after, &record).unwrap());
        assert!(!owned(&Image::new("edited", 0o644), &record).unwrap());
    }

    #[test]
    fn units_name_the_stable_launcher() {
        let suite = Path::new("/h/.agenthub/suite");
        for manager in [Manager::Launchd, Manager::Systemd] {
            let text = manager.unit_text(suite, "/opt/bun/bin:/usr/bin", Some(Path::new("/h/hub")));
            assert!(text.contains("/opt/bun/bin:/usr/bin"), "{text}");
            assert!(
                text.contains("AGENTHUB_HOME") && text.contains("/h/hub"),
                "{text}"
            );
            assert!(text.contains("/h/.agenthub/suite/bin/asuite"), "{text}");
            assert!(!text.contains("pkgs/"), "{text}");
        }
        assert!(
            Manager::Systemd
                .unit_text(suite, "/usr/bin", None)
                .contains("Restart=always")
        );
        assert!(
            !Manager::Systemd
                .unit_text(suite, "/usr/bin", None)
                .contains("WorkingDirectory")
        );
        assert!(
            Manager::Launchd
                .unit_text(suite, "/usr/bin", None)
                .contains("<key>KeepAlive</key>")
        );
    }
}
