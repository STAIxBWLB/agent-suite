use super::Context;
use semver::Version;
use std::{
    collections::BTreeMap,
    io::{Read, Seek, SeekFrom, Write},
    os::{
        fd::AsFd,
        unix::fs::{OpenOptionsExt, PermissionsExt},
    },
    path::PathBuf,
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

/// Socket file name inside a private capture home.
const CAPTURE_SOCKET: &str = "s.sock";
/// Bytes of a capture backend's log kept beside a failed snapshot.
const LOG_TAIL: u64 = 64 * 1024;

/// Read at most the last [`LOG_TAIL`] bytes of `log`, naming what was left
/// out. The backend may still be appending, so the read is bounded too.
fn read_tail(log: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let mut log = std::fs::File::open(log)?;
    let skip = log.metadata()?.len().saturating_sub(LOG_TAIL);
    let mut out = Vec::new();
    if skip > 0 {
        writeln!(out, "[backend log: first {skip} bytes omitted]")?;
        log.seek(SeekFrom::Start(skip))?;
    }
    log.take(LOG_TAIL).read_to_end(&mut out)?;
    Ok(out)
}

/// Write the backend's capture diagnostics to the private `kept` file.
/// Returns whether anything was kept, and a failure to write the log tail
/// after the diagnostic (which then stays). A missing or unreadable backend
/// log is not a failure: there is just nothing to copy.
fn keep_details(
    kept: &std::path::Path,
    detail: &str,
    log: Option<&std::path::Path>,
) -> std::io::Result<(bool, Option<std::io::Error>)> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(kept)?;
    // The create mode passes through the umask; keep it 0600.
    file.set_permissions(PermissionsExt::from_mode(0o600))?;
    if !detail.is_empty() {
        writeln!(file, "{detail}")?;
    }
    let tail = log.and_then(|log| read_tail(log).ok()).unwrap_or_default();
    let failure = file.write_all(&tail).and_then(|()| file.flush()).err();
    Ok((
        !detail.is_empty() || (!tail.is_empty() && failure.is_none()),
        failure,
    ))
}

