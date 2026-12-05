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

const LAYERS: [&str; 8] = [
    "ahub project daemons",
    "codex app-server children of those daemons",
    "Per-session stdio MCP servers",
    "Per-session hub channel bridge",
    "Resident ahub up launchers",
    "Per-peer ahub claude|codex|jcode wrappers",
    "asuite mcp-shim",
    "consoles",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessRecord {
    pub pid: u32,
    pub ppid: u32,
    pub uid: u32,
    pub rss_bytes: u64,
    pub command: String,
    pub argv: Vec<String>,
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
    pub argv: Vec<String>,
    pub rss_bytes: u64,
    pub sockets_or_ports: Vec<String>,
}

pub fn process_table(store: &Store, hub_home: &Path, catalog: &Catalog) -> Result<ProcessReport> {
    let inspect = || -> Result<ProcessReport> {
        let (records, denied_pids) = collect_processes()?;
        let homes = account_homes();
        let home = homes.as_slice();
        let mut report = process_table_from(
            store.home(),
            hub_home,
            catalog,
            home,
            &records,
            &denied_pids,
        );
        attach_socket_endpoints(&mut report, home);
        Ok(report)
    };
    inspect().map_err(|error| {
        format!("process report unavailable: {error}. Check process and socket access, then retry `asuite ps --json` as the suite owner").into()
    })
}

pub fn process_table_from(
    suite_home: &Path,
    hub_home: &Path,
    catalog: &Catalog,
    home: &[PathBuf],
    records: &[ProcessRecord],
    denied_pids: &[u32],
) -> ProcessReport {
    let redact = Redactor::new(home);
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
            .map(|pid| format!("Skipped process {pid}: permission denied"))
            .collect(),
    };

    let hub_home = normalize(hub_home);
    let roots = LaunchRoots {
        packages: normalize(suite_home).join("pkgs"),
        releases: hub_home.join("releases"),
        console: hub_home.join("console"),
    };
    let tools = catalog
        .tools
        .iter()
        .map(|tool| KnownTool {
            source: tool.source.as_str(),
            binaries: tool.binaries.iter().map(String::as_str).collect(),
        })
        .collect::<Vec<_>>();
    let hub_daemons = records
        .iter()
        .filter(|record| is_ahub_project_daemon(&record.argv, &roots))
        .map(|record| record.pid)
        .collect::<BTreeSet<_>>();
    let parents: BTreeMap<_, _> = records
        .iter()
        .map(|record| (record.pid, record.ppid))
        .collect();
    let mut hub_children = records
        .iter()
        .filter(|record| has_hub_ancestor(record, &parents, &hub_daemons))
        .map(|record| record.pid)
        .collect::<BTreeSet<_>>();
    hub_children.retain(|pid| !hub_daemons.contains(pid));

    for record in records {
        let Some(layer) = classify(record, &roots, &tools, &hub_daemons, &hub_children) else {
            continue;
        };
        let group = &mut report.layers[layer];
        group.count += 1;
        group.rss_bytes = group.rss_bytes.saturating_add(record.rss_bytes);
        group.processes.push(ProcessInfo {
            pid: record.pid,
            ppid: record.ppid,
            // The command line is rebuilt from the redacted arguments, so
            // neither field leaks an address or origin.
            command: if record.argv.is_empty() {
                redact.text(&record.command)
            } else {
                redact.argv(&record.argv).join(" ")
            },
            argv: redact.argv(&record.argv),
            rss_bytes: record.rss_bytes,
            sockets_or_ports: record
                .sockets_or_ports
                .iter()
                .map(|endpoint| redact.text(endpoint))
                .collect(),
        });
    }
    for layer in &mut report.layers {
        layer.processes.sort_by_key(|process| process.pid);
    }
    report.warnings.sort();
    report
}

struct KnownTool<'a> {
    source: &'a str,
    binaries: BTreeSet<&'a str>,
}

fn has_hub_ancestor(
    record: &ProcessRecord,
    parents: &BTreeMap<u32, u32>,
    hub_daemons: &BTreeSet<u32>,
) -> bool {
    let mut parent = record.ppid;
    let mut seen = BTreeSet::from([record.pid]);
    while parent != 0 && seen.insert(parent) {
        if hub_daemons.contains(&parent) {
            return true;
        }
        parent = parents.get(&parent).copied().unwrap_or_default();
    }
    false
}

fn package_argument(argument: &str, source: &str) -> bool {
    let Some((scope, name)) = source.split_once('/') else {
        return Path::new(argument)
            .components()
            .any(|part| part.as_os_str() == source);
    };
    let mut previous_is_scope = false;
    Path::new(argument).components().any(|part| {
        let matches = previous_is_scope && part.as_os_str() == name;
        previous_is_scope = part.as_os_str() == scope;
        matches
    })
}

struct LaunchRoots {
    packages: PathBuf,
    releases: PathBuf,
    console: PathBuf,
}

fn path_basename(value: &str) -> &str {
    Path::new(value)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(value)
}

const REDACTED: &str = "<redacted>";

/// Redacts the output copy of a process row (never the argv used for
/// classification) so `asuite ps --json` can go into a public issue
/// (AGENTS.md): private overlay and LAN addresses, `--origin` hosts, the
/// values of `--host`, `--hostname` and `--public-url` unless they name a
/// loopback, a wildcard bind or a public IP literal, and the home directory
/// (shown as `~`, hiding the account name).
struct Redactor {
    /// Known home directories, longest first.
    homes: Vec<String>,
}

/// The home directories an account name can hide in: `$HOME`, its canonical
/// form and the passwd home of the effective user (an agent sandbox or
/// profile `HOME` differs from the home the hub and console run under).
fn account_homes() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        if let Ok(canonical) = home.canonicalize() {
            homes.push(canonical);
        }
        homes.push(home);
    }
    if let Some(home) = passwd_home() {
        if let Ok(canonical) = home.canonicalize() {
            homes.push(canonical);
        }
        homes.push(home);
    }
    homes
}

fn passwd_home() -> Option<PathBuf> {
    passwd_home_with_buffer(1024)
}

fn passwd_home_with_buffer(initial_size: usize) -> Option<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt,
    };

    const MAX_BUFFER_SIZE: usize = 1024 * 1024;
    let mut buffer = Vec::new();
    let mut size = initial_size.max(1);
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    while size <= MAX_BUFFER_SIZE {
        buffer
            .try_reserve_exact(size.checked_sub(buffer.len())?)
            .ok()?;
        buffer.resize(size, 0);
        let mut record = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found = std::ptr::null_mut();
        // SAFETY: the writable record and buffer remain live through the lookup.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                record.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE {
            size = size.checked_mul(2)?;
            continue;
        }
        if status != 0 || found.is_null() {
            return None;
        }
        // SAFETY: a successful lookup with a non-null result initialized record.
        let home = unsafe { record.assume_init() }.pw_dir;
        if home.is_null() {
            return None;
        }
        // SAFETY: pw_dir is a NUL-terminated string backed by the live buffer.
        let bytes = unsafe { CStr::from_ptr(home) }.to_bytes();
        return (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(bytes)));
    }
    None
}

fn path_char(character: char) -> bool {
    character.is_alphanumeric() || "._-".contains(character)
}

impl Redactor {
    fn new(homes: &[PathBuf]) -> Self {
        let mut homes: Vec<String> = homes
            .iter()
            .filter_map(|home| home.to_str())
            .map(|home| home.trim_end_matches('/').to_owned())
            .filter(|home| home.len() > 1)
            .collect();
        homes.sort_by_key(|home| std::cmp::Reverse(home.len()));
        homes.dedup();
        Self { homes }
    }

