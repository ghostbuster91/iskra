//! Who is on the other end of a socket, and whose directory it is in. Without `XDG_RUNTIME_DIR` both
//! live under a name in `/tmp` that any local user can take first.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;

/// Connect to a socket that a process of this user listens on. Anyone else there would be handed
/// everything that is typed, so that is a `PermissionDenied` error.
pub fn connect_own(socket: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket)?;
    check_uid(credentials(&stream)?.uid)?;
    Ok(stream)
}

/// Refuse the client on `stream` unless it is a process of this user.
pub fn check_client(stream: &UnixStream) -> io::Result<()> {
    check_uid(credentials(stream)?.uid)
}

/// The process on the other end of `stream`, from `SO_PEERCRED`.
pub fn credentials(stream: &UnixStream) -> io::Result<libc::ucred> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes and `len` holds `cred`'s size, as
    // `getsockopt(SO_PEERCRED)` requires; the fd is open for the life of `stream`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred)
}

fn check_uid(uid: u32) -> io::Result<()> {
    // SAFETY: `geteuid` has no preconditions and never fails.
    let euid = unsafe { libc::geteuid() };
    if uid == euid {
        return Ok(());
    }
    Err(denied(format!(
        "the other end of the socket belongs to uid {uid}, not {euid}"
    )))
}

fn denied(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

/// Create `dir`, for this user only, or check that the one there is a real directory of this
/// user's.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() || dir == Path::new("/tmp") {
        return Ok(());
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if !meta.file_type().is_dir() {
                return Err(denied(format!("{} is not a real directory", dir.display())));
            }
            // SAFETY: `geteuid` has no preconditions and never fails.
            let euid = unsafe { libc::geteuid() };
            if meta.uid() != euid {
                return Err(denied(format!(
                    "{} is owned by uid {}, not {euid}",
                    dir.display(),
                    meta.uid()
                )));
            }
            // Tighten permissions if inside `/tmp` (fallback socket directory).
            if dir.starts_with("/tmp") && (meta.mode() & 0o077) != 0 {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_directory_of_this_user_holds_sockets() {
        let base = std::env::temp_dir().join(format!("iskra-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("a/b");
        private_dir(&dir).unwrap();
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        private_dir(&dir).unwrap();

        let link = base.join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        for refused in [link.as_path(), Path::new("/etc")] {
            // Root owns `/etc`, and may be running this test.
            if refused == Path::new("/etc") && unsafe { libc::geteuid() } == 0 {
                continue;
            }
            let err = private_dir(refused).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{err}");
        }

        let socket = dir.join("s");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        connect_own(&socket).unwrap();
        assert!(check_uid(u32::MAX - 1).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
