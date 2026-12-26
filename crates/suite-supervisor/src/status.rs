use crate::{Finding, Result, finding};
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};
use suite_catalog::{
    activate,
    catalog::{Catalog, Tool},
    manifest::{ConsolePlugin, Mcp, McpTool},
    process::{self, LiveProcess},
    snapshot,
    store::{RECEIPT, Store, file_digest},
};
use suite_hosts::{
    console,
    entry::{find_receipt, inspect_entry, pending_resumable, plan_entry},
    hosts::{Scope, TABLE},
    paths::{HostEnvironment, HostPaths, ResolveOptions, resolve_host_paths, resolve_skill_roots},
    receipt::{self, Operation, Receipt, Target},
    skills,
};

#[derive(Serialize)]
pub struct Status {
    pub tools: Vec<ToolStatus>,
    pub findings: Vec<Finding>,
}

#[derive(Serialize)]
pub struct ToolStatus {
    pub id: String,
    pub installed: Vec<Version>,
    pub current: Option<Version>,
    pub previous: Option<Version>,
    pub running: Vec<LiveProcess>,
    pub hosts: Vec<Alignment>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<Alignment>,
    pub console: Option<Alignment>,
}

#[derive(Serialize)]
pub struct Alignment {
    pub target: String,
    pub file: PathBuf,
    pub state: &'static str,
}

