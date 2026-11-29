use crate::{
    Result,
    catalog::valid_name,
    store::{LockedStore, Store, open_lock},
};
use semver::Version;
use serde::Serialize;
use std::{
    fs::{self, File, TryLockError},
    io,
    os::fd::AsRawFd,
    path::Path,
};

#[derive(Clone, Debug, PartialEq, Eq, Ord, PartialOrd, Serialize)]
pub struct LiveProcess {
    pub id: String,
    pub version: Version,
    pub pid: u32,
}

pub fn lease(store: &LockedStore<'_>, id: &str, version: &Version) -> Result<File> {
    let directory = store
        .store()
        .home()
        .join("leases")
        .join(id)
        .join(version.to_string());
    fs::create_dir_all(&directory)?;
    let file = open_lock(&directory.join(std::process::id().to_string()))?;
    file.lock()?;

    // The lock must survive exec. The replacement process now owns this descriptor.
    let fd = file.as_raw_fd();
    // SAFETY: fd is held by file throughout both fcntl calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: flags came from F_GETFD for this live descriptor.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(file)
}

pub fn leases(store: &Store) -> Result<Vec<LiveProcess>> {
    let directory = store.home().join("leases");
    let mut processes = Vec::new();
    for tool in optional_directory(&directory)? {
        let id = tool
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 lease tool")?;
        if !valid_name(&id) || !tool.file_type()?.is_dir() {
            return Err(format!("invalid lease tool at {}", tool.path().display()).into());
        }
        for version in fs::read_dir(tool.path())? {
            let version = version?;
            let name = version
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 lease version")?;
            let number = Version::parse(&name)?;
            if !version.file_type()?.is_dir() {
                return Err(
                    format!("invalid lease version at {}", version.path().display()).into(),
                );
            }
            for entry in fs::read_dir(version.path())? {
                let entry = entry?;
                let path = entry.path();
                let pid = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| "non-UTF-8 lease PID")?
                    .parse::<u32>()?;
                if !entry.file_type()?.is_file() {
                    return Err(format!("invalid lease file at {}", path.display()).into());
                }
                let lease = File::open(&path)
                    .map_err(|err| format!("read lease {}: {err}", path.display()))?;
                match lease.try_lock_shared() {
                    Ok(()) => {}
                    Err(TryLockError::WouldBlock) => processes.push(LiveProcess {
                        id: id.clone(),
                        version: number.clone(),
                        pid,
                    }),
                    Err(TryLockError::Error(error)) => {
                        return Err(format!("inspect lease {}: {error}", path.display()).into());
                    }
                }
            }
        }
    }
    processes.sort_unstable();
    Ok(processes)
}

pub(crate) fn optional_directory(path: &Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(path) {
        Ok(entries) => entries.collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}
