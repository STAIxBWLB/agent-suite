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
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(config_error(&file, error)),
    };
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
        if catalog.get(&service.tool).is_none() {
            return Err(config_error(
                file,
                format!("{key}.tool {} is not a catalog tool", service.tool),
            ));
        }
        if let Some(address) = &service.address {
            let parsed: SocketAddr = address.parse().map_err(|_| {
                config_error(
                    file,
                    format!("{key}.address {address} is not an IP:port literal"),
                )
            })?;
            if !parsed.ip().is_loopback() || parsed.port() == 0 {
                return Err(config_error(
                    file,
                    format!(
                        "{key}.address {address} must be a loopback address with a non-zero port"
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

    pub fn unit_path(self, user_home: &Path) -> PathBuf {
        match self {
            Self::Launchd => launchd::unit_path(user_home),
            Self::Systemd => systemd::unit_path(user_home),
        }
    }

    /// The unit runs the stable launcher, never a versioned path.
    /// `search_path` becomes the service's `PATH`, so tool launchers find
    /// the runtimes they found in the shell that ran `enable`.
    pub fn unit_text(self, suite_home: &Path, search_path: &str) -> String {
        let launcher = suite_home.join("bin/asuite");
        match self {
            Self::Launchd => launchd::unit_text(&launcher, suite_home, search_path),
            Self::Systemd => systemd::unit_text(&launcher, suite_home, search_path),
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

    /// Whether the manager has the service loaded; `None` when it could
    /// not be asked or its answer is not recognised.
    pub fn probe(self) -> Option<bool> {
        let command = match self {
            Self::Launchd => launchd::loaded(uid()),
            Self::Systemd => systemd::loaded(),
        };
        let output = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        match self {
            Self::Launchd if output.status.success() => Some(true),
            Self::Launchd if stderr.contains("Could not find service") => Some(false),
            Self::Launchd => None,
            Self::Systemd if !output.status.success() => None,
            Self::Systemd => match stdout.trim() {
                "loaded" => Some(true),
                "not-found" => Some(false),
                _ => None,
            },
        }
    }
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

/// Refuse a unit path that is, or sits under, a symlink below the user home.
fn check_path(unit: &Path, user_home: &Path) -> Result<()> {
    let mut path = unit;
    while path != user_home && path.starts_with(user_home) {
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
    match fs::read(unit) {
        Ok(bytes) if bytes.len() > receipt::CONFIG_LIMIT => Err(refuse(
            unit,
            "is larger than a receipt can restore; move it aside, then retry",
        )),
        Ok(bytes) => Ok(Image::new(bytes, fs::metadata(unit)?.mode() & 0o7777)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Image::absent()),
        Err(error) => Err(refuse(unit, &format!("cannot be read: {error}"))),
    }
}

/// Write `image` to `unit` through a temporary file and a rename.
fn write_unit(unit: &Path, image: &Image) -> Result<()> {
    let Some(bytes) = image.decode()? else {
        return match fs::remove_file(unit) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    };
    let directory = unit.parent().ok_or("unit path has no parent")?;
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(
        ".{}.asuite-{}",
        unit.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("unit"),
        std::process::id()
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(image.mode)
        .open(&temporary)?;
    file.set_permissions(fs::Permissions::from_mode(image.mode))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, unit).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })?;
    Ok(())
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
        let status = Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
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

/// Republish `image` only if the unit still holds `expected`.
fn publish(unit: &Path, expected: &Image, image: &Image) -> Result<()> {
    if read_unit(unit)? != *expected {
        return Err(refuse(unit, CHANGED));
    }
    if expected != image {
        write_unit(unit, image)?;
    }
    Ok(())
}

/// Preview or apply `enable`.
pub fn enable(paths: &Paths<'_>, manager: Manager, apply: bool) -> Result<Plan> {
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, paths.user_home)?;
    let text = manager.unit_text(paths.suite_home, paths.search_path);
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
        _ => {}
    }
    let change = if current == after {
        "unchanged"
    } else if current.bytes.is_none() {
        "add"
    } else {
        "replace"
    };
    let mut plan = Plan {
        action: "enable",
        manager,
        unit: unit.clone(),
        change,
        text: Some(text),
        commands: manager.load(&unit),
        applied: false,
        warnings: Vec::new(),
    };
    if !apply {
        return Ok(plan);
    }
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
    fs::create_dir_all(&receipts)?;
    let written = receipt::write_receipt(&receipt_file, &receipt_image, Some(&record))?;
    publish(&unit, &current, &after)?;
    record.pending = None;
    receipt::write_receipt(&receipt_file, &written, Some(&record))?;
    fs::create_dir_all(paths.suite_home.join("logs"))?;
    run_commands(&plan.commands)?;
    plan.applied = true;
    Ok(plan)
}

/// Preview or apply `disable`.
pub fn disable(paths: &Paths<'_>, manager: Manager, apply: bool) -> Result<Plan> {
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, paths.user_home)?;
    let current = read_unit(&unit)?;
    let receipt_file = receipt::receipt_path(&paths.suite_home.join("receipts"), &target(&unit))?;
    let (receipt_image, existing) = receipt::read_receipt(&receipt_file, &target(&unit))?;
    let mut commands = manager.unload();
    if manager == Manager::Systemd {
        commands.push(systemd::reload());
    }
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
        return Ok(plan);
    };
    if !owned(&current, &existing)? {
        return Err(refuse(&unit, CHANGED));
    }
    plan.change = if existing.before.bytes.is_none() {
        "remove"
    } else {
        "restore"
    };
    if !apply {
        return Ok(plan);
    }
    // Unload must succeed unless the manager says the service is not loaded;
    // otherwise the unit and receipt stay so a retry can unload it.
    let (unload, reload) = plan.commands.split_at(manager.unload().len());
    if manager.probe() != Some(false) {
        run_commands(unload).map_err(|error| {
            format!("{error}; the unit and its receipt were kept, retry disable once the service manager answers")
        })?;
    }
    existing.pending = Some(Pending {
        kind: Operation::Undo,
        start: receipt::image_digest(&current)?,
        result: receipt::image_digest(&existing.before)?,
    });
    let written = receipt::write_receipt(&receipt_file, &receipt_image, Some(&existing))?;
    publish(&unit, &current, &existing.before)?;
    receipt::write_receipt(&receipt_file, &written, None)?;
    if let Err(error) = run_commands(reload) {
        plan.warnings.push(error.to_string());
    }
    plan.applied = true;
    Ok(plan)
}

/// Preview or apply `restart`. Only a unit this suite home enabled, and
/// that is unchanged since, is restarted.
pub fn restart(paths: &Paths<'_>, manager: Manager, apply: bool) -> Result<Plan> {
    let unit = manager.unit_path(paths.user_home);
    check_path(&unit, paths.user_home)?;
    let current = read_unit(&unit)?;
    let receipt_file = receipt::receipt_path(&paths.suite_home.join("receipts"), &target(&unit))?;
    match receipt::read_receipt(&receipt_file, &target(&unit))?.1 {
        Some(existing) if current == existing.after => {}
        Some(_) => return Err(refuse(&unit, CHANGED)),
        None => {
            return Err(refuse(
                &unit,
                "was not enabled from this suite home; run asuite service enable --apply first",
            ));
        }
    }
    let command = manager.restart();
    if apply {
        run_commands(std::slice::from_ref(&command))?;
    }
    Ok(Plan {
        action: "restart",
        manager,
        unit,
        change: "restart",
        text: None,
        commands: vec![command],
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
    /// `None` when the manager could not be asked.
    pub loaded: Option<bool>,
    pub services: Vec<Service>,
}

/// Read-only service state.
pub fn status(paths: &Paths<'_>, manager: Manager, catalog: &Catalog) -> Result<Status> {
    let unit = manager.unit_path(paths.user_home);
    let current = read_unit(&unit)?;
    let expected = Image::new(
        manager.unit_text(paths.suite_home, paths.search_path),
        0o644,
    );
    let loaded = manager.probe();
    Ok(Status {
        manager,
        present: current.bytes.is_some(),
        matches: current.bytes == expected.bytes,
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

fn spawn(service: &Service, suite_home: &Path) -> io::Result<Child> {
    let logs = suite_home.join("logs");
    fs::create_dir_all(&logs)?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(logs.join(format!("service-{}.log", service.name)))?;
    Command::new(&service.program)
        .args(&service.args)
        .current_dir(suite_home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
}

/// Start every declared service and restart one that exits, until SIGTERM
/// or SIGINT. Backoff starts at `first_backoff`, doubles up to 60 s, and
/// resets after 60 s of uptime.
pub fn run(services: Vec<Service>, suite_home: &Path, first_backoff: Duration) -> Result<()> {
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

    fn catalog() -> Catalog {
        Catalog::parse(
            r#"version = 1
[[tools]]
id = "acon"
kind = "release"
source = "example/acon"
binaries = ["acon"]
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
            let text = manager.unit_text(suite, "/opt/bun/bin:/usr/bin");
            assert!(text.contains("/opt/bun/bin:/usr/bin"), "{text}");
            assert!(text.contains("/h/.agenthub/suite/bin/asuite"), "{text}");
            assert!(!text.contains("pkgs/"), "{text}");
        }
        assert!(
            Manager::Systemd
                .unit_text(suite, "/usr/bin")
                .contains("Restart=always")
        );
        assert!(
            !Manager::Systemd
                .unit_text(suite, "/usr/bin")
                .contains("WorkingDirectory")
        );
        assert!(
            Manager::Launchd
                .unit_text(suite, "/usr/bin")
                .contains("<key>KeepAlive</key>")
        );
    }
}
