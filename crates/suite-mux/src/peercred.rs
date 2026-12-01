use std::{io, mem::size_of, os::fd::AsRawFd, os::unix::net::UnixStream};

#[cfg(target_os = "linux")]
type PeerCredentials = libc::ucred;
#[cfg(target_os = "macos")]
type PeerCredentials = libc::xucred;

pub(crate) fn effective_uid() -> u32 {
    // SAFETY: geteuid has no arguments or preconditions.
    unsafe { libc::geteuid() }
}

pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    #[cfg(target_os = "linux")]
    let (level, option) = (libc::SOL_SOCKET, libc::SO_PEERCRED);
    #[cfg(target_os = "macos")]
    let (level, option) = (libc::SOL_LOCAL, libc::LOCAL_PEERCRED);

    let mut credentials = std::mem::MaybeUninit::<PeerCredentials>::uninit();
    let expected = size_of::<PeerCredentials>() as libc::socklen_t;
    let mut length = expected;
    // SAFETY: the borrowed stream keeps the fd open. The buffer is writable
    // for length bytes, and length is a writable socklen_t.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            level,
            option,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    if length != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel returned an unexpected peer credential size",
        ));
    }
    // SAFETY: a successful credential query returned a complete platform struct.
    let credentials = unsafe { credentials.assume_init() };
    #[cfg(target_os = "linux")]
    {
        Ok(credentials.uid)
    }
    #[cfg(target_os = "macos")]
    {
        if credentials.cr_version != libc::XUCRED_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "kernel returned an unknown peer credential version",
            ));
        }
        Ok(credentials.cr_uid)
    }
}