    /// Free text: a socket endpoint, a command line or a warning.
    fn text(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for home in &self.homes {
            text = replace_home(&text, home);
        }
        redact_account_segments(&redact_addresses(&strip_url_userinfo(&text)))
    }
    fn argv(&self, argv: &[String]) -> Vec<String> {
        let argv = self.join_split_homes(argv);
        let mut result = Vec::with_capacity(argv.len());
        let mut pending: Option<&str> = None;
        for argument in &argv {
            if let Some(option) = pending.take()
                && !argument.starts_with("--")
            {
                result.push(if !keep_host_value(option, argument) {
                    REDACTED.to_owned()
                } else {
                    self.text(argument)
                });
                continue;
            }
            if let Some(option) = HOST_OPTIONS.iter().find(|option| *argument == **option) {
                pending = Some(option);
                result.push(argument.clone());
                continue;
            }
            if let Some((option, value)) = argument.split_once('=')
                && HOST_OPTIONS.contains(&option)
            {
                result.push(if !keep_host_value(option, value) {
                    format!("{option}={REDACTED}")
                } else {
                    format!("{option}={}", self.text(value))
                });
                continue;
            }
            if argument.contains(char::is_whitespace) {
                result.push(self.text(&redact_embedded_hosts(argument)));
            } else {
                result.push(self.text(argument));
            }
        }
        result
    }

    /// The macOS `ps` fallback splits argv on whitespace, so a home with a
    /// space can span several arguments. Rejoin such runs for redaction.
    fn join_split_homes(&self, argv: &[String]) -> Vec<String> {
        let mut argv = argv.to_vec();
        for home in self.homes.iter().filter(|home| home.contains(' ')) {
            let pieces: Vec<&str> = home.split(' ').collect();
            let mut index = 0;
            while index + pieces.len() <= argv.len() {
                let last = pieces.len() - 1;
                let matches = argv[index].ends_with(pieces[0])
                    && (1..last).all(|piece| argv[index + piece] == pieces[piece])
                    && argv[index + last]
                        .strip_prefix(pieces[last])
                        .is_some_and(|rest| {
                            rest.chars().next().is_none_or(|next| !path_char(next))
                        });
                if matches {
                    let joined = argv[index..=index + last].join(" ");
                    argv.splice(index..=index + last, [joined]);
                }
                index += 1;
            }
        }
        argv
    }
}

/// Replaces a home directory with `~` where it starts a path (at the start
/// or after a non-path character) and ends at a segment boundary.
fn replace_home(text: &str, home: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = rest.find(home) {
        let before = rest[..found].chars().last().or_else(|| out.chars().last());
        let after = &rest[found + home.len()..];
        let bounded = before.is_none_or(|previous| !path_char(previous) && previous != '/')
            && after.chars().next().is_none_or(|next| !path_char(next));
        out.push_str(&rest[..found]);
        out.push_str(if bounded { "~" } else { home });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Hides the account segment of `/Users/<name>` and `/home/<name>` paths
/// that no known home covers: `~` where the path starts, `<user>` inside a
/// longer path (`/private/Users/<user>`).
fn redact_account_segments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let found = ["/Users/", "/home/"]
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|at| (at, *prefix)))
            .min();
        let Some((at, prefix)) = found else {
            break;
        };
        let name_start = at + prefix.len();
        let name_len = rest[name_start..]
            .find(|character: char| !path_char(character))
            .unwrap_or(rest.len() - name_start);
        let name = &rest[name_start..name_start + name_len];
        let previous = rest[..at].chars().last().or_else(|| out.chars().last());
        out.push_str(&rest[..at]);
        let system_home = prefix == "/home/"
            && name == "linuxbrew"
            && previous.is_none_or(|ch| ch.is_whitespace() || matches!(ch, '=' | ':' | '\'' | '"'));
        let nested = previous.is_some_and(path_char);
        if name.is_empty() || name == "Shared" || (nested && name.starts_with('.')) || system_home {
            out.push_str(prefix);
            rest = &rest[name_start..];
            continue;
        }
        if !nested {
            out.push('~');
        } else {
            out.push_str(prefix);
            out.push_str("<user>");
        }
        rest = &rest[name_start + name.len()..];
    }
    out.push_str(rest);
    out
}

fn strip_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (scheme_end, _) in text.match_indices("://") {
        let start = scheme_end + 3;
        let authority = text[start..]
            .split(|ch: char| ch.is_whitespace() || matches!(ch, '/' | '?' | '#' | '"'))
            .next()
            .unwrap_or_default();
        if let Some((userinfo, _)) = authority.rsplit_once('@') {
            out.push_str(&text[copied..start]);
            copied = start + userinfo.len() + 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

const HOST_OPTIONS: [&str; 4] = ["--origin", "--host", "--hostname", "--public-url"];

fn keep_host_value(option: &str, value: &str) -> bool {
    let value = match value.chars().next() {
        Some(quote @ ('\'' | '"')) => {
            let Some(inner) = value.get(1..).and_then(|rest| rest.strip_suffix(quote)) else {
                return false;
            };
            inner
        }
        _ => value,
    };
    option != "--origin"
        && !value.contains(|ch: char| ch.is_whitespace() || matches!(ch, '\'' | '"' | '\\'))
        && host_value_is_public(value)
}

/// Rewrite host option values inside a shell command argument.
fn redact_embedded_hosts(argument: &str) -> String {
    let mut output = String::with_capacity(argument.len());
    write_embedded_hosts(&mut output, argument, 8);
    output
}

fn write_embedded_hosts(output: &mut String, mut rest: &str, depth: usize) {
    if depth == 0 {
        output.push_str(REDACTED);
        return;
    }
    let mut pending = None;
    while !rest.is_empty() {
        let token = rest.trim_start_matches(char::is_whitespace);
        output.push_str(&rest[..rest.len() - token.len()]);
        if token.is_empty() {
            break;
        }
        let word = shell_word(token);
        let name = word
            .decoded
            .split_once('=')
            .map_or(word.decoded.as_str(), |(name, _)| name);
        let option = HOST_OPTIONS.iter().copied().find(|option| *option == name);
        if !word.closed {
            // An arbitrary argv string can end inside a quoted word.
            output.push_str(REDACTED);
        } else if word.decoded.is_empty() && !word.raw.contains(['\'', '"']) {
            // Shell line continuations alone do not consume a pending value.
            output.push_str(word.raw);
        } else if let Some(previous) = pending.take()
            && option.is_none()
            && !word.raw.starts_with("--")
        {
            output.push_str(redacted_host(previous, word.raw));
        } else if let Some(option) = option {
            if let Some(value) = word.value {
                output.push_str(option);
                output.push('=');
                output.push_str(redacted_host(option, value));
            } else {
                pending = Some(option);
                output.push_str(word.raw);
            }
        } else if let Some(quote) = word.enclosing_quote
            && let Some(inner) = word.raw[1..].strip_suffix(quote)
            && inner.contains(char::is_whitespace)
        {
            // The process display can include the quotes around an entire -c argument.
            output.push(quote);
            if quote == '"' && inner.contains('\\') {
                let decoded = decode_double_quoted(inner);
                let mut redacted = String::with_capacity(decoded.len());
                write_embedded_hosts(&mut redacted, &decoded, depth - 1);
                for ch in redacted.chars() {
                    if matches!(ch, '"' | '\\') {
                        output.push('\\');
                    }
                    output.push(ch);
                }
            } else {
                write_embedded_hosts(output, inner, depth - 1);
            }
            output.push(quote);
        } else if word.raw.contains(['\'', '"', '\\'])
            && HOST_OPTIONS
                .iter()
                .any(|option| word.decoded.contains(option))
        {
            // A mixed word can contain a command and trailing shell syntax.
            // Keep none of it if there is no unambiguous option value span.
            output.push_str(REDACTED);
        } else {
            output.push_str(word.raw);
        }
        rest = &token[word.raw.len()..];
    }
}

fn decode_double_quoted(word: &str) -> String {
    let mut decoded = String::with_capacity(word.len());
    let mut chars = word.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(escaped) = chars.next_if(|ch| matches!(ch, '"' | '\\' | '\n'))
        {
            if escaped != '\n' {
                decoded.push(escaped);
            }
        } else {
            decoded.push(ch);
        }
    }
    decoded
}

fn redacted_host<'a>(option: &str, value: &'a str) -> &'a str {
    if keep_host_value(option, value) {
        value
    } else {
        REDACTED
    }
}

struct ShellWord<'a> {
    raw: &'a str,
    decoded: String,
    value: Option<&'a str>,
    closed: bool,
    enclosing_quote: Option<char>,
}

