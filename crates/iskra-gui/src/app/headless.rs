//! Headless driver for [`AppCore`]: a real `iskra-server` with real PTYs, the real GUI logic and
//! IPC, but no window, no GPU and a scripted keyboard. Scenarios in `scenarios.rs` use it to
//! prove a user flow end to end and leave a transcript in `target/e2e/<scenario>/`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::Shutdown;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use calloop::generic::Generic;
use calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use iskra_config::Config;
use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::remote::RemoteTarget;
use iskra_proto::{ClientMsg, PaneId, ServerMsg, WireKeyAction};
use iskra_server::testing::{TestHome, TestServer, WAIT_TIMEOUT};
use iskra_vt::Key;

use super::{AppCore, AppInit};
use crate::agent_cli::{self, CliRunner, LayoutApplied};
use crate::client::ServerClient;
use crate::input::{AxisInput, InputMods, KeyInput, PointerButton, PointerInput, PointerKind};
use crate::notify::NotifierEvent;
use crate::pasted::Pasted;
use crate::platform::{PasteTarget, PlatformEffect, WindowInfo};
use crate::servers::{ServerId, TunnelError, TunnelReady};

/// The pieces the event loop's callbacks reach.
struct State {
    core: AppCore,
    /// The loop sources watching each server's connection, as the Wayland shell keeps them.
    sources: HashMap<ServerId, RegistrationToken>,
}

/// One GUI attached to one private server. Dropping it writes the transcript.
pub struct Harness {
    name: String,
    transcript: String,
    /// Every effect the GUI asked for, in order, without repeated cursor requests.
    effects: Vec<PlatformEffect>,
    /// What a paste would deliver; set by `SetClipboard` effects and [`Self::copy_elsewhere`].
    clipboard: Pasted,
    last_toast: Option<String>,
    /// The config files the platform watches, as the GUI last asked (`WatchConfigFiles`).
    watched_config_files: Vec<PathBuf>,
    next_notification_id: u32,
    /// Panes whose shell has shown its first prompt (see [`Self::wait_for_shell`]).
    shells_ready: HashSet<PaneId>,
    event_loop: EventLoop<'static, State>,
    state: State,
    /// Other hosts' servers, by host, which `OpenTunnel` reaches: each a real server of its
    /// own, as a daemon on another machine is ([`Self::add_host_server`]).
    hosts: HashMap<String, Rc<TestServer>>,
    /// Hosts whose tunnel fails to open, with what `iskra remote` would report.
    unreachable: HashMap<String, TunnelError>,
    /// Pastes asked for and not answered yet, while [`Self::hold_pastes`] holds them, as a
    /// clipboard owner that answers slowly does.
    held_pastes: Option<Vec<PasteTarget>>,
    /// Tunnel outcomes captured while [`Self::hold_tunnels`] holds them, as a slow ssh process
    /// would be while another command logs in.
    held_tunnels: Option<Vec<(ServerId, Result<TunnelReady, TunnelError>)>>,
    /// This machine's `iskra`, for the effects that run it ([`Self::reach_home_by_ssh`]).
    cli: Option<PathBuf>,
    /// Shared with GUIs attached by [`Harness::attach_another`]. Last, so the GUI disconnects
    /// before its server stops.
    server: Rc<TestServer>,
}

impl Harness {
    /// Start a server, attach a GUI to session `main` and wait for its first pane.
    pub fn start(name: &str) -> Self {
        Self::start_with_server(name, TestServer::start())
    }

    /// [`Self::start`] with a server whose config file holds `toml`.
    pub fn start_with_server_config(name: &str, toml: &str) -> Self {
        Self::start_with_server(name, TestServer::start_with_config(toml))
    }

    /// [`Self::start_with_server_config`] with the real zsh in the panes, whose startup files are
    /// those in `home`. Its prompt must end in `$ `, as the harness expects.
    pub fn start_with_zsh(name: &str, home: &TestHome, toml: &str) -> Self {
        Self::start_with_server(name, TestServer::start_with_zsh(home, toml))
    }

    /// Attach to a server the scenario has started, and restarted, itself.
    pub fn start_with_server(name: &str, server: TestServer) -> Self {
        // Returns once the socket accepts connections.
        drop(server.connect());
        Self::attach(name, Rc::new(server), None, None)
    }

    /// [`Self::start`] for a window whose `[remote] hosts` are `hosts`, each served by a server
    /// of its own that its tunnel reaches (ADR-0029). They connect in the background.
    pub fn start_with_hosts(name: &str, hosts: &[&str]) -> Self {
        let server = TestServer::start();
        drop(server.connect());
        let mut remotes = HashMap::new();
        for host in hosts {
            let remote = TestServer::start();
            drop(remote.connect());
            remotes.insert(host.to_string(), Rc::new(remote));
        }
        let mut config = Config::default();
        config.remote.hosts = hosts.iter().map(|h| h.to_string()).collect();
        Self::attach_with(name, Rc::new(server), None, None, Some(config), remotes)
    }

    /// Serve `host` with a new server, reachable from now on; nothing connects to it yet.
    pub fn add_host_server(&mut self, host: &str) -> Rc<TestServer> {
        let remote = Rc::new(TestServer::start());
        drop(remote.connect());
        let _ = writeln!(
            self.transcript,
            "host {host} serves {}",
            remote.socket().display()
        );
        self.unreachable.remove(host);
        self.hosts.insert(host.to_string(), Rc::clone(&remote));
        remote
    }

    /// The server serving `host`.
    pub fn host_server(&self, host: &str) -> Rc<TestServer> {
        Rc::clone(
            self.hosts
                .get(host)
                .unwrap_or_else(|| panic!("no server for host {host}")),
        )
    }

    /// Make the tunnel to `host` fail with `reason` from now on, as ssh would.
    pub fn make_unreachable(&mut self, host: &str, reason: &str) {
        let _ = writeln!(self.transcript, "host {host} unreachable: {reason}");
        self.unreachable.insert(
            host.to_string(),
            TunnelError::Unreachable(reason.to_string()),
        );
    }

    /// Make the tunnel to `host` fail with a protocol mismatch, as `iskra remote` does when the
    /// remote runs another protocol version (ADR-0029, point 21).
    pub fn make_protocol_mismatch(&mut self, host: &str, reason: &str) {
        let _ = writeln!(self.transcript, "host {host} protocol mismatch: {reason}");
        self.unreachable.insert(
            host.to_string(),
            TunnelError::ProtocolMismatch(reason.to_string()),
        );
    }

    /// Cut the window's connection to `host`, as a dropped ssh link does: the window reads
    /// its end, and the server there drops the client and keeps its sessions.
    pub fn drop_link(&mut self, host: &str) {
        self.shut_link(host, Shutdown::Both);
        self.pump();
    }

    /// [`Self::drop_link`] that the window finds out about on its next turn: until then it can
    /// still send, and hears no answer.
    pub fn stop_hearing(&mut self, host: &str) {
        self.shut_link(host, Shutdown::Read);
    }

