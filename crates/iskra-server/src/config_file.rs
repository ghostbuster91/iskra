//! The daemon's own config file, and whether it changed since the daemon last took settings.

use std::path::{Path, PathBuf};

use iskra_config::{Config, ConfigFormat};

/// A `config.toml` is read by the daemon, a `config.lua` never (ADR-0022).
pub(crate) struct ConfigFile {
    path: Option<PathBuf>,
    /// The text of the file when settings were last taken, from it or from a client.
    seen: Option<Vec<u8>>,
}

impl ConfigFile {
    pub(crate) fn new(path: Option<PathBuf>) -> Self {
        Self { path, seen: None }
    }

    /// The file in use now: a `config.toml` that took the place of a `config.lua`, or this one.
    pub(crate) fn path(&self) -> Option<PathBuf> {
        let path = self.path.as_ref()?;
        if is_lua(path) && !path.exists() {
            let toml = path.with_extension("toml");
            if toml.is_file() {
                return Some(toml);
            }
        }
        Some(path.clone())
    }

    /// Settings were taken just now: what the file says is not news any more.
    pub(crate) fn mark_seen(&mut self) {
        self.seen = self.text();
    }

    /// The config, if the file says something else than when settings were last taken. A file that
    /// is gone, or that is Lua, says nothing.
    pub(crate) fn read_if_changed(&mut self) -> Option<Result<(Config, Vec<String>), String>> {
        let text = self.text()?;
        if self.seen.as_ref() == Some(&text) {
            return None;
        }
        self.seen = Some(text);
        self.path().map(|path| Config::load_from_path(&path))
    }

    fn text(&self) -> Option<Vec<u8>> {
        let path = self.path().filter(|path| !is_lua(path))?;
        std::fs::read(path).ok()
    }
}

pub(crate) fn is_lua(path: &Path) -> bool {
    ConfigFormat::of(path) == ConfigFormat::Lua
}
