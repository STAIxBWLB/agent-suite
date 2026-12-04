use crate::{
    hello::hello_frame,
    peercred::{effective_uid, peer_uid},
    socket::{check_private_directory, path_error, prepare_socket_path, validate_socket_path},
};
use std::{
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const START_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_millis(25);
// v1.2.0 accepts ping before initialization without changing session state.
const HELLO_PROBE_ID: &str = "asuite:shared-hello";
const HELLO_PROBE: &[u8] =
    b"{\"jsonrpc\":\"2.0\",\"id\":\"asuite:shared-hello\",\"method\":\"ping\"}\n";
const MAX_PROBE_RESPONSE: usize = 65536;

/// Connect to an authenticated version-bound backend and send one session hello
/// that names `cwd` as the session working directory.
///
/// The start deadline includes lock contention, backend startup and hello confirmation.
/// The caller can use its stdio backend if this operation fails.
#[allow(clippy::too_many_arguments)] // call site: mcp-shim
pub fn connect_or_start(
    suite_home: &Path,
    tool: &str,
    version: &str,
    backend: &Path,
    env_allowlist: &[String],
    idle_timeout: Duration,
    shim_lease: BorrowedFd<'_>,
    cwd: &Path,
) -> io::Result<UnixStream> {
    let socket =
        std::path::absolute(suite_home).and_then(|home| prepare_socket_path(&home, tool, version));
    connect_socket(
        socket,
        suite_home,
        tool,
        version,
        backend,
        env_allowlist,
        idle_timeout,
        shim_lease,
        cwd,
        None,
    )
}

/// A backend this process started and still owns. Dropping it kills the
/// backend's process group and reaps it; until then its PID stays reserved.
pub struct OwnedBackend {
    _child: StartingChild,
}

/// Like [`connect_or_start`], with the socket at `socket` instead of the versioned
/// path under a suite home. Its directory must already exist, owned by this user
/// with mode 0700. The hello still names `tool` and `version`. A backend this
/// call starts is returned instead of detached, so the caller decides its end.
#[allow(clippy::too_many_arguments)] // call site: snapshot capture
pub fn connect_or_start_at(
    socket: &Path,
    tool: &str,
    version: &str,
    backend: &Path,
    env_allowlist: &[String],
    idle_timeout: Duration,
    shim_lease: BorrowedFd<'_>,
    cwd: &Path,
) -> io::Result<(UnixStream, Option<OwnedBackend>)> {
    let directory = socket.parent().unwrap_or(Path::new("/"));
    // The backend runs in another directory, so a relative path would differ there.
    let prepared = (if socket.is_absolute() {
        validate_socket_path(socket)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path {} is not absolute", socket.display()),
        ))
    })
    .and_then(|()| check_private_directory(directory, effective_uid()))
    .map(|()| socket.to_path_buf());
    let mut owned = None;
    let stream = connect_socket(
        prepared,
        directory,
        tool,
        version,
        backend,
        env_allowlist,
        idle_timeout,
        shim_lease,
        cwd,
        Some(&mut owned),
    )?;
    Ok((stream, owned.map(|child| OwnedBackend { _child: child })))
}

#[allow(clippy::too_many_arguments)]
fn connect_socket(
    socket: io::Result<std::path::PathBuf>,
    context: &Path,
    tool: &str,
    version: &str,
    backend: &Path,
    env_allowlist: &[String],
    idle_timeout: Duration,
    shim_lease: BorrowedFd<'_>,
    cwd: &Path,
    mut owned: Option<&mut Option<StartingChild>>,
) -> io::Result<UnixStream> {
    let deadline = Instant::now() + START_TIMEOUT;
    let try_shared = || {
        let path = socket?;
        let mut handshake = hello_frame(tool, version, cwd, env_allowlist)?;
        handshake.extend_from_slice(HELLO_PROBE);
        loop {
            let mut stream = launch(
                &path,
                backend,
                env_allowlist,
                idle_timeout,
                Some(shim_lease),
                deadline,
                owned.as_deref_mut(),
            )?;
            stream.set_nonblocking(true).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("enable nonblocking hello probe: {error}"),
                )
            })?;
            let confirmed = send_handshake(&mut stream, &handshake, deadline)
                .and_then(|()| confirm_hello(&mut stream, deadline));
            if let Err(error) = confirmed {
                // No host frames have been sent. The previous backend may
                // have exited between connect and its hello reply.
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                ) && pause(deadline).is_ok()
                {
                    continue;
                }
                return Err(error);
            }
            stream.set_nonblocking(false).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("restore blocking shared relay: {error}"),
                )
            })?;
            return Ok(stream);
        }
    };
    try_shared().map_err(|error| {
        path_error(
            error,
            "connect shared MCP session under",
            context,
            "use the stdio backend or check the shared backend and runtime directory before retrying",
        )
    })
}

