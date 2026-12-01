use super::Context;
use semver::Version;
use std::{collections::BTreeMap, time::Duration};
use suite_catalog::{Result, activate, process, snapshot};

pub(super) fn run(context: &Context, id: &str) -> Result<()> {
    let tool = context
        .catalog
        .get(id)
        .ok_or_else(|| format!("unknown MCP tool {id}; select a catalog tool"))?;
    let locked = context.store.lock()?;
    let version = activate::pointer(&context.store, id, "current")?
        .ok_or_else(|| format!("{id} has no active version; run asuite install {id}"))?;
    let backend = snapshot::backend(&context.store, tool, &version)?;
    let captured = match snapshot::load(&context.store, id, &version) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("{id} {version}: cannot load the MCP snapshot: {error}; relaying directly");
            None
        }
    };
    let _lease = process::lease(&locked, id, &version)?;
    drop(locked);

    let idle_timeout = tool.idle_stop.then_some(Duration::from_secs(600));
    suite_shim::run(&backend, captured, idle_timeout, |detail| {
        eprintln!("{id} {version}: MCP snapshot differs from the backend ({detail})");
        if let Err(error) = snapshot::mark_stale(&context.store, id, &version, detail) {
            eprintln!("{id} {version}: cannot record stale MCP snapshot: {error}");
        }
    })
}

pub(super) fn capture(context: &Context, versions: &BTreeMap<String, Version>) {
    for (id, version) in versions {
        if let Some(tool) = context.catalog.get(id)
            && let Err(error) = snapshot::ensure(&context.store, tool, version)
        {
            eprintln!(
                "{id} {version}: MCP snapshot capture failed: {error}; run asuite sync --tools {id} --apply to retry"
            );
        }
    }
}

pub(super) fn doctor(context: &Context, json: bool) -> Result<()> {
    let mut stale = Vec::new();
    for root in process::roots(&context.store)? {
        let marker = snapshot::stale_path(&context.store, &root.id, &root.version);
        if marker.try_exists()? {
            stale.push((root.id, root.version));
        }
    }
    if json {
        return super::write_json(&stale);
    }
    if stale.is_empty() {
        println!("No stale MCP snapshots.");
    }
    for (id, version) in stale {
        println!("{id} {version}: stale MCP snapshot");
    }
    Ok(())
}
