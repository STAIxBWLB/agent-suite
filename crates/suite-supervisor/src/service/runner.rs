//! The runner: starts each declared service and restarts it after an exit.

use super::Service;
use std::{
    fs, io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use suite_catalog::Result;

const MAX_BACKOFF: Duration = Duration::from_secs(60);
const STABLE_UPTIME: Duration = Duration::from_secs(60);
const GOVERN_INTERVAL: Duration = Duration::from_secs(300);
const FIRST_BACKOFF: Duration = Duration::from_secs(1);

/// The delay before the next start and the backoff after it. A run of at
/// least `STABLE_UPTIME` resets to `FIRST_BACKOFF`; each failure doubles the
/// backoff up to `MAX_BACKOFF`.
fn next_backoff(backoff: Duration, uptime: Duration) -> (Duration, Duration) {
    let delay = if uptime >= STABLE_UPTIME {
        FIRST_BACKOFF
    } else {
        backoff
    };
    (delay, (delay * 2).min(MAX_BACKOFF))
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

struct Slot {
    service: Service,
    child: Option<Child>,
    started: Instant,
    next_start: Instant,
    backoff: Duration,
}

/// Open `<suite home>/logs/<name>` for append without following a link or
/// blocking on a FIFO, and accept only a regular file.
fn open_log(suite_home: &Path, name: &str) -> io::Result<fs::File> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;
    let logs = suite_home.join("logs");
    match fs::create_dir(&logs) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    // Open the logs directory without following a link, then the file
    // relative to that descriptor, so neither component can be redirected.
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&logs)?;
    let file =
        CString::new(name.as_bytes()).map_err(|_| io::Error::other("log name contains NUL"))?;
    // SAFETY: openat on a valid directory descriptor and NUL-terminated name.
    let fd = unsafe {
        libc::openat(
            std::os::fd::AsRawFd::as_raw_fd(&directory),
            file.as_ptr(),
            libc::O_WRONLY
                | libc::O_APPEND
                | libc::O_CREAT
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd was just returned by openat and is owned here.
    let log = unsafe { fs::File::from_raw_fd(fd) };
    if !log.metadata()?.file_type().is_file() {
        return Err(io::Error::other(format!(
            "the log {name} is not a regular file"
        )));
    }
    Ok(log)
}

fn spawn(service: &Service, suite_home: &Path) -> io::Result<Child> {
    let log = open_log(suite_home, &format!("service-{}.log", service.name))?;
    Command::new(&service.program)
        .args(&service.args)
        .current_dir(suite_home)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
}

/// Start every declared service and restart one that exits, until SIGTERM
/// or SIGINT. Backoff starts at 1 s, doubles up to 60 s, and
/// resets after 60 s of uptime.
pub fn run(services: Vec<Service>, suite_home: &Path) -> Result<()> {
    // launchd is given no log path; the runner opens its own log with the
    // same guards as a child log. systemd keeps the journal.
    if cfg!(target_os = "macos")
        && let Ok(log) = open_log(suite_home, "service.log")
    {
        use std::os::fd::AsRawFd;
        // SAFETY: dup2 onto the standard descriptors of this process.
        unsafe {
            libc::dup2(log.as_raw_fd(), 1);
            libc::dup2(log.as_raw_fd(), 2);
        }
    }
    let first_backoff = FIRST_BACKOFF;
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let governor_home = suite_home.to_owned();
    if std::thread::Builder::new()
        .name("suite-govern".to_owned())
        .spawn(move || {
            while !STOP.load(Ordering::SeqCst) {
                let result = suite_govern::Sources::load(&governor_home)
                    .and_then(|sources| suite_govern::collect(&governor_home, &sources));
                if let Err(error) = result {
                    eprintln!("asuite service: {error}");
                }
                std::thread::park_timeout(GOVERN_INTERVAL);
            }
        })
        .is_err()
    {
        eprintln!("asuite service: cannot start govern collector");
    }
    let now = Instant::now();
    let mut slots: Vec<Slot> = services
        .into_iter()
        .map(|service| Slot {
            service,
            child: None,
            started: now,
            next_start: now,
            backoff: first_backoff,
        })
        .collect();
    eprintln!("asuite service: running {} declared services", slots.len());
    while !STOP.load(Ordering::SeqCst) {
        let now = Instant::now();
        for slot in &mut slots {
            if let Some(child) = slot.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                slot.child = None;
                let (delay, next) = next_backoff(slot.backoff, slot.started.elapsed());
                slot.next_start = now + delay;
                eprintln!(
                    "asuite service: {} exited ({status}); restarting in {delay:?}",
                    slot.service.name
                );
                slot.backoff = next;
            }
            if slot.child.is_none() && now >= slot.next_start {
                match spawn(&slot.service, suite_home) {
                    Ok(child) => {
                        slot.started = now;
                        slot.child = Some(child);
                    }
                    Err(error) => {
                        eprintln!(
                            "asuite service: {} could not start {}: {error}; retrying in {:?}",
                            slot.service.name,
                            slot.service.program.display(),
                            slot.backoff
                        );
                        let (delay, next) = next_backoff(slot.backoff, Duration::ZERO);
                        slot.next_start = now + delay;
                        slot.backoff = next;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    for slot in &mut slots {
        if let Some(child) = slot.child.as_mut() {
            // SAFETY: signalling our own child by its pid.
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
        }
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    for slot in &mut slots {
        if let Some(child) = slot.child.as_mut() {
            while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    eprintln!("asuite service: stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_starts_at_one_second_doubles_caps_and_resets() {
        let mut backoff = FIRST_BACKOFF;
        let mut delays = Vec::new();
        for _ in 0..9 {
            let (delay, next) = next_backoff(backoff, Duration::from_secs(1));
            delays.push(delay.as_secs());
            backoff = next;
        }
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        // Just under the stable uptime keeps the backoff; reaching it resets.
        assert_eq!(
            next_backoff(backoff, Duration::from_secs(59)).0,
            MAX_BACKOFF
        );
        assert_eq!(
            next_backoff(backoff, STABLE_UPTIME),
            (FIRST_BACKOFF, Duration::from_secs(2))
        );
    }

    #[test]
    fn log_open_refuses_a_symlinked_logs_directory() {
        let root = std::env::temp_dir().join(format!("asuite-logs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let suite = root.join("suite");
        let outside = root.join("outside");
        fs::create_dir_all(&suite).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, suite.join("logs")).unwrap();
        assert!(open_log(&suite, "service.log").is_err());
        assert!(!outside.join("service.log").exists());
        fs::remove_file(suite.join("logs")).unwrap();
        assert!(open_log(&suite, "service.log").is_ok());
        fs::remove_dir_all(&root).unwrap();
    }
}
