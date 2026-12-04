use crate::peercred::{effective_uid, peer_uid};
use std::{
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Component, Path, PathBuf},
};

/// The result of accepting one peer. A rejected connection does not stop the listener.
#[derive(Debug)]
pub enum AcceptOutcome {
    Accepted(UnixStream),
    Rejected(io::Error),
}

/// Listener that authenticates each stream before handing it to a protocol reader.
pub struct SocketListener {
    listener: UnixListener,
    path: PathBuf,
    uid: u32,
}

impl SocketListener {
    /// Bind a new version socket in a private runtime directory.
    ///
    /// The suite home must already exist. An occupied socket path is refused.
    pub fn bind(suite_home: &Path, tool: &str, version: &str) -> io::Result<Self> {
        let path = prepare_socket_path(suite_home, tool, version)?;
        let uid = effective_uid();
        let listener = UnixListener::bind(&path).map_err(|error| {
            let next = match error.kind() {
                io::ErrorKind::AddrInUse
                    if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.file_type().is_socket()) =>
                {
                    "move the non-socket file aside and retry"
                }
                io::ErrorKind::AddrInUse => "check whether the existing listener is live; remove a stale socket only if it refuses connections",
                io::ErrorKind::InvalidInput => "shorten AGENT_SUITE_HOME or the socket path",
                _ => "check directory permissions and the socket path, then retry",
            };
            path_error(error, "bind socket", &path, next)
        })?;
        // Binding happens inside a private directory, so another UID cannot
        // access the socket before its final permissions are applied.
        if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
            drop(listener);
            let _ = fs::remove_file(&path);
            return Err(path_error(
                error,
                "set socket mode 0600 on",
                &path,
                "check ownership and permissions in the runtime directory, then retry",
            ));
        }
        Ok(Self {
            listener,
            path,
            uid,
        })
    }

    /// Return the socket path. Cleanup is the caller's responsibility.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return one authenticated stream or a per-connection rejection.
    ///
    /// An I/O error means the listener failed to accept a connection.
    pub fn accept(&self) -> io::Result<AcceptOutcome> {
        self.accept_with(peer_uid)
    }

    fn accept_with(
        &self,
        credentials: impl FnOnce(&UnixStream) -> io::Result<u32>,
    ) -> io::Result<AcceptOutcome> {
        let (stream, _) = self.listener.accept().map_err(|error| {
            path_error(
                error,
                "accept on socket",
                &self.path,
                "check the listener and retry accepting",
            )
        })?;
        let uid = match credentials(&stream) {
            Ok(uid) => uid,
            Err(error) => {
                return Ok(AcceptOutcome::Rejected(path_error(
                    error,
                    "reject socket peer on",
                    &self.path,
                    "check peer credential support and continue accepting connections",
                )));
            }
        };
        if uid != self.uid {
            return Ok(AcceptOutcome::Rejected(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "reject socket peer on {}: peer UID {uid} differs from listener UID {}; connect as the suite owner and continue accepting connections",
                    self.path.display(),
                    self.uid
                ),
            )));
        }
        Ok(AcceptOutcome::Accepted(stream))
    }
}