pub fn status(
    store: &Store,
    catalog: &Catalog,
    environment: &HostEnvironment<'_>,
    hub: &Path,
) -> Result<Status> {
    let mut findings = Vec::new();
    let live = match process::inspect_with_permissions(store) {
        Ok(inspection) => {
            if !inspection.denied_pids.is_empty() {
                findings.push(finding(
                    "process-permission-denied",
                    format!(
                        "Skipped permission-denied own-UID processes {:?}",
                        inspection.denied_pids
                    ),
                    "asuite ps --json",
                ));
            }
            inspection.live
        }
        Err(error) => {
            findings.push(finding(
                "process-inspection-failed",
                error.to_string(),
                "asuite ps --json",
            ));
            process::leases(store).unwrap_or_default()
        }
    };
    let host_paths = resolve_host_paths(environment, &ResolveOptions::default())?;
    let skill_roots = std::cell::OnceCell::new();
    let directory = store.home().join("receipts");
    let receipts = owned_receipts(store, &mut findings);
    // A write to a file with an interrupted sync breaks that sync's resume.
    let pending_files: BTreeSet<_> = receipts
        .iter()
        .filter(|(_, receipt)| receipt.pending.is_some())
        .map(|(_, receipt)| write_target(&host_paths, &receipt.target).file)
        .collect();
    // Without readable receipts a drifted entry looks like skew, and a sync
    // repair cannot succeed: print inspection commands for host states.
    let receipts_unreadable = findings
        .iter()
        .any(|finding| finding.code == "host-receipts-unreadable");
    // Sync stops on a store it cannot list, whatever --tools selects.
    let store_refusal = activate::current_versions(store)
        .err()
        .map(|error| error.to_string());
    let mut visited = BTreeSet::new();
    let mut active_servers = BTreeSet::new();
    let console_root = console::root(hub)?;
    let mut tools = Vec::new();
    for tool in &catalog.tools {
        let id = tool.id.as_str();
        let installed = activate::installed_versions(store, id).unwrap_or_else(|error| {
            findings.push(finding(
                "installed-versions-unreadable",
                format!("{id}: {error}"),
                format!("ls -ld -- {}", shell_quote(&store.package_dir(id))),
            ));
            Vec::new()
        });
        let mut pointer = |name| {
            activate::pointer(store, id, name).inspect_err(|error| {
                findings.push(finding(
                    "version-pointer-invalid",
                    format!("{id} {name}: {error}. Inspect the pointer before restoring the intended version."),
                    format!("ls -ld -- {}", shell_quote(&store.package_dir(id).join(name))),
                ));
            })
        };
        let current_pointer = pointer("current");
        let current_valid = current_pointer.is_ok();
        let current = current_pointer.ok().flatten();
        let previous = pointer("previous").ok().flatten();
        let running: Vec<_> = live
            .iter()
            .filter(|process| process.id == id)
            .cloned()
            .collect();
        if let Some(version) = &current {
            let marker = snapshot::stale_path(store, id, version);
            match marker.try_exists() {
                // Nothing reads or recaptures a snapshot without the shim.
                Ok(true) if !tool.uses_mcp_shim() => {}
                Ok(true) => findings.push(finding(
                    "stale-snapshot",
                    format!("{id} {version} has a stale MCP snapshot"),
                    snapshot::recapture_command(id),
                )),
                Ok(false) => {}
                Err(error) => findings.push(finding(
                    "snapshot-marker-unreadable",
                    format!("{}: {error}", marker.display()),
                    format!("ls -ld -- {}", shell_quote(&marker)),
                )),
            }
            for process in running.iter().filter(|process| process.version != *version) {
                findings.push(finding(
                    "running-version-skew",
                    format!("{id} PID {} was associated with {}; current is {version}. Verify the PID and command before restarting its session.", process.pid, process.version),
                    format!("ps -p {} -o pid=,uid=,command=", process.pid),
                ));
            }
        }
        // Without the install receipt the active manifest is unknown, so
        // manifest-derived settings are not compared.
        let mut manifest_known = true;
        let manifest = current.as_ref().and_then(|version| {
            store
                .read_receipt(id, version)
                .inspect_err(|error| {
                    manifest_known = false;
                    let path = store.version_dir(id, version).join(RECEIPT);
                    findings.push(finding(
                        "install-receipt-unreadable",
                        format!("{id} {version}: {error}. Inspect the receipt, then reinstall the version."),
                        format!("ls -ld -- {}", shell_quote(&path)),
                    ));
                })
                .ok()
                .and_then(|receipt| receipt.manifest)
        });
        let mcp = tool.mcp_for(manifest.as_ref());
        let mut hosts = Vec::new();
        if current_valid && let Some(mcp) = mcp {
            let tool_workspace = if tool.uses_workspace() {
                crate::doctor::tool_workspace(store.home(), id, &mut findings)
            } else {
                Ok(None)
            };
            if current.is_some() {
                active_servers.insert(mcp.server.clone());
            }
            let mut targets = BTreeMap::new();
            for (host, paths) in &host_paths.paths {
                for file in paths {
                    let target = Target {
                        host: host.clone(),
                        file: file.clone(),
                        name: mcp.server.clone(),
                    };
                    targets.insert((host.clone(), file.clone()), target);
                }
            }
            for (_, receipt) in receipts
                .iter()
                .filter(|(_, receipt)| receipt.target.name == mcp.server)
            {
                let target = write_target(&host_paths, &receipt.target);
                targets.insert((target.host.clone(), target.file.clone()), target);
            }
            for target in targets.into_values() {
                let legacy = legacy_paths_at(&host_paths, &target);
                let resolved = find_receipt(&directory, &target, legacy);
                let receipt_invalid = resolved.is_err();
                let receipt = resolved.ok().and_then(|(path, _, receipt)| {
                    let receipt =
                        receipt.filter(|receipt| receipt.owner.as_deref() == Some("asuite"))?;
                    visited.insert(path.clone());
                    Some((path, receipt))
                });
                if let Some(alignment) = host_alignment(
                    store,
                    tool,
                    current.is_some(),
                    &target,
                    receipt.as_ref(),
                    HostContext {
                        paths: &host_paths,
                        receipts_unreadable,
                        pending_files: &pending_files,
                        store_refusal: store_refusal.as_deref(),
                        mcp,
                        tool_workspace: tool_workspace
                            .as_ref()
                            .map(Option::as_deref)
                            .map_err(|_| ()),
                        manifest_known,
                        receipt_invalid,
                    },
                    &mut findings,
                ) {
                    hosts.push(alignment);
                }
            }
        }
        if current.is_some() && mcp.is_none() && tool.uses_workspace() {
            findings.extend(crate::doctor::check_workspace(store.home(), id));
        }
        let plugin = tool.plugin_for(manifest.as_ref());
        let console = current.as_ref().zip(plugin).and_then(|(version, plugin)| {
            console_alignment(
                store,
                tool,
                version,
                tool.console_slot(Some(plugin)),
                plugin,
                &console_root,
                &mut findings,
            )
        });
        if let Some(version) = current
            .as_ref()
            .filter(|_| plugin.is_none() && manifest_known)
        {
            findings.extend(console_unprovided(store, tool, version, &console_root));
        }
        if current.is_some() && tool.uses_workspace() && (plugin.is_some() || manifest_known) {
            // The apply that this advises would refuse the panel, too.
            let refused = console
                .as_ref()
                .is_some_and(|alignment| alignment.state == "console-module-unsafe");
            findings.extend(
                console_workspace(store, tool, plugin, &console_root)
                    .filter(|finding| !(refused && finding.repair.ends_with(" --apply"))),
            );
        }
        let skills = current
            .as_ref()
            .zip(
                manifest
                    .as_ref()
                    .and_then(|manifest| manifest.skills.as_deref()),
            )
            .filter(|(_, assets)| !assets.is_empty())
            .and_then(|(version, assets)| {
                let roots = skill_roots
                    .get_or_init(|| {
                        resolve_skill_roots(environment, &ResolveOptions::default()).ok()
                    })
                    .as_ref()?;
                Some(skill_alignment(store, tool, version, assets, &roots.roots))
            })
            .unwrap_or_default();
        tools.push(ToolStatus {
            id: id.into(),
            installed,
            current,
            previous,
            running,
            hosts,
            skills,
            console,
        });
    }
    // A journal under an entry name no active manifest uses (renamed since)
    // is still reported, so its interrupted sync can be found.
    for (path, receipt) in &receipts {
        if let Some(pending) = &receipt.pending
            && !visited.contains(path)
        {
            let orphaned = !active_servers.contains(receipt.target.name.as_str());
            let name = &receipt.target.name;
            let label = if orphaned {
                format!("entry {name} (no active tool uses this name)")
            } else {
                format!("entry {name}")
            };
            let target = write_target(&host_paths, &receipt.target);
            findings.push(match pending_resumable(&target, pending) {
                Ok(resumable) => {
                    let state = if resumable { "host-entry-pending" } else { "host-entry-pending-drift" };
                    let mut finding = pending_finding(state, &label, path, &target, &pending.kind, orphaned);
                    if pending.kind == Operation::Undo && orphaned {
                        let reachable = host_paths.paths.get(&target.host)
                            .is_some_and(|paths| paths.as_slice() == std::slice::from_ref(&target.file))
                            || agy_workspace(&target).is_some();
                        let selected = find_receipt(&directory, &target, legacy_paths_at(&host_paths, &target))
                            .is_ok_and(|(selected, _, _)| selected == *path);
                        if resumable && reachable && selected && store_refusal.is_none() {
                            let workspace = agy_workspace(&target).map_or_else(String::new, |workspace| {
                                format!(" --workspace {}", shell_quote(workspace))
                            });
                            let command = format!("asuite sync --hosts {}{workspace} --undo", target.host);
                            finding.detail = format!("{label} {} entry in {} has an interrupted undo. {command} undoes all suite-owned MCP entries and unlinks suite-owned skill links for every tool on this host. It writes without --apply.", target.host, target.file.display());
                            finding.repair = command;
                        } else {
                            if let Some(reason) = &store_refusal {
                                finding.detail.push_str(&format!(" Sync cannot start because it cannot read the suite store: {reason}. Repair the store before retrying."));
                            }
                            if !reachable || !selected {
                                finding.detail.push_str(" Restore the old entry name and host path to the sync selection before retrying.");
                            }
                        }
                    }
                    finding
                }
                Err(error) => finding(
                    "host-entry-unreadable",
                    format!("{}: {error}", target.file.display()),
                    format!("ls -ld -- {}", shell_quote(&target.file)),
                ),
            });
        }
    }
    Ok(Status { tools, findings })
}

