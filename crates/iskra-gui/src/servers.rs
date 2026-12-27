//! The servers one window shows sessions of (ADR-0029): its home daemon, and the daemons on
//! other machines it reaches through `iskra remote` (`[remote] hosts`, `connect_host`).
//!
//! A [`ServerId`] exists only in this window and is never reused, so an id that an event loop
//! source, a worker thread, a notification or a pending request captured never comes to mean
//! another server. It is never sent to a daemon.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use iskra_proto::remote::{self, RemoteTarget};
use iskra_proto::{AttentionItem, SessionId, SessionOverview, WireInboxSnapshot};

use crate::agent_cli::CliRunner;
use crate::client::ServerClient;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ServerId(pub u32);

impl ServerId {
    /// The window's own server: the local daemon, or the host given to `iskra remote <host>`.
    pub const HOME: Self = Self(0);
}

/// Where a server's connection stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkState {
    /// The tunnel is being opened, or the connection made.
    Connecting,
    Up,
    /// Not reached, or lost. A server with a `retry_at` is tried again then; one without is
    /// left alone (it runs another protocol version).
    Down {
        reason: String,
        retry_at: Option<Instant>,
    },
}

/// What [`crate::platform::PlatformEffect::OpenTunnel`] hands back once `iskra remote <host>
/// --detach --batch` has a forward up: the local socket to connect to, and how to run `iskra` on
/// that host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelReady {
    pub socket: PathBuf,
    pub target: RemoteTarget,
}

/// Why opening a tunnel to a host failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelError {
    /// Transient ssh/network/socket failure: the window retries with backoff.
    Unreachable(String),
    /// The host runs another iskra wire protocol version: listed as refused and left alone until
    /// the user asks again (ADR-0029, point 21).
    ProtocolMismatch(String),
}

pub struct Server {
    pub id: ServerId,
    /// The host as `ssh` takes it; `None` for a home server on this machine.
    pub host: Option<String>,
    pub client: Option<ServerClient>,
    pub state: LinkState,
    /// The socket `client` was connected to, named when the connection ends.
    pub socket: Option<PathBuf>,
    /// How `iskra` CLI work for this server runs: here, or on its host through the ssh master.
    pub runner: Option<CliRunner>,
    /// Failed attempts since the connection was last up, for the backoff.
    pub attempts: u32,
    /// Answered our `Hello` with `Welcome`, so it speaks our protocol.
    pub welcomed: bool,
    /// Has this window's config (ADR-0029, point 3): sent at start to home, and to any other
    /// server the first time the window shows it.
    pub configured: bool,
    /// Listed in `[remote] hosts`, so a reload that drops it disconnects it. A host added with
    /// `connect_host` stays.
    pub from_config: bool,
    /// The session this window last showed on this server.
    pub last_session: Option<String>,
    /// Its id, once the server said it.
    pub last_session_id: Option<SessionId>,
    /// Its sessions, from its last `OverviewUpdate`.
    pub overview: Vec<SessionOverview>,
    /// Its part of the Inbox, from its last answer to `QueryInbox`.
    pub inbox: Option<WireInboxSnapshot>,
    /// A `QueryInbox` to it is unanswered.
    pub inbox_pending: bool,
    /// Its attention queue, from its last `AttentionQueue`.
    pub attention: Option<Vec<AttentionItem>>,
    /// The event filters subscribed on its connection.
    pub event_filters: Vec<String>,
    /// This window raises the notifications about its agents (`ServerMsg::AgentNotices`).
    pub agent_notices: bool,
    /// Pushes `OverviewUpdate`s to this window.
    pub overview_subscribed: bool,
}

impl Server {
    /// The window shows this session of it now.
    pub fn showed(&mut self, id: SessionId, name: &str) {
        self.last_session = Some(name.to_string());
        self.last_session_id = Some(id);
    }

    /// The session it showed last is gone.
    pub fn forget_last_session(&mut self) {
        self.last_session = None;
        self.last_session_id = None;
    }

    fn new(id: ServerId, host: Option<String>) -> Self {
        Self {
            id,
            host,
            client: None,
            state: LinkState::Connecting,
            socket: None,
            runner: None,
            attempts: 0,
            welcomed: false,
            configured: false,
            from_config: false,
            last_session: None,
            last_session_id: None,
            overview: Vec::new(),
            inbox: None,
            inbox_pending: false,
            attention: None,
            event_filters: Vec::new(),
            agent_notices: true,
            overview_subscribed: false,
        }
    }

    pub fn is_up(&self) -> bool {
        self.client.is_some() && self.state == LinkState::Up
    }

    /// The name to show beside its sessions: its host, unless it is the window's own server.
    pub fn prefix(&self) -> Option<&str> {
        if self.id == ServerId::HOME {
            None
        } else {
            self.host.as_deref()
        }
    }

    /// Its host, or `this machine`, for messages.
    pub fn label(&self) -> &str {
        self.host.as_deref().unwrap_or("this machine")
    }

    /// Why it shows no sessions, or `None` while it is up.
    pub fn status(&self) -> Option<String> {
        match &self.state {
            LinkState::Up => None,
            LinkState::Connecting => Some("connecting…".to_string()),
            LinkState::Down { reason, .. } => Some(reason.clone()),
        }
    }

    /// Forget what the connection told us, when it ends.
    pub fn forget_session_state(&mut self) {
        self.overview.clear();
        self.inbox = None;
        self.inbox_pending = false;
        self.attention = None;
        self.event_filters.clear();
        self.overview_subscribed = false;
        self.welcomed = false;
    }
}

/// The servers of one window, in the order they were added, and the one it shows.
pub struct Servers {
    list: Vec<Server>,
    next: u32,
    /// The server whose session is on screen.
    pub shown: ServerId,
}