    /// [`Self::drop_link`] that the window finds out about on its next turn: until then what it
    /// sends fails.
    pub fn break_link(&mut self, host: &str) {
        self.shut_link(host, Shutdown::Both);
    }

    fn shut_link(&mut self, host: &str, how: Shutdown) {
        let _ = writeln!(self.transcript, "shut the link to {host}: {how:?}");
        let id = self
            .state
            .core
            .servers
            .find_host(host)
            .unwrap_or_else(|| panic!("the window has no host {host}"));
        let fd = self
            .state
            .core
            .server_fd(id)
            .unwrap_or_else(|| panic!("{host} is not connected"));
        // SAFETY: the fd is the window's open connection; only a duplicate is shut down.
        let dup = unsafe { BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .expect("duplicate the connection");
        let _ = UnixStream::from(dup).shutdown(how);
    }

    /// [`Self::start`] for a window that reached its server through `iskra remote <host>`. The
    /// server is this machine's all the same; only the GUI is told it is elsewhere.
    pub fn start_remote(name: &str, host: &str) -> Self {
        let server = TestServer::start();
        drop(server.connect());
        Self::attach(name, Rc::new(server), None, Some(host.to_string()))
    }

    /// [`Self::start`] for a user whose config is a `config.lua` holding `lua`, with `modules`
    /// (`(path relative to its directory, contents)`) beside it. The GUI loads it as iskra-gui's
    /// `main` does; the server is told to use the same file, as a daemon the GUI starts is, and
    /// so starts with the defaults until the GUI sends it the settings (ADR-0022).
    pub fn start_with_lua_config(name: &str, lua: &str, modules: &[(&str, &str)]) -> Self {
        Self::start_with_lua_config_on_hosts(name, lua, modules, &[])
    }

    /// [`Self::start_with_lua_config`] with a server of its own for each of `hosts`, which the
    /// config can list in `remote.hosts`.
    pub fn start_with_lua_config_on_hosts(
        name: &str,
        lua: &str,
        modules: &[(&str, &str)],
        hosts: &[&str],
    ) -> Self {
        let server = TestServer::start_with_lua_config(lua);
        for (rel, contents) in modules {
            write_file(&server.dir().join(rel), contents);
        }
        drop(server.connect());
        let config_path = server.lua_config_path();
        let remotes = hosts
            .iter()
            .map(|host| {
                let remote = TestServer::start();
                drop(remote.connect());
                (host.to_string(), Rc::new(remote))
            })
            .collect();
        Self::attach_with(
            name,
            Rc::new(server),
            Some(config_path),
            None,
            None,
            remotes,
        )
    }

    /// A second GUI on this one's server and session, as a second window would be. It has
    /// its own transcript, `name`, and its own config file.
    pub fn attach_another(&self, name: &str) -> Self {
        Self::attach(name, Rc::clone(&self.server), None, None)
    }

    /// Attach a GUI. With `config_path` its config is read from that file, as `main` does;
    /// without, it has the defaults and an empty `<name>.toml` for [`Self::edit_config`].
    fn attach(
        name: &str,
        server: Rc<TestServer>,
        config_path: Option<PathBuf>,
        remote_host: Option<String>,
    ) -> Self {
        Self::attach_with(name, server, config_path, remote_host, None, HashMap::new())
    }

    fn attach_with(
        name: &str,
        server: Rc<TestServer>,
        config_path: Option<PathBuf>,
        remote_host: Option<String>,
        config: Option<Config>,
        hosts: HashMap<String, Rc<TestServer>>,
    ) -> Self {
        let client = ServerClient::connect(server.socket()).expect("connect GUI client");
        // A `config.lua` is sent to the server, which never reads one (ADR-0022).
        let (config, lua, config_path, config_files, send_server_config) = match config_path {
            Some(path) => {
                let loaded = iskra_lua::load_config_file(&path).expect("load the GUI config");
                (loaded.config, loaded.runtime, path, loaded.files, true)
            }
            None => {
                let path = server.dir().join(format!("{name}.toml"));
                let config = config.unwrap_or_default();
                (config, None, path.clone(), vec![path], false)
            }
        };

        let event_loop: EventLoop<'static, State> = EventLoop::try_new().expect("event loop");
        let handle = event_loop.handle();
        let (agent_send_tx, agent_send_rx) = calloop::channel::channel();
        handle
            .insert_source(agent_send_rx, |event, _, st: &mut State| {
                if let calloop::channel::Event::Msg(done) = event {
                    st.core.handle_agent_send_prepared(done);
                }
            })
            .expect("agent-send channel");
        let (theme_events_tx, theme_events_rx) = calloop::channel::channel();
        handle
            .insert_source(theme_events_rx, |event, _, st: &mut State| {
                if let calloop::channel::Event::Msg(ev) = event {
                    st.core.handle_theme_worker_event(ev);
                }
            })
            .expect("theme channel");

        let mut core = AppCore::start(AppInit {
            config,
            lua,
            config_path,
            config_dir: None,
            config_files: config_files.clone(),
            send_server_config,
            client,
            socket: server.socket().to_path_buf(),
            runner: CliRunner::Local {
                cli: PathBuf::from("iskra"),
                socket: server.socket().to_path_buf(),
            },
            session_name: "main".to_string(),
            remote_host,
            server_log: Some(server_log_path(&server)),
            initial_toast: None,
            agent_send_tx: agent_send_tx.into(),
            theme_events_tx: theme_events_tx.into(),
        })
        .expect("attach");

        let mut sources = HashMap::new();
        watch_server(&handle, &core, &mut sources, ServerId::HOME);

        // What a compositor's first configure does: a window with server-side decorations.
        core.on_configure(
            None,
            None,
            WindowInfo {
                client_decorations: false,
                ..WindowInfo::INITIAL
            },
        );
        core.after_configure();

        let mut harness = Self {
            name: name.to_string(),
            transcript: format!("# {name}\n"),
            effects: Vec::new(),
            clipboard: Pasted::Text(String::new()),
            last_toast: None,
            watched_config_files: config_files,
            next_notification_id: 1,
            shells_ready: HashSet::new(),
            event_loop,
            state: State { core, sources },
            hosts,
            unreachable: HashMap::new(),
            held_pastes: None,
            held_tunnels: None,
            cli: None,
            server,
        };
        harness.wait_until("the first pane to attach", |core, _| core.focused_pane);
        harness
    }

    /// Reach the home server's machine through `ssh`, a stand-in for OpenSSH that runs the
    /// command it is given, with `cli` as the `iskra` of both machines.
    pub fn reach_home_by_ssh(&mut self, host: &str, ssh: &Path, cli: &Path) {
        let home = self.state.core.servers.get_mut(ServerId::HOME);
        home.expect("home").runner = Some(CliRunner::Remote(RemoteTarget {
            host: host.to_string(),
            control: self.server.dir().join("ssh.ctl"),
            ssh: ssh.display().to_string(),
            remote_bin: cli.display().to_string(),
        }));
        self.cli = Some(cli.to_path_buf());
    }

    /// The window's home server.
    pub fn home_server(&self) -> &Rc<TestServer> {
        &self.server
    }

    /// Where a GUI that had started this server itself would have put its log.
    pub fn server_log(&self) -> PathBuf {
        server_log_path(&self.server)
    }

    /// Stop the server under the attached GUI, as a daemon that died would.
    pub fn stop_server(&mut self) {
        let _ = writeln!(self.transcript, "stop the server");
        self.server.stop();
    }

    /// The server's private directory, removed with it: a place for a scenario's own files.
    pub fn server_dir(&self) -> &Path {
        self.server.dir()
    }

    pub fn core(&self) -> &AppCore {
        &self.state.core
    }

    pub fn core_mut(&mut self) -> &mut AppCore {
        &mut self.state.core
    }

    /// Read what is already queued on the home server's socket into `AppCore` without pumping
    /// another turn yet, for ordering a host request against a user action on the same turn.
    pub fn read_home_now(&mut self) -> bool {
        self.state.core.read_server(ServerId::HOME)
    }

    /// Ask the server something from outside this window, as the `iskra` CLI does.
    pub fn cli_request(&self, msg: &ClientMsg) -> ServerMsg {
        Self::cli_reply(&mut self.cli_send(msg))
    }

    /// Like [`Self::cli_request`], for a request this window has to answer first: read the
    /// answer with [`Self::cli_reply`] afterwards.
    pub fn cli_send(&self, msg: &ClientMsg) -> UnixStream {
        let mut conn = self.server.connect();
        write_frame_blocking(&mut conn, msg).expect("send the CLI request");
        conn
    }

    pub fn cli_reply(conn: &mut UnixStream) -> ServerMsg {
        read_frame_blocking(conn)
            .expect("read the CLI reply")
            .expect("a reply to the CLI request")
    }

    pub fn effects(&self) -> &[PlatformEffect] {
        &self.effects
    }

    /// One turn of the GUI loop: dispatch what arrived, tick, carry out effects, draw.
    pub fn pump(&mut self) {
        self.event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut self.state)
            .expect("dispatch");
        self.state.core.tick(Instant::now());
        self.run_effects();
        self.note_toast();
        self.state.core.flush_servers();
        // Without a renderer this only acknowledges the frame, which keeps the server sending.
        // A compositor answers the frame callback asked for with a draw; here it is at once.
        let frame_callback = self.state.core.will_draw() && self.state.core.wants_frame_callback();
        self.state.core.draw_if_needed();
        if frame_callback {
            self.state.core.on_frame_callback();
        }
    }

