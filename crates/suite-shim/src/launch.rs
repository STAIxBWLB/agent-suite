use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const TOOLS: [&str; 5] = ["claude", "codex", "kimi", "qwen", "pi"];
pub const INSTALLED: &str = ".asuite-govern-launcher";
const DEADLINE: Duration = Duration::from_millis(300);
const RESPONSE_LIMIT: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LauncherReceipt {
    pub version: u8,
    pub original: PathBuf,
    pub link: PathBuf,
}

pub fn receipt_path(home: &Path, kind: &str) -> PathBuf {
    home.join("govern/launchers").join(format!("{kind}.json"))
}

impl LauncherReceipt {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let value: Self = serde_json::from_slice(bytes).ok()?;
        (value.version == 1 && value.original.is_absolute() && value.link.is_absolute())
            .then_some(value)
    }

    pub fn read(home: &Path, kind: &str) -> Option<Self> {
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(receipt_path(home, kind))
            .ok()?;
        let metadata = input.metadata().ok()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
            return None;
        }
        let mut bytes = Vec::new();
        input
            .take((RESPONSE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > RESPONSE_LIMIT {
            return None;
        }
        Self::parse(&bytes)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LaunchOptions {
    env: BTreeMap<String, String>,
    args: Vec<String>,
}

impl LaunchOptions {
    fn valid(&self) -> bool {
        self.env.iter().all(|(name, value)| {
            !name.is_empty()
                && !name.as_bytes().contains(&b'=')
                && !name.as_bytes().contains(&0)
                && !value.as_bytes().contains(&0)
        }) && self.args.iter().all(|arg| !arg.as_bytes().contains(&0))
    }
}

pub fn is_executable(file: &Path) -> bool {
    fs::metadata(file)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

pub fn run_agent(
    home: &Path,
    shim: &Path,
    kind: &str,
    args: Vec<OsString>,
    startup: Option<Instant>,
) -> io::Error {
    let original_available = |file: &Path| {
        is_executable(file)
            && file.canonicalize().is_ok_and(|resolved| {
                resolved != shim && resolved.file_name().is_some_and(|name| name != INSTALLED)
            })
    };
    let original = LauncherReceipt::read(home, kind)
        .map(|receipt| receipt.original)
        .filter(|file| original_available(file));
    let use_planner = original.is_some();
    let original = original.or_else(|| {
        let cwd = std::env::current_dir().ok()?;
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|directory| cwd.join(directory).join(kind))
            .find(|file| original_available(file))
    });
    let Some(original) = original else {
        return io::Error::new(
            io::ErrorKind::NotFound,
            "original agent launcher unavailable",
        );
    };
    let mut command = Command::new(original);
    if use_planner
        && let Ok(cwd) = std::env::current_dir()
        && let Some(options) = launch_options(&home.join("bin/asuite"), kind, &cwd, &args)
    {
        command.envs(options.env).args(options.args);
    }
    if let Some(startup) = startup {
        eprintln!("asuite-govern-profile {}", startup.elapsed().as_micros());
    }
    command.arg0(kind).args(args).exec()
}

fn launch_options(
    planner: &Path,
    kind: &str,
    cwd: &Path,
    args: &[OsString],
) -> Option<LaunchOptions> {
    let mut command = Command::new(planner);
    command
        .args(["govern", "plan", kind, "--cwd"])
        .arg(cwd)
        .args(["--json", "--launcher", "--"])
        .args(args);
    let (status, bytes) = read_command(&mut command, None, DEADLINE, true)?;
    if !status.success() {
        return None;
    }
    serde_json::from_slice::<LaunchOptions>(&bytes)
        .ok()
        .filter(LaunchOptions::valid)
}

fn nonblocking(descriptor: &impl AsRawFd) -> bool {
    let descriptor = descriptor.as_raw_fd();
    // The descriptor remains open for both fcntl calls.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    flags >= 0 && unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0
}

/// Read a bounded response from a subprocess in the caller’s process group.
pub fn bounded_output(
    command: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Option<(ExitStatus, Vec<u8>)> {
    read_command(command, input, timeout, false)
}

fn read_command(
    command: &mut Command,
    mut input: Option<&[u8]>,
    timeout: Duration,
    isolated: bool,
) -> Option<(ExitStatus, Vec<u8>)> {
    let deadline = Instant::now() + timeout;
    if isolated {
        command.process_group(0);
    }
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut reaped = false;
    let response = (|| {
        let mut stdout = child.stdout.take()?;
        let mut stdin = child.stdin.take();
        if !nonblocking(&stdout) || stdin.as_ref().is_some_and(|pipe| !nonblocking(pipe)) {
            return None;
        }
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        let mut eof = false;
        loop {
            if Instant::now() >= deadline {
                return None;
            }
            if let (Some(pipe), Some(data)) = (stdin.as_mut(), input) {
                match pipe.write(data) {
                    Ok(size) => input = Some(&data[size..]),
                    Err(error) if retryable(&error) => {}
                    Err(_) => return None,
                }
                if input.is_some_and(<[u8]>::is_empty) {
                    stdin = None;
                }
            }
            if !eof {
                match stdout.read(&mut buffer) {
                    Ok(0) => eof = true,
                    Ok(size) if bytes.len() + size <= RESPONSE_LIMIT => {
                        bytes.extend_from_slice(&buffer[..size]);
                        continue;
                    }
                    Ok(_) => return None,
                    Err(error) if retryable(&error) => {}
                    Err(_) => return None,
                }
            }
            // Reap only after EOF so a descendant holding stdout cannot
            // outlive the deadline after its parent is reaped.
            if eof && let Some(status) = child.try_wait().ok()? {
                reaped = true;
                return stdin.is_none().then_some((status, bytes));
            }
            thread::sleep(Duration::from_millis(2));
        }
    })();

    if !reaped {
        // An isolated planner and its placement child share a group. The
        // unreaped planner still owns the group ID.
        if isolated {
            let group = -(child.id() as libc::pid_t);
            unsafe { libc::kill(group, libc::SIGKILL) };
        } else {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
    response
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn planner_deadline_and_invalid_responses_produce_no_overrides() {
        let root = tempfile::tempdir().unwrap();
        let planner = root.path().join("planner");
        assert!(launch_options(&planner, "claude", root.path(), &[]).is_none());
        for program in [
            "printf '%s' '{bad json'",
            "printf '%s' '{\"env\":{},\"args\":[]}'; exit 1",
            "exec /bin/sleep 20",
        ] {
            fs::write(&planner, format!("#!/bin/sh\n{program}\n")).unwrap();
            fs::set_permissions(&planner, fs::Permissions::from_mode(0o755)).unwrap();
            let start = Instant::now();
            assert!(launch_options(&planner, "claude", root.path(), &[]).is_none());
            assert!(start.elapsed() < Duration::from_secs(5));
        }
    }
}
