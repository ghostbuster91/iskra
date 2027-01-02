//! Config-file watcher on `kqueue`, the macOS counterpart of the inotify one in `wayland/`.
//!
//! A vnode event names a file descriptor, not a path, and a directory's says only that some
//! entry changed. So each config file is watched twice, itself (writes in place) and through
//! its directory (a save that renames a new file over it, or its first appearance), and an
//! event is only a reason to look: what counts as a change is a watched file's identity, size
//! or modification time differing from the last look.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// What tells one version of a file from the next: device, inode, size and mtime.
type Signature = Option<(u64, u64, u64, i64, i64)>;

fn signature(path: &Path) -> Signature {
    // Follows symlinks: a config linked into a dotfiles checkout is what it points at.
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
}

pub struct ConfigWatcher {
    kq: OwnedFd,
    files: Vec<(PathBuf, Signature)>,
    /// The watched files and directories. A descriptor's events end when it is closed.
    watched: Vec<OwnedFd>,
}

impl ConfigWatcher {
    /// Start watching `files` (see [`Self::watch`]). `None` when there is nothing to watch:
    /// none of the files, and none of their directories, exists.
    pub fn new(files: &[PathBuf]) -> io::Result<Option<Self>> {
        // SAFETY: `kqueue` takes no arguments.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut watcher = Self {
            // SAFETY: `raw` is a descriptor we just opened and own.
            kq: unsafe { OwnedFd::from_raw_fd(raw) },
            files: Vec::new(),
            watched: Vec::new(),
        };
        watcher.watch(files)?;
        Ok((!watcher.watched.is_empty()).then_some(watcher))
    }

    /// Readable when there are events for [`Self::drain_matches`].
    pub fn as_raw_fd(&self) -> RawFd {
        self.kq.as_raw_fd()
    }

    /// Watch exactly `files` from now on: each file that exists, and each one's directory (or,
    /// when that does not exist yet, its nearest ancestor that does).
    ///
    /// A failure on one path does not skip the rest; the first error is returned after the
    /// others are in place.
    ///
    /// A file watched already is still compared with the last look at it: it may have changed
    /// again since, and the event of that ends with the descriptor it was for.
    pub fn watch(&mut self, files: &[PathBuf]) -> io::Result<()> {
        let last_look = std::mem::take(&mut self.files);
        self.files = files
            .iter()
            .map(|file| {
                let seen = last_look.iter().find(|(path, _)| path == file);
                (file.clone(), seen.map_or_else(|| signature(file), |s| s.1))
            })
            .collect();
        let watched = self.rewatch();
        watched.and(self.ask_for_a_look())
    }

    /// Queue an event of our own, so that [`Self::drain_matches`] is called and looks.
    fn ask_for_a_look(&self) -> io::Result<()> {
        let event = |flags, fflags| libc::kevent {
            ident: 0,
            filter: libc::EVFILT_USER,
            flags,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let changes = [
            event(libc::EV_ADD | libc::EV_CLEAR, 0),
            event(0, libc::NOTE_TRIGGER),
        ];
        // SAFETY: valid change records in, no events out.
        let rc = unsafe {
            libc::kevent(
                self.kq.as_raw_fd(),
                changes.as_ptr(),
                changes.len() as libc::c_int,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn rewatch(&mut self) -> io::Result<()> {
        // Closing the old descriptors ends their events.
        self.watched.clear();
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut first_err = None;
        let paths: Vec<PathBuf> = self.files.iter().map(|(path, _)| path.clone()).collect();
        for file in &paths {
            if let Some(dir) = nearest_existing_dir(file)
                && !dirs.contains(&dir)
            {
                dirs.push(dir);
            }
            if file.exists()
                && let Err(err) = self.add(file)
            {
                first_err.get_or_insert(err);
            }
        }
        for dir in &dirs {
            if let Err(err) = self.add(dir) {
                first_err.get_or_insert(err);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    fn add(&mut self, path: &Path) -> io::Result<()> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        // `O_EVTONLY`: for events only, so the volume it is on can still be unmounted.
        // SAFETY: `c_path` is a NUL-terminated string that outlives the call.
        let raw = unsafe { libc::open(c_path.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a descriptor we just opened and own.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let change = libc::kevent {
            ident: raw as libc::uintptr_t,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE
                | libc::NOTE_EXTEND
                | libc::NOTE_ATTRIB
                | libc::NOTE_RENAME
                | libc::NOTE_DELETE
                | libc::NOTE_REVOKE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one valid change record in, no events out.
        let rc = unsafe {
            libc::kevent(
                self.kq.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        self.watched.push(fd);
        Ok(())
    }

    /// Take every queued event and return `true` if a watched file is not what it was at the
    /// last look.
    pub fn drain_matches(&mut self) -> bool {
        self.drain_events() && self.look()
    }

    /// Watch what is there now, and compare every watched file with the last look.
    fn look(&mut self) -> bool {
        // A replaced file is a new inode and a created directory a new place to look. First of
        // all, as the events of the old descriptors end here: whatever happens before the
        // comparison is seen by it, and what happens later is an event. An error leaves fewer
        // watches, never a stale one.
        let _ = self.rewatch();
        let mut changed = false;
        for (path, seen) in &mut self.files {
            let now = signature(path);
            if now != *seen {
                *seen = now;
                changed = true;
            }
        }
        changed
    }

    /// Empty the queue. `true` if there was anything in it.
    fn drain_events(&self) -> bool {
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut any = false;
        loop {
            // SAFETY: `kevent` is plain data; all-zero is a valid value.
            let mut events: [libc::kevent; 16] = unsafe { std::mem::zeroed() };
            // SAFETY: no changes in, room for `events.len()` events out, and a timeout that
            // makes the call return at once.
            let n = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    &zero,
                )
            };
            if n <= 0 {
                return any;
            }
            any = true;
        }
    }
}

/// The directory `file` is in, or the nearest ancestor of it that exists.
fn nearest_existing_dir(file: &Path) -> Option<PathBuf> {
    file.ancestors()
        .skip(1)
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            }
        })
        .find(|dir| dir.is_dir())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Wait for the kernel to queue the events of a change that has just been made.
    fn changed(watcher: &mut ConfigWatcher) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if watcher.drain_matches() {
                return true;
            }
            std::thread::yield_now();
        }
        false
    }

    #[test]
    fn sees_writes_in_place_atomic_saves_and_files_that_appear_later() {
        let dir = std::env::temp_dir().join(format!("iskra-kq-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.lua");
        let module = dir.join("lua").join("keys.lua");
        std::fs::write(&config, "one").unwrap();

        let mut watcher = ConfigWatcher::new(&[config.clone(), module.clone()])
            .unwrap()
            .expect("the config's directory exists");
        assert!(!watcher.drain_matches(), "nothing has changed yet");

        std::fs::write(&config, "two, longer").unwrap();
        assert!(changed(&mut watcher), "a write in place");

        // What editors do: write a new file and rename it over the old one.
        let tmp = dir.join("config.lua.tmp");
        std::fs::write(&tmp, "three, longer still").unwrap();
        std::fs::rename(&tmp, &config).unwrap();
        assert!(changed(&mut watcher), "a rename over the file");
        std::fs::write(&config, "four, written to the new inode").unwrap();
        assert!(
            changed(&mut watcher),
            "the file that replaced it is watched"
        );

        // A reload names its files again. One saved once more in the meantime is not missed.
        std::fs::write(&config, "five, while the last one was being read").unwrap();
        watcher.watch(&[config.clone(), module.clone()]).unwrap();
        assert!(changed(&mut watcher), "a write before the files are named");
        while watcher.drain_events() {}

        // A file in the same directory that is none of ours is an event, and not a change.
        std::fs::write(dir.join("unrelated"), "x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !watcher.drain_events() {
            assert!(
                Instant::now() < deadline,
                "no event for a new directory entry"
            );
            std::thread::yield_now();
        }
        assert!(!watcher.look());

        // A module in a directory that did not exist when the watch began.
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        std::fs::write(&module, "return {}").unwrap();
        assert!(changed(&mut watcher), "a file that appears later");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
