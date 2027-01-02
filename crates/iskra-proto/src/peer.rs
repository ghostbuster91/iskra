//! Who is on the other end of a socket, and whose directory it is in. Without `XDG_RUNTIME_DIR` both
//! live under a name in `/tmp` that any local user can take first.

use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;

/// Connect to a socket that a process of this user listens on. Anyone else there would be handed
/// everything that is typed, so that is a `PermissionDenied` error.
pub fn connect_own(socket: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket)?;
    check_uid(iskra_os::peer_cred(&stream)?.uid)?;
    Ok(stream)
}

/// Refuse the client on `stream` unless it is a process of this user.
pub fn check_client(stream: &UnixStream) -> io::Result<()> {
    check_uid(iskra_os::peer_cred(stream)?.uid)
}

fn check_uid(uid: u32) -> io::Result<()> {
    let euid = iskra_os::current_uid();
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
            let euid = iskra_os::current_uid();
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
            if refused == Path::new("/etc") && iskra_os::current_uid() == 0 {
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