fn write_target(paths: &HostPaths, target: &Target) -> Target {
    let mut target = target.clone();
    if let Some(redirect) = paths
        .redirects
        .iter()
        .find(|redirect| redirect.target == target.host && redirect.from == target.file)
    {
        target.file = redirect.to.clone();
    }
    target
}

fn legacy_paths_at<'a>(paths: &'a HostPaths, target: &Target) -> &'a [PathBuf] {
    if paths
        .paths
        .get(&target.host)
        .is_some_and(|files| files.as_slice() == std::slice::from_ref(&target.file))
    {
        paths
            .legacy_paths
            .get(&target.host)
            .map_or(&[], Vec::as_slice)
    } else {
        &[]
    }
}

fn skill_alignment(
    store: &Store,
    tool: &Tool,
    version: &Version,
    assets: &[String],
    roots: &BTreeMap<String, Vec<PathBuf>>,
) -> Vec<Alignment> {
    let directory = store.home().join("receipts");
    let mut aligned = Vec::new();
    for asset in assets {
        let asset = Path::new(asset);
        let Some(name) = asset.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let source = store.current_asset_path(tool, asset);
        if store
            .package_asset(tool, version, asset)
            .ok()
            .zip(source.canonicalize().ok())
            .is_none_or(|(physical, current)| physical != current || !physical.is_dir())
        {
            continue;
        }
        for (host, locations) in roots {
            let Some(root) = locations.first() else {
                continue;
            };
            let target = skills::Target {
                host,
                root,
                name,
                receipt_dir: &directory,
            };
            if skills::is_aligned(&target, &source).unwrap_or(false) {
                aligned.push(Alignment {
                    target: format!("skill:{host}"),
                    file: root.join(name),
                    state: "aligned",
                });
            }
        }
    }
    aligned
}

fn owned_receipts(store: &Store, findings: &mut Vec<Finding>) -> Vec<(PathBuf, Receipt)> {
    let directory = store.home().join("receipts");
    let unreadable = |path: &Path, error: &io::Error| {
        finding(
            "host-receipts-unreadable",
            format!("{}: {error}", path.display()),
            format!("ls -ld -- {}", shell_quote(path)),
        )
    };
    let mut receipts = Vec::new();
    let files = match fs::read_dir(&directory) {
        Ok(files) => files,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return receipts,
        Err(error) => {
            findings.push(unreadable(&directory, &error));
            return receipts;
        }
    };
    for file in files {
        let file = match file {
            Ok(file) => file,
            Err(error) => {
                findings.push(unreadable(&directory, &error));
                continue;
            }
        };
        let name = file.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name.starts_with("entry-") && name.ends_with(".json"))
        {
            continue;
        }
        let path = file.path();
        match file.file_type() {
            Ok(kind) if kind.is_file() => {}
            Ok(_) => continue,
            Err(error) => {
                findings.push(unreadable(&path, &error));
                continue;
            }
        }
        let read = || -> Result<Option<Receipt>> {
            if file.metadata()?.len() > 24 * 1024 * 1024 {
                return Err("receipt exceeds size limit".into());
            }
            let target: Target = serde_json::from_slice(&fs::read(&path)?)?;
            if !TABLE.hosts.contains_key(&target.host) {
                return Ok(None);
            }
            // Sync reads and clears only the target's own path; a copy
            // elsewhere would report a sync that never completes.
            if receipt::receipt_path(&directory, &target)? != path {
                return Err("receipt is not at the path for its target".into());
            }
            Ok(receipt::read_receipt(&path, &target)?
                .1
                .filter(|receipt| receipt.owner.as_deref() == Some("asuite")))
        };
        match read() {
            Ok(Some(receipt)) => receipts.push((path, receipt)),
            Ok(None) => {}
            Err(error) => findings.push(finding(
                "host-receipt-invalid",
                format!("{}: {error}", path.display()),
                "asuite sync --json",
            )),
        }
    }
    receipts
}

struct HostContext<'a> {
    paths: &'a HostPaths,
    receipts_unreadable: bool,
    pending_files: &'a BTreeSet<PathBuf>,
    store_refusal: Option<&'a str>,
    mcp: &'a Mcp,
    /// `Err` is an invalid setting, which also stops a named sync.
    tool_workspace: std::result::Result<Option<&'a str>, ()>,
    manifest_known: bool,
    receipt_invalid: bool,
}

const PENDING_FILE: &str = "repair withheld: another interrupted sync is pending for this file and a write would break its resume; settle it first";

