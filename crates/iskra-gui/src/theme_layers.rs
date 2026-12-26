//! Which theme the window shows. The config's stays as it is; what Lua actions and the open theme
//! picker put over it is kept here, and the theme on screen is looked up from all of them. Taking
//! one away needs nothing to be restored.

use std::collections::{HashMap, HashSet};

use iskra_config::ThemePalette;
use iskra_proto::SessionId;

use crate::servers::ServerId;

/// The theme highlighted in the open theme picker.
#[derive(Debug)]
pub struct ThemePreview {
    /// The highlighted name.
    pub name: String,
    /// The last highlighted theme that has loaded; `None` before the first.
    pub palette: Option<ThemePalette>,
}

/// From the top: the preview, the session's theme, the server's global one, the config's.
#[derive(Debug, Default)]
pub struct ThemeLayers {
    pub preview: Option<ThemePreview>,
    /// Set with `scope = "session"`. The session's panes have it too.
    sessions: HashMap<(ServerId, SessionId), SessionTheme>,
    /// Set with `scope = "global"`, and the servers whose panes have it.
    global: Option<ThemePalette>,
    global_servers: HashSet<ServerId>,
}

#[derive(Debug)]
struct SessionTheme {
    /// The session's name, which servers know it by in `SetTheme`.
    name: String,
    palette: ThemePalette,
}

/// What Lua actions had set, for telling the servers that it is gone.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ClearedThemes {
    pub sessions: Vec<(ServerId, String)>,
    pub global_servers: Vec<ServerId>,
}

impl ThemeLayers {
    /// The theme on screen while the window shows `session` of `server`.
    pub fn shown<'a>(
        &'a self,
        config: &'a ThemePalette,
        server: ServerId,
        session: Option<SessionId>,
    ) -> &'a ThemePalette {
        self.preview
            .as_ref()
            .and_then(|p| p.palette.as_ref())
            .unwrap_or_else(|| self.committed(config, server, session))
    }

    /// [`Self::shown`] without the preview, which no server knows of: the colors of the session's
    /// panes.
    pub fn committed<'a>(
        &'a self,
        config: &'a ThemePalette,
        server: ServerId,
        session: Option<SessionId>,
    ) -> &'a ThemePalette {
        session
            .and_then(|session| self.sessions.get(&(server, session)))
            .map_or_else(|| self.global(config, server), |s| &s.palette)
    }

    /// The theme of the sessions of `server` without one of their own.
    pub fn global<'a>(&'a self, config: &'a ThemePalette, server: ServerId) -> &'a ThemePalette {
        self.global
            .as_ref()
            .filter(|_| self.global_servers.contains(&server))
            .unwrap_or(config)
    }

    /// Whether some server has another global theme than the config's.
    pub fn has_global(&self) -> bool {
        self.global.is_some()
    }

    pub fn set_session(
        &mut self,
        server: ServerId,
        session: SessionId,
        name: String,
        palette: ThemePalette,
    ) {
        self.sessions
            .insert((server, session), SessionTheme { name, palette });
    }

    /// The name of `session` if it had a theme of its own.
    pub fn clear_session(&mut self, server: ServerId, session: SessionId) -> Option<String> {
        self.sessions.remove(&(server, session)).map(|s| s.name)
    }

    /// The sessions of `server` with a theme of their own.
    pub fn sessions_of(&self, server: ServerId) -> impl Iterator<Item = (&str, &ThemePalette)> {
        self.sessions
            .iter()
            .filter(move |((on, _), _)| *on == server)
            .map(|(_, s)| (s.name.as_str(), &s.palette))
    }

    pub fn set_global(&mut self, server: ServerId, palette: ThemePalette) {
        self.global = Some(palette);
        self.global_servers.insert(server);
    }

    /// `server` gets the window's config, and with it the global theme if there is one.
    pub fn extend_global_to(&mut self, server: ServerId) {
        if self.global.is_some() {
            self.global_servers.insert(server);
        }
    }

    /// The window is done with `server`.
    pub fn forget_server(&mut self, server: ServerId) {
        self.sessions.retain(|(on, _), _| *on != server);
        self.global_servers.remove(&server);
    }

    /// Take away everything Lua actions set. The preview stays while its picker is open.
    pub fn clear_lua(&mut self) -> ClearedThemes {
        self.global = None;
        ClearedThemes {
            sessions: self
                .sessions
                .drain()
                .map(|((server, _), s)| (server, s.name))
                .collect(),
            global_servers: self.global_servers.drain().collect(),
        }
    }
}
