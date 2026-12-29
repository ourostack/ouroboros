//! Which login is at the other end of a Unix socket.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

/// The login that connected `stream`, as the system recorded it then. The other end can't choose it.
#[cfg(target_vendor = "apple")]
pub fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let (mut uid, mut gid) = (u32::MAX, u32::MAX);
    // SAFETY: `stream` keeps its descriptor open, and both pointers are to live integers of the
    // types `getpeereid` writes.
    #[allow(unsafe_code)]
    let done = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) };
    match done {
        0 => Ok(uid),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The login that connected `stream`, as the system recorded it then. The other end can't choose it.
#[cfg(target_os = "linux")]
pub fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let whole = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let mut size = whole;
    // SAFETY: `stream` keeps its descriptor open, `peer` is a live `ucred`, and `size` says how
    // much of it `getsockopt` may write.
    #[allow(unsafe_code)]
    let done = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &raw mut size,
        )
    };
    match done {
        0 if size == whole => Ok(peer.uid),
        0 => Err(std::io::ErrorKind::InvalidData.into()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Nothing here can prove who connected.
#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
pub fn peer_uid(_: &UnixStream) -> std::io::Result<u32> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn the_system_says_who_connected() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("sock");
        let listener = std::os::unix::net::UnixListener::bind(&at).unwrap();
        let _ours = UnixStream::connect(&at).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        let me = dir.path().metadata().unwrap().uid();
        assert_eq!(peer_uid(&accepted).unwrap(), me);
    }
}