/// Check or create the private runtime directories and return the version socket path.
pub fn prepare_socket_path(suite_home: &Path, tool: &str, version: &str) -> io::Result<PathBuf> {
    for (field, value) in [("tool", tool), ("version", version)] {
        if !matches!(Path::new(value).components().next(), Some(Component::Normal(part)) if part == value)
            || value.as_bytes().contains(&0)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "invalid socket {field} {value:?}: expected one path component; check the tool ID and version in the catalog or the tool manifest"
                ),
            ));
        }
    }
    let path = suite_home
        .join("run")
        .join("mcp")
        .join(tool)
        .join(format!("{version}.sock"));
    validate_socket_path(&path)?;
    let uid = effective_uid();
    let metadata = fs::metadata(suite_home).map_err(|error| {
        path_error(
            error,
            "inspect suite home",
            suite_home,
            "set AGENT_SUITE_HOME to an existing directory owned by the suite user",
        )
    })?;
    let problem = if !metadata.is_dir() {
        Some((
            "is not a directory",
            "set AGENT_SUITE_HOME to an existing suite directory",
        ))
    } else if metadata.uid() != uid {
        Some((
            "is owned by another UID",
            "run as the suite owner or set AGENT_SUITE_HOME to a directory you own",
        ))
    } else if metadata.mode() & 0o022 != 0 {
        Some((
            "is group or world writable",
            "remove group and world write access with chmod go-w on this directory",
        ))
    } else {
        None
    };
    if let Some((cause, next)) = problem {
        return Err(permission_error(suite_home, cause, next));
    }
    let mut directory = suite_home.to_path_buf();
    for segment in ["run", "mcp", tool] {
        directory.push(segment);
        ensure_private_directory(&directory, uid)?;
    }

    Ok(path)
}

pub(crate) fn validate_socket_path(path: &Path) -> io::Result<()> {
    // SAFETY: sockaddr_un is a plain C struct for which zero is valid.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Unix socket path {} is too long or contains NUL; shorten AGENT_SUITE_HOME",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn ensure_private_directory(path: &Path, uid: u32) -> io::Result<()> {
    let inspect_parent = "check ownership and write access on the parent directory, then retry";
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| path_error(error, "set mode 0700 on", path, inspect_parent))?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(path_error(
                error,
                "create runtime directory",
                path,
                inspect_parent,
            ));
        }
    }
    check_private_directory(path, uid)
}

/// Refuse a runtime directory that is a symlink, not a directory, owned by
/// another UID or not mode 0700.
pub(crate) fn check_private_directory(path: &Path, uid: u32) -> io::Result<()> {
    let inspect_parent = "check ownership and write access on the parent directory, then retry";
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| path_error(error, "inspect runtime directory", path, inspect_parent))?;
    let problem = if metadata.file_type().is_symlink() {
        Some((
            "is a symlink",
            "replace the symlink with an owned directory of mode 0700 and retry",
        ))
    } else if !metadata.is_dir() {
        Some((
            "is not a directory",
            "move the conflicting entry aside and retry",
        ))
    } else if metadata.uid() != uid {
        Some((
            "is owned by another UID",
            "move this directory aside or chown it to the suite user and retry; you can also set AGENT_SUITE_HOME to a directory you own",
        ))
    } else if metadata.mode() & 0o777 != 0o700 {
        Some((
            "has permissions other than 0700",
            "set this directory's permissions with chmod 700 and retry",
        ))
    } else {
        None
    };
    if let Some((cause, next)) = problem {
        return Err(permission_error(path, cause, next));
    }
    Ok(())
}

pub(crate) fn path_error(error: io::Error, operation: &str, path: &Path, next: &str) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{operation} {}: {error}; {next}", path.display()),
    )
}

