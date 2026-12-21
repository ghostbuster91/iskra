//! What every window shell does the same way: read the command line and the config, reach the
//! server, start the [`AppCore`], and carry out the effects that need no window system.
//!
//! The Wayland shell (`wayland/`) and the AppKit shell (`macos/`) each own their window, their
//! event loop and the effects that touch the desktop.

use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iskra_config::{Config, ConfigFormat, default_config_path, searched_config_dir};
use iskra_gui::agent_cli::{self, AgentCliDone, CliRunner, LayoutApplied};
use iskra_gui::app::{
    AgentSendPrepared, AppCore, AppInit, ThemeWorkerEvent, Toast, initial_window_title,
};
use iskra_gui::client::{ServerClient, find_sibling_binary};
use iskra_gui::links;
use iskra_gui::notify::Notification;
use iskra_gui::platform::{CursorIcon, LoopSender, PasteTarget, PlatformEffect, WindowOp};
use iskra_gui::projects::{self, ProjectWorkerEvent};
use iskra_gui::servers::{self, ServerId, TunnelError, TunnelReady};
use iskra_gui::staging;
use iskra_lua::LuaRuntime;
use iskra_proto::logs::{self, StderrLog};
use iskra_proto::remote::RemoteTarget;
use iskra_proto::{PaneId, daemons, default_socket_dir, own_socket_path};

/// Everything decided before there is a window.
pub struct Startup {
    /// Our own log when nobody watches `stderr` (ADR-0021).
    pub log: Option<StderrLog>,
    pub session_name: String,
    pub socket_path: PathBuf,
    pub config_path: PathBuf,
    pub config: Config,
    /// Where the config was looked for, when no file was named.
    config_dir: Option<PathBuf>,
    config_files: Vec<PathBuf>,
    /// The server lives on this host, reached through `iskra remote` (ADR-0014).
    pub remote: Option<RemoteTarget>,
    lua: Option<LuaRuntime>,
    initial_toast: Option<Toast>,
    send_server_config: bool,
}

impl Startup {
    /// Set up logging, then read the command line and the config it names.
    pub fn from_env() -> Self {
        // A launcher's `stderr` is read by nobody; ours goes to a file then (ADR-0021). A panic
        // is recorded in that file even when `stderr` stays where it is.
        let log = logs::redirect_unwatched_stderr(logs::gui_log_path());
        match &log {
            Some(_) => {
                logs::install_panic_hook("iskra-gui", None);
                logs::announce("iskra-gui");
            }
            None => logs::install_panic_hook("iskra-gui", logs::gui_log_path()),
        }

        let (session_name, socket_path, config_path, explicit_config) = parse_args();
        let (config, lua, config_files, initial_toast) =
            match iskra_lua::load_config_file(&config_path) {
                Ok(loaded) => {
                    for w in &loaded.warnings {
                        eprintln!("iskra-gui config warning ({}): {w}", config_path.display());
                    }
                    (loaded.config, loaded.runtime, loaded.files, None)
                }
                Err(err) => {
                    eprintln!("iskra-gui config error ({}): {err}", config_path.display());
                    (
                        Config::default(),
                        None,
                        err.files,
                        Some(Toast {
                            title: "Config error".to_string(),
                            body: err.message,
                            expires_at: Instant::now() + Duration::from_secs(5),
                        }),
                    )
                }
            };
        // The server may not have read this config (named explicitly) or cannot (a
        // `config.lua`, ADR-0022). A config that failed to load is left out: its defaults would
        // replace whatever the server has.
        let send_server_config = initial_toast.is_none()
            && (explicit_config || ConfigFormat::of(&config_path) == ConfigFormat::Lua);
        let config_dir = match explicit_config {
            true => None,
            false => searched_config_dir(),
        };
        Self {
            log,
            session_name,
            socket_path,
            config_path,
            config,
            config_dir,
            config_files,
            remote: RemoteTarget::from_env(),
            lua,
            initial_toast,
            send_server_config,
        }
    }

    /// The window's title until the server names the session.
    pub fn window_title(&self) -> String {
        initial_window_title(
            &self.session_name,
            self.remote.as_ref().map(|r| r.host.as_str()),
        )
    }

