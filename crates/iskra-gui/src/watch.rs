//! Lightweight Linux `inotify` config-file watcher integrated directly into `calloop`.
//!
//! Watches the config file's parent directory for `IN_CLOSE_WRITE | IN_MOVED_TO | IN_CREATE`
//! so atomic editor saves (`vim`/`nvim` write-temp-and-rename) trigger hot reload reliably.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub struct ConfigWatcher {
    fd: RawFd,
    target_name: Vec<u8>,
}

impl ConfigWatcher {
    /// Start watching `config_path`'s parent directory if it currently exists.
    pub fn new(config_path: &Path) -> io::Result<Option<Self>> {
        let Some(parent) = config_path.parent() else {
            return Ok(None);
        };
        let Some(file_name) = config_path.file_name() else {
            return Ok(None);
        };
        if !parent.is_dir() {
            return Ok(None);
        }

        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let c_dir = CString::new(parent.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in config path"))?;
        let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_ATTRIB;
        let wd = unsafe { libc::inotify_add_watch(fd, c_dir.as_ptr(), mask) };
        if wd < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(fd);
            }
            return Err(err);
        }

        Ok(Some(Self {
            fd,
            target_name: file_name.as_bytes().to_vec(),
        }))
    }

    /// Drain all queued `inotify` events and return `true` if any touched our target filename.
    pub fn drain_matches(&self) -> bool {
        let mut matched = false;
        let mut buf = [0u8; 4096];
        let header_size = std::mem::size_of::<libc::inotify_event>();

        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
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
                if name_len > 0 {
                    let name_slice = &buf[name_start..next_offset];
                    if let Ok(cstr) = CStr::from_bytes_until_nul(name_slice)
                        && OsStr::from_bytes(cstr.to_bytes()).as_bytes()
                            == self.target_name.as_slice()
                    {
                        matched = true;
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
        self.fd
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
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
