use clap::{Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::json;
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use suite_catalog::Result;
use suite_govern::{
    LaunchOverrides, Ledger, Policy, ToolKind, parse_date, plan_with_route, report, status,
};

#[derive(Subcommand)]
pub(super) enum Command {
    /// Propose settings for a new native session.
    Plan {
        #[arg(value_enum)]
        kind: Kind,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long)]
        json: bool,
        /// Emit versioned JSON overrides and record the launch proposal.
        #[arg(long, conflicts_with = "launcher")]
        apply: bool,
        #[arg(long, hide = true)]
        launcher: bool,
        /// Original arguments for precedence checks, after --.
        #[arg(last = true, value_name = "ORIGINAL_ARGS")]
        args: Vec<OsString>,
    },
    /// Disable all governor levers for subsequent launches.
    Off,
    /// Show quota pace, projected exhaustion, credits, and gateway health.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Summarize observed usage for the past seven days or a specified range.
    Report {
        /// Start of the report range, as a UTC date or RFC 3339 timestamp.
        #[arg(long, value_parser = parse_date)]
        since: Option<SystemTime>,
        #[arg(long, value_enum, default_value = "md")]
        format: Format,
    },
    #[command(hide = true)]
    Hook {
        #[arg(value_enum)]
        event: HookEvent,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum HookEvent {
    PostToolUse,
    UserPromptSubmit,
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Kind {
    Claude,
    Codex,
    Kimi,
    Qwen,
    Pi,
}

impl From<Kind> for ToolKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Claude => Self::Claude,
            Kind::Codex => Self::Codex,
            Kind::Kimi => Self::Kimi,
            Kind::Qwen => Self::Qwen,
            Kind::Pi => Self::Pi,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Format {
    Md,
    Json,
}

pub(super) fn run(home: &Path, command: Command) -> Result<()> {
    let now = SystemTime::now();
    match command {
        Command::Plan {
            kind,
            cwd,
            json,
            apply,
            launcher,
            args,
        } => {
            return launch_plan(home, kind.into(), &cwd, json, apply, launcher, &args);
        }
        Command::Hook { event } => {
            const LIMIT: u64 = 16 * 1024 * 1024;
            let mut input = Vec::new();
            if io::stdin().take(LIMIT + 1).read_to_end(&mut input).is_ok()
                && input.len() as u64 <= LIMIT
            {
                let output = match event {
                    HookEvent::PostToolUse => suite_govern::hooks::post_tool_use(home, &input, now),
                    HookEvent::UserPromptSubmit => {
                        suite_govern::hooks::user_prompt_submit(home, &input, now)
                    }
                };
                io::stdout().write_all(&output)?;
            }
        }
        Command::Off => return turn_off(home),
        Command::Status { json } => {
            let results = status(&Ledger::open(home)?, now)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&results)?);
            } else {
                print!("{}", results.markdown());
            }
        }
        Command::Report { since, format } => {
            let results = report(
                &Ledger::open(home)?,
                since.or_else(|| now.checked_sub(Duration::from_secs(7 * 86_400))),
            )?;
            match format {
                Format::Md => print!("{}", results.markdown()),
                Format::Json => println!("{}", serde_json::to_string_pretty(&results)?),
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct ApplyOutput<'a> {
    contract: u32,
    #[serde(flatten)]
    overrides: &'a LaunchOverrides,
    account: Option<&'a str>,
    off: bool,
}

fn print_overrides(overrides: &LaunchOverrides, apply: bool, off: bool) -> Result<()> {
    let output = if apply {
        serde_json::to_string(&ApplyOutput {
            contract: 1,
            overrides,
            account: overrides.account(),
            off,
        })?
    } else {
        serde_json::to_string(overrides)?
    };
    println!("{output}");
    Ok(())
}

fn launch_plan(
    home: &Path,
    kind: ToolKind,
    cwd: &Path,
    json: bool,
    apply: bool,
    launcher: bool,
    args: &[OsString],
) -> Result<()> {
    let policy = Policy::load(home)?;
    if policy.disabled() {
        if apply || launcher {
            return print_overrides(&LaunchOverrides::default(), apply, true);
        } else if json {
            println!("{}", json!({"tool": kind, "reason": "governor off"}));
        } else {
            println!("governor off");
        }
        return Ok(());
    }
    if apply || launcher {
        policy.check_state_path(&home.join("govern"))?;
    }
    let ledger = Ledger::open_for_plan(home)?;
    let mut proposal = plan_with_route(kind, cwd, &policy, &ledger, |request| {
        let adec_home = std::env::var_os("ADEC_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(|home| PathBuf::from(home).join(".adec"))
            })?;
        policy
            .check_state_path(&std::env::current_dir().ok()?.join(adec_home).join("shadow"))
            .ok()?;
        let mut command = std::process::Command::new(home.join("bin/adec"));
        command.args(["route", "placement", "--request", "-", "--json"]);
        let request = serde_json::to_vec(request).ok()?;
        let (status, response) = suite_shim::launch::bounded_output(
            &mut command,
            Some(&request),
            Duration::from_millis(140),
        )?;
        adec_response(status.code(), &response)
    })?;
    if apply || launcher {
        let mut overrides =
            proposal.overrides(&policy, args, |name| std::env::var_os(name).is_some())?;
        if let Some(servers) = proposal.mcp_config(&policy, args) {
            let mut config = tempfile::Builder::new()
                .prefix(".govern-mcp-")
                .tempfile_in(home.join("govern"))
                .map_err(|_| "cannot stage govern MCP profile")?;
            config
                .write_all(&serde_json::to_vec(&json!({"mcpServers": servers}))?)
                .map_err(|_| "cannot write govern MCP profile")?;
            let digest = suite_catalog::store::file_digest(config.path())
                .map_err(|_| "cannot hash govern MCP profile")?;
            let path = home.join("govern").join(format!("mcp-{digest}.json"));
            config
                .persist(&path)
                .map_err(|_| "cannot save govern MCP profile")?;
            overrides.set_mcp_config(&path)?;
        }
        let mut entry = serde_json::to_vec(&proposal)?;
        entry.push(b'\n');
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(home.join("govern/shadow.jsonl"))
            .and_then(|mut log| {
                if !log.metadata()?.is_file() {
                    return Err(io::Error::other("govern log is not a regular file"));
                }
                log.write_all(&entry)
            })
            .map_err(|_| "cannot record govern launch")?;
        return print_overrides(&overrides, apply, false);
    } else if json {
        println!("{}", serde_json::to_string_pretty(&proposal)?);
    } else {
        println!("{}", proposal.reason);
        for (label, value) in [
            ("Account", proposal.account),
            ("Model", proposal.model),
            ("Effort", proposal.effort),
            (
                "Compact at",
                proposal.compact_tokens.map(|value| value.to_string()),
            ),
            ("Subagent model", proposal.subagent_model),
            ("MCP profile", proposal.mcp_profile),
            ("Skill profile", proposal.skill_profile),
        ] {
            if let Some(value) = value {
                println!("{label}: {value}");
            }
        }
    }
    Ok(())
}

fn adec_response(exit_code: Option<i32>, bytes: &[u8]) -> Option<serde_json::Value> {
    let response: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    // The pinned placement CLI exits 3 when it abstains.
    match (exit_code, response["abstain"].as_bool()?) {
        (Some(0), false) | (Some(3), true) => Some(response),
        _ => None,
    }
}

fn turn_off(home: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    let directory = home.join("govern");
    Policy::load(home)?.check_state_path(home)?;
    let _lock = suite_catalog::store::Store::new(home).lock()?;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&directory)
        .map_err(|_| "cannot create govern policy directory")?;
    if !fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.is_dir()) {
        return Err("govern policy directory must be a real directory".into());
    }
    let target = directory.join("policy.toml");
    let mut table: toml::Table = match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.is_file() => {
            let input = fs::read_to_string(&target).map_err(|_| "cannot read govern policy")?;
            toml::from_str(&input).map_err(|_| "invalid govern policy")?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => toml::Table::new(),
        _ => return Err("govern policy must be a regular file".into()),
    };
    table.insert("disabled".to_owned(), true.into());
    let mut temporary =
        tempfile::NamedTempFile::new_in(directory).map_err(|_| "cannot stage govern policy")?;
    temporary
        .write_all(toml::to_string(&table)?.as_bytes())
        .map_err(|_| "cannot stage govern policy")?;
    temporary
        .persist(target)
        .map_err(|_| "cannot save govern policy")?;
    println!("governor off");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::adec_response;

    #[test]
    fn adec_exit_three_passes_an_abstention_to_the_planner() {
        let abstention = br#"{"tool":"claude","repoId":"repo","account":null,"abstain":true}"#;
        assert_eq!(
            adec_response(Some(3), abstention),
            Some(serde_json::from_slice(abstention).unwrap())
        );
        assert!(adec_response(Some(0), abstention).is_none());
        assert!(adec_response(Some(3), br#"{"abstain":false}"#).is_none());
    }
}
