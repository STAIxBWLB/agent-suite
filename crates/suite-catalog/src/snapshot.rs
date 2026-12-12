use crate::{
    Result,
    catalog::Tool,
    manifest::Mcp,
    process,
    store::{Store, open_lock},
};
use semver::Version;
use std::{
    ffi::OsString,
    fs,
    io::Write,
    os::{
        fd::{AsFd, BorrowedFd},
        unix::fs::{DirBuilderExt, PermissionsExt},
    },
    path::PathBuf,
};
use suite_shim::{Backend, Snapshot};

fn snapshot_path(store: &Store, tool: &str, version: &Version) -> PathBuf {
    store
        .home()
        .join("snapshots")
        .join(tool)
        .join(format!("{version}.json"))
}

pub fn stale_path(store: &Store, tool: &str, version: &Version) -> PathBuf {
    store
        .home()
        .join("snapshots")
        .join(tool)
        .join(format!("{version}.stale"))
}

/// Where a failed shared capture keeps its private backend log.
pub fn capture_log_path(store: &Store, tool: &str, version: &Version) -> PathBuf {
    store
        .home()
        .join("snapshots")
        .join(tool)
        .join(format!("{version}.capture.log"))
}

pub fn mark_stale(store: &Store, tool: &str, version: &Version, detail: &str) -> Result<()> {
    let path = stale_path(store, tool, version);
    let directory = path.parent().ok_or("snapshot marker has no parent")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let temporary = tempfile::Builder::new()
        .prefix(".stale-")
        .tempfile_in(directory)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    temporary.as_file().write_all(detail.as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary.persist(&path)?;
    Ok(())
}

pub fn backend(
    store: &Store,
    tool: &Tool,
    version: &Version,
) -> Result<(Backend, Option<Vec<String>>)> {
    let receipt = store.read_receipt(&tool.id, version)?;
    let installed_mcp = receipt
        .manifest
        .as_ref()
        .and_then(|manifest| manifest.mcp.as_ref());
    let mcp = installed_mcp
        .or(tool.mcp.as_ref())
        .ok_or_else(|| format!("{} {version} does not declare an MCP server", tool.id))?;
    let shared_env = installed_mcp
        .filter(|mcp| mcp.shared)
        .map(|mcp| mcp.env.clone());
    Ok((
        backend_for(store, tool, version, &receipt, mcp)?,
        shared_env,
    ))
}

fn backend_for(
    store: &Store,
    tool: &Tool,
    version: &Version,
    receipt: &crate::store::InstallReceipt,
    mcp: &Mcp,
) -> Result<Backend> {
    let binary = tool
        .binaries
        .iter()
        .find(|binary| *binary == &mcp.server)
        .or_else(|| tool.binaries.first())
        .ok_or_else(|| format!("{} has no declared launcher", tool.id))?;
    let relative = receipt
        .binaries
        .get(binary)
        .ok_or_else(|| format!("{} {version} receipt has no {binary} launcher", tool.id))?;
    let root = store.version_dir(&tool.id, version).canonicalize()?;
    let program = root.join(relative).canonicalize()?;
    if !program.starts_with(&root) || !program.is_file() {
        return Err(format!(
            "{} {version} MCP launcher is outside its installed version root: {}",
            tool.id,
            program.display()
        )
        .into());
    }
    Ok(Backend {
        tool: tool.id.clone(),
        program,
        args: [OsString::from("mcp")].into(),
    })
}

pub fn load(store: &Store, tool: &str, version: &Version) -> Result<Option<Snapshot>> {
    let path = snapshot_path(store, tool, version);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("read snapshot {}: {error}", path.display()).into()),
    };
    // The file bytes are dropped once the results are held as shared text.
    suite_shim::parse_snapshot(&bytes)
        .map(Some)
        .map_err(|error| format!("parse snapshot {}: {error}", path.display()).into())
}