    /// Stand in for the platform: remember the clipboard, answer pastes and notifications.
    fn run_effects(&mut self) {
        while !self.state.core.effects.is_empty() {
            for effect in std::mem::take(&mut self.state.core.effects) {
                if matches!(effect, PlatformEffect::SetCursor(_))
                    && self.last_cursor() == Some(&effect)
                {
                    continue;
                }
                let _ = writeln!(self.transcript, "  effect {effect:?}");
                match &effect {
                    PlatformEffect::SetClipboard(text) => {
                        self.clipboard = Pasted::Text(text.clone());
                    }
                    PlatformEffect::RequestPaste(target) => match self.held_pastes.as_mut() {
                        Some(held) => held.push(*target),
                        None => {
                            let pasted = self.clipboard.clone();
                            self.state.core.on_paste(*target, pasted);
                        }
                    },
                    PlatformEffect::WatchConfigFiles(files) => {
                        self.watched_config_files = files.clone();
                    }
                    PlatformEffect::Notify(notification) => {
                        if let Some(tag) = notification.tag {
                            let id = self.next_notification_id;
                            self.next_notification_id += 1;
                            self.state
                                .core
                                .handle_notifier_event(NotifierEvent::Shown { tag, id });
                        }
                    }
                    // As `iskra remote <host> --detach --batch` would, at once (or later while held).
                    PlatformEffect::OpenTunnel { server, host } => {
                        let result = self.resolve_tunnel(host);
                        match self.held_tunnels.as_mut() {
                            Some(held) => held.push((*server, result)),
                            None => self.state.core.tunnel_opened(*server, result),
                        }
                    }
                    PlatformEffect::StagePaste {
                        server,
                        pane,
                        pasted,
                    } => {
                        let runner = self.state.core.runner(*server).cloned();
                        let runner = runner.expect("a paste for a connected server");
                        let cli = self.cli.clone().unwrap_or_else(|| PathBuf::from("iskra"));
                        let staged = crate::staging::stage(&cli, &runner, pasted.clone());
                        self.state.core.paste_staged(*server, *pane, staged);
                    }
                    // With the real CLI at hand (`reach_home_by_ssh`), as `main` does.
                    PlatformEffect::ApplyLayout {
                        server,
                        layout,
                        session,
                        cwd,
                    } if self.cli.is_some() => {
                        let runner = self.state.core.runner(*server).cloned();
                        let runner = runner.expect("a layout for a connected server");
                        let args = agent_cli::layout_args(layout, session, cwd.as_deref());
                        let config = self.state.core.config_path.clone();
                        let outcome = agent_cli::apply_layout(&runner, &config, &args);
                        let _ = writeln!(self.transcript, "  iskra {args:?}: {outcome:?}");
                        let layout = layout.clone();
                        let done = LayoutApplied { layout, outcome };
                        self.state.core.layout_applied(*server, done);
                    }
                    PlatformEffect::WatchServer(server) => {
                        let handle = self.event_loop.handle();
                        watch_server(&handle, &self.state.core, &mut self.state.sources, *server);
                    }
                    PlatformEffect::UnwatchServer(server) => {
                        if let Some(token) = self.state.sources.remove(server) {
                            self.event_loop.handle().remove(token);
                        }
                    }
                    _ => {}
                }
                self.effects.push(effect);
            }
        }
    }

    /// Toasts are how the GUI reports most outcomes, so the transcript records each new one.
    fn note_toast(&mut self) {
        let toast = self
            .state
            .core
            .toast
            .as_ref()
            .map(|t| format!("{}: {}", t.title, t.body));
        if toast.is_some() && toast != self.last_toast {
            let _ = writeln!(
                self.transcript,
                "  toast {}",
                toast.as_deref().unwrap_or("")
            );
        }
        self.last_toast = toast;
    }

    fn last_cursor(&self) -> Option<&PlatformEffect> {
        self.effects
            .iter()
            .rev()
            .find(|e| matches!(e, PlatformEffect::SetCursor(_)))
    }

    /// Pump until `probe` returns `Some`, failing the test with the screen and the transcript
    /// so far after [`WAIT_TIMEOUT`]. `what` completes "timed out waiting for …".
    pub fn wait_until<T>(
        &mut self,
        what: &str,
        mut probe: impl FnMut(&AppCore, &[PlatformEffect]) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        loop {
            if let Some(found) = probe(&self.state.core, &self.effects) {
                let _ = writeln!(self.transcript, "wait: {what}");
                return found;
            }
            if Instant::now() >= deadline {
                let _ = writeln!(self.transcript, "TIMEOUT waiting for {what}");
                panic!(
                    "timed out waiting for {what}\n--- screen ---\n{}\n--- transcript ---\n{}",
                    self.screen(),
                    self.transcript
                );
            }
            self.pump();
        }
    }