/// The warning's pointer to the kept details, or why they could not be kept.
fn details_note(
    kept: &std::path::Path,
    written: std::io::Result<(bool, Option<std::io::Error>)>,
) -> String {
    let failure = match written {
        Ok((true, None)) => return format!("; details: {}", kept.display()),
        Ok((true, Some(error))) => {
            return format!(
                "; details: {} (copying the backend log into it failed: {error})",
                kept.display()
            );
        }
        Ok((false, None)) => None,
        Ok((false, Some(error))) | Err(error) => Some(error),
    };
    let _ = std::fs::remove_file(kept);
    failure.map_or_else(String::new, |error| {
        format!(
            "; could not keep the details in {}: {error}",
            kept.display()
        )
    })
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
                    let Some(env_allowlist) = shared else {
                        return Ok(suite_shim::capture(backend, None)?.0);
                    };
                    // Each capture pass (one working directory each) gets its own
                    // private suite home, so its own backend process: stability is
                    // then checked across processes, never on the live shared socket.
                    // Each home keeps the backends capture started there; dropping
                    // one kills its process group and reaps it.
                    type Home = (PathBuf, tempfile::TempDir, Vec<suite_mux::OwnedBackend>);
                    let homes = std::cell::RefCell::new(Vec::<Home>::new());
                    let kept = snapshot::capture_log_path(&context.store, id, version);
                    let version = version.to_string();
                    let connect = |cwd: &std::path::Path| {
                        let mut homes = homes.borrow_mut();
                        let index = match homes.iter().position(|(dir, _, _)| dir == cwd) {
                            Some(index) => index,
                            None => {
                                // /tmp keeps the socket path short; 0700 under any umask.
                                let home = tempfile::Builder::new()
                                    .prefix("asc")
                                    .permissions(PermissionsExt::from_mode(0o700))
                                    .tempdir_in("/tmp")?;
                                // The umask can clear bits from the requested mode.
                                std::fs::set_permissions(
                                    home.path(),
                                    PermissionsExt::from_mode(0o700),
                                )?;
                                homes.push((cwd.to_path_buf(), home, Vec::new()));
                                homes.len() - 1
                            }
                        };
                        // A fixed short socket name keeps the path within sockaddr_un
                        // for any tool ID and version; the hello carries both.
                        let (stream, owned) = suite_mux::connect_or_start_at(
                            &homes[index].1.path().join(CAPTURE_SOCKET),
                            id,
                            &version,
                            &backend.program,
                            env_allowlist,
                            Duration::from_secs(1),
                            lease,
                            cwd,
                        )?;
                        homes[index].2.extend(owned);
                        Ok(stream)
                    };
                    let captured = suite_shim::capture(backend, Some(&connect));
                    // Stop capture's backends on success, failure or timeout,
                    // before their logs are read and their homes removed.
                    for (_, _, owned) in homes.borrow_mut().iter_mut() {
                        owned.clear();
                    }
                    let (snapshot, socket_error) = captured?;
                    let _ = std::fs::remove_file(&kept);
                    if let Some(error) = socket_error {
                        // Backend-supplied text (error details, the private homes'
                        // log) goes to a private file; stderr gets the summary.
                        let (summary, detail) = error.split_once('\n').unwrap_or((&error, ""));
                        let log = homes.borrow().last().map(|(_, home, _)| {
                            home.path().join(CAPTURE_SOCKET).with_extension("log")
                        });
                        let log = details_note(&kept, keep_details(&kept, detail, log.as_deref()));
                        eprintln!(
                            "{id} {version}: shared MCP capture failed: {summary}{log}; shared sessions skip snapshot verification until `asuite sync --tools {id} --apply` recaptures it"
                        );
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

#[cfg(test)]
mod tests {
    use super::{LOG_TAIL, details_note, keep_details, read_tail};

    #[test]
    fn capture_details_write_failure_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("missing/capture.log");
        let note = details_note(&kept, keep_details(&kept, "detail", None));
        assert!(
            note.starts_with(&format!(
                "; could not keep the details in {}: ",
                kept.display()
            )),
            "{note}"
        );

        let kept = dir.path().join("capture.log");
        let note = details_note(&kept, keep_details(&kept, "detail", None));
        assert_eq!(note, format!("; details: {}", kept.display()));
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "detail\n");

        let empty = dir.path().join("empty.log");
        assert_eq!(details_note(&empty, keep_details(&empty, "", None)), "");
        assert!(!empty.exists());
    }

    #[test]
    fn capture_log_copy_keeps_a_bounded_tail() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("s.log");
        let mut text = vec![b'a'; 10];
        text.extend(std::iter::repeat_n(b'b', LOG_TAIL as usize));
        std::fs::write(&log, &text).unwrap();
        let out = String::from_utf8(read_tail(&log).unwrap()).unwrap();
        let (note, tail) = out.split_once('\n').unwrap();
        assert_eq!(note, "[backend log: first 10 bytes omitted]");
        assert_eq!(tail.len() as u64, LOG_TAIL);
        assert!(tail.bytes().all(|byte| byte == b'b'));

        std::fs::write(&log, "short").unwrap();
        assert_eq!(read_tail(&log).unwrap(), b"short");
    }

    #[test]
    fn log_tail_write_failure_keeps_the_diagnostic_and_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("capture.log");
        std::fs::write(&kept, "detail\n").unwrap();
        let failure = std::io::Error::other("disk full");
        let note = details_note(&kept, Ok((true, Some(failure))));
        assert_eq!(
            note,
            format!(
                "; details: {} (copying the backend log into it failed: disk full)",
                kept.display()
            )
        );
        assert!(kept.exists());

        let note = details_note(&kept, Ok((false, Some(std::io::Error::other("disk full")))));
        assert_eq!(
            note,
            format!(
                "; could not keep the details in {}: disk full",
                kept.display()
            )
        );
        assert!(!kept.exists());
    }
}
