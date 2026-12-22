//! Where pasted files are kept on the machine whose programs read them:
//! `$XDG_CACHE_HOME/iskra/pasted/`, a directory of its own for each paste, so names never clash.
//! They are copies nobody would clean up, so each paste removes those older than [`KEEP`].

use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a pasted file is kept: long enough for an agent's conversation to come back to it.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A new, empty directory for one paste, which only this user can read.
pub fn create() -> io::Result<PathBuf> {
    let root = root().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither $XDG_CACHE_HOME nor $HOME is set",
        )
    })?;
    create_in(&root, SystemTime::now())
}

/// A new, empty directory only this user can read, for a file on its way to another machine.
/// The caller removes it.
pub fn create_temporary() -> io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("iskra-{}", unique()));
    DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

fn create_in(root: &Path, now: SystemTime) -> io::Result<PathBuf> {
    DirBuilder::new().recursive(true).mode(0o700).create(root)?;
    prune(root, now);
    let dir = root.join(unique());
    DirBuilder::new().mode(0o700).create(&dir)?;
    Ok(dir)
}

fn root() -> Option<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_CACHE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".cache")))
        .map(|cache| cache.join("iskra").join("pasted"))
}

/// `<milliseconds since 1970>-<pid>-<count>`.
pub(crate) fn unique() -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let n = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{ms}-{}-{n}", std::process::id())
}

/// When the paste kept in `name` was made; `None` for a name that is not [`unique`]'s.
fn made_at(name: &str) -> Option<SystemTime> {
    let mut parts = name.split('-').map(|part| part.parse::<u64>().ok());
    let (ms, _pid, _count) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_millis(ms))
}

/// Remove the pastes older than [`KEEP`]. Anything else in there is not ours to remove.
fn prune(root: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .file_name()
            .to_str()
            .and_then(made_at)
            .and_then(|made| now.duration_since(made).ok())
            .is_some_and(|age| age > KEEP);
        if old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_removes_the_old_ones_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("iskra-stage-{}", unique()));
        let old = create_in(&root, SystemTime::now()).unwrap();
        fs::write(old.join("shot.png"), "x").unwrap();
        fs::create_dir(root.join("1-notes")).unwrap();

        let soon = SystemTime::now() + KEEP - Duration::from_secs(60);
        create_in(&root, soon).unwrap();
        assert!(old.join("shot.png").exists());

        let later = SystemTime::now() + KEEP + Duration::from_secs(60);
        let new = create_in(&root, later).unwrap();
        assert!(!old.exists());
        assert!(new.exists() && root.join("1-notes").exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