    /// The focused pane as the GUI has decoded it, one line per row, trailing blanks trimmed.
    pub fn screen(&self) -> String {
        screen_of(&self.state.core)
    }

    /// `pane` as the GUI has decoded it, one line per row, trailing blanks trimmed.
    pub fn pane_screen(&self, pane: PaneId) -> String {
        pane_text(&self.state.core, pane)
    }

    /// Wait until the focused pane's screen satisfies `pred`.
    pub fn wait_screen(&mut self, what: &str, mut pred: impl FnMut(&str) -> bool) {
        self.wait_until(what, |core, _| pred(&screen_of(core)).then_some(()));
    }

    /// Wait until `pane`'s screen, read like [`Self::screen`], satisfies `pred`. The pane need
    /// not have focus.
    pub fn wait_pane(&mut self, pane: PaneId, what: &str, mut pred: impl FnMut(&str) -> bool) {
        self.wait_until(what, |core, _| pred(&pane_text(core, pane)).then_some(()));
    }

    /// Wait until a line of `pane` contains `text`. A line is one as in [`Self::wait_line`], so
    /// `text` may be wider than the pane.
    pub fn wait_pane_line(&mut self, pane: PaneId, what: &str, text: &str) {
        self.wait_until(what, |core, _| {
            logical_lines(core, pane)
                .iter()
                .any(|(_, line)| line.contains(text))
                .then_some(())
        });
    }

    /// Rewrite the GUI's config file and reload it, as the Wayland shell's file watcher does.
    pub fn edit_config(&mut self, toml: &str) {
        let _ = writeln!(self.transcript, "config file <<\n{toml}");
        std::fs::write(&self.state.core.config_path, toml).expect("write GUI config");
        self.state.core.reload_config(None);
        self.pump();
    }

    /// Have the window look for its config in the directory it is in, as one started without
    /// `--config` does.
    pub fn search_for_config(&mut self) {
        let dir = self.state.core.config_path.parent();
        self.state.core.config_dir = Some(dir.expect("config directory").to_path_buf());
        self.state.core.reload_config(None);
        self.pump();
    }

    /// Write `contents` to `rel` in the config's directory. If the platform watches that file
    /// (the GUI's last `WatchConfigFiles`), reload as the Wayland shell's watcher then does.
    /// Returns whether it did.
    pub fn write_config_file(&mut self, rel: &str, contents: &str) -> bool {
        let path = self
            .state
            .core
            .config_path
            .parent()
            .expect("config directory")
            .join(rel);
        let watched = self.watched_config_files.contains(&path);
        let _ = writeln!(
            self.transcript,
            "config file {rel} ({}) <<\n{contents}",
            if watched { "watched" } else { "not watched" }
        );
        write_file(&path, contents);
        if watched {
            self.state.core.reload_config(None);
            self.pump();
        }
        watched
    }

    /// The config files the platform watches.
    pub fn watched_config_files(&self) -> &[PathBuf] {
        &self.watched_config_files
    }

    /// Wait until some line of the focused pane, trimmed, equals `line` and the cursor has left
    /// it. A line is what the program printed: a row and the rows the terminal soft-wrapped it
    /// onto, so a line wider than the pane (a long temp path) still matches. The tty hands a
    /// line's text and its line break to the server separately, so a line can show complete
    /// while the cursor is still at its end, one row above where the next step expects it.
    pub fn wait_line(&mut self, line: &str) {
        let what = format!("a screen line {line:?}");
        self.wait_until(&what, |core, _| {
            let pane = core.focused_pane?;
            let cursor_row = core.frames.get(&pane)?.cursor.map(|c| c.y);
            logical_lines(core, pane)
                .iter()
                .any(|(rows, text)| {
                    text.trim() == line && !cursor_row.is_some_and(|row| rows.contains(&row))
                })
                .then_some(())
        });
    }

    /// Press and release one chord, e.g. `"ctrl+shift+h"`, `"tab"`, `"a"`, `"?"`.
    pub fn key(&mut self, chord: &str) {
        let _ = writeln!(self.transcript, "key {chord}");
        let (mods, key, utf8) = parse_chord(chord);
        self.press(mods, key, utf8);
        self.pump();
    }

    /// [`Self::key`], held long enough for the keyboard to repeat it.
    pub fn hold_key(&mut self, chord: &str) {
        let _ = writeln!(self.transcript, "hold {chord}");
        let (mods, key, utf8) = parse_chord(chord);
        let repeat = WireKeyAction::Repeat;
        self.press_as(
            mods,
            key,
            utf8,
            &[WireKeyAction::Press, repeat, repeat, repeat],
        );
        self.pump();
        self.press_as(mods, key, utf8, &[repeat, WireKeyAction::Release]);
        self.pump();
    }

    /// Press `chords` and then `chord` before the loop turns once, hold that until `done`, and let
    /// it repeat then.
    pub fn hold_key_until(
        &mut self,
        chords: &[&str],
        chord: &str,
        done: impl Fn(&AppCore) -> bool,
    ) {
        let _ = writeln!(self.transcript, "keys {chords:?}, hold {chord}");
        for chord in chords {
            let (mods, key, utf8) = parse_chord(chord);
            self.press(mods, key, utf8);
        }
        let (mods, key, utf8) = parse_chord(chord);
        self.press_as(mods, key, utf8, &[WireKeyAction::Press]);
        self.wait_until("a held key to do its work", |core, _| {
            done(core).then_some(())
        });
        let ending = [WireKeyAction::Repeat, WireKeyAction::Release];
        self.press_as(mods, key, utf8, &ending);
        self.pump();
    }

    /// Press `chords` one after another before the loop turns once: a user faster than any
    /// server's answer.
    pub fn keys_in_one_turn(&mut self, chords: &[&str]) {
        for chord in chords {
            let _ = writeln!(self.transcript, "key {chord} (same turn)");
            let (mods, key, utf8) = parse_chord(chord);
            self.press(mods, key, utf8);
        }
        self.pump();
    }

    /// Before the first text typed into a pane, wait for its shell's first prompt. A pane
    /// exists before its shell is running, and what is typed until then is echoed by the tty
    /// and run later with its output on the prompt's own row, where no scenario looks for it.
    /// On a loaded machine the shell can take that long.
    fn wait_for_shell(&mut self) {
        let Some(pane) = self.state.core.focused_pane else {
            return;
        };
        if self.shells_ready.contains(&pane) {
            return;
        }
        self.wait_prompt();
        self.shells_ready.insert(pane);
    }

    /// Wait until the focused pane's cursor is at a shell prompt. Use it between two commands
    /// when the second one's output is waited for with [`Self::wait_line`]: the first one's
    /// output shows before the shell is back at its prompt, and a command typed in between
    /// prints on the prompt's own row. Wait for something of the first command before this,
    /// or the prompt it was typed at is the one found.
    pub fn wait_prompt(&mut self) {
        self.wait_until("a shell prompt", |core, _| {
            at_shell_prompt(core, core.focused_pane?).then_some(())
        });
    }

