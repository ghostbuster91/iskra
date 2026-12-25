//! Lightweight Linux `inotify` config-file watcher integrated directly into `calloop`.
//!
//! Watches each config file's parent directory for `IN_CLOSE_WRITE | IN_MOVED_TO`, so atomic editor
//! saves (`vim`/`nvim` write-temp-and-rename) trigger hot reload reliably. `IN_CREATE` counts only
//! for a directory or a link: a new file is still empty, and its `IN_CLOSE_WRITE` follows. A
//! `config.lua` brings the modules it requires, so the set of files can change on every reload
//! ([`ConfigWatcher::watch`]).

use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub struct ConfigWatcher {
    fd: OwnedFd,
    /// Watched directory and the file name in it, one entry per file.
    watches: Vec<(libc::c_int, PathBuf)>,
}

impl ConfigWatcher {
    /// Start watching `files` (see [`Self::watch`]). `None` when none of their directories
    /// exists.
    pub fn new(files: &[PathBuf]) -> io::Result<Option<Self>> {
        let raw_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut watcher = Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw_fd) },
            watches: Vec::new(),
        };
        watcher.watch(files)?;
        Ok((!watcher.watches.is_empty()).then_some(watcher))
    }

    /// Watch exactly `files` from now on: each one's parent directory (or, when a subdirectory
    /// does not exist yet, the nearest existing ancestor for that subdirectory's name), and if
    /// the file is a symlink into another directory (Nix/dotfiles), its target's directory too.
    ///
    /// A failure on one path does not skip the rest or leak watches; the first error is returned
    /// after updating the active watch set.
    pub fn watch(&mut self, files: &[PathBuf]) -> io::Result<()> {
        let mut watches = Vec::with_capacity(files.len() * 2);
        let mut first_err = None;
        for file in files {
            if let Err(err) = self.add_file(file, &mut watches)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        let kept: HashSet<libc::c_int> = watches.iter().map(|(wd, _)| *wd).collect();
        let dropped: HashSet<libc::c_int> = self
            .watches
            .iter()
            .map(|(wd, _)| *wd)
            .filter(|wd| !kept.contains(wd))
            .collect();
        for wd in dropped {
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
        }
        self.watches = watches;
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// The watches for one file. Watching a directory twice gives back the same descriptor.
    fn add_file(&self, file: &Path, watches: &mut Vec<(libc::c_int, PathBuf)>) -> io::Result<()> {
        let mut target = file;
        let (parent, watch_name, missing_ancestor) = loop {
            let Some(name) = target.file_name() else {
                return Ok(());
            };
            let parent = match target.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            if parent.is_dir() {
                let missing = target != file;
                if missing && parent == Path::new("/") {
                    return Ok(());
                }
                break (parent, name, missing);
            }
            // Stop if `parent` exists as a non-directory (e.g. `/dev/null/...`) or we cannot walk higher.
            if std::fs::symlink_metadata(parent).is_ok()
                || parent == target
                || parent == Path::new(".")
            {
                return Ok(());
            }
            target = parent;
        };
        let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_ATTRIB;
        let add_watch = |dir: &Path| -> io::Result<libc::c_int> {
            let c_dir = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in config path")
            })?;
            let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c_dir.as_ptr(), mask) };
            if wd < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(wd)
            }
        };
        let push_unique =
            |watches: &mut Vec<(libc::c_int, PathBuf)>, wd: libc::c_int, path: PathBuf| {
                if !watches.iter().any(|(existing_wd, existing)| {
                    *existing_wd == wd && existing.file_name() == path.file_name()
                }) {
                    watches.push((wd, path));
                }
            };

        let wd = add_watch(parent)?;
        push_unique(watches, wd, parent.join(watch_name));

        // Follow symlinks (e.g. Nix/dotfiles) so editing the target file also triggers hot reload.
        if !missing_ancestor
            && let Ok(canon) = std::fs::canonicalize(file)
            && let (Some(canon_parent), Some(canon_name)) = (canon.parent(), canon.file_name())
            && canon_parent.is_dir()
        {
            let parent_canon = std::fs::canonicalize(parent).ok();
            if parent_canon.as_deref() != Some(canon_parent) {
                if let Ok(target_wd) = add_watch(canon_parent) {
                    push_unique(watches, target_wd, canon.clone());
                }
            } else if canon_name.as_bytes() != watch_name.as_bytes() {
                push_unique(watches, wd, canon.clone());
            }
        }
        Ok(())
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
                        let ev_name = OsStr::from_bytes(cstr.to_bytes());
                        if self.watches.iter().any(|(wd, target)| {
                            *wd == ev.wd
                                && target.file_name() == Some(ev_name)
                                && (ev.mask & libc::IN_CREATE == 0
                                    || std::fs::symlink_metadata(target)
                                        .is_ok_and(|m| !m.is_file()))
                        }) {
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

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "iskra-watch-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_atomic_rename_and_direct_write() {
        let dir = temp_dir("rename");
        let cfg_path = dir.join("config.toml");
        let watcher = ConfigWatcher::new(std::slice::from_ref(&cfg_path))
            .unwrap()
            .unwrap();

        // Direct write
        std::fs::write(&cfg_path, "[font]\nsize = 13.0\n").unwrap();
        assert!(watcher.drain_matches());
        assert!(!watcher.drain_matches());

        // Moved away and written anew, as nvim saves by default: not before the file is whole.
        std::fs::rename(&cfg_path, dir.join("config.toml~")).unwrap();
        let mut file = std::fs::File::create(&cfg_path).unwrap();
        assert!(!watcher.drain_matches(), "the new file is empty");
        std::io::Write::write_all(&mut file, b"[font]\nsize = 15.0\n").unwrap();
        assert!(!watcher.drain_matches());
        drop(file);
        assert!(watcher.drain_matches());

        // A link to a file that is there already
        std::fs::remove_file(&cfg_path).unwrap();
        let _ = watcher.drain_matches();
        std::os::unix::fs::symlink(dir.join("config.toml~"), &cfg_path).unwrap();
        assert!(watcher.drain_matches());
        std::fs::remove_file(&cfg_path).unwrap();
        let _ = watcher.drain_matches();

        // Atomic write + rename (nvim/vim style)
        let tmp = dir.join(".config.toml.tmp");
        std::fs::write(&tmp, "[font]\nsize = 14.0\n").unwrap();
        assert!(!watcher.drain_matches());
        std::fs::rename(&tmp, &cfg_path).unwrap();
        assert!(watcher.drain_matches());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_watched_files_follow_what_the_config_requires() {
        let dir = temp_dir("modules");
        std::fs::create_dir_all(dir.join("lua")).unwrap();
        let config = dir.join("config.lua");
        let theme = dir.join("lua/theme.lua");
        let keys = dir.join("keys.lua");
        let mut watcher = ConfigWatcher::new(&[config.clone(), theme.clone()])
            .unwrap()
            .unwrap();

        std::fs::write(&theme, "return {}").unwrap();
        assert!(watcher.drain_matches(), "a module in a subdirectory");
        std::fs::write(&keys, "return {}").unwrap();
        assert!(!watcher.drain_matches(), "not required yet");

        // The config stops requiring the theme and requires the keys instead.
        watcher.watch(&[config.clone(), keys.clone()]).unwrap();
        std::fs::write(&theme, "return { name = 'nord' }").unwrap();
        assert!(!watcher.drain_matches(), "no longer required");
        std::fs::write(&keys, "return { leader = 'ctrl+a' }").unwrap();
        assert!(watcher.drain_matches());
        std::fs::write(&config, "return {}").unwrap();
        assert!(watcher.drain_matches());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creating_a_missing_module_subdirectory_triggers_reload() {
        let dir = temp_dir("missing-subdir");
        let config = dir.join("config.lua");
        let missing_module = dir.join("lua/flash.lua");
        let mut watcher = ConfigWatcher::new(&[config.clone(), missing_module.clone()])
            .unwrap()
            .unwrap();

        // Creating the `lua/` subdirectory itself triggers a match so reload can upgrade the watch.
        std::fs::create_dir_all(dir.join("lua")).unwrap();
        assert!(watcher.drain_matches());

        // Re-arming watches now watches `lua/flash.lua` directly.
        watcher.watch(&[config, missing_module.clone()]).unwrap();
        std::fs::write(&missing_module, "return { scope = 'pane' }\n").unwrap();
        assert!(watcher.drain_matches());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
