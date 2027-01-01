use crate::{
    Finding, Result, finding,
    service::{Place, workspace_place},
};
use semver::Version;
use serde::Serialize;
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use suite_catalog::{
    activate,
    catalog::Catalog,
    process,
    store::{InstalledTree, RECEIPT, Store, inspect_tree},
};
use suite_hosts::paths::HostEnvironment;

// agent-hub#1781 shipped the preview-only default in this release.
const AHUB_RELEASES_PRUNE_MIN_VERSION: Version = Version::new(0, 51, 0);

/// Use the same setting for host alignment and the diagnostic shown by doctor.
/// `Err` means that the setting is invalid, so no entry can be compared with it.
pub(crate) fn tool_workspace(
    home: &Path,
    id: &str,
    findings: &mut Vec<Finding>,
) -> std::result::Result<Option<String>, ()> {
    // Only achan has a console plugin that Suite leaves out.
    let console = id == "achan";
    let unset = if console {
        "achan-workspace-unset"
    } else {
        "ajob-workspace-unset"
    };
    let setting = crate::service::load_workspace(home, id).and_then(|dir| match dir {
        Some(dir) => Ok(Ok(dir)),
        None => workspace_place(home, id).map(Err),
    });
    match setting {
        Ok(Ok(dir)) => {
            if console {
                findings.push(finding(
                    "achan-console-unavailable",
                    "The achan console plugin is unregistered. Console registrations cannot pass ACHAN_WORKSPACE to a single plugin.",
                    "Use the read-only achan MCP tools or run achan status in the configured workspace.",
                ));
            }
            Ok(Some(dir))
        }
        Ok(Err(place)) => {
            let plugin = if console {
                " and the console plugin is unregistered"
            } else {
                ""
            };
            let file = home.join("config.toml");
            let file = file.display();
            let key = "workspace = \"/absolute/path/to/workspace\"";
            let (place, lines) = match place {
                Place::Table => (format!("this to {file}"), format!("[tools.{id}]\n{key}")),
                Place::Key => (
                    format!("this key to the tools.{id} table in {file}"),
                    key.into(),
                ),
                Place::Entry => (
                    format!("this entry to the inline tools table in {file}"),
                    format!("{id} = {{ {key} }}"),
                ),
            };
            findings.push(finding(
                unset,
                format!("Default sync skips {id} MCP{plugin}. Named sync uses the host launch directory."),
                format!("For a fixed MCP workspace, add {place} and preview with asuite sync --tools {id}:\n{lines}"),
            ));
            Ok(None)
        }
        Err(error) => {
            findings.push(invalid_workspace(id, &error.to_string()));
            Err(())
        }
    }
}

fn invalid_workspace(id: &str, error: &str) -> Finding {
    finding(
        if id == "achan" {
            "achan-workspace-invalid"
        } else {
            "ajob-workspace-invalid"
        },
        error,
        format!("Correct tools.{id}.workspace and rerun asuite doctor."),
    )
}

/// The setting also stops a named sync of a release without an MCP server.
pub(crate) fn check_workspace(home: &Path, id: &str) -> Option<Finding> {
    let error = crate::service::load_workspace(home, id).err()?;
    Some(invalid_workspace(id, &error.to_string()))
}

#[derive(Serialize)]
pub struct Doctor {
    pub findings: Vec<Finding>,
    pub retained_versions: Vec<RetainedVersion>,
    pub hub_release_directory: HubReleaseDirectory,
}

#[derive(Serialize)]
pub struct RetainedVersion {
    pub tool: String,
    pub version: Version,
    pub running_pids: Vec<u32>,
}

#[derive(Default, Serialize)]
pub struct HubReleaseDirectory {
    pub count: Option<u64>,
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub prune: Vec<&'static str>,
}