/// Decode a shell word while retaining its original spelling and assignment value.
fn shell_word(text: &str) -> ShellWord<'_> {
    let mut quote = None;
    let mut escaped = false;
    let mut decoded = String::new();
    let mut enclosing = None;
    let mut assignment = None;
    let mut end = text.len();
    for (index, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            if ch == '\n' {
                continue;
            }
        } else if ch == '\\' && !matches!(quote, Some(('\'', _))) {
            escaped = true;
            continue;
        } else if let Some((open, start)) = quote {
            if ch == open {
                quote = None;
                if start == 0 {
                    enclosing = Some((open, index + 1));
                }
                continue;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some((ch, index));
            continue;
        } else if ch.is_whitespace() {
            end = index;
            break;
        }
        if ch == '=' && assignment.is_none() {
            assignment = Some(index + 1);
        }
        decoded.push(ch);
    }
    let raw = &text[..end];
    ShellWord {
        raw,
        decoded,
        value: assignment.map(|start| &raw[start..]),
        closed: quote.is_none(),
        enclosing_quote: enclosing
            .filter(|&(_, closing)| closing == end)
            .map(|(quote, _)| quote),
    }
}

/// Whether a `--host`, `--hostname` or `--public-url` value may stay: a
/// loopback, a wildcard bind or a public IP literal. A hostname is redacted.
fn host_value_is_public(value: &str) -> bool {
    let authority = value.split_once("://").map_or(value, |(_, rest)| rest);
    let authority = authority.split(['/', '?', '#']).next().unwrap_or_default();
    // Userinfo can carry a credential: never keep such a value.
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else if authority.matches(':').count() == 1 {
        authority.split(':').next().unwrap_or_default()
    } else {
        authority
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(address) => address.is_loopback() || address.is_unspecified() || !private_address(host),
        Err(_) => false,
    }
}

/// Replaces private IPv4 addresses (10/8, 172.16/12, 192.168/16, the
/// 100.64/10 overlay range) and unique-local IPv6 (fc00::/7) inside an
/// argument.
fn redact_addresses(argument: &str) -> String {
    let mut out = String::with_capacity(argument.len());
    let bytes = argument.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let is_part = |byte: u8| byte.is_ascii_hexdigit() || byte == b'.' || byte == b':';
        if is_part(bytes[index]) && (index == 0 || !bytes[index - 1].is_ascii_alphanumeric()) {
            let end = (index..bytes.len())
                .find(|&position| !is_part(bytes[position]))
                .unwrap_or(bytes.len());
            let token = &argument[index..end];
            let address_token = token.trim_end_matches('.');
            let punctuation = &token[address_token.len()..];
            // A trailing ":port" belongs to the address token for IPv4.
            let (address, rest) = match address_token.split_once(':') {
                Some((host, port)) if host.contains('.') => (host, Some(port)),
                _ => (address_token, None),
            };
            if private_address(address) {
                out.push_str("<redacted>");
                if let Some(port) = rest {
                    out.push(':');
                    out.push_str(port);
                }
                out.push_str(punctuation);
                index = end;
                continue;
            }
            out.push_str(token);
            index = end;
            continue;
        }
        let character = argument[index..].chars().next().unwrap_or_default();
        out.push(character);
        index += character.len_utf8().max(1);
    }
    out
}

fn private_address(token: &str) -> bool {
    if let Ok(address) = token.parse::<std::net::Ipv4Addr>() {
        let [a, b, ..] = address.octets();
        return address.is_private() || (a == 100 && (64..128).contains(&b));
    }
    token.parse::<std::net::Ipv6Addr>().is_ok_and(|address| {
        // An IPv4-mapped address (::ffff:10.0.0.5) hides a private IPv4.
        address
            .to_ipv4_mapped()
            .is_some_and(|mapped| private_address(&mapped.to_string()))
            || (address.segments()[0] & 0xfe00) == 0xfc00
    })
}

fn launch_target(argv: &[String]) -> Option<(&str, &[String])> {
    let (executable, args) = argv.split_first()?;
    if matches!(
        path_basename(executable),
        "bun" | "node" | "nodejs" | "deno"
    ) {
        let mut args = args;
        loop {
            let (argument, remaining) = args.split_first()?;
            match argument.as_str() {
                "--" => {
                    return remaining
                        .split_first()
                        .map(|(script, args)| (script.as_str(), args));
                }
                "run" => args = remaining,
                "--cwd" | "--preload" | "-r" | "--require" | "--import" | "--loader"
                | "--env-file" | "--config" => {
                    let (_, tail) = remaining.split_first()?;
                    args = tail;
                }
                option if evaluates_code(option) => return None,
                option if option.starts_with('-') => args = remaining,
                _ => return Some((argument.as_str(), remaining)),
            }
        }
    }
    Some((executable, args))
}

/// Whether an interpreter option runs inline code, so the next argument is
/// not a script: `-e`, `--eval[=..]`, `-p`, `--print[=..]` and short clusters
/// such as `-pe`.
fn evaluates_code(option: &str) -> bool {
    if let Some(long) = option.strip_prefix("--") {
        let name = long.split_once('=').map_or(long, |(name, _)| name);
        return matches!(name, "eval" | "print");
    }
    option.strip_prefix('-').is_some_and(|cluster| {
        !cluster.is_empty()
            && cluster.bytes().all(|byte| byte.is_ascii_alphabetic())
            && cluster.bytes().any(|byte| matches!(byte, b'e' | b'p'))
    })
}

fn strip_launch_root<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    let found = path.strip_prefix(root).ok();
    #[cfg(target_os = "macos")]
    let found = found.or_else(|| {
        let alias = suite_catalog::process::macos_private_path_alias(root)?;
        path.strip_prefix(alias).ok()
    });
    found
}

fn hub_release_script(program: &Path, root: &Path) -> bool {
    let Some(relative) = strip_launch_root(program, root) else {
        return false;
    };
    // Preserved sources can sit directly under releases or under a version.
    let mut components = relative.iter().rev();
    components.by_ref().take(3).eq(["main.ts", "cli", "src"])
        && components
            .next()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("source-") && name.len() > "source-".len())
        && components.nth(1).is_none()
}

fn console_program(program: &str, roots: &LaunchRoots) -> bool {
    if matches!(path_basename(program), "acon" | "agent-console") {
        return true;
    }
    let path = Path::new(program);
    if let Some(relative) = strip_launch_root(path, &roots.console) {
        let mut components = relative.iter();
        return components.next().is_some() && components.eq(["bin", "acon.js"]);
    }
    path_basename(program) == "acon.js" && package_argument(program, "@staix/agent-console")
}

fn ahub_program(program: &str, roots: &LaunchRoots) -> bool {
    matches!(path_basename(program), "ahub" | "agent-hub")
        || strip_launch_root(Path::new(program), &roots.packages.join("ahub")).is_some()
        || package_argument(program, "@staix/agent-hub")
        || hub_release_script(Path::new(program), &roots.releases)
}

fn ahub_subcommand(mut args: &[String]) -> Option<&str> {
    loop {
        let (argument, remaining) = args.split_first()?;
        match argument.as_str() {
            "--project" => {
                let (project, tail) = remaining.split_first()?;
                if project.starts_with("--") {
                    return None;
                }
                args = tail;
            }
            "--live-test" => args = remaining,
            command => return Some(command),
        }
    }
}

fn is_ahub_project_daemon(argv: &[String], roots: &LaunchRoots) -> bool {
    launch_target(argv).is_some_and(|(program, args)| {
        let normalized = normalize_program(program);
        (ahub_program(program, roots) || ahub_program(&normalized, roots))
            && args
                .windows(2)
                .any(|pair| pair[0] == "--project" && !pair[1].starts_with('-'))
            && ahub_subcommand(args) == Some("daemon")
    })
}