fn permission_error(path: &Path, cause: &str, next: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} {cause}; {next}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        time::Duration,
    };

    fn suite_home() -> tempfile::TempDir {
        // macOS limits Unix socket path length, including the temporary root.
        tempfile::tempdir_in("/tmp").unwrap()
    }

    #[test]
    fn bind_errors_keep_the_kind_and_explain_the_remedy() {
        let home = suite_home();
        let invalid = SocketListener::bind(home.path(), "fixture", "1.0/beta")
            .err()
            .unwrap();
        assert_eq!(invalid.kind(), io::ErrorKind::InvalidInput);
        assert!(
            invalid
                .to_string()
                .contains(r#"invalid socket version "1.0/beta""#)
        );
        assert!(
            invalid
                .to_string()
                .contains("check the tool ID and version")
        );
        let missing = home.path().join("missing");
        let error = SocketListener::bind(&missing, "fixture", "1.0.0")
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains(&missing.display().to_string()));
        assert!(error.to_string().contains("set AGENT_SUITE_HOME"));

        let version = "a".repeat(140);
        let socket = home.path().join(format!("run/mcp/fixture/{version}.sock"));
        let error = SocketListener::bind(home.path(), "fixture", &version)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains(&socket.display().to_string()));
        assert!(error.to_string().contains("shorten AGENT_SUITE_HOME"));
        assert!(!home.path().join("run").exists());
        let long_home = home.path().join("d".repeat(140));
        fs::create_dir(&long_home).unwrap();
        let error = prepare_socket_path(&long_home, "fixture", "1.0.0").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("shorten AGENT_SUITE_HOME"));
        assert!(!long_home.join("run").exists());
    }

    #[test]
    fn bind_creates_private_directories_and_socket_and_refuses_occupied_path() {
        let home = suite_home();
        let listener = SocketListener::bind(home.path(), "fixture", "1.0.0").unwrap();
        for path in ["run", "run/mcp", "run/mcp/fixture"] {
            let metadata = fs::symlink_metadata(home.path().join(path)).unwrap();
            assert!(metadata.is_dir());
            assert_eq!(metadata.mode() & 0o777, 0o700);
        }
        let metadata = fs::symlink_metadata(listener.path()).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);

        let error = SocketListener::bind(home.path(), "fixture", "1.0.0")
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(
            error
                .to_string()
                .contains(&listener.path().display().to_string())
        );
        assert!(error.to_string().contains("only if it refuses connections"));
        let mut client = UnixStream::connect(listener.path()).unwrap();
        client.write_all(b"first frame").unwrap();
        let AcceptOutcome::Accepted(mut stream) = listener.accept().unwrap() else {
            panic!("same-user peer was rejected");
        };
        let mut frame = [0; 11];
        stream.read_exact(&mut frame).unwrap();
        assert_eq!(&frame, b"first frame");

        let occupied = home.path().join("run/mcp/fixture/2.0.0.sock");
        fs::write(&occupied, b"existing file").unwrap();
        let error = SocketListener::bind(home.path(), "fixture", "2.0.0")
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(error.to_string().contains("move the non-socket file aside"));
        assert_eq!(fs::read(occupied).unwrap(), b"existing file");
    }

    #[test]
    fn refuses_group_or_world_access_and_symlinked_directory() {
        let home = suite_home();
        let directory = home.path().join("run/mcp/fixture");
        fs::create_dir_all(&directory).unwrap();
        for path in ["run", "run/mcp"] {
            fs::set_permissions(home.path().join(path), fs::Permissions::from_mode(0o700)).unwrap();
        }
        for mode in [0o750, 0o770, 0o701] {
            fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
            let refused = SocketListener::bind(home.path(), "fixture", "1.0.0");
            assert_eq!(
                refused.err().unwrap().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(fs::metadata(&directory).unwrap().mode() & 0o777, mode);
            assert!(!directory.join("1.0.0.sock").exists());
        }
        fs::remove_dir(&directory).unwrap();
        std::os::unix::fs::symlink(home.path(), directory).unwrap();
        let refused = SocketListener::bind(home.path(), "fixture", "1.0.0");
        assert_eq!(
            refused.err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn rejects_foreign_uid_and_credential_failure_before_first_frame() {
        let home = suite_home();
        let listener = SocketListener::bind(home.path(), "fixture", "1.0.0").unwrap();
        std::thread::scope(|scope| {
            for uid in [
                Ok(effective_uid().wrapping_add(1)),
                Err(io::Error::other("credential query failed")),
            ] {
                let mut client = UnixStream::connect(listener.path()).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let accepted = scope.spawn(|| listener.accept_with(|_| uid));
                // No frame is sent. Closure before this read is the evidence.
                assert_eq!(client.read(&mut [0]).unwrap(), 0);
                let AcceptOutcome::Rejected(error) = accepted.join().unwrap().unwrap() else {
                    panic!("unverified peer was accepted");
                };
                assert!(error.to_string().starts_with("reject socket peer on "));
            }
        });
    }
}
