use crate::Result;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use suite_catalog::{catalog::Catalog, store::Store};

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "macos")]
use std::process::Command;

const LAYERS: [&str; 6] = [
    "shims",
    "mcp_backends",
    "hub_daemons",
    "hub_children",
    "launchers",
    "consoles",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRecord {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub rss_bytes: u64,
    pub command: String,
    pub sockets_or_ports: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProcessReport {
    pub layers: Vec<ProcessLayer>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProcessLayer {
    pub name: String,
    pub count: usize,
    pub rss_bytes: u64,
    pub processes: Vec<ProcessInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub ppid: u32,
    pub command: String,
    pub rss_bytes: u64,
    pub sockets_or_ports: Vec<String>,
}

pub fn process_table(store: &Store) -> Result<ProcessReport> {
    let (records, denied_pids) = collect_processes()?;
    let catalog = Catalog::load(store.home())?;
    let mut report = process_table_from(store.home(), &catalog, &records, &denied_pids);
    attach_socket_endpoints(&mut report)?;
    Ok(report)
}

pub fn process_table_from(
    suite_home: &Path,
    catalog: &Catalog,
    records: &[ProcessRecord],
    denied_pids: &[u32],
) -> ProcessReport {
    let mut report = ProcessReport {
        layers: LAYERS
            .iter()
            .map(|name| ProcessLayer {
                name: (*name).into(),
                ..ProcessLayer::default()
            })
            .collect(),
        warnings: denied_pids
            .iter()
            .map(|pid| format!("Skipped own-UID process {pid}: permission denied"))
            .collect(),
    };

    let suite_home = normalize(suite_home);
    let tools = catalog
        .tools
        .iter()
        .map(|tool| {
            (
                tool.id.as_str(),
                tool.binaries
                    .iter()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let hub_daemons = records
        .iter()
        .filter(|record| is_hub_daemon(&record.command))
        .map(|record| record.pid)
        .collect::<BTreeSet<_>>();
    let mut hub_children = records
        .iter()
        .filter(|record| has_hub_ancestor(record, records, &hub_daemons))
        .map(|record| record.pid)
        .collect::<BTreeSet<_>>();
    hub_children.retain(|pid| !hub_daemons.contains(pid));

    for record in records {
        let Some(layer) = classify(record, &suite_home, &tools, &hub_daemons, &hub_children) else {
            continue;
        };
        let group = &mut report.layers[layer];
        group.count += 1;
        group.rss_bytes = group.rss_bytes.saturating_add(record.rss_bytes);
        group.processes.push(ProcessInfo {
            pid: record.pid,
            ppid: record.ppid,
            command: record.command.clone(),
            rss_bytes: record.rss_bytes,
            sockets_or_ports: record.sockets_or_ports.clone(),
        });
    }
    for layer in &mut report.layers {
        layer.processes.sort_by_key(|process| process.pid);
    }
    report.warnings.sort();
    report
}

fn classify(
    record: &ProcessRecord,
    suite_home: &Path,
    tools: &BTreeMap<&str, BTreeSet<&str>>,
    hub_daemons: &BTreeSet<u32>,
    hub_children: &BTreeSet<u32>,
) -> Option<usize> {
    let command = record.command.as_str();
    let executable = command.split_whitespace().next().unwrap_or("");
    let basename = Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(executable);

    if basename == "asuite" && command.contains("mcp-shim") {
        return Some(0);
    }
    if Path::new(executable).starts_with(suite_home)
        && command.split_whitespace().any(|arg| arg == "mcp")
    {
        return Some(1);
    }
    if hub_daemons.contains(&record.pid) {
        return Some(2);
    }
    if is_console(command) {
        return Some(5);
    }
    if hub_children.contains(&record.pid) {
        return Some(3);
    }
    if Path::new(executable).starts_with(suite_home)
        || basename == "asuite"
        || tools.values().any(|binaries| binaries.contains(basename))
    {
        return Some(4);
    }
    None
}

fn is_hub_daemon(command: &str) -> bool {
    let basename = command
        .split_whitespace()
        .next()
        .and_then(|path| Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
    (basename == "ahub" || basename == "agent-hub")
        && command.split_whitespace().any(|arg| {
            matches!(
                arg,
                "mcp" | "serve" | "channel-bridge" | "daemon" | "hub-serve"
            )
        })
}

fn is_console(command: &str) -> bool {
    let executable = command.split_whitespace().next().unwrap_or("");
    let basename = Path::new(executable)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    matches!(basename, "acon" | "agent-console") || command.contains("agent-console")
}

fn has_hub_ancestor(
    record: &ProcessRecord,
    records: &[ProcessRecord],
    daemons: &BTreeSet<u32>,
) -> bool {
    let by_pid = records
        .iter()
        .map(|item| (item.pid, item.ppid))
        .collect::<BTreeMap<_, _>>();
    let mut parent = record.ppid;
    let mut visited = BTreeSet::new();
    while parent != 0 && visited.insert(parent) {
        if daemons.contains(&parent) {
            return true;
        }
        parent = by_pid.get(&parent).copied().unwrap_or_default();
    }
    false
}

fn normalize(path: &Path) -> PathBuf {
    match path.canonicalize() {
        Ok(path) => path,
        Err(_) => path.to_owned(),
    }
}

fn attach_socket_endpoints(report: &mut ProcessReport) -> Result<()> {
    let pids = report
        .layers
        .iter()
        .flat_map(|layer| layer.processes.iter().map(|process| process.pid))
        .collect::<Vec<_>>();
    #[cfg(target_os = "linux")]
    let (sockets, denied) = {
        let names = linux_socket_names()?;
        let mut sockets = BTreeMap::new();
        let mut denied = Vec::new();
        for pid in &pids {
            match linux_process_sockets(*pid, &names) {
                Ok(Some(found)) => {
                    sockets.insert(*pid, found);
                }
                Ok(None) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    denied.push(*pid)
                }
                Err(error) => return Err(format!("inspect process {pid} sockets: {error}").into()),
            }
        }
        (sockets, denied)
    };
    #[cfg(target_os = "macos")]
    let (sockets, denied) = macos_socket_names(&pids)?;
    for layer in &mut report.layers {
        layer.processes.retain_mut(|process| {
            if denied.contains(&process.pid) {
                layer.rss_bytes = layer.rss_bytes.saturating_sub(process.rss_bytes);
                layer.count = layer.count.saturating_sub(1);
                return false;
            }
            if let Some(names) = sockets.get(&process.pid) {
                process.sockets_or_ports = names.clone();
            }
            true
        });
    }
    report.warnings.extend(denied.iter().map(|pid| {
        format!("Skipped own-UID process {pid}: permission denied reading socket endpoints")
    }));
    report.warnings.sort();
    report.warnings.dedup();
    Ok(())
}

#[cfg(target_os = "linux")]
fn linux_process_sockets(
    pid: u32,
    socket_names: &BTreeMap<String, String>,
) -> std::io::Result<Option<Vec<String>>> {
    let directory = Path::new("/proc").join(pid.to_string()).join("fd");
    let mut sockets = BTreeSet::new();
    for fd in fs::read_dir(directory)? {
        let fd = fd?;
        match fs::read_link(fd.path()) {
            Ok(target) => {
                let target = target.to_string_lossy();
                if let Some(inode) = target
                    .strip_prefix("socket:[")
                    .and_then(|value| value.strip_suffix(']'))
                    && let Some(name) = socket_names.get(inode)
                {
                    sockets.insert(name.clone());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Some(sockets.into_iter().collect()))
}

#[cfg(target_os = "linux")]
fn collect_processes() -> Result<(Vec<ProcessRecord>, Vec<u32>)> {
    use std::os::unix::fs::MetadataExt;

    let mut records = Vec::new();
    let mut denied = Vec::new();
    let own_uid = suite_catalog::process::invoking_uid();
    for entry in fs::read_dir("/proc").map_err(|error| format!("list /proc: {error}"))? {
        let entry = entry.map_err(|error| format!("read /proc entry: {error}"))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        match linux_record(&entry.path(), pid) {
            Ok(record) if record.uid == own_uid => records.push(record),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                let uid = fs::metadata(entry.path())
                    .map(|metadata| metadata.uid())
                    .ok();
                if uid == Some(own_uid) {
                    denied.push(pid);
                } else {
                    return Err(format!("inspect process {pid}: {error}").into());
                }
            }
            Err(error) => return Err(format!("inspect process {pid}: {error}").into()),
        }
    }
    records.sort_by_key(|record| record.pid);
    denied.sort_unstable();
    Ok((records, denied))
}

#[cfg(target_os = "linux")]
fn linux_record(path: &Path, pid: u32) -> std::io::Result<ProcessRecord> {
    let status = fs::read_to_string(path.join("status"))?;
    let uid = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|uid| uid.parse().ok())
        .ok_or_else(|| std::io::Error::other("process status has no UID"))?;
    let rss_bytes = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|rss| rss.parse::<u64>().ok())
        .unwrap_or_default()
        .saturating_mul(1024);
    let stat = fs::read_to_string(path.join("stat"))?;
    let close = stat
        .rfind(')')
        .ok_or_else(|| std::io::Error::other("malformed process stat"))?;
    let fields = stat[close + 1..].split_whitespace().collect::<Vec<_>>();
    let ppid = fields
        .get(1)
        .ok_or_else(|| std::io::Error::other("process stat has no parent PID"))?
        .parse()
        .map_err(std::io::Error::other)?;
    let raw = fs::read(path.join("cmdline"))?;
    let command = if raw.is_empty() {
        stat[..stat.find('(').unwrap_or_default()].trim().to_owned()
    } else {
        String::from_utf8_lossy(&raw)
            .split('\0')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    Ok(ProcessRecord {
        pid,
        ppid,
        uid,
        rss_bytes,
        command,
        sockets_or_ports: Vec::new(),
    })
}

#[cfg(target_os = "linux")]
fn linux_socket_names() -> Result<BTreeMap<String, String>> {
    let mut sockets = BTreeMap::new();
    for (file, protocol) in [
        ("tcp", "tcp"),
        ("tcp6", "tcp6"),
        ("udp", "udp"),
        ("udp6", "udp6"),
    ] {
        let path = Path::new("/proc/net").join(file);
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && file.ends_with('6') => {
                continue;
            }
            Err(error) => {
                return Err(format!("read socket table {}: {error}", path.display()).into());
            }
        };
        for line in contents.lines().skip(1) {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            if fields.len() < 10 {
                continue;
            }
            let Some((_, port)) = fields[1].rsplit_once(':') else {
                continue;
            };
            let Ok(port) = u16::from_str_radix(port, 16) else {
                continue;
            };
            sockets.insert(fields[9].to_owned(), format!("{protocol}:{port}"));
        }
    }
    let path = Path::new("/proc/net/unix");
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("read socket table {}: {error}", path.display()))?;
    for line in contents.lines().skip(1) {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() >= 7 {
            let name = fields
                .get(7)
                .map_or_else(|| "unix".to_owned(), |path| format!("unix:{path}"));
            sockets.insert(fields[6].to_owned(), name);
        }
    }
    Ok(sockets)
}

#[cfg(target_os = "macos")]
fn collect_processes() -> Result<(Vec<ProcessRecord>, Vec<u32>)> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,uid=,rss=,command="])
        .output()
        .map_err(|error| format!("run ps for process inspection: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "ps process inspection failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let mut records = Vec::new();
    for (line_number, line) in String::from_utf8_lossy(&output.stdout).lines().enumerate() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() < 5 {
            return Err(format!("parse ps output row {}", line_number + 1).into());
        }
        records.push(ProcessRecord {
            pid: fields[0].parse()?,
            ppid: fields[1].parse()?,
            uid: fields[2].parse()?,
            rss_bytes: fields[3].parse::<u64>()?.saturating_mul(1024),
            command: fields[4..].join(" "),
            sockets_or_ports: Vec::new(),
        });
    }
    let own_uid = suite_catalog::process::invoking_uid();
    records.retain(|record| record.uid == own_uid);
    Ok((records, Vec::new()))
}

#[cfg(target_os = "macos")]
type SocketEndpoints = BTreeMap<u32, Vec<String>>;

#[cfg(target_os = "macos")]
fn macos_socket_names(pids: &[u32]) -> Result<(SocketEndpoints, Vec<u32>)> {
    let mut sockets = BTreeMap::<u32, BTreeSet<String>>::new();
    let mut denied = BTreeSet::new();
    for chunk in pids.chunks(128) {
        let pid_list = chunk
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let output = Command::new("/usr/sbin/lsof")
            .args(["-nP", "-a", "-p", &pid_list, "-Fptn"])
            .output()
            .map_err(|error| format!("run lsof for socket inspection: {error}"))?;
        let mut current_pid = None;
        let mut socket_type = false;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some(pid) = line
                .strip_prefix('p')
                .and_then(|value| value.parse::<u32>().ok())
            {
                current_pid = Some(pid);
                socket_type = false;
            } else if let Some(kind) = line.strip_prefix('t') {
                socket_type = matches!(kind, "IPv4" | "IPv6" | "unix");
            } else if let Some(name) = line.strip_prefix('n')
                && socket_type
                && let Some(pid) = current_pid
            {
                sockets.entry(pid).or_default().insert(name.to_owned());
            }
        }
        if !output.status.success() && !output.stderr.is_empty() {
            let detail = String::from_utf8_lossy(&output.stderr);
            if !detail.contains("Permission denied") {
                return Err(format!("lsof socket inspection failed: {detail}").into());
            }
            for pid in chunk {
                let single = Command::new("/usr/sbin/lsof")
                    .args(["-nP", "-a", "-p", &pid.to_string(), "-Fptn"])
                    .output()
                    .map_err(|error| format!("inspect process {pid} sockets: {error}"))?;
                if String::from_utf8_lossy(&single.stderr).contains("Permission denied") {
                    denied.insert(*pid);
                } else if !single.status.success()
                    && !single.stderr.is_empty()
                    && single.stdout.is_empty()
                {
                    return Err(format!(
                        "inspect process {pid} sockets failed: {}",
                        String::from_utf8_lossy(&single.stderr)
                    )
                    .into());
                }
            }
            if denied.is_empty() {
                return Err(format!("lsof socket inspection failed: {detail}").into());
            }
        }
    }
    Ok((
        sockets
            .into_iter()
            .map(|(pid, names)| (pid, names.into_iter().collect()))
            .collect(),
        denied.into_iter().collect(),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn collect_processes() -> Result<(Vec<ProcessRecord>, Vec<u32>)> {
    Err("process inspection is supported on macOS and Linux".into())
}

#[cfg(test)]
mod tests {
    use super::{ProcessRecord, process_table_from};
    use std::path::Path;
    use suite_catalog::catalog::Catalog;

    #[test]
    fn fixture_process_table_reports_six_layers_and_rss_totals() {
        let catalog = Catalog::parse(
            r#"version = 1
[[tools]]
id = "fixture"
kind = "release"
source = "example/fixture"
pin = "1.0.0"
binaries = ["fixture"]
"#,
        )
        .unwrap();
        let records = vec![
            ProcessRecord {
                pid: 10,
                ppid: 1,
                uid: 7,
                rss_bytes: 100,
                command: "/suite/bin/asuite mcp-shim fixture".into(),
                sockets_or_ports: vec!["unix:/tmp/shim.sock".into()],
            },
            ProcessRecord {
                pid: 11,
                ppid: 10,
                uid: 7,
                rss_bytes: 200,
                command: "/suite/pkgs/fixture/1.0.0/bin/fixture mcp".into(),
                sockets_or_ports: Vec::new(),
            },
            ProcessRecord {
                pid: 20,
                ppid: 1,
                uid: 7,
                rss_bytes: 300,
                command: "/suite/bin/ahub serve".into(),
                sockets_or_ports: vec!["127.0.0.1:8900".into()],
            },
            ProcessRecord {
                pid: 21,
                ppid: 20,
                uid: 7,
                rss_bytes: 400,
                command: "node /opt/agent-hub/worker.js".into(),
                sockets_or_ports: Vec::new(),
            },
            ProcessRecord {
                pid: 30,
                ppid: 1,
                uid: 7,
                rss_bytes: 500,
                command: "/suite/bin/.asuite-launcher".into(),
                sockets_or_ports: Vec::new(),
            },
            ProcessRecord {
                pid: 40,
                ppid: 1,
                uid: 7,
                rss_bytes: 600,
                command: "/Applications/acon.app/Contents/MacOS/acon serve".into(),
                sockets_or_ports: vec!["127.0.0.1:3210".into()],
            },
            ProcessRecord {
                pid: 50,
                ppid: 1,
                uid: 7,
                rss_bytes: 999,
                command: "/usr/bin/unrelated".into(),
                sockets_or_ports: Vec::new(),
            },
        ];
        let report = process_table_from(Path::new("/suite"), &catalog, &records, &[99]);
        assert_eq!(
            report
                .layers
                .iter()
                .map(|layer| layer.name.as_str())
                .collect::<Vec<_>>(),
            [
                "shims",
                "mcp_backends",
                "hub_daemons",
                "hub_children",
                "launchers",
                "consoles"
            ]
        );
        assert_eq!(
            report
                .layers
                .iter()
                .map(|layer| layer.count)
                .collect::<Vec<_>>(),
            [1; 6]
        );
        assert_eq!(
            report
                .layers
                .iter()
                .map(|layer| layer.rss_bytes)
                .collect::<Vec<_>>(),
            [100, 200, 300, 400, 500, 600]
        );
        assert_eq!(
            report.warnings,
            ["Skipped own-UID process 99: permission denied"]
        );
        assert_eq!(
            report.layers[0].processes[0].sockets_or_ports,
            ["unix:/tmp/shim.sock"]
        );
    }
}