fn classify(
    record: &ProcessRecord,
    roots: &LaunchRoots,
    tools: &[KnownTool<'_>],
    hub_daemons: &BTreeSet<u32>,
    hub_children: &BTreeSet<u32>,
) -> Option<usize> {
    let (program, args) = launch_target(&record.argv)?;
    let executable = path_basename(program);
    let has_arg = |value: &str| args.iter().any(|argument| argument == value);
    let normalized = normalize_program(program);
    let path = Path::new(normalized.as_ref());

    if executable == "asuite" && args.first().is_some_and(|arg| arg == "mcp-shim") {
        return Some(6);
    }
    if console_program(program, roots) || console_program(&normalized, roots) {
        return Some(7);
    }
    if hub_daemons.contains(&record.pid) {
        return Some(0);
    }
    if executable == "codex"
        && args.first().is_some_and(|arg| arg == "app-server")
        && hub_children.contains(&record.pid)
    {
        return Some(1);
    }
    if path.ends_with("plugins/agent-hub/server.js") {
        return Some(3);
    }
    if has_arg("mcp")
        && (strip_launch_root(Path::new(program), &roots.packages).is_some()
            || strip_launch_root(path, &roots.packages).is_some()
            || tools.iter().any(|tool| {
                tool.binaries.contains(executable) || package_argument(program, tool.source)
            }))
    {
        return Some(2);
    }
    if ahub_program(program, roots) || ahub_program(&normalized, roots) {
        return match ahub_subcommand(args) {
            Some("up") => Some(4),
            Some("claude" | "codex" | "jcode") => Some(5),
            _ => None,
        };
    }
    None
}

fn normalize_program(program: &str) -> std::borrow::Cow<'_, str> {
    let path = Path::new(program);
    if path.is_absolute()
        && let Ok(canonical) = path.canonicalize()
        && let Ok(canonical) = canonical.into_os_string().into_string()
    {
        return canonical.into();
    }
    program.into()
}

fn normalize(path: &Path) -> PathBuf {
    match path.canonicalize() {
        Ok(path) => path,
        Err(_) => path.to_owned(),
    }
}

fn attach_socket_endpoints(report: &mut ProcessReport, home: &[PathBuf]) {
    let pids = report
        .layers
        .iter()
        .flat_map(|layer| layer.processes.iter().map(|process| process.pid))
        .collect::<Vec<_>>();
    #[cfg(target_os = "linux")]
    let endpoints = {
        let names = linux_socket_names();
        pids.iter()
            .map(|pid| {
                let result = match &names {
                    // A process that exited after collection has no endpoints.
                    Ok(names) => socket_result(linux_process_sockets(*pid, names)),
                    Err(error) => Err(error.to_string()),
                };
                (*pid, result)
            })
            .collect::<BTreeMap<_, _>>()
    };
    #[cfg(target_os = "macos")]
    let endpoints = {
        let result = macos_socket_names(&pids);
        pids.iter()
            .map(|pid| {
                let endpoints = match &result {
                    Ok((_, denied)) if denied.contains(pid) => Err("permission denied".to_owned()),
                    Ok((sockets, _)) => Ok(sockets.get(pid).cloned().unwrap_or_default()),
                    Err(error) => Err(error.to_string()),
                };
                (*pid, endpoints)
            })
            .collect::<BTreeMap<_, _>>()
    };
    apply_socket_endpoints(report, home, endpoints);
}

fn apply_socket_endpoints(
    report: &mut ProcessReport,
    home: &[PathBuf],
    endpoints: BTreeMap<u32, std::result::Result<Vec<String>, String>>,
) {
    let redact = Redactor::new(home);
    for process in report
        .layers
        .iter_mut()
        .flat_map(|layer| &mut layer.processes)
    {
        match endpoints.get(&process.pid) {
            // lsof endpoints name peers (an overlay address included).
            Some(Ok(names)) => {
                process.sockets_or_ports = names.iter().map(|name| redact.text(name)).collect()
            }
            Some(Err(error)) => {
                process.sockets_or_ports = vec!["unknown".into()];
                // lsof stderr can name addresses and home paths.
                report.warnings.push(format!(
                    "Process {}: socket endpoints unknown: {}",
                    process.pid,
                    redact.text(error)
                ));
            }
            None => {}
        }
    }
    report.warnings.sort();
    report.warnings.dedup();
}

#[cfg(target_os = "linux")]
fn linux_process_sockets(
    pid: u32,
    socket_names: &BTreeMap<String, String>,
) -> std::io::Result<Vec<String>> {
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
    Ok(sockets.into_iter().collect())
}

/// A process that exited after collection has no endpoints: NotFound is
/// not a warning.
#[cfg(any(target_os = "linux", test))]
fn socket_result(result: std::io::Result<Vec<String>>) -> std::result::Result<Vec<String>, String> {
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result.map_err(|error| error.to_string()),
    }
}

/// Whether a permission-denied PID is reported: own-UID or unknown owner.
#[cfg(any(target_os = "linux", test))]
fn report_denied(owner: Option<u32>, own_uid: u32) -> bool {
    owner.is_none_or(|owner| owner == own_uid)
}