impl Servers {
    /// The id of the session on screen, once its server said it.
    pub fn shown_session(&self) -> Option<SessionId> {
        self.get(self.shown)?.last_session_id
    }

    /// A window with only its home server, connected through `client`.
    pub fn new(
        client: ServerClient,
        socket: PathBuf,
        host: Option<String>,
        runner: CliRunner,
    ) -> Self {
        let mut home = Server::new(ServerId::HOME, host);
        home.client = Some(client);
        home.socket = Some(socket);
        home.runner = Some(runner);
        home.state = LinkState::Up;
        home.configured = true;
        Self {
            list: vec![home],
            next: 1,
            shown: ServerId::HOME,
        }
    }

    /// Add a server on `host`, not connected yet, under an id never used before.
    pub fn add(&mut self, host: String, from_config: bool) -> ServerId {
        let id = ServerId(self.next);
        self.next += 1;
        let mut server = Server::new(id, Some(host));
        server.from_config = from_config;
        self.list.push(server);
        id
    }

    pub fn remove(&mut self, id: ServerId) -> Option<Server> {
        let pos = self.list.iter().position(|s| s.id == id)?;
        Some(self.list.remove(pos))
    }

    pub fn get(&self, id: ServerId) -> Option<&Server> {
        self.list.iter().find(|s| s.id == id)
    }

    pub fn get_mut(&mut self, id: ServerId) -> Option<&mut Server> {
        self.list.iter_mut().find(|s| s.id == id)
    }

    pub fn shown(&self) -> Option<&Server> {
        self.get(self.shown)
    }

    pub fn home(&self) -> Option<&Server> {
        self.get(ServerId::HOME)
    }

    /// The server on `host`, if the window has one.
    pub fn find_host(&self, host: &str) -> Option<ServerId> {
        self.list
            .iter()
            .find(|s| s.host.as_deref() == Some(host))
            .map(|s| s.id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Server> {
        self.list.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Server> {
        self.list.iter_mut()
    }

    pub fn ids(&self) -> Vec<ServerId> {
        self.list.iter().map(|s| s.id).collect()
    }

    /// The servers connected now.
    pub fn up(&self) -> Vec<ServerId> {
        self.list
            .iter()
            .filter(|s| s.is_up())
            .map(|s| s.id)
            .collect()
    }

    pub fn client_mut(&mut self, id: ServerId) -> Option<&mut ServerClient> {
        self.get_mut(id)?.client.as_mut()
    }

    /// The host shown beside `id`'s sessions, as [`Server::prefix`].
    pub fn prefix(&self, id: ServerId) -> Option<&str> {
        self.get(id)?.prefix()
    }

    /// `host:session` for a session of a server other than home, `session` for home's.
    pub fn session_label(&self, id: ServerId, session: &str) -> String {
        match self.prefix(id) {
            Some(host) => format!("{host}:{session}"),
            None => session.to_string(),
        }
    }
}

/// Open (or reuse) the ssh master and forward to `host` with `cli` (`iskra remote <host> --detach
/// --batch`), and say where to connect. ssh may not prompt: a host that wants a password or an
/// unknown host key fails, with what `iskra remote` says to do about it. Blocks for as long as
/// ssh takes, so it runs off the event loop.
pub fn open_tunnel(cli: &Path, host: &str) -> Result<TunnelReady, TunnelError> {
    let out = Command::new(cli)
        .args(["remote", host, "--detach", "--batch"])
        .env_remove("ISKRA_PANE")
        .env_remove("ISKRA_TAB")
        .env_remove("ISKRA_SESSION")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| TunnelError::Unreachable(format!("cannot run {}: {e}", cli.display())))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let last = stderr
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .unwrap_or_default();
        let last = last.strip_prefix("error: ").unwrap_or(last);
        let msg = if last.is_empty() {
            format!("iskra remote {host} failed ({})", out.status)
        } else {
            last.to_string()
        };
        return Err(
            if out.status.code() == Some(remote::EXIT_PROTOCOL_MISMATCH) {
                TunnelError::ProtocolMismatch(msg)
            } else {
                TunnelError::Unreachable(msg)
            },
        );
    }
    let (socket, control) = remote::remote_paths(&remote::remote_dir(), host);
    Ok(TunnelReady {
        socket,
        target: RemoteTarget {
            host: host.to_string(),
            control,
            ssh: remote::ssh_program(),
            remote_bin: remote::remote_bin(host),
        },
    })
}

/// How long to wait before trying a lost server again after `attempts` failures: doubling from a
/// second, never more than half a minute.
pub fn retry_delay(attempts: u32) -> Duration {
    let secs = 1u64 << attempts.saturating_sub(1).min(5);
    Duration::from_secs(secs.min(30))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_tunnel_distinguishes_protocol_mismatch_from_unreachable() {
        let dir = std::env::temp_dir().join(format!("iskra-open-tunnel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write_cli = |name: &str, code: i32, msg: &str| {
            let path = dir.join(name);
            iskra_server::testing::write_script(
                &path,
                &format!("#!/bin/sh\necho 'error: {msg}' >&2\nexit {code}\n"),
            );
            path
        };

        let mismatch = write_cli(
            "cli-mismatch",
            remote::EXIT_PROTOCOL_MISMATCH,
            "box runs iskra protocol v1, this machine v2",
        );
        assert_eq!(
            open_tunnel(&mismatch, "box"),
            Err(TunnelError::ProtocolMismatch(
                "box runs iskra protocol v1, this machine v2".to_string()
            ))
        );

        let unreachable = write_cli("cli-unreachable", 1, "ssh to box failed");
        assert_eq!(
            open_tunnel(&unreachable, "box"),
            Err(TunnelError::Unreachable("ssh to box failed".to_string()))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