#[cfg(test)]
fn connect_or_launch(
    path: &Path,
    backend: &Path,
    env_allowlist: &[String],
    idle_timeout: Duration,
    shim_lease: Option<BorrowedFd<'_>>,
    deadline: Instant,
) -> io::Result<UnixStream> {
    launch(
        path,
        backend,
        env_allowlist,
        idle_timeout,
        shim_lease,
        deadline,
        None,
    )
}

/// Connect, or start a backend and connect. A started backend goes to `owned`
/// when given (replacing, and so stopping, an earlier one), else to a reaper.
fn launch(
    path: &Path,
    backend: &Path,
    env_allowlist: &[String],
    idle_timeout: Duration,
    shim_lease: Option<BorrowedFd<'_>>,
    deadline: Instant,
    owned: Option<&mut Option<StartingChild>>,
) -> io::Result<UnixStream> {
    if let Connection::Ready(stream) = connect_existing(path, deadline)? {
        return Ok(stream);
    }
    // This descriptor stays in the shim. It serializes publication of the
    // PID on the separate lifetime lock inherited by the backend.
    let launch_lock = open_start_lock(&path.with_extension("launch.lock"))?;
    loop {
        remaining(deadline)?;
        match launch_lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                if let Connection::Ready(stream) = connect_existing(path, deadline)? {
                    return Ok(stream);
                }
                pause(deadline)?;
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }

    let lock_path = path.with_extension("start.lock");
    let lock = open_start_lock(&lock_path)?;
    loop {
        if let Connection::Ready(stream) = connect_existing(path, deadline)? {
            return Ok(stream);
        }
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                if let Some(pid) = departed_backend(&lock)? {
                    // Exit and descriptor closure can race the PID check.
                    match lock.try_lock() {
                        Ok(()) => break,
                        Err(TryLockError::WouldBlock) => {
                            let command_path =
                                lock_path.display().to_string().replace('\'', "'\"'\"'");
                            return Err(io::Error::new(
                                io::ErrorKind::WouldBlock,
                                format!(
                                    "shared backend PID {pid} exited but {} is still held; run lsof -- '{command_path}' to identify the holder, then retry after it exits",
                                    lock_path.display()
                                ),
                            ));
                        }
                        Err(TryLockError::Error(error)) => return Err(error),
                    }
                }
                pause(deadline)?;
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }

    // A running backend holds the lifetime lock. Recheck under both locks
    // before deciding to unlink or spawn.
    loop {
        match connect_existing(path, deadline)? {
            Connection::Ready(stream) => return Ok(stream),
            Connection::Absent => break,
            Connection::Refused(stale) => match fs::symlink_metadata(path) {
                Ok(current) if same_socket(&current, &stale) => match fs::remove_file(path) {
                    Ok(()) => break,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                    Err(error) => return Err(error),
                },
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            },
            Connection::Pending => pause(deadline)?,
        }
    }

    remaining(deadline)?;
    let log_path = path.with_extension("log");
    let child = spawn_backend(
        path,
        backend,
        env_allowlist,
        idle_timeout,
        &lock,
        shim_lease,
    )?;
    let pid = child.id();
    let mut child = StartingChild(Some(child));
    record_backend(&lock, pid)?;
    loop {
        if child.exited()? {
            let status = child.cancel();
            // 126/127 come after a successful exec: an env or sh shebang
            // could not run its interpreter (and wrote why to the log), or
            // the backend chose that status. Name both checks.
            let next = if status
                .and_then(|status| status.code())
                .is_some_and(|code| matches!(code, 126 | 127))
            {
                format!(
                    "{}; inspect {}",
                    launcher_check(backend),
                    log_path.display()
                )
            } else {
                format!("inspect {}", log_path.display())
            };
            let status = status.map_or_else(
                || "exit status unavailable".into(),
                |status| status.to_string(),
            );
            return Err(io::Error::other(format!(
                "shared backend exited during startup: {status}; {next}"
            )));
        }
        let startup_error = |error| {
            path_error(
                error,
                "wait for shared backend on",
                path,
                &format!(
                    "inspect the backend log at {} and retry",
                    log_path.display()
                ),
            )
        };
        if let Connection::Ready(stream) =
            connect_existing(path, deadline).map_err(startup_error)?
        {
            match owned {
                Some(slot) => *slot = Some(child),
                None => child.detach()?,
            }
            return Ok(stream);
        }
        pause(deadline).map_err(startup_error)?;
    }
}