fn host_alignment(
    store: &Store,
    tool: &Tool,
    active: bool,
    target: &Target,
    receipt: Option<&(PathBuf, Receipt)>,
    context: HostContext<'_>,
    findings: &mut Vec<Finding>,
) -> Option<Alignment> {
    let file = &target.file;
    // A direct entry for a shim-enabled tool was synced with --direct.
    let mut direct = false;
    let mut stale = None;
    let invalid_setting = context.tool_workspace.is_err().then(|| {
        format!(
            "repair withheld: sync stops on an invalid setting; correct tools.{}.workspace first",
            tool.id
        )
    });
    // Why a named sync leaves the entry of a workspace tool alone.
    let mut skipped = None;
    let mut inspect = || -> Result<Option<&'static str>> {
        // The journal compares raw file images, so check it before parsing.
        if let Some((_, receipt)) = receipt
            && let Some(pending) = &receipt.pending
        {
            // Edited after the interruption: the rerun is refused too.
            return Ok(Some(if pending_resumable(target, pending)? {
                "host-entry-pending"
            } else {
                "host-entry-pending-drift"
            }));
        }
        let actual = inspect_entry(target, None)?;
        if !active {
            return Ok(actual.is_some().then_some("host-tool-no-active-version"));
        }
        if let Some((_, receipt)) = receipt
            && inspect_entry(target, Some(&receipt.after))? != actual
        {
            return Ok(Some("host-entry-drift"));
        }
        let Some(actual) = actual else {
            return Ok(None);
        };
        let command = actual.get("command");
        let (executable, arguments) =
            if let Some(argv) = command.and_then(serde_json::Value::as_array) {
                (
                    argv.first().and_then(serde_json::Value::as_str),
                    argv.get(1..),
                )
            } else {
                (
                    command.and_then(serde_json::Value::as_str),
                    actual
                        .get("args")
                        .and_then(serde_json::Value::as_array)
                        .map(Vec::as_slice),
                )
            };
        let arguments = arguments.and_then(|args| {
            args.iter()
                .map(serde_json::Value::as_str)
                .collect::<Option<Vec<_>>>()
        });
        let bin = store.home().join("bin");
        let stable = executable
            .zip(arguments.as_ref())
            .is_some_and(|(executable, args)| {
                let executable = Path::new(executable);
                (tool.uses_mcp_shim()
                    && executable == bin.join("asuite")
                    && *args == ["mcp-shim", tool.id.as_str()])
                    || (tool
                        .binaries
                        .iter()
                        .any(|binary| executable == bin.join(binary))
                        && match context.tool_workspace {
                            Ok(Some(dir)) => *args == ["mcp", "--workspace", dir],
                            Ok(None) => *args == ["mcp"],
                            Err(()) => matches!(args[..], ["mcp"] | ["mcp", "--workspace", _]),
                        })
            });
        let Some((executable, args)) = executable.zip(arguments).filter(|_| stable) else {
            if tool.uses_workspace() {
                skipped = match receipt {
                    Some(_) => foreign_workspace_entry(&bin.join(&tool.id), &tool.id, &actual),
                    None => Some("it has no valid Suite receipt"),
                };
            }
            return Ok(Some("host-entry-skew"));
        };
        // Same launch mode, but the launcher or settings derived from the
        // manifest (tool grants) differ from what sync would write now.
        let shim = tool.uses_mcp_shim() && args == ["mcp-shim", tool.id.as_str()];
        direct = tool.uses_mcp_shim() && !shim;
        let workspace = agy_workspace(target);
        let executable = if shim {
            bin.join("asuite")
        } else {
            mcp_binary(tool, context.mcp)
                .map_or_else(|| executable.into(), |binary| bin.join(binary))
        };
        let wanted = host_entry(&target.host, &executable, &args, context.mcp, workspace);
        // Settings are compared only for an entry asuite owns: a hand-made
        // entry may carry host settings (env) a replacement would drop.
        // An unreadable or unsafe receipt still marks the entry as asuite's;
        // a readable one with another owner does not.
        let owned = receipt.is_some() || context.receipt_invalid;
        let drift = if workspace.is_some() && actual.get("cwd") != wanted.get("cwd") {
            Some("has a missing or incorrect workspace cwd")
        } else if wanted
            .pointer("/env/AMEM_ORIGIN_HOST")
            .is_some_and(|marker| actual.pointer("/env/AMEM_ORIGIN_HOST") != Some(marker))
        {
            Some("has a missing or incorrect AMEM_ORIGIN_HOST")
        } else {
            None
        };
        if owned && let Some(detail) = drift {
            stale = Some((wanted, detail));
            return Ok(Some("host-entry-drift"));
        }
        if actual == wanted || !context.manifest_known || !owned {
            return Ok(Some("aligned"));
        }
        stale = Some((wanted, "lags the installed manifest"));
        Ok(Some("host-entry-stale"))
    };
    let state = match inspect() {
        Ok(state) => state?,
        Err(error) => {
            findings.push(finding(
                "host-entry-unreadable",
                format!("{}: {error}", file.display()),
                format!("ls -ld -- {}", shell_quote(file)),
            ));
            "unreadable"
        }
    };
    if state == "host-tool-no-active-version" {
        findings.push(finding(
            state,
            format!(
                "{} has an entry in {} and no active suite version",
                tool.id,
                file.display()
            ),
            format!("asuite install {}", tool.id),
        ));
    } else if state == "host-entry-drift"
        && stale.is_none()
        && let Some((receipt_path, _)) = receipt
    {
        findings.push(finding(
            state,
            format!("{} {} entry in {} differs from its receipt. Compare the files and reconcile the managed entry before syncing again.", tool.id, target.host, file.display()),
            format!("ls -ld -- {} {}", shell_quote(file), shell_quote(receipt_path)),
        ));
    } else if matches!(state, "host-entry-pending" | "host-entry-pending-drift")
        && let Some((receipt_path, receipt)) = receipt
        && let Some(pending) = &receipt.pending
    {
        findings.push(pending_finding(
            state,
            &tool.id,
            receipt_path,
            target,
            &pending.kind,
            false,
        ));
    } else if let Some((entry, detail)) = stale {
        // Ask sync's own planner (read-only) whether the repair can succeed.
        let mut paths = context.paths.clone();
        paths.paths = BTreeMap::from([(target.host.clone(), vec![file.clone()])]);
        let planned = if let Some(reason) = context.store_refusal {
            Err(format!(
                "repair withheld: sync stops on the store: {reason}"
            ))
        } else if let Some(reason) = &invalid_setting {
            Err(reason.clone())
        } else if context.pending_files.contains(file) {
            Err(PENDING_FILE.to_owned())
        } else {
            plan_entry(
                &paths,
                &target.host,
                &target.name,
                Some(entry),
                Some("asuite"),
            )
            .map(drop)
            .map_err(|error| format!("sync refuses it: {error}"))
        };
        let (refusal, repair) = match planned {
            Ok(_) => (
                String::new(),
                skew_repair(
                    &tool.id,
                    target,
                    context.paths,
                    context.receipts_unreadable,
                    direct,
                ),
            ),
            Err(error) => (
                format!("; {error}"),
                format!("ls -ld -- {}", shell_quote(file)),
            ),
        };
        let (refusal, repair) = launcher_repair(store, tool, direct, refusal, repair);
        findings.push(finding(
            state,
            format!(
                "{} {} entry in {} {detail}{refusal}",
                tool.id,
                target.host,
                file.display()
            ),
            repair,
        ));
    } else if state == "host-entry-skew" {
        let pending = context.pending_files.contains(file);
        let withheld = skipped.is_some() || invalid_setting.is_some() || pending;
        let repair = skew_repair(
            &tool.id,
            target,
            context.paths,
            context.receipts_unreadable || withheld,
            false,
        );
        let refusal = match (skipped, invalid_setting) {
            (Some(reason), _) => {
                format!("; sync leaves it alone because {reason}. Review the entry by hand")
            }
            (None, Some(reason)) => format!("; {reason}"),
            (None, None) if pending => format!("; {PENDING_FILE}"),
            (None, None) => String::new(),
        };
        let (refusal, repair) = launcher_repair(store, tool, false, refusal, repair);
        findings.push(finding(
            state,
            format!(
                "{} {} entry in {}{refusal}",
                tool.id,
                target.host,
                file.display()
            ),
            repair,
        ));
    }
    Some(Alignment {
        target: target.host.clone(),
        file: file.clone(),
        state,
    })
}