#[cfg(target_os = "linux")]
fn collect_processes() -> Result<(Vec<ProcessRecord>, Vec<u32>)> {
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
                // hidepid hides other users' processes; stat still names the
                // owner, so only own-UID PIDs are reported.
                let owner = {
                    use std::os::unix::fs::MetadataExt;
                    match fs::metadata(entry.path()) {
                        Ok(metadata) => Some(metadata.uid()),
                        // The process exited between the read and the stat.
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(_) => None,
                    }
                };
                if report_denied(owner, own_uid) {
                    denied.push(pid);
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
    let open = stat
        .find('(')
        .ok_or_else(|| std::io::Error::other("malformed process stat"))?;
    let close = stat
        .rfind(')')
        .filter(|close| *close > open)
        .ok_or_else(|| std::io::Error::other("malformed process stat"))?;
    let fields = stat[close + 1..].split_whitespace().collect::<Vec<_>>();
    let ppid = fields
        .get(1)
        .ok_or_else(|| std::io::Error::other("process stat has no parent PID"))?
        .parse()
        .map_err(std::io::Error::other)?;
    let raw = fs::read(path.join("cmdline"))?;
    let argv = if raw.is_empty() {
        vec![stat[open + 1..close].to_owned()]
    } else {
        raw.split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect::<Vec<_>>()
    };
    let command = argv.join(" ");
    Ok(ProcessRecord {
        pid,
        ppid,
        uid,
        rss_bytes,
        command,
        argv,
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
        .args(["-axww", "-o", "pid=,ppid=,uid=,rss=,command="])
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
    let own_uid = suite_catalog::process::invoking_uid();
    let mut arguments = MacosArguments::new();
    let mut records = Vec::new();
    for (line_number, line) in String::from_utf8_lossy(&output.stdout).lines().enumerate() {
        if let Some(record) = parse_macos_ps_row(line, line_number + 1, own_uid, |pid| {
            arguments.as_mut().and_then(|reader| reader.read(pid))
        })? {
            records.push(record);
        }
    }
    Ok((records, Vec::new()))
}

#[cfg(target_os = "macos")]
struct MacosArguments {
    buffer: Vec<u8>,
}

#[cfg(target_os = "macos")]
impl MacosArguments {
    fn new() -> Option<Self> {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut limit = 0_i32;
        let mut size = std::mem::size_of_val(&limit);
        // SAFETY: mib and the writable limit/size fields live through sysctl.
        let result = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                (&raw mut limit).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 || size != std::mem::size_of_val(&limit) || limit <= 0 {
            return None;
        }
        let limit = usize::try_from(limit).ok()?;
        let mut buffer = Vec::new();
        buffer.try_reserve_exact(limit).ok()?;
        buffer.resize(limit, 0);
        Some(Self { buffer })
    }

    fn read(&mut self, pid: u32) -> Option<Vec<String>> {
        let mut mib = [
            libc::CTL_KERN,
            libc::KERN_PROCARGS2,
            libc::c_int::try_from(pid).ok()?,
        ];
        let mut size = self.buffer.len();
        // SAFETY: mib and the writable byte buffer and size live through sysctl.
        let result = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                self.buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        // XNU may fill an undersized buffer with the tail of the string area.
        // Treat a full buffer as truncated rather than parsing it as argv.
        if result != 0 || size >= self.buffer.len() {
            return None;
        }
        parse_procargs2(self.buffer.get(..size)?)
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_procargs2(bytes: &[u8]) -> Option<Vec<String>> {
    let argc = usize::try_from(i32::from_ne_bytes(bytes.get(..4)?.try_into().ok()?)).ok()?;
    let strings = bytes.get(4..)?;
    let exec_end = strings.iter().position(|&byte| byte == 0)?;
    if argc == 0 {
        return None;
    }
    // XNU aligns the exec path to the target's pointer size; supported
    // Darwin processes are 64-bit. Stop at that boundary, because an
    // empty argv[0] is indistinguishable from more padding otherwise.
    let start = (exec_end + 1).next_multiple_of(8);
    if strings
        .get(exec_end + 1..start)?
        .iter()
        .any(|&byte| byte != 0)
    {
        return None;
    }
    let mut args = strings.get(start..)?;
    if argc > args.len() {
        return None;
    }
    let mut argv = Vec::with_capacity(argc);
    for _ in 0..argc {
        let end = args.iter().position(|&byte| byte == 0)?;
        argv.push(String::from_utf8_lossy(&args[..end]).into_owned());
        args = &args[end + 1..];
    }
    Some(argv)
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_ps_row(
    line: &str,
    row: usize,
    own_uid: u32,
    read_argv: impl FnOnce(u32) -> Option<Vec<String>>,
) -> Result<Option<ProcessRecord>> {
    let mut fields = line.split_whitespace();
    let [Some(pid), Some(ppid), Some(uid), Some(rss), Some(program)] =
        std::array::from_fn(|_| fields.next())
    else {
        return Err(format!(
            "malformed macOS ps row {row} (expected PID, PPID, UID, RSS and command)"
        )
        .into());
    };
    // Darwin ps can print an unsigned UID in signed form, such as -2 for nobody.
    let uid = uid
        .parse::<u32>()
        .or_else(|_| uid.parse::<i32>().map(|uid| uid as u32))
        .map_err(|error| format!("invalid UID in macOS ps row {row}: {error}"))?;
    if uid != own_uid {
        return Ok(None);
    }
    let numeric = |field: &str, name: &str| {
        field
            .parse::<u32>()
            .map_err(|error| format!("invalid {name} in macOS ps row {row}: {error}"))
    };
    let pid = numeric(pid, "PID")?;
    let ppid = numeric(ppid, "PPID")?;
    let rss_bytes = rss
        .parse::<u64>()
        .map_err(|error| format!("invalid RSS in macOS ps row {row}: {error}"))?
        .saturating_mul(1024);
    // ponytail: the ps fallback flattens operands that contain spaces
    // when the kernel won't return argv for this PID.
    let argv = read_argv(pid).unwrap_or_else(|| {
        std::iter::once(program)
            .chain(fields)
            .map(str::to_owned)
            .collect()
    });
    Ok(Some(ProcessRecord {
        pid,
        ppid,
        uid,
        rss_bytes,
        command: argv.join(" "),
        argv,
        sockets_or_ports: Vec::new(),
    }))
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
                return Err(
                    format!("lsof socket inspection for PIDs {pid_list} failed: {detail}").into(),
                );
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
                return Err(
                    format!("lsof socket inspection for PIDs {pid_list} failed: {detail}").into(),
                );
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
    use super::{ProcessRecord, apply_socket_endpoints, parse_macos_ps_row, process_table_from};
    use std::path::Path;
    use suite_catalog::catalog::Catalog;

    #[test]
    fn ps_report_redacts_command_and_socket_endpoints() {
        let catalog = Catalog::parse(
            "version = 1
[[tools]]
id = 'ahub'
kind = 'npm'
source = '@staix/agent-hub'
pin = '0.50.0'
binaries = ['ahub']",
        )
        .unwrap();
        let records = [fixture_record(
            20,
            1,
            100,
            &[
                "acon",
                "--origin",
                "http://100.100.1.2:7000",
                "--listen",
                "10.0.0.5:7000",
            ],
            &["127.0.0.1:7000->100.100.9.9:5555"],
        )];
        let mut report = process_table_from(
            Path::new("/suite"),
            Path::new("/hub"),
            &catalog,
            &[],
            &records,
            &[],
        );
        let process = report
            .layers
            .iter()
            .flat_map(|layer| &layer.processes)
            .find(|process| process.pid == 20)
            .expect("console process classified");
        assert_eq!(
            process.command,
            "acon --origin <redacted> --listen <redacted>:7000"
        );
        assert_eq!(
            process.sockets_or_ports,
            ["127.0.0.1:7000-><redacted>:5555"]
        );
        apply_socket_endpoints(
            &mut report,
            &[],
            [(
                20,
                Ok(vec!["[fd00::7]:443".to_owned(), "*:7000".to_owned()]),
            )]
            .into(),
        );
        let process = report
            .layers
            .iter()
            .flat_map(|layer| &layer.processes)
            .find(|process| process.pid == 20)
            .unwrap();
        assert_eq!(process.sockets_or_ports, ["[<redacted>]:443", "*:7000"]);
        let json = serde_json::to_string(&report).unwrap();
        for leaked in ["100.100", "10.0.0.5", "fd00"] {
            assert!(!json.contains(leaked), "{json}");
        }
    }

    #[test]
    fn ps_arguments_redact_private_addresses_and_origin_hosts() {
        let argv: Vec<String> = [
            "acon",
            "--listen",
            "100.100.1.2:7000",
            "--origin",
            "console.example.internal",
            "--origin=https://box.example.internal",
            "http://192.168.1.20:8080/x",
            "--peer=fd12:3456::1",
            "--public",
            "8.8.8.8",
            "v1.2.3",
        ]
        .iter()
        .map(|value| (*value).to_owned())
        .collect();
        assert_eq!(
            super::Redactor::new(&[]).argv(&argv),
            [
                "acon",
                "--listen",
                "<redacted>:7000",
                "--origin",
                "<redacted>",
                "--origin=<redacted>",
                "http://<redacted>:8080/x",
                "--peer=<redacted>",
                "--public",
                "8.8.8.8",
                "v1.2.3",
            ]
        );
    }

    #[test]
    fn ps_report_hides_home_account_and_hostnames() {
        let catalog = Catalog::parse(
            "version = 1
[[tools]]
id = 'ahub'
kind = 'npm'
source = '@staix/agent-hub'
pin = '0.50.0'
binaries = ['ahub']",
        )
        .unwrap();
        let home = Path::new("/home/fixture-user");
        let records = [fixture_record(
            20,
            1,
            100,
            &[
                "acon",
                "--config",
                "/home/fixture-user/.config/acon.toml",
                "--host",
                "box.example.internal",
                "--hostname=gw.example.internal",
                "--public-url",
                "https://console.example.internal:8443/x",
                "--public-url=http://[::ffff:10.0.0.5]:80/",
                "--host=127.0.0.1",
                "--hostname",
                "0.0.0.0",
                "--host=::",
                "--public-url=http://8.8.8.8:80/",
                "v1.2.3",
            ],
            &["/home/fixture-user/.agenthub/hub.sock"],
        )];
        let mut report = process_table_from(
            Path::new("/suite"),
            Path::new("/hub"),
            &catalog,
            &[home.to_path_buf()],
            &records,
            &[],
        );
        apply_socket_endpoints(
            &mut report,
            &[home.to_path_buf()],
            [(
                20,
                Err("lsof: /home/fixture-user/x: ::ffff:100.64.1.2".into()),
            )]
            .into(),
        );
        let process = report
            .layers
            .iter()
            .flat_map(|layer| &layer.processes)
            .find(|process| process.pid == 20)
            .expect("console process classified");
        assert_eq!(
            process.argv,
            [
                "acon",
                "--config",
                "~/.config/acon.toml",
                "--host",
                "<redacted>",
                "--hostname=<redacted>",
                "--public-url",
                "<redacted>",
                "--public-url=<redacted>",
                "--host=127.0.0.1",
                "--hostname",
                "0.0.0.0",
                "--host=::",
                "--public-url=http://8.8.8.8:80/",
                "v1.2.3",
            ]
        );
        assert_eq!(
            report.warnings,
            ["Process 20: socket endpoints unknown: lsof: ~/x: <redacted>"]
        );
        let json = serde_json::to_string(&report).unwrap();
        for leaked in ["fixture-user", "example.internal", "10.0.0.5", "100.64"] {
            assert!(!json.contains(leaked), "{json}");
        }
    }

    #[test]
    fn account_segments_hide_when_home_differs_or_is_split() {
        use super::Redactor;
        use std::path::PathBuf;
        let strings = |values: &[&str]| values.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        // A sandbox HOME differs from the home the process was started under.
        let sandbox = Redactor::new(&[PathBuf::from("/home/fixture-sandbox")]);
        assert_eq!(
            sandbox.argv(&strings(&[
                "acon",
                "--config=/home/fixture-user/a.toml",
                "/Users/fixture-user"
            ])),
            ["acon", "--config=~/a.toml", "~"]
        );
        assert_eq!(
            sandbox.text("/private/Users/fixture-user/y /Users/Shared/z"),
            "/private/Users/<user>/y /Users/Shared/z"
        );
        // macOS ps splits a home with a space over two arguments.
        let spaced = Redactor::new(&[PathBuf::from("/Users/fixture user")]);
        assert_eq!(
            spaced.argv(&strings(&[
                "acon",
                "--config",
                "/Users/fixture",
                "user/.config/a.toml",
                "user"
            ])),
            ["acon", "--config", "~/.config/a.toml", "user"]
        );
        // Userinfo is never kept, and a missing value leaves the next flag.
        let none = Redactor::new(&[]);
        assert_eq!(
            none.argv(&strings(&[
                "acon",
                "--public-url=http://fixture:secret@127.0.0.1:80/",
                "--host",
                "--port",
                "80",
            ])),
            ["acon", "--public-url=<redacted>", "--host", "--port", "80"]
        );
    }

    #[test]
    fn nested_home_directories_and_linuxbrew_are_preserved() {
        use super::Redactor;
        let redactor = Redactor::new(&[]);
        assert_eq!(
            redactor.text(r#"--config=/home/alice/app "/Users/alice/app" file:/home/alice/x"#),
            r#"--config=~/app "~/app" file:~/x"#
        );
        assert_eq!(
            redactor
                .text("/store/profile/home/.claude/plugins/x /home/linuxbrew/.linuxbrew/bin/node"),
            "/store/profile/home/.claude/plugins/x /home/linuxbrew/.linuxbrew/bin/node"
        );
        for (input, expected) in [
            ("file:///Users/bob/proj", "file://~/proj"),
            ("--dirs=/tmp,/Users/bob/x", "--dirs=/tmp,~/x"),
            ("cd /tmp;/home/bob/run", "cd /tmp;~/run"),
            ("(/home/bob/x)", "(~/x)"),
            ("x >/home/bob/log", "x >~/log"),
            (
                "/System/Volumes/Data/Users/bob/x",
                "/System/Volumes/Data/Users/<user>/x",
            ),
            ("/var/home/bob/x", "/var/home/<user>/x"),
            ("/home/.alice/x", "~/x"),
            ("/Users/..alice/x", "~/x"),
            ("/var/home/linuxbrew/bin", "/var/home/<user>/bin"),
            ("/mnt/c/Users/Bob/x", "/mnt/c/Users/<user>/x"),
        ] {
            assert_eq!(redactor.text(input), expected);
        }
        let brew = Redactor::new(&[std::path::PathBuf::from("/home/linuxbrew")]);
        assert_eq!(
            brew.text("/home/linuxbrew/.linuxbrew/bin/node"),
            "~/.linuxbrew/bin/node"
        );
    }

    #[test]
    fn passwd_home_retries_with_a_larger_buffer() {
        let home = super::passwd_home();
        assert_eq!(super::passwd_home_with_buffer(0), home);
        assert_eq!(super::passwd_home_with_buffer(1), home);
        assert!(super::passwd_home_with_buffer(1024 * 1024 + 1).is_none());
        assert!(home.is_none_or(|path| path.is_absolute()));
    }

    #[test]
    fn sentence_period_is_preserved_without_matching_a_version() {
        // Non-routable synthetic literals exercise the private address ranges.
        let v4 = std::net::Ipv4Addr::from([100, 64, 0, 1]);
        let v6 = std::net::Ipv6Addr::from([0xfd00, 0, 0, 0, 0, 0, 0, 1]);
        let warning = format!("connect {v4}. failed; {v6}. 1.2.3.4.5");
        assert_eq!(
            super::redact_addresses(&warning),
            "connect <redacted>. failed; <redacted>. 1.2.3.4.5"
        );
    }

    #[test]
    fn shell_arguments_apply_the_same_host_policy_to_split_and_exact_argv() {
        let redactor = super::Redactor::new(&[]);
        let command = "acon  --origin 'https://internal.example' --hostname box --public-url=\"https://203.0.113.10\"";
        let split = [
            "-c",
            "acon",
            "--origin",
            "'https://internal.example'",
            "--hostname",
            "box",
            "--public-url=\"https://203.0.113.10\"",
        ]
        .map(str::to_owned);
        assert_eq!(
            redactor.argv(&["-c".to_owned(), command.to_owned()]),
            [
                "-c",
                "acon  --origin <redacted> --hostname <redacted> --public-url=\"https://203.0.113.10\""
            ]
        );
        assert_eq!(
            redactor.argv(&split),
            [
                "-c",
                "acon",
                "--origin",
                "<redacted>",
                "--hostname",
                "<redacted>",
                "--public-url=\"https://203.0.113.10\""
            ]
        );
        assert_eq!(
            redactor
                .argv(&["acon --origin 'two words' --public-url=https://example.test".to_owned()]),
            ["acon --origin <redacted> --public-url=<redacted>"]
        );
    }

    #[test]
    fn embedded_host_options_hide_quoted_names_and_escaped_values() {
        let redactor = super::Redactor::new(&[]);
        for (command, expected) in [
            (
                r"acon --hostname=8.8.8.8\ box.internal --verbose",
                "acon --hostname=<redacted> --verbose",
            ),
            (
                "acon '--origin' internal.example",
                "acon '--origin' <redacted>",
            ),
            (
                r"acon \--origin internal.example",
                r"acon \--origin <redacted>",
            ),
            (r#"acon "--origin" x"#, r#"acon "--origin" <redacted>"#),
            (r#"acon --origin="a b""#, "acon --origin=<redacted>"),
            (r"acon --origin\=host.example", "acon --origin=<redacted>"),
        ] {
            assert_eq!(
                redactor.argv(&[command.to_owned()]),
                [expected],
                "{command}"
            );
        }
    }

    #[test]
    fn embedded_host_options_hide_line_continuations() {
        let redactor = super::Redactor::new(&[]);
        for (command, expected) in [
            (
                "acon --origin\\\n internal.example",
                "acon --origin\\\n <redacted>",
            ),
            (
                "acon --origin=\\\ninternal.example",
                "acon --origin=<redacted>",
            ),
            (
                "sh -c \"acon --origin\\\n internal.example\"",
                "sh -c \"acon --origin <redacted>\"",
            ),
            (
                "acon --origin \\\n  internal.example",
                "acon --origin \\\n  <redacted>",
            ),
            (
                "sh -c \"acon --origin \\\n  internal.example\"",
                "sh -c \"acon --origin   <redacted>\"",
            ),
            (r#"acon --origin "" next"#, "acon --origin <redacted> next"),
        ] {
            assert_eq!(redactor.argv(&[command.to_owned()]), [expected]);
        }
    }

    #[test]
    fn embedded_hosts_fail_closed_on_quoted_commands_with_suffixes() {
        let redactor = super::Redactor::new(&[]);
        for (command, expected) in [
            (
                "sh -c 'acon --origin host.example'; echo done",
                "sh -c <redacted> echo done",
            ),
            (
                r#"sh -c "acon --origin host.example"&&true"#,
                "sh -c <redacted>",
            ),
            (r#"'a --origin x'"b""#, "<redacted>"),
        ] {
            assert_eq!(redactor.argv(&[command.to_owned()]), [expected]);
        }
    }

    #[test]
    fn embedded_hosts_fail_closed_on_unterminated_quotes() {
        let redactor = super::Redactor::new(&[]);
        for (command, expected) in [
            (r#""unterminated --origin host.example"#, "<redacted>"),
            (
                "sh -c 'unterminated --origin host.example",
                "sh -c <redacted>",
            ),
        ] {
            assert_eq!(redactor.argv(&[command.to_owned()]), [expected]);
        }
    }

    #[test]
    fn embedded_host_redaction_preserves_enclosing_shell_quotes() {
        let redactor = super::Redactor::new(&[]);
        for (command, expected) in [
            (
                "sh -c 'acon --origin x'",
                "sh -c 'acon --origin <redacted>'",
            ),
            (
                r#"sh -c "acon --origin x""#,
                r#"sh -c "acon --origin <redacted>""#,
            ),
            (
                r#"sh -c "acon --origin \"internal host\"""#,
                r#"sh -c "acon --origin <redacted>""#,
            ),
            (
                r#"sh -c "acon --origin first\\ second""#,
                r#"sh -c "acon --origin <redacted>""#,
            ),
        ] {
            assert_eq!(
                redactor.argv(&[command.to_owned()]),
                [expected],
                "{command}"
            );
        }
    }

    #[test]
    fn url_userinfo_redaction_preserves_known_home_masking_for_empty_hosts() {
        let homes = ["/opt/account".into()];
        let redactor = super::Redactor::new(&homes);
        assert_eq!(redactor.text("ssh://u@/opt/account/x"), "ssh://~/x");
    }

    #[test]
    fn userinfo_is_removed_from_arbitrary_url_arguments() {
        let argv = [
            "--remote=https://alice:token@example.test/x",
            "ssh://alice:tok'en@example.test",
            "--host=https://alice:token@example.test",
            "https://example.test/x?ref=alice@example.test",
            "https://alice:token@example.test,ssh://bob:token@example.test",
        ]
        .map(str::to_owned);
        assert_eq!(
            super::Redactor::new(&[]).argv(&argv),
            [
                "--remote=https://example.test/x",
                "ssh://example.test",
                "--host=<redacted>",
                "https://example.test/x?ref=alice@example.test",
                "https://example.test,ssh://example.test"
            ]
        );
    }

    #[test]
    fn ipv4_mapped_ipv6_is_redacted_when_private() {
        assert_eq!(
            super::redact_addresses("::ffff:10.0.0.5 ::ffff:100.64.0.1 ::ffff:8.8.8.8"),
            "<redacted> <redacted> ::ffff:8.8.8.8"
        );
    }

    #[test]
    fn inline_code_options_stop_script_detection() {
        for option in [
            "-e",
            "--eval",
            "--eval=1",
            "-p",
            "--print",
            "--print=x",
            "-pe",
            "-ep",
        ] {
            assert!(super::evaluates_code(option), "{option}");
            let argv: Vec<String> = ["node", option, "/x/main.ts"]
                .iter()
                .map(|value| (*value).to_owned())
                .collect();
            assert_eq!(super::launch_target(&argv), None, "{option}");
        }
        for option in [
            "--inspect",
            "--evaluate-later",
            "-i",
            "--max-old-space-size=4096",
        ] {
            assert!(!super::evaluates_code(option), "{option}");
        }
    }

    #[test]
    fn exited_processes_and_foreign_hidden_pids_are_not_warnings() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            super::socket_result(Err(Error::from(ErrorKind::NotFound))),
            Ok(Vec::new())
        );
        assert!(super::socket_result(Err(Error::from(ErrorKind::PermissionDenied))).is_err());
        assert!(super::report_denied(Some(501), 501));
        assert!(super::report_denied(None, 501));
        assert!(!super::report_denied(Some(0), 501));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn launch_root_matches_the_macos_alias_only_path() {
        let root = Path::new("/private/var/folders/suite");
        assert_eq!(
            super::strip_launch_root(Path::new("/var/folders/suite/bin/x"), root),
            Some(Path::new("bin/x"))
        );
        assert_eq!(
            super::strip_launch_root(Path::new("/elsewhere/bin/x"), root),
            None
        );
    }

    #[test]
    fn procargs2_keeps_spaces_and_empty_operands_and_skips_environment() {
        let mut bytes = 3_i32.to_ne_bytes().to_vec();
        bytes.extend_from_slice(b"/bin/sleep\0");
        bytes.resize(4 + 16, 0);
        bytes.extend_from_slice(b"/fixture/with space/sleep\0\0one two\0ENV=outside\0");
        assert_eq!(
            super::parse_procargs2(&bytes).unwrap(),
            ["/fixture/with space/sleep", "", "one two"]
        );

        let mut empty_first = 2_i32.to_ne_bytes().to_vec();
        empty_first.extend_from_slice(b"/bin/sleep\0");
        empty_first.resize(4 + 16, 0);
        empty_first.push(0);
        empty_first.extend_from_slice(b"30\0FIXTURE=placeholder\0");
        assert_eq!(super::parse_procargs2(&empty_first).unwrap(), ["", "30"]);

        let mut truncated = 2_i32.to_ne_bytes().to_vec();
        truncated.extend_from_slice(b"/bin/sleep\0");
        truncated.resize(4 + 16, 0);
        truncated.extend_from_slice(b"sleep\0unterminated");
        assert!(super::parse_procargs2(&truncated).is_none());
        assert!(super::parse_procargs2(&[0; 3]).is_none());
        assert!(super::parse_procargs2(&(-1_i32).to_ne_bytes()).is_none());
        let mut zero_argc = 0_i32.to_ne_bytes().to_vec();
        zero_argc.extend_from_slice(b"/bin/sleep\0");
        assert!(super::parse_procargs2(&zero_argc).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_process_listing_recovers_argv0_with_a_space() {
        use std::{os::unix::process::CommandExt, process::Command};

        let temporary = tempfile::tempdir().unwrap();
        let operand = temporary.path().join("with space").join("sleep");
        let mut child = Command::new("/bin/sleep")
            .arg0(&operand)
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let records = super::collect_processes();
        let _ = child.kill();
        let _ = child.wait();
        let record = records
            .unwrap()
            .0
            .into_iter()
            .find(|record| record.pid == pid)
            .unwrap();
        assert_eq!(record.argv, [operand.to_str().unwrap(), "30"]);
    }

    #[test]
    fn macos_ps_skips_nobody_and_keeps_own_uid() {
        let rows = [
            "12 1 -2 64 /usr/sbin/distnoted agent",
            "42 1 501 128 asuite mcp-shim amem",
        ];
        let mut records = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            records.extend(parse_macos_ps_row(row, index + 1, 501, |_| None).unwrap());
        }
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].pid, 42);
        assert_eq!(records[0].uid, 501);
        assert_eq!(records[0].rss_bytes, 128 * 1024);
    }

    #[test]
    fn macos_ps_validates_only_own_process_fields_and_accepts_both_uid_spellings() {
        let signed = "bad 1 -2 bad nobody";
        let unsigned = "bad 1 4294967294 bad nobody";
        for row in [signed, unsigned] {
            assert!(
                parse_macos_ps_row(row, 1, 501, |_| panic!("foreign PID queried"))
                    .unwrap()
                    .is_none()
            );
            assert!(
                parse_macos_ps_row(row, 1, u32::MAX - 1, |_| None)
                    .unwrap_err()
                    .to_string()
                    .contains("invalid PID")
            );
        }
        let own = parse_macos_ps_row("12 1 501 bad own", 1, 501, |_| None).unwrap_err();
        assert!(own.to_string().contains("invalid RSS"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn empty_linux_cmdline_falls_back_to_stat_name() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join("status"),
            "Uid: 501
VmRSS: 2 kB
",
        )
        .unwrap();
        std::fs::write(root.join("stat"), "42 (name with ) spaces) S 1").unwrap();
        std::fs::write(root.join("cmdline"), "").unwrap();
        assert_eq!(
            super::linux_record(root, 42).unwrap().argv,
            ["name with ) spaces"]
        );
    }

    #[test]
    fn launch_classification_normalizes_symlinks_and_uses_command_position() {
        let temp = tempfile::tempdir().unwrap();
        let hub = temp.path().join("hub");
        let script = hub.join("releases/source-abc/src/cli/main.ts");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&script, "").unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&hub, &alias).unwrap();
        let aliased = alias.join("releases/source-abc/src/cli/main.ts");
        let program = aliased.to_str().unwrap();
        let records = [
            fixture_record(
                10,
                1,
                100,
                &[
                    "node",
                    "--inspect",
                    "--max-old-space-size=4096",
                    program,
                    "--project",
                    "/repo",
                    "daemon",
                ],
                &[],
            ),
            fixture_record(11, 10, 200, &["codex", "app-server"], &[]),
            fixture_record(
                12,
                1,
                300,
                &["bun", "--hot", program, "--project", "/repo", "up"],
                &[],
            ),
            fixture_record(13, 1, 400, &["bun", program, "--live-test", "claude"], &[]),
            fixture_record(14, 1, 500, &["ahub", "send", "--to", "codex"], &[]),
            fixture_record(15, 1, 600, &["ahub", "send", "--text", "up"], &[]),
        ];
        let catalog = Catalog::parse(
            "version = 1
[[tools]]
id = 'ahub'
kind = 'npm'
source = '@staix/agent-hub'
pin = '0.50.0'
binaries = ['ahub']",
        )
        .unwrap();
        let mut report =
            process_table_from(Path::new("/suite"), &hub, &catalog, &[], &records, &[]);
        apply_socket_endpoints(
            &mut report,
            &[],
            [(10, Err("permission denied".into()))].into(),
        );
        for (layer, pid, rss) in [(0, 10, 100), (1, 11, 200), (4, 12, 300), (5, 13, 400)] {
            let layer = &report.layers[layer];
            assert_eq!(
                (layer.count, layer.rss_bytes, layer.processes[0].pid),
                (1, rss, pid)
            );
        }
        assert_eq!(report.layers[0].processes[0].sockets_or_ports, ["unknown"]);
        // The output copy hides the temp dir's account segment.
        assert_eq!(
            report.layers[0].processes[0].argv[3],
            super::Redactor::new(&[]).text(program)
        );
        assert!(report.warnings[0].contains("socket endpoints unknown"));
    }

    #[test]
    fn fixture_process_table_reports_issue_one_layers_and_rss_totals() {
        let catalog = Catalog::parse(
            r#"version = 1
[[tools]]
id = "ahub"
kind = "npm"
source = "@staix/agent-hub"
pin = "0.50.0"
binaries = ["ahub"]
[[tools]]
id = "amem"
kind = "npm"
source = "@staix/agent-mem"
pin = "0.43.0"
binaries = ["amem"]
"#,
        )
        .unwrap();
        let records = vec![
            fixture_record(
                10,
                1,
                100,
                &["/suite/bin/asuite", "mcp-shim", "amem"],
                &["unix:/tmp/shim.sock"],
            ),
            fixture_record(
                20,
                1,
                200,
                &[
                    "bun",
                    "/hub/releases/0.50.0/source-abc/src/cli/main.ts",
                    "--project",
                    "/repo/agent-console",
                    "daemon",
                ],
                &[],
            ),
            fixture_record(
                21,
                20,
                300,
                &["/Applications/Codex.app/Contents/MacOS/codex", "app-server"],
                &[],
            ),
            fixture_record(
                22,
                1,
                220,
                &[
                    "bun",
                    "/hub/releases/source-def/src/cli/main.ts",
                    "--project",
                    "/repo",
                    "daemon",
                ],
                &[],
            ),
            fixture_record(23, 22, 330, &["codex", "app-server"], &[]),
            fixture_record(
                24,
                1,
                770,
                &["bun", "/hub/releases/source-def/src/cli/main.ts", "codex"],
                &[],
            ),
            fixture_record(
                30,
                1,
                400,
                &[
                    "bun",
                    "--smol",
                    "/dotfiles/node_modules/@staix/agent-mem/bin/amem.js",
                    "mcp",
                ],
                &["tcp:3210"],
            ),
            fixture_record(
                40,
                1,
                500,
                &[
                    "bun",
                    "/suite/pkgs/ahub/0.50.0/node_modules/@staix/agent-hub/plugins/agent-hub/server.js",
                ],
                &[],
            ),
            fixture_record(
                50,
                1,
                600,
                &["bun", "/home/example/.local/bin/ahub", "up"],
                &[],
            ),
            fixture_record(
                60,
                1,
                700,
                &[
                    "bun",
                    "--cwd",
                    "/project",
                    "--preload=/project/start.js",
                    "/home/example/.local/bin/ahub",
                    "claude",
                ],
                &[],
            ),
            fixture_record(
                70,
                1,
                800,
                &["bun", "/hub/console/current/bin/acon.js", "serve"],
                &[],
            ),
            fixture_record(80, 1, 900, &["/usr/bin/unrelated", "arg"], &[]),
            fixture_record(
                81,
                1,
                910,
                &[
                    "/usr/bin/echo",
                    "ahub",
                    "--project",
                    "/repo",
                    "daemon",
                    "mcp-shim",
                ],
                &[],
            ),
            fixture_record(82, 1, 920, &["/suite2/pkgs/fake/bin/fake.js", "mcp"], &[]),
            fixture_record(
                83,
                1,
                930,
                &[
                    "node",
                    "/suite/pkgs/agent-console/console/main/bin/daemon.js",
                    "--project",
                    "/repo/agent-console",
                    "daemon",
                ],
                &[],
            ),
            fixture_record(84, 1, 940, &["jcode", "--cwd", "/repo/agent-hub"], &[]),
            fixture_record(85, 1, 950, &["sh", "-c", "agent-console"], &[]),
            fixture_record(
                86,
                1,
                960,
                &[
                    "node",
                    "/repo/other.js",
                    "--cwd",
                    "/hub/console/current/bin/acon.js",
                ],
                &[],
            ),
            fixture_record(
                87,
                1,
                970,
                &[
                    "bun",
                    "/repo/other.js",
                    "--project",
                    "/hub/releases/0.50.0/source-abc/src/cli/main.ts",
                    "daemon",
                ],
                &[],
            ),
            fixture_record(
                88,
                1,
                980,
                &[
                    "bun",
                    "/hub/releases/extra/0.50.0/source-def/src/cli/main.ts",
                    "--project",
                    "/repo",
                    "daemon",
                ],
                &[],
            ),
        ];
        let report = process_table_from(
            Path::new("/suite"),
            Path::new("/hub"),
            &catalog,
            &[],
            &records,
            &[99],
        );
        assert_eq!(
            report
                .layers
                .iter()
                .map(|layer| layer.name.as_str())
                .collect::<Vec<_>>(),
            [
                "ahub project daemons",
                "codex app-server children of those daemons",
                "Per-session stdio MCP servers",
                "Per-session hub channel bridge",
                "Resident ahub up launchers",
                "Per-peer ahub claude|codex|jcode wrappers",
                "asuite mcp-shim",
                "consoles"
            ]
        );
        assert_eq!(
            report
                .layers
                .iter()
                .map(|layer| layer.count)
                .collect::<Vec<_>>(),
            [2, 2, 1, 1, 1, 2, 1, 1]
        );
        assert_eq!(
            report
                .layers
                .iter()
                .map(|layer| layer.rss_bytes)
                .collect::<Vec<_>>(),
            [420, 630, 400, 500, 600, 1470, 100, 800]
        );
        assert_eq!(report.warnings, ["Skipped process 99: permission denied"]);
        assert_eq!(
            report.layers[6].processes[0].sockets_or_ports,
            ["unix:/tmp/shim.sock"]
        );
        assert!(
            !report.layers[7]
                .processes
                .iter()
                .any(|process| process.pid == 83)
        );
        assert_eq!(
            report.layers[2].processes[0].argv[2],
            "/dotfiles/node_modules/@staix/agent-mem/bin/amem.js"
        );
    }

    fn fixture_record(
        pid: u32,
        ppid: u32,
        rss_bytes: u64,
        argv: &[&str],
        sockets: &[&str],
    ) -> ProcessRecord {
        ProcessRecord {
            pid,
            ppid,
            uid: 7,
            rss_bytes,
            command: argv.join(" "),
            argv: argv.iter().map(|argument| (*argument).to_owned()).collect(),
            sockets_or_ports: sockets.iter().map(|socket| (*socket).to_owned()).collect(),
        }
    }
}