fn record_backend(lock: &File, pid: u32) -> io::Result<()> {
    lock.set_len(0)?;
    lock.write_all_at(format!("{pid}\n").as_bytes(), 0)
}

fn departed_backend(lock: &File) -> io::Result<Option<libc::pid_t>> {
    let mut bytes = [0; 32];
    let count = lock.read_at(&mut bytes, 0)?;
    let pid = std::str::from_utf8(&bytes[..count])
        .ok()
        .and_then(|text| text.strip_suffix('\n'))
        .and_then(|text| text.parse::<libc::pid_t>().ok())
        .filter(|pid| *pid > 0);
    let Some(pid) = pid else {
        return Ok(None);
    };
    // SAFETY: pid is strictly positive and signal zero only checks existence.
    let result = unsafe { libc::kill(pid, 0) };
    Ok(
        (result < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            .then_some(pid),
    )
}

struct StartingChild(Option<Child>);

impl StartingChild {
    fn exited(&self) -> io::Result<bool> {
        let child = self.0.as_ref().expect("starting child is present");
        // SAFETY: zeros are valid in siginfo_t, and waitid writes the result
        // when this child has exited. WNOWAIT keeps its PID reserved for
        // group cleanup even when a wrapper has already exited.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: the PID identifies our child and info is writable.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(error);
        }
        // SAFETY: waitid succeeded, and si_pid is zero if the child is still alive.
        Ok(unsafe { info.si_pid() } != 0)
    }

    fn cancel(&mut self) -> Option<ExitStatus> {
        let mut child = self.0.take()?;
        let killed = libc::pid_t::try_from(child.id())
            .ok()
            .filter(|pgid| *pgid > 0)
            .is_some_and(|pgid| {
                // SAFETY: spawn_backend placed this unreaped child in its
                // own process group. Negative PID addresses just that group.
                unsafe { libc::kill(-pgid, libc::SIGKILL) == 0 }
            });
        if !killed && child.kill().is_err() {
            return child.try_wait().ok().flatten();
        }
        child.wait().ok()
    }

    fn detach(mut self) -> io::Result<()> {
        // If thread creation fails, the captured guard kills and reaps the child.
        // Otherwise the shim reaps it when the backend exits normally.
        thread::Builder::new().spawn(move || self.reap())?;
        Ok(())
    }

    fn reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.wait();
        }
    }
}

impl Drop for StartingChild {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn spawn_backend(
    path: &Path,
    backend: &Path,
    env_allowlist: &[String],
    idle_timeout: Duration,
    lifetime_lock: &File,
    shim_lease: Option<BorrowedFd<'_>>,
) -> io::Result<Child> {
    let backend = fs::canonicalize(backend).map_err(|error| {
        path_error(
            error,
            "resolve shared backend executable",
            backend,
            "check the installed launcher path and permissions, then retry",
        )
    })?;
    let cwd = backend.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "shared backend has no package directory",
        )
    })?;
    let log_path = path.with_extension("log");
    let output = open_backend_log(&log_path).map_err(|error| {
        path_error(error, "open private shared backend log", &log_path,
            "replace symlinks or non-regular files, ensure suite-user ownership and chmod 600, then retry")
    })?;
    let mut command = Command::new(&backend);
    command
        .arg("mcp")
        .arg("--listen")
        .arg(path)
        .arg("--idle-exit-ms")
        .arg(idle_timeout.as_millis().to_string())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output);
    for name in env_allowlist {
        // Keep PATH available to the launcher, including env-based shebangs.
        if name != "PATH" {
            command.env_remove(name);
        }
    }
    let lock_fd = lifetime_lock.as_raw_fd();
    let lease_fd = shim_lease.map(|lease| lease.as_raw_fd());
    // Keep the same locked file description alive in the backend. Contending
    // shims can connect while it runs, but a full backlog cannot authorize unlinking.
    // SAFETY: setsid and fcntl are async-signal-safe; the borrowed file
    // keeps lock_fd open in the parent through spawn, as does shim_lease.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = lease_fd
                && libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
            {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(lock_fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().map_err(|error| {
        // A failed exec leaves the just-emptied log empty: name the launcher.
        let next = if exec_failed(&error) {
            launcher_hint(&backend)
        } else {
            format!(
                "inspect the backend log at {} and retry",
                log_path.display()
            )
        };
        path_error(error, "start shared backend", backend.as_path(), &next)
    })
}

fn exec_failed(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::EACCES | libc::ENOEXEC)
    )
}