fn launcher_repair(
    store: &Store,
    tool: &Tool,
    direct: bool,
    refusal: String,
    repair: String,
) -> (String, String) {
    if tool.uses_mcp_shim() && !direct && repair.starts_with("asuite sync ") {
        let bin = store.home().join("bin");
        let preflight = || -> Result<()> {
            activate::preflight_launcher(&bin, &std::env::current_exe()?)?;
            Ok(())
        };
        if let Err(error) = preflight() {
            return (
                format!("; sync refuses the launcher: {error}"),
                format!(
                    "ls -ld -- {} {}",
                    shell_quote(&bin.join(activate::LAUNCHER)),
                    shell_quote(&bin.join("asuite"))
                ),
            );
        }
    }
    (refusal, repair)
}

/// The recovery for an interrupted sync recorded in a receipt's journal.
fn pending_finding(
    state: &'static str,
    label: &str,
    path: &Path,
    target: &Target,
    kind: &Operation,
    orphaned: bool,
) -> Finding {
    let file = target.file.display();
    let command = match kind {
        Operation::Undo => "asuite sync --undo",
        _ => "asuite sync --apply",
    };
    let orphaned_undo = orphaned && *kind == Operation::Undo;
    let rerun = if orphaned_undo {
        "Inspect the journal before retrying the undo"
    } else if command == "asuite sync --undo" {
        "Rerun it with its original host and tool selection"
    } else {
        "Rerun it with its original options while the tool version it synced is active (a changed manifest is refused as a different intent)"
    };
    let detail = if state == "host-entry-pending" {
        format!(
            "{label} {} entry in {file} has an interrupted {command} pending in its receipt. {rerun} before syncing again.",
            target.host
        )
    } else {
        let retry = if orphaned_undo {
            "rerun the undo with a selection that includes this entry"
        } else {
            "rerun the interrupted command with its original options"
        };
        format!(
            "{file} changed after an interrupted {command} of {label} {}. Undo only the changes made since then, so the whole file matches a digest in the pending journal of {}, {retry}, then reapply those changes.",
            target.host,
            path.display()
        )
    };
    finding(
        state,
        detail,
        format!(
            "ls -ld -- {} {}",
            shell_quote(&target.file),
            shell_quote(path)
        ),
    )
}

/// Recover agy's workspace from the canonical project config path in its receipt.
fn agy_workspace(target: &Target) -> Option<&Path> {
    if target.host != "agy" || !target.file.is_absolute() {
        return None;
    }
    TABLE.hosts[&target.host]
        .files
        .iter()
        .filter(|definition| definition.scope == Scope::Project)
        .find_map(|definition| {
            let suffix = Path::new(&definition.path);
            if !target.file.ends_with(suffix) {
                return None;
            }
            suffix
                .components()
                .try_fold(target.file.as_path(), |path, _| path.parent())
        })
}