    /// How `iskra` CLI work for the home server runs (Slice 8F): here against its socket, or on
    /// the remote host when attached through `iskra remote` (ADR-0014).
    fn cli_runner(&self) -> CliRunner {
        match &self.remote {
            Some(r) => CliRunner::Remote(r.clone()),
            None => CliRunner::Local {
                cli: find_sibling_binary("iskra"),
                socket: self.socket_path.clone(),
            },
        }
    }

    /// Connect to the server (starting a local one if need be) and attach. Exits the process
    /// when there is no server to talk to.
    pub fn start_core(
        self,
        agent_send_tx: LoopSender<AgentSendPrepared>,
        theme_events_tx: LoopSender<ThemeWorkerEvent>,
    ) -> (AppCore, Housekeeping) {
        // Through `iskra remote` the server lives on another host: never start a local one
        // there.
        let client = match &self.remote {
            Some(r) => ServerClient::connect(&self.socket_path).unwrap_or_else(|e| {
                eprintln!(
                    "iskra-gui: cannot reach iskra-server on {} through {}: {e}",
                    r.host,
                    self.socket_path.display()
                );
                std::process::exit(1);
            }),
            None => ServerClient::connect_or_spawn(&self.socket_path)
                .expect("connect to or spawn iskra-server"),
        };
        let runner = self.cli_runner();
        // After an upgrade the previous daemon keeps its sessions on its own socket (ADR-0016).
        let initial_toast = self.initial_toast.or_else(|| {
            if self.remote.is_some() {
                return None;
            }
            let probes = daemons::probe_others(
                &default_socket_dir(),
                &self.socket_path,
                daemons::PROBE_TIMEOUT,
            );
            daemons::others_summary(&probes, &self.socket_path).map(|summary| Toast {
                title: "Sessions on another iskra-server".to_string(),
                body: format!("{summary}. `iskra daemons` lists them, with how to attach or stop."),
                expires_at: Instant::now() + Duration::from_secs(12),
            })
        });
        let core = AppCore::start(AppInit {
            config: self.config,
            lua: self.lua,
            config_path: self.config_path,
            config_dir: self.config_dir,
            config_files: self.config_files,
            send_server_config: self.send_server_config,
            client,
            socket: self.socket_path.clone(),
            runner,
            session_name: self.session_name,
            remote_host: self.remote.as_ref().map(|r| r.host.clone()),
            // A remote daemon's log is on its own host.
            server_log: match &self.remote {
                Some(_) => None,
                None => logs::server_log_path(&self.socket_path),
            },
            initial_toast,
            agent_send_tx,
            theme_events_tx,
        })
        .expect("attach to iskra-server");
        let housekeeping = Housekeeping {
            log: self.log,
            last_log_check: Instant::now(),
        };
        (core, housekeeping)
    }
}

/// A result a worker thread hands back to the thread that owns the [`AppCore`].
pub enum WorkerEvent {
    AgentCli(AgentCliDone),
    /// How an `iskra layout-apply` run for a server ended.
    LayoutApplied(ServerId, LayoutApplied),
    /// How an `iskra projects` run for a server ended.
    Project(ServerId, ProjectWorkerEvent),
    /// How `iskra remote <host> --detach --batch` for a server ended (ADR-0029).
    Tunnel(ServerId, Result<TunnelReady, TunnelError>),
    /// A paste made files by `staging::stage` (ADR-0032): the pane it is for, and the text to
    /// paste or why there is none.
    PasteStaged(ServerId, PaneId, Result<String, String>),
    AgentSend(AgentSendPrepared),
    Theme(ThemeWorkerEvent),
    /// A link the desktop did not open: `(url, reason)`.
    LinkFailed(String, String),
}

impl WorkerEvent {
    pub fn deliver(self, core: &mut AppCore) {
        match self {
            Self::AgentCli(done) => core.handle_agent_cli_done(done),
            Self::LayoutApplied(server, done) => core.layout_applied(server, done),
            Self::Project(server, ev) => core.handle_project_worker_event(server, ev),
            Self::Tunnel(server, result) => core.tunnel_opened(server, result),
            Self::PasteStaged(server, pane, staged) => core.paste_staged(server, pane, staged),
            Self::AgentSend(done) => core.handle_agent_send_prepared(done),
            Self::Theme(ev) => core.handle_theme_worker_event(ev),
            Self::LinkFailed(url, reason) => core.link_open_failed(url, &reason),
        }
    }
}

