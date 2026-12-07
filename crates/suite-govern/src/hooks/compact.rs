use super::{HookResult, log, policy, private_directory};
use crate::{Mode, epoch_ms};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

const MIN_BYTES: usize = 4096;
const TAIL_LINES: usize = 20;
static SPILL_ID: AtomicU64 = AtomicU64::new(0);

pub(super) fn run(home: &Path, input: &[u8], now: SystemTime) -> HookResult<Vec<u8>> {
    let policy = policy(home)?;
    if policy.output_mode == Mode::Off {
        return Ok(vec![]);
    }
    let input: Value = serde_json::from_slice(input).map_err(drop)?;
    if input["hook_event_name"] != "PostToolUse" || input["tool_name"] != "Bash" {
        return Ok(vec![]);
    }
    let command = input["tool_input"]["command"].as_str().ok_or(())?;
    let runner = runner(command).ok_or(())?;
    let response = &input["tool_response"];
    if response["interrupted"] != false || response["isImage"] != false {
        return Ok(vec![]);
    }
    let stdout = response["stdout"].as_str().ok_or(())?;
    response["stderr"].as_str().ok_or(())?;
    if stdout.len() < MIN_BYTES {
        return Ok(vec![]);
    }

    let (mut preview, dropped_lines) = compact(stdout, runner);
    if dropped_lines == 0 {
        return Ok(vec![]);
    }
    let name = format!(
        "bash-{:016x}-{:08x}-{:016x}.json",
        epoch_ms(now),
        std::process::id(),
        SPILL_ID.fetch_add(1, Ordering::Relaxed)
    );
    let destination = home.join("govern/out").join(&name);
    let path = destination.to_str().ok_or(())?;
    if path.chars().any(char::is_control) {
        return Ok(vec![]);
    }
    if !preview.ends_with('\n') {
        preview.push('\n');
    }
    preview.push_str(&format!(
        "[asuite omitted {dropped_lines} routine stdout lines. Full Bash output (JSON): {path}]\n"
    ));
    let Some(saved_bytes) = stdout
        .len()
        .checked_sub(preview.len())
        .filter(|saved| *saved > 0)
    else {
        return Ok(vec![]);
    };
    if policy.output_mode == Mode::Shadow {
        log(
            home,
            json!({"event":"output_compaction","mode":"shadow","saved_bytes":saved_bytes,
                   "dropped_lines":dropped_lines}),
            now,
        );
        return Ok(vec![]);
    }

    let mut replacement = response.clone();
    replacement["stdout"] = preview.into();
    let output = serde_json::to_vec(&json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "updatedToolOutput": replacement
        }
    }))
    .map_err(drop)?;
    let dir = private_directory(home, "out")?;
    spill(&dir.join(name), response)?;
    Ok(output)
}

fn spill(path: &Path, value: &Value) -> HookResult<()> {
    let bytes = serde_json::to_vec(value).map_err(drop)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(drop)?;
    if file
        .write_all(&bytes)
        .and_then(|()| file.sync_all())
        .is_err()
    {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(());
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Runner {
    Cargo,
    Go,
    Pytest,
    Node,
    Git,
}

fn runner(command: &str) -> Option<Runner> {
    // These are positive command signatures. Treat options obscuring the
    // executable and custom git output formats as unknown.
    let words: Vec<_> = command.split_whitespace().collect();
    match words.as_slice() {
        ["cargo", "test" | "build" | "check" | "clippy", ..] => Some(Runner::Cargo),
        ["go", "test" | "build", ..] => Some(Runner::Go),
        ["pytest", ..] | ["python" | "python3", "-m", "pytest", ..] => Some(Runner::Pytest),
        [
            "npm" | "pnpm" | "yarn",
            "install" | "ci" | "test" | "build",
            ..,
        ]
        | ["npm" | "pnpm" | "yarn", "run", "test" | "build", ..]
        | ["jest" | "vitest", ..]
        | ["bun", "test" | "install", ..] => Some(Runner::Node),
        ["git", "log", options @ ..]
            if options
                .iter()
                .all(|option| matches!(*option, "--oneline" | "--no-color" | "--no-decorate")) =>
        {
            Some(Runner::Git)
        }
        _ => None,
    }
}

fn compact(stdout: &str, runner: Runner) -> (String, usize) {
    let tail_start = stdout
        .split_inclusive('\n')
        .count()
        .saturating_sub(TAIL_LINES);
    let mut preview = String::with_capacity(stdout.len());
    let mut dropped = 0;
    // `git log` prints the newest commits first, so keep its head; other
    // runners end with their summary, so keep their tail.
    let protected = |index: usize| match runner {
        Runner::Git => index < TAIL_LINES,
        _ => index >= tail_start,
    };
    for (index, line) in stdout.split_inclusive('\n').enumerate() {
        if !protected(index) && routine(line.trim(), runner) {
            dropped += 1;
        } else {
            preview.push_str(line);
        }
    }
    (preview, dropped)
}

fn routine(line: &str, runner: Runner) -> bool {
    // Preserve unknown lines, including runner-specific traceback details and
    // multiline diagnostics. Stderr and the tail are never filtered.
    let lower = line.to_ascii_lowercase();
    if ["error", "fail", "panic", "exception", "exit", "warn"]
        .iter()
        .any(|keyword| lower.contains(keyword))
    {
        return false;
    }
    match runner {
        Runner::Cargo => {
            (line.starts_with("test ") && line.ends_with(" ... ok"))
                || ["Compiling ", "Checking ", "Downloading ", "Downloaded "]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
        }
        Runner::Go => {
            let mut words = line.split_whitespace();
            match (words.next(), words.next(), words.next(), words.next()) {
                (Some("ok"), Some(_), Some("(cached)"), None) => true,
                (Some("ok"), Some(_), Some(duration), None) => duration
                    .strip_suffix('s')
                    .is_some_and(|value| value.parse::<f64>().is_ok()),
                _ => false,
            }
        }
        Runner::Pytest => {
            let mut words = line.split_whitespace();
            matches!(
                (words.next(), words.next(), words.next(), words.next()),
                (Some(file), Some(progress), Some(percent), None)
                    if file.ends_with(".py")
                        && progress.bytes().all(|byte| byte == b'.')
                        && percent.starts_with('[') && percent.ends_with("%]")
            ) || {
                // Real pytest pads the percentage: "[  5%]" splits in two.
                let mut words = line.split_whitespace();
                matches!(
                    (words.next(), words.next(), words.next(), words.next(), words.next()),
                    (Some(file), Some(progress), Some("["), Some(percent), None)
                        if file.ends_with(".py")
                            && progress.bytes().all(|byte| byte == b'.')
                            && percent.ends_with("%]")
                )
            }
        }
        Runner::Node => {
            line.starts_with("PASS ")
                || line.starts_with("(pass) ")
                || line.starts_with("npm http fetch GET 200 ")
                || line.starts_with("npm http fetch GET 304 ")
        }
        Runner::Git => {
            // Commit hash lines of the default format stay, so every kept
            // message can be traced to its commit.
            line.starts_with("Author: ")
                || line.starts_with("Date: ")
                || line.split_once(' ').is_some_and(|(hash, _)| hex(hash, 7))
        }
    }
}

fn hex(value: &str, min: usize) -> bool {
    (min..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}