/// The repair printed for `host-entry-skew`: a sync that can succeed in the
/// reported state, else an inspection command.
fn skew_repair(
    tool: &str,
    target: &Target,
    host_paths: &HostPaths,
    receipts_unreadable: bool,
    direct: bool,
) -> String {
    let file = &target.file;
    let workspace = if receipts_unreadable {
        None
    } else if target.host == "agy" {
        agy_workspace(target).map(|workspace| format!(" --workspace {}", shell_quote(workspace)))
    } else if host_paths
        .paths
        .get(&target.host)
        .is_some_and(|paths| paths.contains(file))
    {
        Some(String::new())
    } else {
        None
    };
    workspace.map_or_else(
        || format!("ls -ld -- {}", shell_quote(file)),
        |workspace| {
            format!(
                "asuite sync --hosts {} --tools {tool}{workspace}{} --apply",
                target.host,
                if direct { " --direct" } else { "" }
            )
        },
    )
}

/// Why `entry` is not one that Suite registers for a workspace tool with this
/// `launcher`. `None` means that a named sync may replace it.
pub fn foreign_workspace_entry(launcher: &Path, id: &str, entry: &Value) -> Option<&'static str> {
    let (program, args) = match entry["command"].as_array().and_then(|a| a.split_first()) {
        Some((program, args)) => (program, args),
        None => (
            &entry["command"],
            entry["args"].as_array().map_or(&[][..], Vec::as_slice),
        ),
    };
    let program = program.as_str().map(Path::new);
    // Suite 0.1.45 registered ajob through its shim, which cannot start it now.
    if id == "ajob"
        && program == Some(&*launcher.with_file_name("asuite"))
        && matches!(args, [shim, tool] if shim == "mcp-shim" && tool == "ajob")
    {
        return None;
    }
    if program != Some(launcher) {
        return Some("the recorded launcher differs");
    }
    match args {
        [mcp] if mcp == "mcp" => None,
        [mcp, flag, _] if mcp == "mcp" && flag == "--workspace" => None,
        _ => Some("the recorded launcher arguments differ"),
    }
}

/// The launcher binary `asuite sync --direct` names for a tool's MCP server.
pub fn mcp_binary<'a>(tool: &'a Tool, mcp: &Mcp) -> Option<&'a str> {
    tool.binaries
        .iter()
        .find(|binary| **binary == mcp.server)
        .or_else(|| tool.binaries.first())
        .map(String::as_str)
}

/// The MCP entry `asuite sync` writes for one host.
pub fn host_entry(
    host: &str,
    executable: &Path,
    args: &[&str],
    mcp: &Mcp,
    workspace: Option<&Path>,
) -> Value {
    if host == "agy"
        && let Some(workspace) = workspace
    {
        return json!({ "command": executable, "args": args, "cwd": workspace });
    }
    match host {
        "claude" => {
            let mut entry = json!({ "command": executable, "args": args, "type": "stdio" });
            if mcp.server == "amem" {
                entry["env"] = json!({ "AMEM_ORIGIN_HOST": "claude" });
            }
            entry
        }
        "opencode" => {
            let command: Vec<_> = std::iter::once(json!(executable))
                .chain(args.iter().map(|arg| json!(arg)))
                .collect();
            json!({ "type": "local", "command": command, "enabled": true })
        }
        "codex" => {
            let grants = read_only_tools(mcp)
                .into_iter()
                .map(|name| (name.to_owned(), json!({"approval_mode": "approve"})))
                .collect::<serde_json::Map<_, _>>();
            let mut entry = json!({"command": executable, "args": args});
            if !grants.is_empty() {
                entry["tools"] = Value::Object(grants);
            }
            entry
        }
        "copilot" => {
            json!({ "command": executable, "args": args, "type": "local", "tools": ["*"] })
        }
        "jcode" => json!({ "command": executable, "args": args, "shared": false }),
        _ => json!({ "command": executable, "args": args }),
    }
}

fn read_only_tools(mcp: &Mcp) -> BTreeSet<&str> {
    let mut permissions = BTreeMap::new();
    for tool in &mcp.tools {
        let (name, allow) = match tool {
            McpTool::Detail { name, read_only } => (name.as_str(), *read_only == Some(true)),
            McpTool::Name(name) => (name.as_str(), false),
        };
        if !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            permissions
                .entry(name)
                .and_modify(|stored| *stored &= allow)
                .or_insert(allow);
        }
    }
    permissions
        .into_iter()
        .filter_map(|(name, allow)| allow.then_some(name))
        .collect()
}

#[derive(Deserialize)]
struct InstalledPlugin {
    api: u32,
    tool: String,
    module: PathBuf,
    sha256: String,
}

/// An interrupted undo, which `conflict` names the receipt of when another
/// writer changed the manifest since.
fn console_undo(id: &str, path: &Path, conflict: Option<&Path>) -> Finding {
    let undo = format!("asuite sync --hosts console --tools {id} --undo");
    match conflict {
        Some(receipt) => finding(
            "console-undo-conflict",
            format!(
                "Console manifest {} changed during an interrupted undo. Keep a copy if the edit matters, {}, then run {undo}.",
                path.display(),
                console::restore_before_step(receipt)
            ),
            format!("ls -ld -- {} {}", shell_quote(path), shell_quote(receipt)),
        ),
        None => finding(
            "console-undo-pending",
            format!(
                "An interrupted undo of console manifest {} is pending. Finish it before applying again.",
                path.display()
            ),
            undo,
        ),
    }
}

