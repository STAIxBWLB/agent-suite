use crate::{Result, receipt::Image, refuse};
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};
use tempfile::Builder;

fn same_node(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev() && first.ino() == second.ino()
}

pub(crate) fn check_path(path: &Path, directory: bool) -> Result<Option<Metadata>> {
    let clean: PathBuf = path.components().collect();
    if !path.is_absolute()
        || clean.as_os_str() != path.as_os_str()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(refuse(
            "unsafe-path",
            path,
            "supply an absolute physical path without parent segments",
        ));
    }
    let mut current = PathBuf::new();
    let mut parts = path.components().peekable();
    let mut last = None;
    while let Some(part) = parts.next() {
        current.push(part);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(refuse(
                    "io-error",
                    path,
                    format!("inspect {}: {error}", current.display()),
                ));
            }
        };
        let needs_directory = directory || parts.peek().is_some();
        if metadata.is_symlink()
            || if needs_directory {
                !metadata.is_dir()
            } else {
                !metadata.is_file() || metadata.nlink() != 1
            }
        {
            return Err(refuse(
                "unsafe-path",
                path,
                format!(
                    "unsafe component {}; use a plain file and directories without links",
                    current.display()
                ),
            ));
        }
        if current.canonicalize()? != current {
            return Err(refuse(
                "unsafe-path",
                path,
                "use the exact physical path spelling",
            ));
        }
        last = Some(metadata);
    }
    Ok(last)
}

pub(crate) fn ensure_directory(path: &Path) -> Result<()> {
    check_path(path, true)?;
    DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    check_path(path, true)?;
    Ok(())
}

pub(crate) fn read_image(path: &Path, limit: usize) -> Result<Image> {
    let Some(named) = check_path(path, false)? else {
        return Ok(Image::absent());
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let first = file.metadata()?;
    if !same_node(&first, &named) || !first.is_file() || first.nlink() != 1 {
        return Err(refuse("file-changed", path, "path changed while opening"));
    }
    let size = usize::try_from(first.len()).unwrap_or(usize::MAX);
    if size > limit {
        return Err(refuse("size-limit", path, format!("exceeds {limit} bytes")));
    }
    let mut bytes = Vec::with_capacity(size);
    (&file).take(size as u64 + 1).read_to_end(&mut bytes)?;
    let end = file.metadata()?;
    if bytes.len() != size
        || first.len() != end.len()
        || first.modified()? != end.modified()?
        || (first.ctime(), first.ctime_nsec()) != (end.ctime(), end.ctime_nsec())
        || !check_path(path, false)?.is_some_and(|current| same_node(&current, &end))
    {
        return Err(refuse(
            "file-changed",
            path,
            "configuration changed while reading",
        ));
    }
    Ok(Image::new(bytes, first.mode() & 0o7777))
}

pub(crate) fn publish(path: &Path, limit: usize, expected: &Image, next: &Image) -> Result<()> {
    let verify = || {
        if read_image(path, limit)? != *expected {
            return Err(refuse(
                "file-changed",
                path,
                "configuration changed before publication",
            ));
        }
        Ok(())
    };
    verify()?;
    if expected == next {
        return Ok(());
    }
    let Some(data) = next.decode()? else {
        fs::remove_file(path)?;
        return Ok(());
    };
    if data.len() > limit {
        return Err(refuse(
            "size-limit",
            path,
            format!("output exceeds {limit} bytes"),
        ));
    }
    let parent = path.parent().ok_or("configuration path has no parent")?;
    ensure_directory(parent)?;
    let before = fs::symlink_metadata(parent)?;
    let mut temporary = Builder::new().prefix(".agent-hosts-").tempfile_in(parent)?;
    temporary.write_all(&data)?;
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(next.mode))?;
    temporary.as_file().sync_all()?;
    verify()?;
    if !check_path(temporary.path(), false)?.is_some_and(|named| {
        temporary
            .as_file()
            .metadata()
            .is_ok_and(|opened| same_node(&named, &opened))
    }) || !check_path(parent, true)?.is_some_and(|after| same_node(&before, &after))
    {
        return Err(refuse(
            "file-changed",
            path,
            "directory or temporary file changed before publication",
        ));
    }
    temporary.persist(path)?;
    Ok(())
}

fn lock_name(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".agent-hosts.lock");
    name.into()
}

fn lock_held(name: &Path) -> Box<dyn std::error::Error + Send + Sync> {
    refuse(
        "lock-held",
        name,
        "wait for the writer; remove a stale lock only after confirming the writer stopped",
    )
}

/// Refuse in a preview the lock that would stop the write, without taking it.
pub(crate) fn check_config_lock(path: &Path) -> Result<()> {
    let name = lock_name(path);
    match fs::symlink_metadata(&name) {
        Ok(_) => Err(lock_held(&name)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn with_config_lock<T>(path: &Path, work: impl FnOnce() -> Result<T>) -> Result<T> {
    check_path(path, false)?;
    ensure_directory(path.parent().ok_or("configuration path has no parent")?)?;
    let lock_name = lock_name(path);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_name)
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                lock_held(&lock_name)
            } else {
                error.into()
            }
        })?;
    let lock = ConfigLock {
        path: lock_name,
        file,
    };
    let result = work();
    drop(lock);
    result
}

struct ConfigLock {
    path: PathBuf,
    file: File,
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        // Remove only our own live sentinel, never a lock left by another writer.
        if let Ok(Some(named)) = check_path(&self.path, false)
            && self
                .file
                .metadata()
                .is_ok_and(|opened| same_node(&named, &opened))
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}