/// Capture a missing or stale snapshot. `capture` receives the backend, the
/// shared environment allowlist when the installed manifest is shared, and the lease.
pub fn ensure(
    store: &Store,
    tool: &Tool,
    version: &Version,
    capture: impl FnOnce(&Backend, Option<&[String]>, BorrowedFd<'_>) -> Result<Snapshot>,
) -> Result<()> {
    let locked = store.lock()?;
    let receipt = store.read_receipt(&tool.id, version)?;
    let declares_mcp = receipt
        .manifest
        .as_ref()
        .and_then(|manifest| manifest.mcp.as_ref())
        .or(tool.mcp.as_ref())
        .is_some();
    if !declares_mcp {
        return Ok(());
    }
    let lease = process::lease(&locked, &tool.id, version)?;
    drop(locked);
    let snapshot_file = snapshot_path(store, &tool.id, version);
    let directory = snapshot_file
        .parent()
        .ok_or("snapshot path has no parent")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let capture_lock = open_lock(&snapshot_file.with_extension("capture.lock"))?;
    capture_lock.lock()?;
    let marker = stale_path(store, &tool.id, version);
    let marker_claim = marker.with_file_name(format!(
        ".{}.{}.{}-{}.stale-capture",
        tool.id,
        version,
        std::process::id(),
        unique_suffix()
    ));
    let had_stale_marker = match fs::rename(&marker, &marker_claim) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(format!("claim stale marker {}: {error}", marker.display()).into());
        }
    };
    // Same transport rule as `mcp-shim`: shared only when the installed manifest says so.
    // Classify from the installed manifest so a launcher error cannot hide a
    // missing socket handshake; resolve errors flow through `result` so a
    // claimed stale marker is restored.
    let shared = receipt
        .manifest
        .as_ref()
        .and_then(|manifest| manifest.mcp.as_ref())
        .is_some_and(|mcp| mcp.shared);
    // A shared tool's snapshot without a socket handshake stays eligible for recapture.
    if !had_stale_marker
        && matches!(load(store, &tool.id, version), Ok(Some(snapshot)) if !shared || snapshot.socket.is_some())
    {
        return Ok(());
    }
    let result = (|| {
        let (backend, shared_env) = backend(store, tool, version)?;
        let snapshot = capture(&backend, shared_env.as_deref(), lease.as_fd())?;
        let bytes = serde_json::to_vec(&snapshot)?;
        let temporary = tempfile::Builder::new()
            .prefix(".snapshot-")
            .tempfile_in(directory)?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        temporary.as_file().write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&snapshot_file)
            .map_err(|error| format!("write snapshot {}: {error}", snapshot_file.display()))?;
        Ok(())
    })();
    if had_stale_marker {
        if result.is_err() {
            match fs::hard_link(&marker_claim, &marker) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        fs::remove_file(&marker_claim)?;
    }
    result
}

fn unique_suffix() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64)
}

pub fn recapture_command(id: &str) -> String {
    format!("asuite sync --tools {id} --apply")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot written by asuite 0.1.24 loads without a recapture, and its
    /// repeated tool lists are held once (#162).
    #[test]
    fn a_0_1_24_snapshot_loads_with_shared_results() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::new(home.path());
        let version = Version::new(1, 0, 0);
        let path = snapshot_path(&store, "fixture", &version);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let list = r#"{"tools":[{"name":"t","inputSchema":{"type":"object"}}]}"#;
        let stdio = format!(
            r#"{{"lazy":true,"initialize":{{"2025-03-26":{{"initialize":{{"protocolVersion":"2025-03-26"}},"tools_list":{list}}},"2025-06-18":{{"initialize":{{"protocolVersion":"2025-06-18"}},"tools_list":{list}}}}},"server_discover":{{"capabilities":{{}}}},"stateless_tools_list":{list},"skills_list":null,"skills_get":{{}},"resources_list":null,"resources_templates_list":null"#
        );
        fs::write(&path, format!(r#"{stdio},"socket":{stdio}}}}}"#)).unwrap();
        let snapshot = load(&store, "fixture", &version).unwrap().unwrap();
        let socket = snapshot.socket.as_deref().unwrap();
        let first = &snapshot.initialize["2025-03-26"].tools_list;
        assert_eq!(first.get(), list);
        for other in [
            &snapshot.initialize["2025-06-18"].tools_list,
            snapshot.stateless_tools_list.as_ref().unwrap(),
            &socket.initialize["2025-06-18"].tools_list,
        ] {
            assert!(first.shares(other));
        }
        assert_eq!(
            snapshot.initialize["2025-06-18"].initialize.get(),
            r#"{"protocolVersion":"2025-06-18"}"#
        );
    }
}
