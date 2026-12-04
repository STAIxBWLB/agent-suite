use super::Context;
use semver::Version;
use std::{
    collections::BTreeMap,
    os::fd::AsFd,
    time::{Duration, Instant},
};
use suite_catalog::{Result, activate, catalog::Catalog, process, snapshot, store::Store};

pub(super) struct StartupProfile {
    pub home_us: u128,
    pub catalog_us: u128,
}

pub(super) fn run(
    store: &Store,
    catalog: &Catalog,
    id: &str,
    profile: Option<StartupProfile>,
) -> Result<()> {
    let tool = catalog
        .get(id)
        .ok_or_else(|| format!("unknown MCP tool {id}; select a catalog tool"))?;
    if !tool.uses_mcp_shim() {
        return Err(format!(
            "{id} requires its direct MCP launcher; run `asuite sync --tools {id} --apply`"
        )
        .into());
    }
    let pin_started = profile.as_ref().map(|_| Instant::now());
    let locked = store.lock()?;
    let version = activate::pointer(store, id, "current")?
        .ok_or_else(|| format!("{id} has no active version; run asuite install {id}"))?;
    let lease = process::lease(&locked, id, &version)?;
    drop(locked);
    let pinned = pin_started.map(|_| Instant::now());
    let (backend, shared_env) =
        snapshot::backend(store, tool, &version).map_err(|error| runtime_error(id, error))?;
    let backend_ready = pinned.map(|_| Instant::now());
    let captured = match snapshot::load(store, id, &version) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!(
                "{id} {version}: cannot load the MCP snapshot: {error}; relaying directly; recapture with `{}`",
                snapshot::recapture_command(id)
            );
            None
        }
    };
    if let (Some(profile), Some(pin_started), Some(pinned), Some(backend_ready)) =
        (profile, pin_started, pinned, backend_ready)
    {
        eprintln!(
            "asuite-shim-profile {}",
            serde_json::json!({
                "home_us":profile.home_us,
                "catalog_us":profile.catalog_us,
                "pin_us":(pinned - pin_started).as_micros(),
                "backend_us":(backend_ready - pinned).as_micros(),
                "snapshot_us":backend_ready.elapsed().as_micros()
            })
        );
    }

    let idle_timeout = tool.idle_stop.then_some(Duration::from_secs(600));
    let on_stale = |detail: &str| {
        let current = activate::pointer(store, id, "current").ok().flatten();
        let next_step = match current {
            Some(current) if current == version => {
                format!("recapture with `{}`", snapshot::recapture_command(id))
            }
            Some(current) => format!("restart the session to use current {id} {current}"),
            None => "check the active version with `asuite list` before restarting the session"
                .to_owned(),
        };
        eprintln!("{id} {version}: MCP snapshot differs from the backend ({detail}); {next_step}");
        if let Err(error) = snapshot::mark_stale(store, id, &version, detail) {
            eprintln!("{id} {version}: cannot record stale MCP snapshot: {error}");
        }
    };
    let result = if let Some(env_allowlist) = shared_env {
        let shared_version = version.to_string();
        suite_shim::run_shared(&backend, captured, idle_timeout, on_stale, || {
            suite_mux::connect_or_start(
                store.home(),
                id,
                &shared_version,
                &backend.program,
                &env_allowlist,
                Duration::from_secs(600),
                lease.as_fd(),
                &std::env::current_dir()?,
            )
        })
    } else {
        suite_shim::run(&backend, captured, idle_timeout, on_stale)
    };
    result.map_err(|error| runtime_error(id, error))
}

fn runtime_error(
    id: &str,
    error: Box<dyn std::error::Error + Send + Sync>,
) -> Box<dyn std::error::Error + Send + Sync> {
    if error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::InvalidData)
    {
        return format!(
            "{id}: {error}; send MCP frames no larger than 8 MiB and restart the session"
        )
        .into();
    }
    format!("{id}: {error}; inspect the installed launcher or review host registration with `asuite sync --tools {id}` before applying changes").into()
}

pub(super) fn capture(context: &Context, versions: &BTreeMap<String, Version>) {
    for (id, version) in versions {
        if let Some(tool) = context.catalog.get(id)
            && tool.uses_mcp_shim()
            && let Err(error) = snapshot::ensure(
                &context.store,
                tool,
                version,
                |backend, shared, lease| {
                    let stdio_only = |reason: &str| {
                        eprintln!(
                            "{id} {version}: shared MCP capture failed: {reason}; shared sessions skip snapshot verification until `asuite sync --tools {id} --apply` recaptures it"
                        );
                    };
                    let Some(env_allowlist) = shared else {
                        return Ok(suite_shim::capture(backend, None)?.0);
                    };
                    // A private suite home keeps capture off the live shared socket;
                    // /tmp keeps its socket path short whatever the suite home is.
                    // The socket home must be 0700 whatever the umask is.
                    let private = match tempfile::Builder::new()
                        .prefix("asuite-capture-")
                        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
                        .tempdir_in("/tmp")
                    {
                        Ok(private) => private,
                        Err(error) => {
                            stdio_only(&format!(
                                "cannot create a private capture directory in /tmp: {error}"
                            ));
                            return Ok(suite_shim::capture(backend, None)?.0);
                        }
                    };
                    let version = version.to_string();
                    let connect = |cwd: &std::path::Path| {
                        // ponytail: a backend left idle by capture exits after one second.
                        suite_mux::connect_or_start(
                            private.path(),
                            id,
                            &version,
                            &backend.program,
                            env_allowlist,
                            Duration::from_secs(1),
                            lease,
                            cwd,
                        )
                    };
                    let (snapshot, socket_error) = suite_shim::capture(backend, Some(&connect))?;
                    if let Some(error) = socket_error {
                        // The private home and its backend log go away with capture.
                        let log = private
                            .path()
                            .join("run/mcp")
                            .join(id)
                            .join(format!("{version}.log"));
                        let tail = log_tail(&log);
                        if tail.is_empty() {
                            stdio_only(&error);
                        } else {
                            stdio_only(&format!("{error}; backend log: {tail}"));
                        }
                    }
                    Ok(snapshot)
                },
            )
        {
            eprintln!(
                "{id} {version}: MCP snapshot capture failed: {error}; run asuite sync --tools {id} --apply to retry"
            );
        }
    }
}

/// The last lines of a backend log, reading and printing at most 1 KiB.
fn log_tail(path: &std::path::Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    const LIMIT: u64 = 1024;
    let mut bytes = Vec::new();
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let start = file
        .seek(SeekFrom::End(0))
        .unwrap_or(0)
        .saturating_sub(LIMIT);
    if file.seek(SeekFrom::Start(start)).is_err()
        || file.take(LIMIT).read_to_end(&mut bytes).is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    lines[lines.len().saturating_sub(5)..].join(" | ")
}