    /// Type text on a US keyboard; `\n` is Enter.
    pub fn type_text(&mut self, text: &str) {
        self.wait_for_shell();
        self.type_in_program(text);
    }

    /// Type a line that a shell runs, and wait until it is back at a new prompt and reads keys
    /// again. Until then the terminal has some of them for itself, such as Ctrl+R.
    pub fn run_line(&mut self, line: &str) {
        self.type_text(line);
        let last = line.lines().last().unwrap_or(line);
        // Compared without whitespace: a long line wraps, and where it does depends on the
        // length of the paths in it, so the break may fall anywhere in its end.
        let solid =
            |text: &str| -> String { text.chars().filter(|c| !c.is_whitespace()).collect() };
        let last = solid(last);
        let end: String = last.chars().skip(last.chars().count().max(8) - 8).collect();
        self.wait_until("the line to be echoed", |core, _| {
            solid(&screen_of(core)).ends_with(&end).then_some(())
        });
        self.type_in_program("\n");
        self.wait_prompt();
    }

    /// [`Self::type_text`] into a program that is not a shell (an editor, a TUI): typed at once,
    /// with no shell prompt to wait for.
    pub fn type_in_program(&mut self, text: &str) {
        let _ = writeln!(self.transcript, "type {text:?}");
        for ch in text.chars() {
            if ch == '\n' {
                self.press(InputMods::default(), Key::Enter, None);
                continue;
            }
            let (key, shift) =
                us_key(ch).unwrap_or_else(|| panic!("no US key types {ch:?}; use `key`"));
            let mods = InputMods {
                shift,
                ..InputMods::default()
            };
            self.press(mods, key, Some(ch));
        }
        self.pump();
    }

    /// Type `text` as an input method does: all of it at once, and as no key of the keyboard.
    pub fn insert_text(&mut self, text: &str) {
        let _ = writeln!(self.transcript, "insert {text:?}");
        let input = KeyInput::new(Key::Unidentified, None, Some(text.to_string()));
        let core = &mut self.state.core;
        core.handle_key_tagged(input, WireKeyAction::Press, "(headless)");
        self.pump();
    }

    /// The window gains or loses keyboard focus.
    pub fn set_focus(&mut self, focused: bool) {
        let _ = writeln!(self.transcript, "focus {focused}");
        self.state.core.on_focus(focused);
        self.pump();
    }

    /// Deliver an asynchronous reply from the `iskra projects` worker, run for the shown server.
    pub fn deliver_project_event(&mut self, ev: crate::projects::ProjectWorkerEvent) {
        let _ = writeln!(self.transcript, "project_event {ev:?}");
        let server = self.state.core.servers.shown;
        self.state.core.handle_project_worker_event(server, ev);
        self.pump();
    }

    /// The user picked `action` on notification `id` ("default" is a click on its body).
    pub fn notification_action(&mut self, id: u32, action: &str) {
        let _ = writeln!(self.transcript, "notification {id} action {action}");
        self.state
            .core
            .handle_notifier_event(NotifierEvent::Action {
                id,
                key: action.to_string(),
            });
        self.pump();
    }

    /// Row and first column, in the focused pane, where the last line that reads `line` once
    /// trimmed starts (a line as in [`Self::wait_line`]). Fails the test if there is none; wait
    /// for the line first.
    pub fn locate_line(&self, line: &str) -> (u16, u16) {
        let lines = self
            .state
            .core
            .focused_pane
            .map(|pane| logical_lines(&self.state.core, pane))
            .unwrap_or_default();
        let (rows, text) = lines
            .iter()
            .rfind(|(_, text)| text.trim() == line)
            .unwrap_or_else(|| panic!("no screen line {line:?}\n{}", self.screen()));
        let col = text.chars().take_while(|c| *c == ' ').count();
        (*rows.start(), col as u16)
    }

    /// Answer pastes only on [`Self::release_pastes`], as a slow clipboard owner would.
    pub fn hold_pastes(&mut self) {
        let _ = writeln!(self.transcript, "hold pastes");
        self.held_pastes = Some(Vec::new());
    }

    /// Answer the pastes held since [`Self::hold_pastes`] with the clipboard, and answer the
    /// next ones at once again.
    pub fn release_pastes(&mut self) {
        let _ = writeln!(self.transcript, "release pastes");
        for target in self.held_pastes.take().unwrap_or_default() {
            let pasted = self.clipboard.clone();
            self.state.core.on_paste(target, pasted);
        }
        self.pump();
    }

    fn resolve_tunnel(&self, host: &str) -> Result<TunnelReady, TunnelError> {
        match (self.unreachable.get(host), self.hosts.get(host)) {
            (Some(err), _) => Err(err.clone()),
            (None, Some(remote)) => Ok(TunnelReady {
                socket: remote.socket().to_path_buf(),
                target: RemoteTarget {
                    host: host.to_string(),
                    control: remote.dir().join("ssh.ctl"),
                    ssh: "ssh".to_string(),
                    remote_bin: "iskra".to_string(),
                },
            }),
            (None, None) => Err(TunnelError::Unreachable(format!(
                "ssh: Could not resolve hostname {host}: Name or service not known"
            ))),
        }
    }

    /// Hold `OpenTunnel` outcomes until [`Self::release_tunnels`], capturing what ssh would have
    /// returned when the attempt began.
    pub fn hold_tunnels(&mut self) {
        let _ = writeln!(self.transcript, "hold tunnels");
        self.held_tunnels = Some(Vec::new());
    }

    /// Deliver the `OpenTunnel` outcomes held since [`Self::hold_tunnels`], and answer the next
    /// ones at once again.
    pub fn release_tunnels(&mut self) {
        self.release_tunnels_without_pump();
        self.pump();
    }

    /// Deliver held `OpenTunnel` outcomes without pumping the loop yet, leaving any resulting
    /// `SwitchSession` in flight so a test can inject input before `Attached` arrives.
    pub fn release_tunnels_without_pump(&mut self) {
        let _ = writeln!(self.transcript, "release tunnels");
        for (server, result) in self.held_tunnels.take().unwrap_or_default() {
            self.state.core.tunnel_opened(server, result);
        }
        self.run_effects();
        self.state.core.flush_servers();
    }

    /// Another program put `pasted` on the clipboard, as a file manager does with copied files.
    pub fn copy_elsewhere(&mut self, pasted: Pasted) {
        let _ = writeln!(self.transcript, "clipboard {pasted:?}");
        self.clipboard = pasted;
    }

    /// Drop `pasted`, dragged from another program, on the first cell of `pane`.
    pub fn drop_on(&mut self, pane: PaneId, pasted: Pasted) {
        let _ = writeln!(self.transcript, "drop {pasted:?} on pane {}", pane.0);
        let (x, y) = self.cell_center_in(pane, 0, 0);
        self.state.core.on_drop(x, y, pasted);
        self.pump();
    }