/// A [`PlatformEffect`] that [`Workers`] leaves to the shell, which carries it out with its own
/// window, clipboard, notifier and event loop. Each is as the variant of that name.
pub enum ShellEffect {
    SetTitle(String),
    SetCursor(CursorIcon),
    SetClipboard(String),
    RequestPaste(PasteTarget),
    Notify(Notification),
    /// The AppKit shell has no way to close a notification, so it never reads the id.
    CloseNotification(#[cfg_attr(target_os = "macos", allow(dead_code))] u32),
    Window(WindowOp),
    WatchConfigFiles(Vec<PathBuf>),
    WatchServer(ServerId),
    UnwatchServer(ServerId),
}

/// Runs `iskra` CLI children, each the way the server it is for wants it
/// ([`AppCore::runner`]). Their outcomes come back as [`WorkerEvent`]s through `events`, which
/// must wake the shell's event loop.
pub struct Workers {
    events: LoopSender<WorkerEvent>,
}

impl Workers {
    pub fn new(events: LoopSender<WorkerEvent>) -> Self {
        Self { events }
    }

    /// The sending halves [`Startup::start_core`] takes.
    pub fn core_senders(&self) -> (LoopSender<AgentSendPrepared>, LoopSender<ThemeWorkerEvent>) {
        let (send, theme) = (self.events.clone(), self.events.clone());
        (
            LoopSender::new(move |done| send.send(WorkerEvent::AgentSend(done))),
            LoopSender::new(move |ev| theme.send(WorkerEvent::Theme(ev))),
        )
    }

