//! Lightweight Linux `inotify` config-file watcher integrated directly into `calloop`.
//!
//! Watches the config file's parent directory for `IN_CLOSE_WRITE | IN_MOVED_TO | IN_CREATE`
//! so atomic editor saves (`vim`/`nvim` write-temp-and-rename) trigger hot reload reliably.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub struct ConfigWatcher {
    fd: OwnedFd,
    watches: Vec<(libc::c_int, Vec<u8>)>,
}

impl ConfigWatcher {
    /// Start watching `config_path`'s parent directory (and, if `config_path` is a symlink into
    /// another directory, its canonical target's parent too) if it currently exists.
    pub fn new(config_path: &Path) -> io::Result<Option<Self>> {
        let Some(file_name) = config_path.file_name() else {
            return Ok(None);
        };
        let parent = match config_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if !parent.is_dir() {
            return Ok(None);
        }

        let raw_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_ATTRIB;

        let add_watch = |dir: &Path| -> io::Result<libc::c_int> {
            let c_dir = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in config path")
            })?;
            let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c_dir.as_ptr(), mask) };
            if wd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(wd)
            }
        };

        let mut watches = Vec::with_capacity(2);
        let wd = add_watch(parent)?;
        watches.push((wd, file_name.as_bytes().to_vec()));

        // Follow symlinks (e.g. Nix/dotfiles) so editing the target file also triggers hot reload.
        if let Ok(canon) = std::fs::canonicalize(config_path)
            && let (Some(canon_parent), Some(canon_name)) = (canon.parent(), canon.file_name())
            && canon_parent.is_dir()
        {
            let parent_canon = std::fs::canonicalize(parent).ok();
            if parent_canon.as_deref() != Some(canon_parent) {
                if let Ok(target_wd) = add_watch(canon_parent) {
                    watches.push((target_wd, canon_name.as_bytes().to_vec()));
                }
            } else if canon_name.as_bytes() != file_name.as_bytes() {
                watches.push((wd, canon_name.as_bytes().to_vec()));
            }
        }

        Ok(Some(Self { fd, watches }))
    }

    /// Drain all queued `inotify` events and return `true` if any touched a watched filename
    /// (or if the kernel event queue overflowed).
    pub fn drain_matches(&self) -> bool {
        let mut matched = false;
        let mut buf = [0u8; 4096];
        let header_size = std::mem::size_of::<libc::inotify_event>();

        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let total = n as usize;
            let mut offset = 0usize;
            while offset + header_size <= total {
                let ev = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const libc::inotify_event)
                };
                let name_len = ev.len as usize;
                let name_start = offset + header_size;
                let next_offset = name_start.saturating_add(name_len);
                if next_offset > total {
                    break;
                }
                if (ev.mask & libc::IN_Q_OVERFLOW) != 0 {
                    matched = true;
                } else if name_len > 0 {
                    let name_slice = &buf[name_start..next_offset];
                    if let Ok(cstr) = CStr::from_bytes_until_nul(name_slice) {
                        let ev_name = OsStr::from_bytes(cstr.to_bytes()).as_bytes();
                        if self
                            .watches
                            .iter()
                            .any(|(wd, target)| *wd == ev.wd && ev_name == target.as_slice())
                        {
                            matched = true;
                        }
                    }
                }
                offset = next_offset;
            }
        }
        matched
    }
}

impl AsRawFd for ConfigWatcher {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_atomic_rename_and_direct_write() {
        let dir = std::env::temp_dir().join(format!(
            "iskra-watch-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let watcher = ConfigWatcher::new(&cfg_path).unwrap().unwrap();

        // Direct write
        std::fs::write(&cfg_path, "[font]\nsize = 13.0\n").unwrap();
        assert!(watcher.drain_matches());
        assert!(!watcher.drain_matches());

        // Atomic write + rename (nvim/vim style)
        let tmp = dir.join(".config.toml.tmp");
        std::fs::write(&tmp, "[font]\nsize = 14.0\n").unwrap();
        assert!(!watcher.drain_matches());
        std::fs::rename(&tmp, &cfg_path).unwrap();
        assert!(watcher.drain_matches());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