    /// Centre of a cell of the focused pane, in the logical pixels pointer events use.
    fn cell_center(&self, row: u16, col: u16) -> (f64, f64) {
        let pane = self.state.core.focused_pane.expect("a focused pane");
        self.cell_center_in(pane, row, col)
    }

    fn cell_center_in(&self, pane: PaneId, row: u16, col: u16) -> (f64, f64) {
        let core = &self.state.core;
        let (x0, y0, _, _) = core.pane_origin_and_size(pane).expect("pane geometry");
        let m = core.text.metrics();
        let scale = f64::from(core.scale.factor());
        let x = f64::from(x0) + (f64::from(col) + 0.5) * f64::from(m.width);
        // Scene space starts under the title bar; surface space includes it.
        let y = f64::from(y0)
            + f64::from(core.decorations().titlebar_h)
            + (f64::from(row) + 0.5) * f64::from(m.height);
        (x / scale, y / scale)
    }

    /// One pointer event over a cell of the focused pane.
    pub fn pointer(&mut self, row: u16, col: u16, kind: PointerKind) {
        let (x, y) = self.cell_center(row, col);
        self.state.core.on_pointer(&PointerInput { x, y, kind });
        self.run_effects();
    }

    /// Left-click a point given in scene pixels (physical, below the title bar), as the
    /// renderer and `AppCore::pane_geom` place things.
    pub fn click_scene_px(&mut self, x: f32, y: f32) {
        let _ = writeln!(self.transcript, "click at scene ({x}, {y}) px");
        let core = &self.state.core;
        let scale = f64::from(core.scale.factor());
        let x = f64::from(x) / scale;
        let y = (f64::from(y) + f64::from(core.decorations().titlebar_h)) / scale;
        for kind in [
            PointerKind::Motion,
            PointerKind::Press(PointerButton::Left),
            PointerKind::Release(PointerButton::Left),
        ] {
            self.state.core.on_pointer(&PointerInput { x, y, kind });
            self.run_effects();
        }
        self.pump();
    }

    /// Press the left button at scene pixels `from`, move through `to`, and release.
    pub fn drag_scene_px(&mut self, from: (f32, f32), to: (f32, f32)) {
        let _ = writeln!(
            self.transcript,
            "drag scene ({}, {}) -> ({}, {}) px",
            from.0, from.1, to.0, to.1
        );
        let to_logical = |core: &AppCore, (px, py): (f32, f32)| -> (f64, f64) {
            let scale = f64::from(core.scale.factor());
            (
                f64::from(px) / scale,
                (f64::from(py) + f64::from(core.decorations().titlebar_h)) / scale,
            )
        };
        let (x0, y0) = to_logical(&self.state.core, from);
        let (x1, y1) = to_logical(&self.state.core, to);
        let mid = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
        for (x, y, kind) in [
            (x0, y0, PointerKind::Motion),
            (x0, y0, PointerKind::Press(PointerButton::Left)),
            (mid.0, mid.1, PointerKind::Motion),
            (x1, y1, PointerKind::Motion),
            (x1, y1, PointerKind::Release(PointerButton::Left)),
        ] {
            self.state.core.on_pointer(&PointerInput { x, y, kind });
            self.run_effects();
        }
        self.pump();
    }

    /// Hold `mods`, with the pointer over a cell of the focused pane, until the next click.
    pub fn hover(&mut self, row: u16, col: u16, mods: InputMods) {
        let _ = writeln!(self.transcript, "hover row {row} col {col} {mods:?}");
        self.state.core.on_modifiers(mods);
        self.pointer(row, col, PointerKind::Motion);
        self.pump();
    }

    /// Left-click a cell of the focused pane `times` in a row, holding `mods`.
    pub fn click(&mut self, row: u16, col: u16, times: u8, mods: InputMods) {
        let _ = writeln!(
            self.transcript,
            "click x{times} row {row} col {col} {mods:?}"
        );
        self.state.core.on_modifiers(mods);
        self.pointer(row, col, PointerKind::Motion);
        for _ in 0..times {
            self.pointer(row, col, PointerKind::Press(PointerButton::Left));
            self.pointer(row, col, PointerKind::Release(PointerButton::Left));
        }
        self.state.core.on_modifiers(InputMods::default());
        self.pump();
    }

    /// Press the left button on one cell of the focused pane, move to another on the same
    /// row, and release, holding `mods`.
    pub fn drag(&mut self, row: u16, from_col: u16, to_col: u16, mods: InputMods) {
        let _ = writeln!(
            self.transcript,
            "drag row {row} col {from_col} -> {to_col} {mods:?}"
        );
        self.state.core.on_modifiers(mods);
        self.pointer(row, from_col, PointerKind::Motion);
        self.pointer(row, from_col, PointerKind::Press(PointerButton::Left));
        let step: i32 = if to_col >= from_col { 1 } else { -1 };
        let mut col = i32::from(from_col);
        while col != i32::from(to_col) {
            col += step;
            self.pointer(row, col as u16, PointerKind::Motion);
        }
        self.pointer(row, to_col, PointerKind::Release(PointerButton::Left));
        self.state.core.on_modifiers(InputMods::default());
        self.pump();
    }

    /// Turn the wheel over a cell of the focused pane; negative `steps` scroll back.
    pub fn scroll(&mut self, row: u16, col: u16, steps: i32) {
        let pane = self.state.core.focused_pane.expect("a focused pane");
        self.scroll_in(pane, row, col, steps);
    }

    /// [`Self::scroll`] over a cell of `pane`, focused or not.
    pub fn scroll_in(&mut self, pane: PaneId, row: u16, col: u16, steps: i32) {
        let _ = writeln!(
            self.transcript,
            "scroll {steps} in pane {} at row {row} col {col}",
            pane.0
        );
        let vertical = AxisInput {
            absolute: f64::from(steps) * 15.0,
            discrete: steps,
            ..AxisInput::default()
        };
        self.scroll_axis(pane, row, col, vertical);
    }

    /// One scroll event as a touchpad sends it: a few pixels, no clicks.
    pub fn scroll_px(&mut self, row: u16, col: u16, absolute: f64) {
        let pane = self.state.core.focused_pane.expect("a focused pane");
        let _ = writeln!(
            self.transcript,
            "scroll {absolute}px at row {row} col {col}"
        );
        let vertical = AxisInput {
            absolute,
            ..AxisInput::default()
        };
        self.scroll_axis(pane, row, col, vertical);
    }

    fn scroll_axis(&mut self, pane: PaneId, row: u16, col: u16, vertical: AxisInput) {
        let (x, y) = self.cell_center_in(pane, row, col);
        let kind = PointerKind::Axis {
            horizontal: AxisInput::default(),
            vertical,
        };
        self.state.core.on_pointer(&PointerInput { x, y, kind });
        self.run_effects();
        self.pump();
    }