fn launcher_check(backend: &Path) -> String {
    format!(
        "check that the launcher {} and its interpreter exist and are executable",
        backend.display()
    )
}

fn launcher_hint(backend: &Path) -> String {
    format!("{}, then retry", launcher_check(backend))
}

fn open_backend_log(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != effective_uid()
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "shared backend log {} must be a private regular file owned by the suite user with no other links; check its ownership and permissions",
                path.display()
            ),
        ));
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    // ponytail: writes append directly and can grow for one backend life.
    // Start with an empty log after the lifetime lock is released. Move to
    // bounded rotation if single-run growth becomes a measured problem.
    file.set_len(0)?;
    Ok(file)
}

fn open_start_lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            path_error(
                error,
                "open shared MCP start lock",
                path,
                "check directory access and retry",
            )
        })?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != effective_uid() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "shared MCP start lock {} must be a private regular file owned by the suite user; check file ownership and permissions",
                path.display()
            ),
        ));
    }
    Ok(file)
}

enum Connection {
    Ready(UnixStream),
    Absent,
    Refused(Metadata),
    Pending,
}

fn connect_existing(path: &Path, deadline: Instant) -> io::Result<Connection> {
    remaining(deadline)?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Connection::Absent),
        Err(error) => return Err(error),
    };
    let uid = effective_uid();
    if !metadata.file_type().is_socket() || metadata.uid() != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "shared MCP path {} is not a socket owned by the suite user; check the conflicting entry and its ownership",
                path.display()
            ),
        ));
    }
    let stream = match connect_bounded(path, deadline) {
        Ok(stream) => stream,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Connection::Absent),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            return Ok(Connection::Refused(metadata));
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(Connection::Pending),
        Err(error) => return Err(error),
    };
    if peer_uid(&stream)? != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "shared MCP socket {} has a peer owned by another UID; check which process owns the listener",
                path.display()
            ),
        ));
    }
    if metadata.mode() & 0o777 != 0o600 {
        // The verified 0700 directory protects the socket before chmod.
        // Keep the backend's inherited umask for its session work.
        if !same_socket(&fs::symlink_metadata(path)?, &metadata) {
            return Ok(Connection::Pending);
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|error| {
            path_error(
                error,
                "set shared socket mode 0600 on",
                path,
                "check socket ownership and retry",
            )
        })?;
    }
    Ok(Connection::Ready(stream))
}

fn same_socket(current: &Metadata, expected: &Metadata) -> bool {
    current.file_type().is_socket()
        && current.dev() == expected.dev()
        && current.ino() == expected.ino()
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let duration = deadline.saturating_duration_since(Instant::now());
    if duration.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "shared backend was not ready within three seconds",
        ));
    }
    Ok(duration)
}

fn pause(deadline: Instant) -> io::Result<()> {
    thread::sleep(remaining(deadline)?.min(RETRY_INTERVAL));
    Ok(())
}

fn send_handshake(stream: &mut UnixStream, mut frame: &[u8], deadline: Instant) -> io::Result<()> {
    while !frame.is_empty() {
        remaining(deadline)?;
        match stream.write(frame) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "shared MCP socket closed while sending the hello and ping",
                ));
            }
            Ok(written) => frame = &frame[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_socket(stream, libc::POLLOUT, deadline)?;
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("write shared hello and ping: {error}"),
                ));
            }
        }
    }
    Ok(())
}