pub fn doctor(
    store: &Store,
    catalog: &Catalog,
    environment: &HostEnvironment<'_>,
    hub: &Path,
) -> Result<Doctor> {
    let status = crate::status::status(store, catalog, environment, hub)?;
    let mut findings = status.findings;
    let mut retained_versions = Vec::new();
    let roots = match process::roots(store) {
        Ok(roots) => roots,
        Err(error) => {
            findings.push(finding(
                "store-inventory",
                format!("Could not enumerate installed package versions: {error}"),
                format!("ls -ld -- {}", shell_quote(&store.home().join("pkgs"))),
            ));
            Vec::new()
        }
    };
    for root in roots {
        let id = &root.id;
        let version = &root.version;
        let state = status.tools.iter().find(|tool| tool.id == *id);
        if let Some(state) = state
            && state.current.as_ref() != Some(version)
            && state.previous.as_ref() != Some(version)
        {
            retained_versions.push(RetainedVersion {
                tool: id.clone(),
                version: version.clone(),
                running_pids: state
                    .running
                    .iter()
                    .filter(|process| process.version == *version)
                    .map(|process| process.pid)
                    .collect(),
            });
        }
        let receipt_path = root.path.join(RECEIPT);
        let receipt = (|| -> Result<_> {
            if !fs::symlink_metadata(&receipt_path)?.is_file() {
                return Err("expected a regular install receipt".into());
            }
            store.read_receipt(id, version)
        })();
        let inspect_version = format!("find {} -print", shell_quote(&root.path));
        match receipt {
            Ok(receipt) => {
                match inspect_tree(&root.path, &receipt) {
                    Ok(InstalledTree::Verified) => {}
                    Ok(InstalledTree::PythonCaches(caches)) => {
                        let paths = caches.iter().map(|cache| cache.path.display().to_string())
                            .collect::<Vec<_>>().join(", ");
                        findings.push(finding(
                            "store-python-cache",
                            format!("{id} {version}: installed files match the receipt apart from added Python caches: {paths}"),
                            format!("asuite repair {id}"),
                        ));
                    }
                    Err(error) => findings.push(finding(
                        "store-integrity",
                        format!("{id} {version} failed its recorded digest: {error}. Restore or move the damaged version directory aside after its last process exits."),
                        &inspect_version,
                    )),
                }
                if let Some(tool) = catalog.get(id)
                    && receipt.source != tool.source
                {
                    findings.push(finding(
                        "receipt-source",
                        format!("{id} {version}: receipt source {} differs from catalog source {}. Verify the intended source and restore its catalog and package before reinstalling.", receipt.source, tool.source),
                        &inspect_version,
                    ));
                }
            }
            Err(error) => findings.push(finding(
                "receipt-health",
                format!("{id} {version}: cannot read {}: {error}. Restore the receipt or move the damaged version directory aside once unused.", receipt_path.display()),
                &inspect_version,
            )),
        }
    }
    inspect_shared_sockets(store, catalog, &mut findings);
    let mut hub_release_directory = release_directory_report(&hub.join("releases"), &mut findings);
    if hub_release_directory.count.is_some_and(|count| count > 0) {
        let supports_prune = activate::pointer(store, "ahub", "current")
            .ok()
            .flatten()
            .is_some_and(|version| {
                !version
                    .cmp_precedence(&AHUB_RELEASES_PRUNE_MIN_VERSION)
                    .is_lt()
            });
        if !supports_prune {
            hub_release_directory.prune.push("asuite install ahub");
        }
        hub_release_directory.prune.push("ahub releases prune");
    }
    Ok(Doctor {
        findings,
        retained_versions,
        hub_release_directory,
    })
}

fn inspect_shared_sockets(store: &Store, catalog: &Catalog, findings: &mut Vec<Finding>) {
    let run = store.home().join("run");
    if !check_endpoint(&run, false, findings) {
        return;
    }
    let mcp = run.join("mcp");
    if !check_endpoint(&mcp, false, findings) {
        return;
    }
    for tool in &catalog.tools {
        let directory = mcp.join(&tool.id);
        if !check_endpoint(&directory, false, findings) {
            continue;
        }
        match fs::read_dir(&directory) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry)
                            if entry
                                .file_name()
                                .to_str()
                                .and_then(|name| name.strip_suffix(".sock"))
                                .is_some_and(|version| Version::parse(version).is_ok()) =>
                        {
                            check_endpoint(&entry.path(), true, findings);
                        }
                        Ok(_) => {}
                        Err(error) => socket_read_failure(&directory, &error, findings),
                    }
                }
            }
            Err(error) => socket_read_failure(&directory, &error, findings),
        }
    }
}

fn check_endpoint(path: &Path, socket: bool, findings: &mut Vec<Finding>) -> bool {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(error) => {
            socket_read_failure(path, &error, findings);
            return false;
        }
    };
    let expected_type = if socket {
        metadata.file_type().is_socket()
    } else {
        metadata.is_dir()
    };
    if !expected_type || metadata.uid() != process::invoking_uid() {
        findings.push(finding(
            "shared-socket-endpoint",
            format!("{} has the wrong type or owner for a shared MCP endpoint. Inspect it before replacing it.", path.display()),
            format!("ls -ld -- {}", shell_quote(path)),
        ));
        return false;
    }
    let mode = if socket { 0o600 } else { 0o700 };
    let actual = metadata.permissions().mode() & 0o777;
    if actual != mode {
        findings.push(finding(
            "shared-socket-permissions",
            format!(
                "{} has mode {actual:04o}, expected {mode:04o}",
                path.display()
            ),
            format!("chmod {mode:o} -- {}", shell_quote(path)),
        ));
    }
    true
}