    /// Carry out `effect` if it needs no window system, and hand it back if it does. Work for a
    /// server that is gone is dropped (ADR-0029, point 11).
    ///
    /// Every variant is named here, and every [`ShellEffect`] in the shell, so that a new one
    /// does not build until it is carried out by one of the two.
    pub fn run_effect(&self, core: &AppCore, effect: PlatformEffect) -> Option<ShellEffect> {
        match effect {
            PlatformEffect::OpenUrl(url) => {
                if !links::is_openable_url(&url) {
                    return None;
                }
                let tx = self.events.clone();
                let failed = url.clone();
                links::open(iskra_os::DESKTOP_OPENER, &url, move |reason| {
                    tx.send(WorkerEvent::LinkFailed(failed, reason));
                });
            }
            PlatformEffect::RunAgentCli { server, kind, pane } => {
                let runner = core.runner(server)?;
                let tx = self.events.clone();
                agent_cli::spawn(runner, &core.config_path, kind, pane, move |done| {
                    tx.send(WorkerEvent::AgentCli(done));
                });
            }
            PlatformEffect::ListProjects { server } => {
                let runner = core.runner(server)?;
                let tx = self.events.clone();
                projects::spawn_list(runner, &core.config_path, move |ev| {
                    tx.send(WorkerEvent::Project(server, ev));
                });
            }
            PlatformEffect::CreateProjectDir { server, query } => {
                let runner = core.runner(server)?;
                let tx = self.events.clone();
                projects::spawn_create(runner, &core.config_path, query, move |ev| {
                    tx.send(WorkerEvent::Project(server, ev));
                });
            }
            PlatformEffect::StagePaste {
                server,
                pane,
                pasted,
            } => {
                let runner = core.runner(server)?.clone();
                let tx = self.events.clone();
                let cli = find_sibling_binary("iskra");
                let spawned = std::thread::Builder::new()
                    .name("iskra-paste".to_string())
                    .spawn(move || {
                        let staged = staging::stage(&cli, &runner, pasted);
                        tx.send(WorkerEvent::PasteStaged(server, pane, staged));
                    });
                if let Err(e) = spawned {
                    let failed = Err(format!("cannot start a thread to copy them: {e}"));
                    self.events
                        .send(WorkerEvent::PasteStaged(server, pane, failed));
                }
            }
            PlatformEffect::OpenTunnel { server, host } => {
                let tx = self.events.clone();
                let cli = find_sibling_binary("iskra");
                let spawned = std::thread::Builder::new()
                    .name("iskra-tunnel".to_string())
                    .spawn(move || {
                        let result = servers::open_tunnel(&cli, &host);
                        tx.send(WorkerEvent::Tunnel(server, result));
                    });
                if let Err(e) = spawned {
                    let failed =
                        TunnelError::Unreachable(format!("cannot start a thread for ssh: {e}"));
                    self.events.send(WorkerEvent::Tunnel(server, Err(failed)));
                }
            }
            PlatformEffect::ApplyLayout {
                server,
                layout,
                session,
                cwd,
            } => {
                let runner = core.runner(server)?;
                let args = agent_cli::layout_args(&layout, &session, cwd.as_deref());
                let tx = self.events.clone();
                agent_cli::spawn_layout(runner, &core.config_path, layout, &args, move |done| {
                    tx.send(WorkerEvent::LayoutApplied(server, done));
                });
            }
            PlatformEffect::SetTitle(title) => return Some(ShellEffect::SetTitle(title)),
            PlatformEffect::SetCursor(icon) => return Some(ShellEffect::SetCursor(icon)),
            PlatformEffect::SetClipboard(text) => return Some(ShellEffect::SetClipboard(text)),
            PlatformEffect::RequestPaste(target) => {
                return Some(ShellEffect::RequestPaste(target));
            }
            PlatformEffect::Notify(notification) => {
                return Some(ShellEffect::Notify(notification));
            }
            PlatformEffect::CloseNotification(id) => {
                return Some(ShellEffect::CloseNotification(id));
            }
            PlatformEffect::Window(op) => return Some(ShellEffect::Window(op)),
            PlatformEffect::WatchConfigFiles(files) => {
                return Some(ShellEffect::WatchConfigFiles(files));
            }
            PlatformEffect::WatchServer(server) => return Some(ShellEffect::WatchServer(server)),
            PlatformEffect::UnwatchServer(server) => {
                return Some(ShellEffect::UnwatchServer(server));
            }
        }
        None
    }
}

/// The work of one turn of a shell's event loop that is not drawing.
pub struct Housekeeping {
    log: Option<StderrLog>,
    last_log_check: Instant,
}

impl Housekeeping {
    /// Age the GUI's clocks. A window can stay open for weeks; keep the log it writes to
    /// bounded meanwhile.
    pub fn tick(&mut self, core: &mut AppCore) {
        let now = Instant::now();
        core.tick(now);
        if let Some(log) = &self.log
            && now.duration_since(self.last_log_check) >= logs::CHECK_INTERVAL
        {
            self.last_log_check = now;
            log.maintain();
        }
    }
}

/// A duplicate of the descriptor of `server`'s connection, for the event loop to watch: what
/// the loop polls stays open until the shell stops watching it, whatever becomes of the
/// connection meanwhile.
pub fn server_watch_fd(core: &AppCore, server: ServerId) -> Option<OwnedFd> {
    let fd = core.server_fd(server)?;
    // SAFETY: `fd` is the connection `core` holds open right now; it is only duplicated.
    match unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned() {
        Ok(owned) => Some(owned),
        Err(err) => {
            eprintln!("iskra-gui: cannot watch a server connection: {err}");
            None
        }
    }
}

/// `server`'s connection is ready to be read or written. `false` once it is finished and not
/// to be watched any more.
pub fn server_ready(core: &mut AppCore, server: ServerId, readable: bool, writable: bool) -> bool {
    (!writable || core.flush_server(server)) && (!readable || core.read_server(server))
}

/// Run `cmd` with no input or output, and collect it when it ends.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn spawn_and_reap(mut cmd: std::process::Command) {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Ok(mut child) = cmd.spawn() {
        let _ = std::thread::Builder::new()
            .name("iskra-reap".to_string())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

fn parse_args() -> (String, PathBuf, PathBuf, bool) {
    let mut args = std::env::args().skip(1);
    let mut session = "main".to_string();
    let mut socket: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--session" | "-s" => {
                if let Some(s) = args.next() {
                    session = s;
                }
            }
            "--socket" => {
                socket = args.next().map(PathBuf::from);
            }
            "--config" => {
                config = args.next().map(PathBuf::from);
            }
            _ => {}
        }
    }
    let explicit_config = config.is_some();
    (
        session,
        socket.unwrap_or_else(own_socket_path),
        config.unwrap_or_else(default_config_path),
        explicit_config,
    )
}
