//! What every window shell does the same way: read the command line and the config, reach the
//! server, start the [`AppCore`], and carry out the effects that need no window system.
//!
//! The Wayland shell (`wayland/`) and the AppKit shell (`macos/`) each own their window, their
//! event loop and the effects that touch the desktop.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use iskra_config::{Config, ConfigFormat, default_config_path};
use iskra_gui::agent_cli::{self, AgentCliDone, CliRunner};
use iskra_gui::app::{
    AgentSendPrepared, AppCore, AppInit, ThemeWorkerEvent, Toast, initial_window_title,
};
use iskra_gui::client::{ServerClient, find_sibling_binary};
use iskra_gui::flash;
use iskra_gui::platform::{LoopSender, PlatformEffect};
use iskra_gui::projects::{self, ProjectWorkerEvent};
use iskra_lua::LuaRuntime;
use iskra_proto::logs::{self, StderrLog};
use iskra_proto::remote::RemoteTarget;
use iskra_proto::{daemons, default_socket_dir, default_socket_path};

/// The program that opens a URL with the desktop's handler.
#[cfg(target_os = "macos")]
const URL_OPENER: &str = "open";
#[cfg(not(target_os = "macos"))]
const URL_OPENER: &str = "xdg-open";

/// Everything decided before there is a window.
pub struct Startup {
    /// Our own log when nobody watches `stderr` (ADR-0021).
    pub log: Option<StderrLog>,
    pub session_name: String,
    pub socket_path: PathBuf,
    pub config_path: PathBuf,
    pub config: Config,
    pub config_files: Vec<PathBuf>,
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
        Self {
            log,
            session_name,
            socket_path,
            config_path,
            config,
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

    /// How this window runs `iskra` verbs.
    pub fn cli_runner(&self) -> CliRunner {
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
            config_files: self.config_files,
            send_server_config: self.send_server_config,
            client,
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
            socket_path: self.socket_path,
        };
        (core, housekeeping)
    }
}

/// A result a worker thread hands back to the thread that owns the [`AppCore`].
pub enum WorkerEvent {
    AgentCli(AgentCliDone),
    Project(ProjectWorkerEvent),
    AgentSend(AgentSendPrepared),
    Theme(ThemeWorkerEvent),
}

impl WorkerEvent {
    pub fn deliver(self, core: &mut AppCore) {
        match self {
            Self::AgentCli(done) => core.handle_agent_cli_done(done),
            Self::Project(ev) => core.handle_project_worker_event(ev),
            Self::AgentSend(done) => core.handle_agent_send_prepared(done),
            Self::Theme(ev) => core.handle_theme_worker_event(ev),
        }
    }
}

/// Runs `iskra` CLI children (Slice 8F): locally against this GUI's socket, or on the remote
/// host when attached through `iskra remote` (ADR-0014). Their outcomes come back as
/// [`WorkerEvent`]s through `events`, which must wake the shell's event loop.
pub struct Workers {
    cli: CliRunner,
    events: LoopSender<WorkerEvent>,
}

impl Workers {
    pub fn new(cli: CliRunner, events: LoopSender<WorkerEvent>) -> Self {
        Self { cli, events }
    }

    /// The sending halves [`Startup::start_core`] takes.
    pub fn core_senders(&self) -> (LoopSender<AgentSendPrepared>, LoopSender<ThemeWorkerEvent>) {
        let (send, theme) = (self.events.clone(), self.events.clone());
        (
            LoopSender::new(move |done| send.send(WorkerEvent::AgentSend(done))),
            LoopSender::new(move |ev| theme.send(WorkerEvent::Theme(ev))),
        )
    }

    /// Carry out `effect` if it needs no window system, and hand it back if it does.
    pub fn run_effect(&self, core: &AppCore, effect: PlatformEffect) -> Option<PlatformEffect> {
        match effect {
            PlatformEffect::OpenUrl(uri) => open_url(&uri),
            PlatformEffect::RunAgentCli { kind, pane } => {
                let tx = self.events.clone();
                agent_cli::spawn(&self.cli, kind, pane, move |done| {
                    tx.send(WorkerEvent::AgentCli(done));
                });
            }
            PlatformEffect::ListProjects => {
                let tx = self.events.clone();
                projects::spawn_list(&self.cli, Some(&core.config_path), move |ev| {
                    tx.send(WorkerEvent::Project(ev));
                });
            }
            PlatformEffect::CreateProjectDir { query } => {
                let tx = self.events.clone();
                projects::spawn_create(&self.cli, Some(&core.config_path), query, move |ev| {
                    tx.send(WorkerEvent::Project(ev));
                });
            }
            PlatformEffect::ApplyLayout {
                layout,
                session,
                cwd,
            } => {
                let mut args = vec!["layout-apply".to_string(), "--session".into(), session];
                if let Some(cwd) = cwd {
                    args.push("--cwd".into());
                    args.push(cwd);
                }
                args.push("--".into());
                args.push(layout);
                let mut cmd = self.cli.command(&args);
                if matches!(self.cli, CliRunner::Local { .. }) {
                    cmd.env("ISKRA_CONFIG", &core.config_path);
                }
                spawn_and_reap(cmd);
            }
            other => return Some(other),
        }
        None
    }
}

/// The work of one turn of a shell's event loop that is not drawing.
pub struct Housekeeping {
    log: Option<StderrLog>,
    last_log_check: Instant,
    socket_path: PathBuf,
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

    /// The server socket is ready to be read or written. `false` once the connection is
    /// finished and the window is on its way out.
    pub fn server_ready(&self, core: &mut AppCore, readable: bool, writable: bool) -> bool {
        if writable
            && core.client.has_pending_writes()
            && let Err(err) = core.client.flush()
        {
            core.server_write_failed(&self.socket_path, &err);
            return false;
        }
        !readable || core.read_server(&self.socket_path)
    }

    /// Send what the GUI queued for the server. `false` when the connection broke.
    pub fn flush(&self, core: &mut AppCore) -> bool {
        match core.client.flush() {
            Ok(_) => true,
            Err(err) => {
                core.server_write_failed(&self.socket_path, &err);
                false
            }
        }
    }
}

/// The window moved to a display with another scale factor: size the text and the surface
/// for it, and tell the server the grid that now fits.
pub fn apply_scale_factor(core: &mut AppCore, factor: i32) {
    let factor = factor.max(1);
    if core.scale_factor == factor {
        return;
    }
    core.scale_factor = factor;
    let eff_pt = core.effective_font_size_pt();
    core.text.reconfigure(
        core.config.font.family.as_deref(),
        eff_pt,
        core.config.font.line_height,
        factor as f32,
    );
    let (pw, ph) = core.physical_size();
    if let Some(renderer) = core.renderer.as_mut() {
        renderer.resize(pw, ph);
    }
    core.send_resize();
    core.request_redraw();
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

fn open_url(uri: &str) {
    if !flash::is_openable_url(uri) {
        return;
    }
    let mut cmd = std::process::Command::new(URL_OPENER);
    cmd.arg(uri);
    spawn_and_reap(cmd);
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
        socket.unwrap_or_else(default_socket_path),
        config.unwrap_or_else(default_config_path),
        explicit_config,
    )
}