fn confirm_hello(stream: &mut UnixStream, deadline: Instant) -> io::Result<()> {
    let mut response = Vec::new();
    let mut byte = [0; 1];
    // Read exactly one frame, leaving any later bytes for the relay. Poll
    // the descriptor against the deadline instead of installing socket timeouts.
    loop {
        remaining(deadline)?;
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "shared backend closed before answering the hello probe",
                ));
            }
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if response.len() == MAX_PROBE_RESPONSE => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "shared backend hello probe response exceeded 64 KiB",
                ));
            }
            Ok(_) => response.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait_socket(stream, libc::POLLIN, deadline)?;
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("read shared hello probe reply: {error}"),
                ));
            }
        }
    }
    let response: serde_json::Value = serde_json::from_slice(&response).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid JSON in shared backend hello probe response: {error}"),
        )
    })?;
    if response["jsonrpc"] == "2.0"
        && response["id"] == HELLO_PROBE_ID
        && response["result"].is_object()
        && response.get("error").is_none()
    {
        return Ok(());
    }
    if let Some(message) = response
        .pointer("/error/message")
        .and_then(serde_json::Value::as_str)
    {
        return Err(io::Error::other(format!(
            "shared backend rejected the hello or ping: {message:?}"
        )));
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "shared backend returned an unexpected hello probe response",
    ))
}