/// A registration of another version that stays after a rollback to a version
/// without a plugin.
fn console_unprovided(
    store: &Store,
    tool: &Tool,
    version: &Version,
    plugins: &Path,
) -> Option<Finding> {
    let id = &tool.id;
    let slot = tool.console_slot(None);
    let receipts = store.home().join("receipts");
    let file = plugins.join(format!("{slot}.json"));
    if !console::registered_by(plugins, &receipts, slot, &store.package_dir(id)).unwrap_or(false) {
        return None;
    }
    if console::pending_undo(plugins, &receipts, slot).unwrap_or(false) {
        let conflict = console::pending_undo_conflict(plugins, &receipts, slot).ok()?;
        return Some(console_undo(id, &file, conflict.as_deref()));
    }
    Some(finding(
        "console-version-skew",
        format!(
            "{} is the console plugin of another version, and {id} {version} has none",
            file.display()
        ),
        format!("asuite sync --hosts console --tools {id} --undo"),
    ))
}

/// The workspace file that Suite wrote for a console plugin follows the setting.
/// An invalid setting has its own finding.
fn console_workspace(
    store: &Store,
    tool: &Tool,
    plugin: Option<&ConsolePlugin>,
    plugins: &Path,
) -> Option<Finding> {
    let id = &tool.id;
    let slot = tool.console_slot(plugin);
    let receipts = store.home().join("receipts");
    let registered =
        console::registered_by(plugins, &receipts, slot, &store.package_dir(id)).unwrap_or(false);
    // The undo of the registration removes this file too, and has its finding.
    if registered
        && (plugin.is_none() || console::pending_undo(plugins, &receipts, slot).unwrap_or(false))
    {
        return None;
    }
    let setting = match plugin {
        Some(_) => crate::service::load_workspace(store.home(), id).ok()?,
        None => None,
    };
    let root = console::workspaces_root(plugins);
    let file = root.join(format!("{slot}.json"));
    let undo = format!("asuite sync --hosts console --tools {id} --undo");
    let (detail, repair) = match console::workspace_skew(&root, &receipts, slot, setting.as_deref())
    {
        Ok(None) => return None,
        Ok(Some(_)) if plugin.is_none() => (
            format!(
                "{} is left from a console plugin, and the active {id} has none",
                file.display()
            ),
            undo,
        ),
        // The interrupted removal of a file whose plugin stays registered
        // followed the setting instead.
        Ok(Some(Operation::Undo)) if !registered => (
            format!(
                "an interrupted undo of the {id} console plugin left {}",
                file.display()
            ),
            undo,
        ),
        Ok(Some(_)) => (
            format!(
                "{} does not match the tools.{id}.workspace setting",
                file.display()
            ),
            format!("asuite sync --hosts console --tools {id} --apply"),
        ),
        // Sync refuses the file for the same reason.
        Err(error) => (
            error.to_string(),
            format!("ls -ld -- {}", shell_quote(&file)),
        ),
    };
    Some(finding("console-workspace-skew", detail, repair))
}

