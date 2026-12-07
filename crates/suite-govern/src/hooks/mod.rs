//! Session hooks (G3): output compaction for Claude Code `PostToolUse` and
//! context or idle notices for `UserPromptSubmit`.
//!
//! Every hook fails open: any error yields empty stdout, which Claude Code
//! treats as "leave everything unchanged". Logs and state hold labels, sizes
//! and counts only, never command text, paths of the person's files or output.

mod compact;
mod notice;

use crate::{Policy, epoch_ms, policy::Mode};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

/// Run the `PostToolUse` hook on one hook input and return its stdout.
pub fn post_tool_use(home: &Path, input: &[u8], now: SystemTime) -> Vec<u8> {
    compact::run(home, input, now).unwrap_or_default()
}

/// Run the `UserPromptSubmit` hook on one hook input and return its stdout.
pub fn user_prompt_submit(home: &Path, input: &[u8], now: SystemTime) -> Vec<u8> {
    notice::run(home, input, now).unwrap_or_default()
}

type HookResult<T> = Result<T, ()>;

fn policy(home: &Path) -> HookResult<Policy> {
    let policy = Policy::load(home).map_err(drop)?;
    policy
        .check_state_path(&home.join("govern"))
        .map_err(drop)?;
    if policy.disabled() {
        return Err(());
    }
    Ok(policy)
}

fn active(mode: Mode) -> bool {
    mode != Mode::Off
}

/// A private directory under `<suite home>/govern`, created `0700`. A symlink
/// or a non-directory at the path is refused.
fn private_directory(home: &Path, name: &str) -> HookResult<PathBuf> {
    let govern = home.join("govern");
    for directory in [govern.clone(), govern.join(name)] {
        match DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(()),
        }
        let metadata = fs::symlink_metadata(&directory).map_err(drop)?;
        if !metadata.is_dir() || metadata.mode() & 0o077 != 0 {
            return Err(());
        }
    }
    Ok(govern.join(name))
}

/// Append one label-only JSON line to `govern/hooks.jsonl`.
fn log(home: &Path, mut entry: serde_json::Value, now: SystemTime) {
    entry["at"] = epoch_ms(now).into();
    let Ok(mut line) = serde_json::to_vec(&entry) else {
        return;
    };
    line.push(b'\n');
    let _ = private_directory(home, "out").and_then(|_| {
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(home.join("govern/hooks.jsonl"))
            .and_then(|mut file| {
                let metadata = file.metadata()?;
                if !metadata.is_file() || metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
                    return Err(io::Error::other("hook log is not a regular file"));
                }
                file.write_all(&line)
            })
            .map_err(drop)
    });
}