fn connect_bounded(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    // SAFETY: sockaddr_un is a plain C struct for which zeroes are valid.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    validate_socket_path(path)?;
    let bytes = path.as_os_str().as_bytes();
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (output, byte) in address.sun_path.iter_mut().zip(bytes) {
        *output = *byte as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    #[cfg(target_os = "linux")]
    let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(target_os = "macos")]
    let flags = libc::SOCK_STREAM;
    // SAFETY: The socket domain, type and protocol are valid requested constants.
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socket returned a fresh descriptor which this function takes ownership of.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    #[cfg(target_os = "macos")]
    // SAFETY: The stream owns an open descriptor and F_SETFD accepts the passed flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(true)?;
    // SAFETY: The address is initialized and length covers its populated prefix.
    if unsafe { libc::connect(fd, (&raw const address).cast(), length) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
        wait_socket(&stream, libc::POLLOUT, deadline)?;
        if let Some(error) = stream.take_error()? {
            return Err(error);
        }
        stream.peer_addr()?;
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn wait_socket(stream: &UnixStream, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    let mut descriptor = libc::pollfd {
        fd: stream.as_raw_fd(),
        events,
        revents: 0,
    };
    loop {
        let timeout = remaining(deadline)?.as_millis().max(1) as libc::c_int;
        // SAFETY: the borrowed stream owns the live fd, and poll receives one writable slot.
        let ready = unsafe { libc::poll(&mut descriptor, 1, timeout) };
        if ready > 0 {
            return Ok(());
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(io::Error::new(
                    error.kind(),
                    format!("wait for shared MCP socket readiness: {error}"),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SocketListener;
    use std::os::{fd::AsFd, unix::fs::symlink};

    #[test]
    fn explicit_socket_requires_a_private_directory() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let lease = open_start_lock(&home.path().join("lease")).unwrap();
        let socket = home.path().join("s.sock");
        for mode in [0o755, 0o770] {
            fs::set_permissions(home.path(), fs::Permissions::from_mode(mode)).unwrap();
            let error = connect_or_start_at(
                &socket,
                "fixture",
                "1.0.0",
                Path::new("/usr/bin/false"),
                &[],
                Duration::from_secs(1),
                lease.as_fd(),
                home.path(),
            )
            .map(drop)
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
            assert!(!home.path().join("s.log").exists());
        }
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let error = connect_or_start_at(
            Path::new("s.sock"),
            "fixture",
            "1.0.0",
            Path::new("/usr/bin/false"),
            &[],
            Duration::from_secs(1),
            lease.as_fd(),
            home.path(),
        )
        .map(drop)
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
    }

    #[test]
    fn owned_backend_stays_reserved_until_dropped_then_is_reaped() {
        // Answers the hello probe, then hangs or exits on its own (the idle-exit race).
        let script = r#"
import json, socket, sys, time
path = sys.argv[sys.argv.index("--listen") + 1]
server = socket.socket(socket.AF_UNIX)
server.bind(path)
server.listen()
connection, _ = server.accept()
lines = connection.makefile("rb")
lines.readline()
probe = json.loads(lines.readline())
connection.sendall((json.dumps({"jsonrpc": "2.0", "id": probe["id"], "result": {}}) + "\n").encode())
if sys.argv[-1] == "hang":
    time.sleep(60)
"#;
        for mode in ["hang", "exit"] {
            let home = tempfile::tempdir_in("/tmp").unwrap();
            fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let lease = open_start_lock(&home.path().join("lease")).unwrap();
            let launcher = home.path().join("backend");
            fs::write(
                &launcher,
                format!("#!/bin/sh\nexec python3 -c '{script}' \"$@\" {mode}\n"),
            )
            .unwrap();
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
            let (stream, owned) = connect_or_start_at(
                &home.path().join("s.sock"),
                "fixture",
                "1.0.0",
                &launcher,
                &[],
                Duration::from_secs(30),
                lease.as_fd(),
                home.path(),
            )
            .unwrap();
            let owned = owned.expect("this call started the backend");
            let pid = libc::pid_t::try_from(owned._child.0.as_ref().unwrap().id()).unwrap();
            drop(stream);
            if mode == "exit" {
                thread::sleep(Duration::from_millis(300));
            }
            // Unreaped, the PID cannot be reused even after the backend exits.
            // SAFETY: signal zero only checks existence.
            assert_eq!(
                unsafe { libc::kill(pid, 0) },
                0,
                "{mode}: PID released early"
            );
            drop(owned);
            // SAFETY: as above.
            assert_eq!(
                unsafe { libc::kill(pid, 0) },
                -1,
                "{mode}: backend {pid} survived"
            );
            assert_lifetime_lock_released(&home.path().join("s.sock"));
        }
    }

    #[test]
    fn startup_failure_kills_wrapper_descendants_and_preserves_private_log() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = prepare_socket_path(home.path(), "fixture", "1.0.0").unwrap();
        let launcher = home.path().join("backend");
        fs::write(
            &launcher,
            "#!/bin/sh\n/bin/sleep 30 &\nprintf 'wrapper failed\\n' >&2\nexit 42\n",
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let error = connect_or_launch(
            &path,
            &launcher,
            &[],
            Duration::from_secs(1),
            None,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap_err();
        let log_path = path.with_extension("log");
        assert!(error.to_string().contains("exit status: 42"));
        assert!(error.to_string().contains(&log_path.display().to_string()));
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "wrapper failed\n");
        assert_eq!(fs::metadata(&log_path).unwrap().mode() & 0o777, 0o600);

        assert_lifetime_lock_released(&path);
    }

    fn assert_lifetime_lock_released(path: &Path) {
        let contender = open_start_lock(&path.with_extension("start.lock")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match contender.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) => pause(deadline).unwrap(),
                Err(error) => panic!("retake lifetime lock: {error}"),
            }
        }
    }

    #[test]
    fn startup_deadline_kills_live_wrapper_and_descendants() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = prepare_socket_path(home.path(), "fixture", "1.0.0").unwrap();
        let launcher = home.path().join("backend");
        fs::write(
            &launcher,
            "#!/bin/sh\n/bin/sleep 30 &\nprintf '%s' \"$!\" > descendant\nwait\n",
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let error = connect_or_launch(
            &path,
            &launcher,
            &[],
            Duration::from_secs(1),
            None,
            Instant::now() + START_TIMEOUT,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        // The live wrapper launched a child that held an inherited descriptor.
        let descendant = fs::read_to_string(home.path().join("descendant")).unwrap();
        assert!(descendant.parse::<u32>().unwrap() > 0);
        assert_lifetime_lock_released(&path);
    }

    #[test]
    fn next_backend_start_truncates_the_private_append_log() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = prepare_socket_path(home.path(), "fixture", "1.0.0").unwrap();
        let launcher = home.path().join("backend");
        let lease = open_start_lock(&path.with_extension("start.lock")).unwrap();
        lease.try_lock().unwrap();
        let log = path.with_extension("log");
        let go = home.path().join("go");
        for message in ["first", "second"] {
            let _ = fs::remove_file(&go);
            fs::write(
                &launcher,
                format!(
                    "#!/bin/sh\ni=0\nwhile [ ! -e '{}' ]; do i=$((i+1)); [ $i -gt 500 ] && exit 1; sleep 0.01; done\nprintf '{message} stdout\n'\nprintf '{message} stderr\n' >&2\n",
                    go.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
            let mut backend =
                spawn_backend(&path, &launcher, &[], Duration::from_secs(1), &lease, None).unwrap();
            // A second, independently opened description writes after the
            // truncation. Without O_APPEND the backend would write at its own
            // offset 0 and overwrite this line.
            let mut other = OpenOptions::new().append(true).open(&log).unwrap();
            other.write_all(b"other writer\n").unwrap();
            drop(other);
            fs::write(&go, b"").unwrap();
            assert!(backend.wait().unwrap().success());
            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                format!("other writer\n{message} stdout\n{message} stderr\n")
            );
            assert_eq!(fs::metadata(&log).unwrap().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn failed_launcher_exec_names_the_launcher_not_the_log() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = prepare_socket_path(home.path(), "fixture", "1.0.0").unwrap();
        // The missing launcher fails at canonicalize, before the log is
        // opened; the other two reach the spawn errno path.
        let missing = home.path().join("missing-backend");
        let not_executable = home.path().join("plain-backend");
        fs::write(&not_executable, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&not_executable, fs::Permissions::from_mode(0o600)).unwrap();
        let broken = home.path().join("broken-backend");
        fs::write(&broken, "#!/nonexistent/interpreter\n").unwrap();
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o700)).unwrap();
        for launcher in [&missing, &not_executable, &broken] {
            let error = connect_or_launch(
                &path,
                launcher,
                &[],
                Duration::from_secs(1),
                None,
                Instant::now() + START_TIMEOUT,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(&launcher.display().to_string()), "{error}");
            assert!(!error.contains(".log"), "{error}");
        }
        // env runs, cannot find the interpreter and exits 127 after writing
        // the cause to the log: name the launcher and the log.
        let env_launcher = home.path().join("env-backend");
        fs::write(
            &env_launcher,
            "#!/usr/bin/env fixture-missing-interpreter\n",
        )
        .unwrap();
        fs::set_permissions(&env_launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let error = connect_or_launch(
            &path,
            &env_launcher,
            &[],
            Duration::from_secs(1),
            None,
            Instant::now() + START_TIMEOUT,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("127"), "{error}");
        assert!(
            error.contains(&env_launcher.display().to_string()),
            "{error}"
        );
        assert!(
            error.contains(&path.with_extension("log").display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn backend_log_refusal_names_the_file_and_its_repair() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = prepare_socket_path(home.path(), "fixture", "1.0.0").unwrap();
        let log = path.with_extension("log");
        let original = home.path().join("keep");
        fs::write(&original, b"untouched").unwrap();
        symlink(&original, &log).unwrap();
        let error = connect_or_launch(
            &path,
            Path::new("/bin/sh"),
            &[],
            Duration::from_secs(1),
            None,
            Instant::now() + START_TIMEOUT,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(&log.display().to_string()), "{error}");
        assert!(error.contains("chmod 600"), "{error}");
        assert!(!error.contains("inspect the backend log"), "{error}");
        assert_eq!(fs::read(original).unwrap(), b"untouched");
    }

    #[test]
    fn shared_backend_starts_in_its_own_process_group_and_session() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let launcher = home.path().join("backend");
        fs::write(&launcher, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let lock = open_start_lock(&home.path().join("fixture.start.lock")).unwrap();
        lock.try_lock().unwrap();
        let child = spawn_backend(
            &home.path().join("fixture.sock"),
            &launcher,
            &[],
            Duration::from_secs(1),
            &lock,
            None,
        )
        .unwrap();
        let pid = libc::pid_t::try_from(child.id()).unwrap();
        let _guard = StartingChild(Some(child));

        // SAFETY: These functions accept 0 (self) or the PID of the guarded child.
        let (shim_pgid, shim_sid, backend_pgid, backend_sid) = unsafe {
            (
                libc::getpgid(0),
                libc::getsid(0),
                libc::getpgid(pid),
                libc::getsid(pid),
            )
        };
        assert!(shim_pgid > 0 && shim_sid > 0);
        assert_eq!(backend_pgid, pid);
        assert_eq!(backend_sid, pid);
        assert_ne!(backend_pgid, shim_pgid);
        assert_ne!(backend_sid, shim_sid);
    }

    #[test]
    fn shared_backend_inherits_the_host_umask() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let launcher = home.path().join("backend");
        fs::write(&launcher, "#!/bin/sh\numask > observed-mask\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let lock = open_start_lock(&home.path().join("fixture.start.lock")).unwrap();
        lock.try_lock().unwrap();
        let expected = Command::new("/bin/sh")
            .args(["-c", "umask"])
            .output()
            .unwrap();
        assert!(expected.status.success());
        let mut child = spawn_backend(
            &home.path().join("fixture.sock"),
            &launcher,
            &[],
            Duration::from_secs(1),
            &lock,
            None,
        )
        .unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(
            fs::read(home.path().join("observed-mask")).unwrap(),
            expected.stdout
        );
    }

    #[test]
    fn full_backlog_does_not_remove_socket_while_backend_holds_lock() {
        use std::os::unix::net::UnixListener;

        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = prepare_socket_path(home.path(), "fixture", "1.0.0").unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        // SAFETY: listener keeps the descriptor open, and 1 is a valid backlog.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
        let lock = open_start_lock(&path.with_extension("start.lock")).unwrap();
        lock.try_lock().unwrap();
        let launcher = home.path().join("backend");
        fs::write(&launcher, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let backend = StartingChild(Some(
            spawn_backend(&path, &launcher, &[], Duration::from_secs(1), &lock, None).unwrap(),
        ));
        drop(lock);
        let contender = open_start_lock(&path.with_extension("start.lock")).unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(TryLockError::WouldBlock)
        ));

        let mut queued = Vec::new();
        let mut full = false;
        for _ in 0..8 {
            match connect_bounded(&path, Instant::now() + Duration::from_millis(100)) {
                Ok(connection) => queued.push(connection),
                Err(error) => {
                    #[cfg(target_os = "macos")]
                    assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
                    #[cfg(target_os = "linux")]
                    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                    full = true;
                    break;
                }
            }
        }
        assert!(
            full && !queued.is_empty(),
            "the listening backlog must be full"
        );
        let original = fs::symlink_metadata(&path).unwrap();
        let error = connect_or_launch(
            &path,
            &home.path().join("missing-backend"),
            &[],
            Duration::from_secs(1),
            None,
            Instant::now() + Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(same_socket(
            &fs::symlink_metadata(&path).unwrap(),
            &original
        ));
        drop(backend);
        contender.try_lock().unwrap();
    }

    #[test]
    fn removes_only_a_refused_socket_under_the_start_lock() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let listener = SocketListener::bind(home.path(), "fixture", "1.0.0").unwrap();
        let path = listener.path().to_owned();
        drop(listener);
        // A concurrent test can briefly hold the listener fd between fork and exec.
        let deadline = Instant::now() + Duration::from_secs(1);
        while !matches!(
            connect_existing(&path, deadline).unwrap(),
            Connection::Refused(_)
        ) {
            pause(deadline).unwrap();
        }
        let launch = || {
            connect_or_launch(
                &path,
                &home.path().join("missing-backend"),
                &[],
                Duration::from_secs(1),
                None,
                Instant::now() + Duration::from_secs(1),
            )
        };
        let error = launch().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!path.exists());

        let target = home.path().join("target");
        fs::write(&target, b"keep").unwrap();
        fs::write(&path, b"keep socket path").unwrap();
        assert_eq!(
            launch().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read(&path).unwrap(), b"keep socket path");

        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert_eq!(
            launch().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read_link(&path).unwrap(), target);
    }

    #[test]
    fn reports_a_departed_backend_while_an_inherited_lock_is_held() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = prepare_socket_path(home.path(), "fixture", "1.0.0").unwrap();
        let lock = open_start_lock(&path.with_extension("start.lock")).unwrap();
        lock.try_lock().unwrap();
        let launcher = home.path().join("holder");
        fs::write(&launcher, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let holder = StartingChild(Some(
            spawn_backend(&path, &launcher, &[], Duration::from_secs(1), &lock, None).unwrap(),
        ));
        let mut exited = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = exited.id();
        assert!(exited.wait().unwrap().success());
        record_backend(&lock, pid).unwrap();
        drop(lock);

        let error = connect_or_launch(
            &path,
            &home.path().join("missing-backend"),
            &[],
            Duration::from_secs(1),
            None,
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(error.to_string().contains(&format!("PID {pid} exited")));
        assert!(error.to_string().contains("run lsof --"));
        assert!(!path.exists());
        drop(holder);
        open_start_lock(&path.with_extension("start.lock"))
            .unwrap()
            .try_lock()
            .unwrap();
    }

    #[test]
    fn start_lock_contention_uses_the_same_deadline() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = prepare_socket_path(home.path(), "fixture", "1.0.0").unwrap();
        let lock = open_start_lock(&path.with_extension("start.lock")).unwrap();
        lock.try_lock().unwrap();
        let error = connect_or_launch(
            &path,
            &home.path().join("missing-backend"),
            &[],
            Duration::from_secs(1),
            None,
            Instant::now() + Duration::from_millis(30),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(!path.exists());
    }
}