    /// Press and release `key` with `mods` held, as a Wayland compositor reports it: each
    /// modifier is a key of its own, pressed before the modifier state that includes it and
    /// released before the state that drops it.
    fn press(&mut self, mods: InputMods, key: Key, ch: Option<char>) {
        self.press_as(
            mods,
            key,
            ch,
            &[WireKeyAction::Press, WireKeyAction::Release],
        );
    }

    fn press_as(&mut self, mods: InputMods, key: Key, ch: Option<char>, actions: &[WireKeyAction]) {
        // Each held modifier's key, and the modifier state once it is down.
        let mut held: Vec<(Key, InputMods)> = Vec::new();
        let mut state = InputMods::default();
        for (on, modifier, set) in [
            (
                mods.ctrl,
                Key::ControlLeft,
                (|m| m.ctrl = true) as fn(&mut InputMods),
            ),
            (mods.alt, Key::AltLeft, |m| m.alt = true),
            (mods.shift, Key::ShiftLeft, |m| m.shift = true),
            (mods.logo, Key::MetaLeft, |m| m.logo = true),
        ] {
            if on {
                set(&mut state);
                held.push((modifier, state));
            }
        }
        let core = &mut self.state.core;
        let modifier_key =
            |modifier, action| compositor_key(InputMods::default(), modifier, None, action);
        for &(modifier, down) in &held {
            let press = WireKeyAction::Press;
            core.handle_key_tagged(modifier_key(modifier, press), press, "(headless)");
            core.on_modifiers(down);
        }
        for &action in actions {
            let input = compositor_key(mods, key, ch, action);
            core.handle_key_tagged(input, action, "(headless)");
        }
        for i in (0..held.len()).rev() {
            let (modifier, _) = held[i];
            let release = WireKeyAction::Release;
            core.handle_key_tagged(modifier_key(modifier, release), release, "(headless)");
            let up = i
                .checked_sub(1)
                .map_or_else(InputMods::default, |j| held[j].1);
            core.on_modifiers(up);
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = writeln!(self.transcript, "--- final screen ---\n{}", self.screen());
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target")));
        let dir = target.join("e2e").join(&self.name);
        if std::fs::create_dir_all(&dir).is_ok() {
            let _ = std::fs::write(dir.join("transcript.txt"), &self.transcript);
        }
    }
}

/// Read `server`'s connection when it has something, as the Wayland shell does. The source owns
/// a duplicate of the descriptor, so it stays valid until the source goes.
fn watch_server(
    handle: &LoopHandle<'static, State>,
    core: &AppCore,
    sources: &mut HashMap<ServerId, RegistrationToken>,
    server: ServerId,
) {
    if let Some(token) = sources.remove(&server) {
        handle.remove(token);
    }
    let Some(fd) = core.server_fd(server) else {
        return;
    };
    // SAFETY: `fd` is the connection `core` holds open right now; it is only duplicated.
    let owned: OwnedFd = unsafe { BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .expect("duplicate the server connection");
    let source = Generic::new(owned, Interest::READ, Mode::Level);
    let token = handle
        .insert_source(source, move |_, _, st: &mut State| {
            Ok(if st.core.read_server(server) {
                PostAction::Continue
            } else {
                st.sources.remove(&server);
                PostAction::Remove
            })
        })
        .expect("server socket source");
    sources.insert(server, token);
}

fn write_file(path: &std::path::Path, contents: &str) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).expect("create the config directory");
    }
    std::fs::write(path, contents).expect("write a config file");
}

fn server_log_path(server: &TestServer) -> PathBuf {
    server
        .dir()
        .join(iskra_proto::logs::server_log_file_name(server.socket()))
}

fn screen_of(core: &AppCore) -> String {
    core.focused_pane
        .map(|pane| pane_text(core, pane))
        .unwrap_or_default()
}

fn pane_text(core: &AppCore, pane: PaneId) -> String {
    let Some(frame) = core.frames.get(&pane) else {
        return String::new();
    };
    let mut out = String::new();
    for row in 0..frame.rows {
        out.push_str(row_text(frame, row).trim_end());
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out
}

/// The pane's lines as the program printed them, each with the rows it covers: a row, then
/// the rows the terminal soft-wrapped it onto. Blanks at the end of a row that wrapped are in
/// the middle of the line and stay; those at the end of the line go.
fn logical_lines(core: &AppCore, pane: PaneId) -> Vec<(std::ops::RangeInclusive<u16>, String)> {
    let Some(frame) = core.frames.get(&pane) else {
        return Vec::new();
    };
    let mut lines: Vec<(std::ops::RangeInclusive<u16>, String)> = Vec::new();
    for row in 0..frame.rows {
        let text = row_text(frame, row);
        match lines.last_mut() {
            Some((rows, line)) if frame.row_continues_previous(row) => {
                *rows = *rows.start()..=row;
                line.push_str(&text);
            }
            _ => lines.push((row..=row, text)),
        }
    }
    for (_, line) in &mut lines {
        line.truncate(line.trim_end().len());
    }
    lines
}

/// Row `row` of `frame` as text, every cell of it: a blank cell is a space.
fn row_text(frame: &iskra_vt::Frame, row: u16) -> String {
    let mut line = String::new();
    for col in 0..frame.cols {
        match frame.cell(row, col).map(|c| c.text.as_str()) {
            Some(text) if !text.is_empty() => line.push_str(text),
            _ => line.push(' '),
        }
    }
    line
}

/// Whether `pane`'s cursor sits right after a `/bin/sh` prompt (`$ `, or `# ` as root).
fn at_shell_prompt(core: &AppCore, pane: PaneId) -> bool {
    let Some(frame) = core.frames.get(&pane) else {
        return false;
    };
    let Some(cursor) = frame.cursor else {
        return false;
    };
    let before: String = (0..cursor.x)
        .map(
            |col| match frame.cell(cursor.y, col).map(|c| c.text.as_str()) {
                Some(text) if !text.is_empty() => text,
                _ => " ",
            },
        )
        .collect();
    before.ends_with("$ ") || before.ends_with("# ")
}

/// What the Wayland shell (`wayland/keys.rs`) makes of the key a US layout has at `key`, where it
/// is for `ch` with the Shift state in `mods`.
fn compositor_key(mods: InputMods, key: Key, ch: Option<char>, action: WireKeyAction) -> KeyInput {
    let layout_char = ch.filter(|c| !mods.shift || c.is_alphabetic());
    let text = (action != WireKeyAction::Release).then(|| xkb_text(mods, key, ch));
    KeyInput {
        ctrl_char: ch.filter(|c| matches!(c, ' '..='~')),
        ..KeyInput::new(key, layout_char, text)
    }
}

/// The text libxkbcommon gives for a key, empty when it types nothing. Alt and Super do not
/// change it; Ctrl makes a control character where there is one.
fn xkb_text(mods: InputMods, key: Key, ch: Option<char>) -> String {
    let typed = match key {
        Key::Enter => Some('\r'),
        Key::Tab if !mods.shift => Some('\t'),
        Key::Escape => Some('\x1b'),
        Key::Backspace => Some('\x08'),
        Key::Delete => Some('\x7f'),
        _ => ch,
    };
    let text = typed.map(|c| match c {
        '@'..='~' | ' ' if mods.ctrl => char::from(c as u8 & 0x1f),
        '2' if mods.ctrl => '\0',
        '3'..='7' if mods.ctrl => char::from(c as u8 - b'3' + 0x1b),
        '8' if mods.ctrl => '\x7f',
        '/' if mods.ctrl => '\x1f',
        c => c,
    });
    text.map(String::from).unwrap_or_default()
}

/// `"ctrl+shift+h"` → modifiers, physical key and the character it is for, whatever Ctrl or Alt
/// make of it (none for a named key).
fn parse_chord(chord: &str) -> (InputMods, Key, Option<char>) {
    let mut mods = InputMods::default();
    // Handle literal `+` ("+") and modified `+` ("ctrl++", "ctrl+shift++") without producing
    // spurious empty modifier tokens.
    let (mods_part, key_tok) = if chord == "+" {
        ("", "+")
    } else if let Some(prefix) = chord.strip_suffix("++") {
        (prefix, "+")
    } else if let Some((prefix, key)) = chord.rsplit_once('+') {
        (prefix, key)
    } else {
        ("", chord)
    };
    assert!(!key_tok.is_empty(), "empty chord {chord:?}");
    if !mods_part.is_empty() {
        for part in mods_part.split('+') {
            match part {
                "ctrl" => mods.ctrl = true,
                "alt" => mods.alt = true,
                "shift" => mods.shift = true,
                "logo" | "super" => mods.logo = true,
                other => panic!("unknown modifier {other:?} in chord {chord:?}"),
            }
        }
    }
    let named = match key_tok {
        "enter" => Some(Key::Enter),
        "tab" => Some(Key::Tab),
        "escape" | "esc" => Some(Key::Escape),
        "backspace" => Some(Key::Backspace),
        "delete" => Some(Key::Delete),
        "insert" => Some(Key::Insert),
        "up" => Some(Key::ArrowUp),
        "down" => Some(Key::ArrowDown),
        "left" => Some(Key::ArrowLeft),
        "right" => Some(Key::ArrowRight),
        "page_up" => Some(Key::PageUp),
        "page_down" => Some(Key::PageDown),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        _ => None,
    };
    if let Some(key) = named {
        return (mods, key, None);
    }
    if key_tok == "space" {
        return (mods, Key::Space, Some(' '));
    }
    let mut chars = key_tok.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        panic!("unknown key {key_tok:?} in chord {chord:?}");
    };
    let (key, needs_shift) =
        us_key(ch).unwrap_or_else(|| panic!("no US key for {ch:?} in chord {chord:?}"));
    mods.shift |= needs_shift;
    let shifted = (' '..='~').find(|c| us_key(*c) == Some((key, true)));
    let typed = shifted.filter(|_| mods.shift).unwrap_or(ch);
    (mods, key, Some(typed))
}

