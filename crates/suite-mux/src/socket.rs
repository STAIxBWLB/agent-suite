use crate::peercred::{effective_uid, peer_uid};
use std::{
    fs, io,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Component, Path, PathBuf},
};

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
        for value in [tool, version] {
            if !matches!(Path::new(value).components().next(), Some(Component::Normal(part)) if part == value)
                || value.as_bytes().contains(&0)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tool and version must be single path components",
                ));
            }
        }
        let uid = effective_uid();
        let metadata = fs::metadata(suite_home)?;
        if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} must be an owner-controlled suite directory",
                    suite_home.display()
                ),
            ));
        }
        let mut directory = suite_home.to_path_buf();
        for segment in ["run", "mcp", tool] {
            directory.push(segment);
            ensure_private_directory(&directory, uid)?;
        }

        let path = directory.join(format!("{version}.sock"));
        let listener = UnixListener::bind(&path)?;
        // Binding happens inside a private directory, so another UID cannot
        // access the socket before its final permissions are applied.
        if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
            drop(listener);
            let _ = fs::remove_file(&path);
            return Err(error);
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

    /// Return a same-UID stream, or close an unauthenticated peer.
    pub fn accept(&self) -> io::Result<UnixStream> {
        self.accept_with(peer_uid)
    }

    fn accept_with(
        &self,
        credentials: impl FnOnce(&UnixStream) -> io::Result<u32>,
    ) -> io::Result<UnixStream> {
        let (stream, _) = self.listener.accept()?;
        if credentials(&stream)? != self.uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unix socket peer UID does not match the listener UID",
            ));
        }
        Ok(stream)
    }
}

fn ensure_private_directory(path: &Path, uid: u32) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => fs::set_permissions(path, fs::Permissions::from_mode(0o700))?,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be an owned directory with mode 0700",
                path.display()
            ),
        ));
    }
    Ok(())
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

        let other = SocketListener::bind(home.path(), "fixture", "1.0.0");
        assert_eq!(other.err().unwrap().kind(), io::ErrorKind::AddrInUse);
        let mut client = UnixStream::connect(listener.path()).unwrap();
        client.write_all(b"first frame").unwrap();
        let mut stream = listener.accept().unwrap();
        let mut frame = [0; 11];
        stream.read_exact(&mut frame).unwrap();
        assert_eq!(&frame, b"first frame");

        let occupied = home.path().join("run/mcp/fixture/2.0.0.sock");
        fs::write(&occupied, b"existing file").unwrap();
        assert!(SocketListener::bind(home.path(), "fixture", "2.0.0").is_err());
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
                assert!(accepted.join().unwrap().is_err());
            }
        });
    }
}