fn console_alignment(
    store: &Store,
    tool: &Tool,
    version: &Version,
    slot: &str,
    declared: &ConsolePlugin,
    root: &Path,
    findings: &mut Vec<Finding>,
) -> Option<Alignment> {
    let path = root.join(format!("{slot}.json"));
    let module_root = store.version_dir(&tool.id, version);
    let mut conflict = None;
    // Of the active release, whatever is registered: an apply registers that one.
    let refused = tool
        .uses_workspace()
        .then(|| {
            let module = store.package_asset(tool, version, Path::new(&declared.path));
            console::refused_module_path(&module.ok()?).ok()?
        })
        .flatten();
    let mut inspect = || -> Result<Option<&'static str>> {
        if let Some(receipt) =
            console::pending_undo_conflict(root, &store.home().join("receipts"), slot)?
        {
            conflict = Some(receipt);
            return Ok(Some("console-undo-conflict"));
        }
        if console::pending_undo(root, &store.home().join("receipts"), slot)? {
            return Ok(Some("console-undo-pending"));
        }
        let package = store.package_dir(&tool.id);
        let owned =
            console::owned_by_package(root, &store.home().join("receipts"), slot, &package)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Without a console, there is nothing to register the panel in.
                let expected = refused.is_some() && root.parent().is_some_and(Path::is_dir);
                return Ok((owned || expected).then_some("console-manifest-missing"));
            }
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() || metadata.len() > 1024 * 1024 {
            return Err("expected a regular console manifest of at most 1 MiB".into());
        }
        let plugin: InstalledPlugin = serde_json::from_slice(&fs::read(&path)?)?;
        if plugin.tool != slot {
            return Ok(Some("console-tool-slot-mismatch"));
        }
        if !plugin.module.starts_with(package) {
            return Ok(owned.then_some("console-entry-drift"));
        }
        if !plugin.module.starts_with(&module_root) {
            return Ok(Some("console-version-skew"));
        }
        let module = plugin.module.canonicalize()?;
        let wanted = store.package_asset(tool, version, Path::new(&declared.path))?;
        if module != wanted || Some(plugin.api) != declared.api {
            return Ok(Some("console-entry-drift"));
        }
        if file_digest(&module)? != plugin.sha256 {
            return Ok(Some("console-hash-skew"));
        }
        Ok(Some("aligned"))
    };
    let state = match inspect() {
        Ok(state) => match state? {
            "aligned"
            | "console-version-skew"
            | "console-hash-skew"
            | "console-manifest-missing"
            | "console-entry-drift"
                if refused.is_some() =>
            {
                "console-module-unsafe"
            }
            state => state,
        },
        Err(error) => {
            findings.push(finding(
                "console-manifest-unreadable",
                format!("{}: {error}", path.display()),
                format!(
                    "ls -ld -- {} {}",
                    shell_quote(&path),
                    shell_quote(&module_root)
                ),
            ));
            "unreadable"
        }
    };
    if matches!(state, "console-undo-conflict" | "console-undo-pending") {
        findings.push(console_undo(&tool.id, &path, conflict.as_deref()));
    } else if let Some(part) = refused.filter(|_| state == "console-module-unsafe") {
        findings.push(finding(
            state,
            format!(
                "The console does not load the {} panel, because others own or can write to {}; the modes inside a package are part of its checksum",
                tool.id,
                part.display()
            ),
            format!("ls -ld -- {}", shell_quote(&part)),
        ));
    } else if state == "console-tool-slot-mismatch" {
        findings.push(finding(
            state,
            format!(
                "Console manifest {} names a different tool than slot {slot}",
                path.display()
            ),
            format!("ls -ld -- {}", shell_quote(&path)),
        ));
    } else if matches!(
        state,
        "console-version-skew"
            | "console-hash-skew"
            | "console-manifest-missing"
            | "console-entry-drift"
    ) {
        findings.push(finding(
            state,
            format!(
                "{} console manifest {} does not match current {version}",
                tool.id,
                path.display()
            ),
            format!("asuite sync --hosts console --tools {} --apply", tool.id),
        ));
    }
    Some(Alignment {
        target: slot.into(),
        file: path,
        state,
    })
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(host: &str, file: &str) -> Target {
        Target {
            host: host.into(),
            file: file.into(),
            name: "fixture".into(),
        }
    }

    #[test]
    fn only_ajob_has_a_replaceable_shim_entry() {
        for (id, replaceable) in [("ajob", true), ("achan", false)] {
            let launcher = Path::new("/s/bin").join(id);
            let shim = json!({ "command": "/s/bin/asuite", "args": ["mcp-shim", id] });
            let reason = foreign_workspace_entry(&launcher, id, &shim);
            assert_eq!(reason.is_none(), replaceable, "{id}");
            let own = json!({ "command": launcher, "args": ["mcp"] });
            assert_eq!(foreign_workspace_entry(&launcher, id, &own), None);
        }
    }

    #[test]
    fn agy_alignment_leaves_a_foreign_receipt_cwd_to_its_owner() {
        use suite_hosts::entry::apply_entry;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = Store::new(root.join("suite"));
        let catalog = Catalog::parse(include_str!("../../../catalog/v1.toml")).unwrap();
        let tool = catalog.get("amem").unwrap();
        let config = root.join("workspace/.agents/mcp_config.json");
        let directory = store.home().join("receipts");
        let target = Target {
            host: "agy".into(),
            file: config.clone(),
            name: "amem".into(),
        };
        let paths = HostPaths {
            paths: [("agy".into(), vec![config])].into(),
            suite_receipts: Some(directory.clone()),
            ..HostPaths::default()
        };
        let plan = plan_entry(
            &paths,
            "agy",
            "amem",
            Some(json!({
                "command": store.home().join("bin/asuite"),
                "args": ["mcp-shim", "amem"]
            })),
            Some("other"),
        )
        .unwrap();
        apply_entry(&plan, &directory, &Default::default()).unwrap();

        let mut findings = Vec::new();
        // Discovery supplies no owned receipt for this target. The readable
        // foreign receipt is still present when host_alignment checks ownership.
        assert!(owned_receipts(&store, &mut findings).is_empty());
        let alignment = host_alignment(
            &store,
            tool,
            true,
            &target,
            None,
            HostContext {
                paths: &paths,
                receipts_unreadable: false,
                pending_files: &BTreeSet::new(),
                store_refusal: None,
                mcp: tool.mcp.as_ref().unwrap(),
                tool_workspace: Ok(None),
                manifest_known: true,
                receipt_invalid: false,
            },
            &mut findings,
        )
        .unwrap();
        assert_eq!(alignment.state, "aligned");
        assert!(findings.is_empty());
    }

    #[test]
    fn skew_repair_names_a_runnable_sync_or_an_inspection() {
        let mut paths = HostPaths::default();
        paths
            .paths
            .insert("kimi".into(), vec![PathBuf::from("/h/.kimi-code/mcp.json")]);
        let user = target("kimi", "/h/.kimi-code/mcp.json");
        assert_eq!(
            skew_repair("fixture", &user, &paths, false, false),
            "asuite sync --hosts kimi --tools fixture --apply"
        );
        // A direct entry for a shim-enabled tool keeps its mode.
        assert_eq!(
            skew_repair("fixture", &user, &paths, false, true),
            "asuite sync --hosts kimi --tools fixture --direct --apply"
        );
        // Unreadable receipts: a sync cannot succeed, so inspect instead.
        assert_eq!(
            skew_repair("fixture", &user, &paths, true, false),
            "ls -ld -- '/h/.kimi-code/mcp.json'"
        );
        // A file outside the resolved paths falls back to inspection.
        assert_eq!(
            skew_repair(
                "fixture",
                &target("kimi", "/elsewhere/mcp.json"),
                &paths,
                false,
                false
            ),
            "ls -ld -- '/elsewhere/mcp.json'"
        );
        let agy = TABLE.hosts["agy"]
            .files
            .iter()
            .find(|definition| definition.scope == Scope::Project)
            .unwrap();
        let file = Path::new("/work/it's").join(&agy.path);
        assert_eq!(
            skew_repair(
                "fixture",
                &target("agy", file.to_str().unwrap()),
                &paths,
                false,
                false
            ),
            "asuite sync --hosts agy --tools fixture --workspace '/work/it'\"'\"'s' --apply"
        );
    }
}