/// The US-layout key that types `ch`, and whether it needs Shift.
fn us_key(ch: char) -> Option<(Key, bool)> {
    const LETTERS: [Key; 26] = [
        Key::KeyA,
        Key::KeyB,
        Key::KeyC,
        Key::KeyD,
        Key::KeyE,
        Key::KeyF,
        Key::KeyG,
        Key::KeyH,
        Key::KeyI,
        Key::KeyJ,
        Key::KeyK,
        Key::KeyL,
        Key::KeyM,
        Key::KeyN,
        Key::KeyO,
        Key::KeyP,
        Key::KeyQ,
        Key::KeyR,
        Key::KeyS,
        Key::KeyT,
        Key::KeyU,
        Key::KeyV,
        Key::KeyW,
        Key::KeyX,
        Key::KeyY,
        Key::KeyZ,
    ];
    const DIGITS: [Key; 10] = [
        Key::Digit0,
        Key::Digit1,
        Key::Digit2,
        Key::Digit3,
        Key::Digit4,
        Key::Digit5,
        Key::Digit6,
        Key::Digit7,
        Key::Digit8,
        Key::Digit9,
    ];
    Some(match ch {
        'a'..='z' => (LETTERS[(ch as u8 - b'a') as usize], false),
        'A'..='Z' => (LETTERS[(ch as u8 - b'A') as usize], true),
        '0'..='9' => (DIGITS[(ch as u8 - b'0') as usize], false),
        ' ' => (Key::Space, false),
        ')' => (Key::Digit0, true),
        '!' => (Key::Digit1, true),
        '@' => (Key::Digit2, true),
        '#' => (Key::Digit3, true),
        '$' => (Key::Digit4, true),
        '%' => (Key::Digit5, true),
        '^' => (Key::Digit6, true),
        '&' => (Key::Digit7, true),
        '*' => (Key::Digit8, true),
        '(' => (Key::Digit9, true),
        '`' => (Key::Backquote, false),
        '~' => (Key::Backquote, true),
        '-' => (Key::Minus, false),
        '_' => (Key::Minus, true),
        '=' => (Key::Equal, false),
        '+' => (Key::Equal, true),
        '[' => (Key::BracketLeft, false),
        '{' => (Key::BracketLeft, true),
        ']' => (Key::BracketRight, false),
        '}' => (Key::BracketRight, true),
        '\\' => (Key::Backslash, false),
        '|' => (Key::Backslash, true),
        ';' => (Key::Semicolon, false),
        ':' => (Key::Semicolon, true),
        '\'' => (Key::Quote, false),
        '"' => (Key::Quote, true),
        ',' => (Key::Comma, false),
        '<' => (Key::Comma, true),
        '.' => (Key::Period, false),
        '>' => (Key::Period, true),
        '/' => (Key::Slash, false),
        '?' => (Key::Slash, true),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_chord_handles_literal_plus_keys() {
        let (mods, key, ch) = parse_chord("ctrl++");
        assert!(mods.ctrl);
        assert!(mods.shift);
        assert_eq!(key, Key::Equal);
        assert_eq!(ch, Some('+'));

        let (mods, key, ch) = parse_chord("+");
        assert!(!mods.ctrl);
        assert!(mods.shift);
        assert_eq!(key, Key::Equal);
        assert_eq!(ch, Some('+'));
    }

    #[test]
    fn a_chord_comes_with_the_text_xkb_gives_it() {
        for (chord, text) in [
            ("a", "a"),
            ("shift+a", "A"),
            ("shift+1", "!"),
            ("alt+a", "a"),
            ("ctrl+b", "\x02"),
            ("ctrl+shift+b", "\x02"),
            ("ctrl+/", "\x1f"),
            ("enter", "\r"),
            ("backspace", "\x08"),
            ("shift+tab", ""),
            ("left", ""),
        ] {
            let (mods, key, ch) = parse_chord(chord);
            let pressed = compositor_key(mods, key, ch, WireKeyAction::Press);
            assert_eq!(pressed.utf8.as_deref(), Some(text), "{chord}");
            let released = compositor_key(mods, key, ch, WireKeyAction::Release);
            assert_eq!(released.utf8, None, "{chord}");
        }
    }
}
