use super::Context;
use semver::Version;
use std::{
    collections::BTreeMap,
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
    let _lease = process::lease(&locked, id, &version)?;
    drop(locked);
    let pinned = pin_started.map(|_| Instant::now());
    let backend =
        snapshot::backend(store, tool, &version).map_err(|error| runtime_error(id, error))?;
    let backend_ready = pinned.map(|_| Instant::now());
    let captured = match snapshot::load(store, id, &version) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!(
                "{id} {version}: cannot load the MCP snapshot: {error}; relaying directly; recapture with `{}`",
                recapture_command(id)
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
    suite_shim::run(&backend, captured, idle_timeout, |detail| {
        let current = activate::pointer(store, id, "current").ok().flatten();
        let next_step = match current {
            Some(current) if current == version => {
                format!("recapture with `{}`", recapture_command(id))
            }
            Some(current) => format!("restart the session to use current {id} {current}"),
            None => "check the active version with `asuite list` before restarting the session"
                .to_owned(),
        };
        eprintln!("{id} {version}: MCP snapshot differs from the backend ({detail}); {next_step}");
        if let Err(error) = snapshot::mark_stale(store, id, &version, detail) {
            eprintln!("{id} {version}: cannot record stale MCP snapshot: {error}");
        }
    })
    .map_err(|error| runtime_error(id, error))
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
            && let Err(error) = snapshot::ensure(&context.store, tool, version)
        {
            eprintln!(
                "{id} {version}: MCP snapshot capture failed: {error}; run asuite sync --tools {id} --apply to retry"
            );
        }
    }
}

pub(super) fn doctor(context: &Context, json: bool) -> Result<()> {
    #[derive(serde::Serialize)]
    struct StaleSnapshot {
        tool: String,
        version: Version,
        next_step: String,
    }

    let current = activate::current_versions(&context.store)?;
    let mut stale = Vec::new();
    for (id, version) in current {
        let marker = snapshot::stale_path(&context.store, &id, &version);
        if marker.try_exists()? {
            stale.push(StaleSnapshot {
                next_step: recapture_command(&id),
                tool: id,
                version,
            });
        }
    }
    if json {
        return super::write_json(&stale);
    }
    if stale.is_empty() {
        println!("No stale MCP snapshots.");
    }
    for snapshot in stale {
        println!(
            "{} {}: stale MCP snapshot; recapture with `{}`",
            snapshot.tool, snapshot.version, snapshot.next_step
        );
    }
    Ok(())
}

fn recapture_command(id: &str) -> String {
    format!("asuite sync --tools {id} --apply")
}