fn socket_read_failure(path: &Path, error: &io::Error, findings: &mut Vec<Finding>) {
    findings.push(finding(
        "shared-socket-inspection-failed",
        format!("{}: {error}", path.display()),
        format!("ls -ld -- {}", shell_quote(path)),
    ));
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\"'\"'"))
}

fn release_directory_report(path: &Path, findings: &mut Vec<Finding>) -> HubReleaseDirectory {
    match measure_release_directory(path) {
        Ok(report) => report,
        Err(error) => {
            findings.push(finding(
                "hub-release-inventory",
                format!("Could not measure the hub release directory: {error}"),
                format!("find {} -print", shell_quote(path)),
            ));
            HubReleaseDirectory::default()
        }
    }
}

fn measure_release_directory(path: &Path) -> io::Result<HubReleaseDirectory> {
    fn regular_file_bytes(
        path: &Path,
        bytes: &mut u64,
        stack: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        stack.push(path.to_owned());
        while let Some(directory) = stack.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let metadata = fs::symlink_metadata(entry.path())?;
                if metadata.is_dir() && !metadata.file_type().is_symlink() {
                    stack.push(entry.path());
                } else if metadata.is_file() && !metadata.file_type().is_symlink() {
                    *bytes = bytes.saturating_add(metadata.len());
                }
            }
        }
        Ok(())
    }

    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(HubReleaseDirectory {
            count: Some(0),
            bytes: Some(0),
            prune: Vec::new(),
        }),
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            let mut count = 0;
            let mut bytes = 0;
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let metadata = fs::symlink_metadata(entry.path())?;
                if metadata.is_dir() && !metadata.file_type().is_symlink() {
                    count += 1;
                    let mut stack = Vec::new();
                    regular_file_bytes(&entry.path(), &mut bytes, &mut stack)?;
                } else if metadata.is_file() && !metadata.file_type().is_symlink() {
                    bytes = bytes.saturating_add(metadata.len());
                }
            }
            Ok(HubReleaseDirectory {
                count: Some(count),
                bytes: Some(bytes),
                prune: Vec::new(),
            })
        }
        Ok(_) => Err(io::Error::other("release root is not a plain directory")),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{fs::symlink, net::UnixListener};

    #[test]
    fn release_directory_counts_top_level_directories_without_following_links() {
        let temp = tempfile::tempdir().unwrap();
        let releases = temp.path().join("releases");
        let version = releases.join("1.0.0");
        fs::create_dir_all(&version).unwrap();
        fs::write(version.join("ahub"), b"binary").unwrap();
        fs::write(temp.path().join("external"), b"ignored").unwrap();
        symlink(temp.path().join("external"), releases.join("link")).unwrap();
        let report = measure_release_directory(&releases).unwrap();
        assert_eq!(report.count, Some(1));
        assert_eq!(report.bytes, Some(6));
    }

    #[test]
    fn release_inventory_failure_is_reported_without_a_prune_command() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("outside");
        fs::create_dir(&target).unwrap();
        let releases = temp.path().join("releases");
        symlink(&target, &releases).unwrap();
        let mut findings = Vec::new();
        let report = release_directory_report(&releases, &mut findings);

        assert_eq!(report.count, None);
        assert_eq!(report.bytes, None);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "hub-release-inventory");
        assert_eq!(
            findings[0].repair,
            format!("find {} -print", super::shell_quote(&releases))
        );
        assert!(!findings[0].repair.contains("prune"));
    }

    #[test]
    fn shared_socket_diagnostics_leave_modes_and_missing_paths_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path());
        let catalog = Catalog::load(store.home()).unwrap();
        let mut findings = Vec::new();
        inspect_shared_sockets(&store, &catalog, &mut findings);
        assert!(findings.is_empty());
        let run = store.home().join("run");
        let mcp = run.join("mcp");
        let directory = mcp.join("amem");
        fs::create_dir_all(&directory).unwrap();
        for path in [&run, &mcp, &directory] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = directory.join("1.0.0.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o666)).unwrap();
        inspect_shared_sockets(&store, &catalog, &mut findings);
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].repair,
            format!("chmod 600 -- {}", shell_quote(&socket))
        );
        assert_eq!(
            fs::symlink_metadata(&socket).unwrap().permissions().mode() & 0o777,
            0o666
        );
    }

    #[test]
    fn release_directory_io_failure_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let release_target = temp.path().join("outside");
        fs::create_dir(&release_target).unwrap();
        let releases = temp.path().join("releases");
        symlink(release_target, &releases).unwrap();
        assert!(measure_release_directory(&releases).is_err());
    }
}
