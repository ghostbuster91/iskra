//! `iskra-gui` Slice 4A entrypoint: configurable, themed multi-pane Wayland + `wgpu` client attached to `iskra-server`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iskra_config::{Config, ConfigFormat, default_config_path, searched_config_dir};
use iskra_gui::agent_cli::{self, AgentCliDone, CliRunner};
use iskra_gui::app::{
    AgentSendPrepared, AppCore, AppInit, ThemeWorkerEvent, Toast, initial_window_title,
};
use iskra_gui::client::{ServerClient, find_sibling_binary};
use iskra_gui::input::{PointerInput, PointerKind};
use iskra_gui::links;
use iskra_gui::notify::NotifierEvent;
use iskra_gui::pasted::{self, Pasted, PastedKind};
use iskra_gui::platform::{PasteTarget, PlatformEffect, Scale, WindowOp};
use iskra_gui::projects::{self, ProjectWorkerEvent};
use iskra_gui::renderer::GpuRenderer;
use iskra_gui::servers::{self, ServerId, TunnelError, TunnelReady};
use iskra_gui::staging;
use iskra_proto::remote::RemoteTarget;
use iskra_proto::{
    MAX_PASTE_BYTES, PaneId, WireKeyAction, daemons, default_socket_dir, logs, own_socket_path,
};

mod wayland;
use wayland::keys::{input_mods, key_input, physical_key};
use wayland::notifier::DesktopNotifier;
use wayland::pointer::pointer_input;
use wayland::repeat::KeyRepeat;
use wayland::scale::FractionalScale;
use wayland::watch::ConfigWatcher;
use wayland::window::{window_info, xdg_resize_edge};

use smithay_client_toolkit::activation::{ActivationHandler, ActivationState, RequestData};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler;
use smithay_client_toolkit::data_device_manager::data_offer::DataOfferHandler;
use smithay_client_toolkit::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler,
};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, ReadPipe, WritePipe};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::channel as loop_channel;
use smithay_client_toolkit::reexports::calloop::generic::Generic;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, Mode, PostAction, RegistrationToken,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_data_device, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, Proxy, QueueHandle};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keysym, Modifiers, RepeatInfo,
};
use smithay_client_toolkit::seat::pointer::{
    CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    DecorationMode, Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_activation, delegate_compositor, delegate_data_device, delegate_keyboard,
    delegate_output, delegate_pointer, delegate_registry, delegate_seat, delegate_shm,
    delegate_xdg_shell, delegate_xdg_window, registry_handlers,
};

/// The pane a paste is for, and the text to paste or why there is none.
type StagedPaste = (ServerId, PaneId, Result<String, String>);

/// The Wayland window around an [`AppCore`].
struct App {
    core: AppCore,
    conn: Connection,
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    /// Outputs the window surface currently overlaps (from `wl_surface.enter`/`leave`).
    surface_outputs: Vec<wl_output::WlOutput>,
    shm: Shm,
    data_device_manager: DataDeviceManagerState,
    data_device: Option<smithay_client_toolkit::data_device_manager::data_device::DataDevice>,
    data_device_seat: Option<wl_seat::WlSeat>,
    copy_source: Option<CopyPasteSource>,
    clipboard_text: String,
    /// The drag over the window, while it holds something that can be dropped here.
    drag: Option<IncomingDrag>,
    qh: QueueHandle<App>,
    last_serial: u32,
    /// Goes before `window`, whose surface it is for.
    fractional_scale: Option<FractionalScale>,
    window: Window,
    compositor: CompositorState,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    key_repeat: KeyRepeat,
    key_repeat_timer: Option<RegistrationToken>,
    keyboard_seat: Option<wl_seat::WlSeat>,
    pointer: Option<ThemedPointer>,
    /// Seat owning `pointer`, for `xdg_toplevel` move/resize/menu requests.
    pointer_seat: Option<wl_seat::WlSeat>,
    /// Cursor last set on the pointer (reset on enter, when the compositor forgets it).
    cursor_icon: Option<CursorIcon>,
    loop_handle: smithay_client_toolkit::reexports::calloop::LoopHandle<'static, App>,
    config_watcher: Option<ConfigWatcher>,
    /// freedesktop notifications over D-Bus (agent alerts + OSC 9/777).
    notifier: DesktopNotifier,
    /// Outcomes of agent interop CLI runs, delivered back onto the event loop.
    agent_cli_tx: loop_channel::Sender<AgentCliDone>,
    /// Links the desktop did not open, `(url, reason)`, delivered back onto the event loop.
    link_failed_tx: loop_channel::Sender<(String, String)>,
    /// Outcomes of `iskra projects` runs for a server, delivered back onto the event loop.
    project_worker_tx: loop_channel::Sender<(ServerId, ProjectWorkerEvent)>,
    /// Outcomes of `iskra remote <host> --detach --batch` for a server (ADR-0029).
    tunnel_tx: loop_channel::Sender<(ServerId, Result<TunnelReady, TunnelError>)>,
    /// Pastes made files by `staging::stage`, delivered back onto the event loop (ADR-0032).
    staged_paste_tx: loop_channel::Sender<StagedPaste>,
    /// The event loop sources watching each server's connection.
    server_sources: HashMap<ServerId, RegistrationToken>,
    activation: Option<ActivationState>,
    /// Whether a `wl_surface.frame` callback is already in flight on `self.window`.
    frame_callback_pending: bool,
    /// When a renderer may be made in place of one that was lost. `None` before the first.
    next_renderer: Option<Instant>,
}

/// How often to try to get a renderer after a GPU reset.
const RENDERER_RETRY: Duration = Duration::from_secs(1);

/// The Wayland side of `App`: carries out what the GUI logic queued in `effects`.
impl App {
    /// The pointer is gone, without a word about the buttons it held.
    fn lose_pointer(&mut self) {
        let Some(pointer) = self.pointer.take() else {
            return;
        };
        pointer.pointer().release();
        self.pointer_seat = None;
        self.cursor_icon = None;
        self.core.on_pointer(&PointerInput {
            x: 0.0,
            y: 0.0,
            kind: PointerKind::Leave,
        });
        self.run_effects();
    }

    /// Entry point for Wayland key events: log the raw event, then hand it on platform-neutral.
    fn handle_wl_key(&mut self, event: KeyEvent, action: WireKeyAction, tag: &str) {
        if self.core.debug_keys {
            eprintln!(
                "[iskra:keys] +{}ms {action:?}{tag} raw={} key={:?} keysym={:#x}",
                self.core.start_time.elapsed().as_millis(),
                event.raw_code,
                physical_key(event.raw_code, event.keysym),
                event.keysym.raw(),
            );
        }
        let pressed = action != WireKeyAction::Release;
        let input = key_input(event, self.core.modifiers, pressed);
        self.core.handle_key_tagged(input, action, tag);
    }

    /// Repeat the held key `delay` from now, and then as fast as the compositor says.
    fn repeat_key_after(&mut self, delay: Duration) {
        if let Some(token) = self.key_repeat_timer.take() {
            self.loop_handle.remove(token);
        }
        let timer =
            self.loop_handle
                .insert_source(Timer::from_duration(delay), |_, (), app: &mut App| {
                    let Some((event, gap)) = app.key_repeat.tick() else {
                        return TimeoutAction::Drop;
                    };
                    app.handle_wl_key(event, WireKeyAction::Repeat, "(timer)");
                    TimeoutAction::ToDuration(gap)
                });
        match timer {
            Ok(token) => self.key_repeat_timer = Some(token),
            Err(err) => eprintln!("iskra-gui: a held key will not repeat: {err}"),
        }
    }

    /// Before a draw while a custom shader is loaded: ask the compositor to say when it wants
    /// the next frame. The request rides on the commit that presents the draw, and its answer
    /// (`CompositorHandler::frame`) is what steps the shader's animation, in step with the
    /// display and not at all while the window is hidden.
    fn request_frame_callback(&mut self) {
        if self.core.wants_frame_callback() && !self.frame_callback_pending {
            let surface = self.window.wl_surface();
            surface.frame(&self.qh, surface.clone());
            self.frame_callback_pending = true;
        }
    }

    /// Have the buffers drawn from now on, of whatever scale, cover the window at its present size.
    fn cover_window(&self) {
        if let Some(fractional) = &self.fractional_scale {
            fractional.cover(self.core.logical_width, self.core.logical_height);
        }
    }

    fn make_renderer(&mut self) -> Result<(), String> {
        self.next_renderer = Some(Instant::now() + RENDERER_RETRY);
        let (pw, ph) = self.core.physical_size();
        let display_ptr = self.conn.backend().display_ptr().cast();
        let surface_ptr = self.window.wl_surface().id().as_ptr().cast();
        let gpu = unsafe { GpuRenderer::new(display_ptr, surface_ptr, pw, ph) }?;
        if self.core.debug_render {
            eprintln!("[iskra:render] gpu {}", gpu.backend_summary());
        }
        self.core.renderer = Some(gpu);
        Ok(())
    }

    /// After a GPU reset: let go of the renderer, then make a new one as soon as the driver is
    /// back. The window shows its last frame meanwhile.
    fn recover_renderer(&mut self) {
        if self
            .core
            .renderer
            .as_ref()
            .is_some_and(GpuRenderer::is_lost)
        {
            eprintln!("iskra-gui: the GPU was reset, starting to draw again");
            self.core.on_renderer_lost();
        }
        if self.renderer_due().is_some_and(|wait| wait.is_zero()) {
            match self.make_renderer() {
                Ok(()) => self.core.request_redraw(),
                Err(err) => eprintln!("iskra-gui: {err}"),
            }
        }
    }

    /// How long until a renderer is to be made in place of one that was lost.
    fn renderer_due(&self) -> Option<Duration> {
        let next = self.next_renderer?;
        let missing = self.core.renderer.is_none();
        missing.then(|| next.saturating_duration_since(Instant::now()))
    }

    /// Carry out queued effects, including any that doing so queues in turn.
    fn run_effects(&mut self) {
        while !self.core.effects.is_empty() {
            let mut batch = std::mem::take(&mut self.core.effects);
            for effect in batch.drain(..) {
                self.run_effect(effect);
            }
            if self.core.effects.is_empty() {
                // Keep the allocation for the next round.
                self.core.effects = batch;
            }
        }
    }

    fn run_effect(&mut self, effect: PlatformEffect) {
        match effect {
            PlatformEffect::SetTitle(title) => self.window.set_title(title),
            PlatformEffect::SetCursor(icon) => self.apply_cursor(icon),
            PlatformEffect::SetClipboard(text) => self.set_selection(text),
            PlatformEffect::RequestPaste(target) => self.start_paste(target),
            PlatformEffect::OpenUrl(url) => {
                if !links::is_openable_url(&url) {
                    return;
                }
                let tx = self.link_failed_tx.clone();
                let failed = url.clone();
                links::open("xdg-open", &url, move |reason| {
                    let _ = tx.send((failed, reason));
                });
            }
            PlatformEffect::Notify(notification) => {
                let tag = notification.tag;
                if !self.notifier.show(notification)
                    && let Some(tag) = tag
                {
                    self.core
                        .handle_notifier_event(NotifierEvent::Failed { tag });
                }
            }
            PlatformEffect::CloseNotification(id) => self.notifier.close(id),
            PlatformEffect::Window(op) => self.run_window_op(op),
            PlatformEffect::RunAgentCli { server, kind, pane } => {
                // Work for a server that is gone is dropped (ADR-0029, point 11).
                let Some(runner) = self.core.runner(server).cloned() else {
                    return;
                };
                let tx = self.agent_cli_tx.clone();
                agent_cli::spawn(&runner, &self.core.config_path, kind, pane, move |done| {
                    let _ = tx.send(done);
                });
            }
            PlatformEffect::WatchConfigFiles(files) => {
                if let Some(watcher) = self.config_watcher.as_mut()
                    && let Err(err) = watcher.watch(&files)
                {
                    eprintln!("iskra-gui: failed to watch the config's files: {err}");
                }
            }
            PlatformEffect::ListProjects { server } => {
                let Some(runner) = self.core.runner(server).cloned() else {
                    return;
                };
                let tx = self.project_worker_tx.clone();
                projects::spawn_list(&runner, &self.core.config_path, move |ev| {
                    let _ = tx.send((server, ev));
                });
            }
            PlatformEffect::CreateProjectDir { server, query } => {
                let Some(runner) = self.core.runner(server).cloned() else {
                    return;
                };
                let tx = self.project_worker_tx.clone();
                projects::spawn_create(&runner, &self.core.config_path, query, move |ev| {
                    let _ = tx.send((server, ev));
                });
            }
            PlatformEffect::StagePaste {
                server,
                pane,
                pasted,
            } => {
                let Some(runner) = self.core.runner(server).cloned() else {
                    return;
                };
                let tx = self.staged_paste_tx.clone();
                let cli = find_sibling_binary("iskra");
                let spawned = std::thread::Builder::new()
                    .name("iskra-paste".to_string())
                    .spawn(move || {
                        let _ = tx.send((server, pane, staging::stage(&cli, &runner, pasted)));
                    });
                if let Err(e) = spawned {
                    let failed = Err(format!("cannot start a thread to copy them: {e}"));
                    self.core.paste_staged(server, pane, failed);
                }
            }
            PlatformEffect::OpenTunnel { server, host } => {
                let tx = self.tunnel_tx.clone();
                let cli = find_sibling_binary("iskra");
                let spawned = std::thread::Builder::new()
                    .name("iskra-tunnel".to_string())
                    .spawn(move || {
                        let _ = tx.send((server, servers::open_tunnel(&cli, &host)));
                    });
                if let Err(e) = spawned {
                    let failed = Err(TunnelError::Unreachable(format!(
                        "cannot start a thread for ssh: {e}"
                    )));
                    self.core.tunnel_opened(server, failed);
                }
            }
            PlatformEffect::WatchServer(server) => self.watch_server(server),
            PlatformEffect::UnwatchServer(server) => {
                if let Some(token) = self.server_sources.remove(&server) {
                    self.loop_handle.remove(token);
                }
            }
            PlatformEffect::ApplyLayout {
                server,
                layout,
                session,
                cwd,
            } => {
                let Some(runner) = self.core.runner(server).cloned() else {
                    return;
                };
                let mut args = vec!["layout-apply".to_string(), "--session".into(), session];
                if let Some(cwd) = cwd {
                    args.push("--cwd".into());
                    args.push(cwd);
                }
                args.push("--".into());
                args.push(layout);
                spawn_and_reap(runner.command(&args, &self.core.config_path));
            }
        }
    }

    /// Read `server`'s connection when it is readable, and flush it when it is writable. The
    /// source owns a duplicate of the descriptor, so what it polls stays open until the source
    /// is removed, whatever becomes of the connection meanwhile.
    fn watch_server(&mut self, server: ServerId) {
        if let Some(token) = self.server_sources.remove(&server) {
            self.loop_handle.remove(token);
        }
        let Some(fd) = self.core.server_fd(server) else {
            return;
        };
        // SAFETY: `fd` is the connection `core` holds open right now; it is only duplicated.
        let Ok(owned) = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned() else {
            return;
        };
        let source = Generic::new(owned, Interest::BOTH, Mode::Edge);
        let token = self
            .loop_handle
            .insert_source(source, move |readiness, _, app: &mut App| {
                let open = (!readiness.writable || app.core.flush_server(server))
                    && (!readiness.readable || app.core.read_server(server));
                if open {
                    Ok(PostAction::Continue)
                } else {
                    app.server_sources.remove(&server);
                    Ok(PostAction::Remove)
                }
            });
        match token {
            Ok(token) => {
                self.server_sources.insert(server, token);
            }
            Err(err) => eprintln!("iskra-gui: cannot watch a server connection: {err}"),
        }
    }

    fn run_window_op(&mut self, op: WindowOp) {
        match op {
            WindowOp::RequestDecorations { server } => {
                self.window.request_decoration_mode(Some(if server {
                    DecorationMode::Server
                } else {
                    DecorationMode::Client
                }));
            }
            WindowOp::SetMaximized(true) => self.window.set_maximized(),
            WindowOp::SetMaximized(false) => self.window.unset_maximized(),
            WindowOp::Minimize => self.window.set_minimized(),
            WindowOp::Raise { token } => self.activate_window(token),
            // The rest act on the pointer press being handled.
            WindowOp::Move | WindowOp::Resize(_) | WindowOp::ShowMenu { .. } => {
                let Some(seat) = self.pointer_seat.as_ref() else {
                    return;
                };
                let serial = self.last_serial;
                match op {
                    WindowOp::Move => self.window.move_(seat, serial),
                    WindowOp::Resize(edge) => {
                        self.window.resize(seat, serial, xdg_resize_edge(edge));
                    }
                    WindowOp::ShowMenu { x, y } => {
                        self.window.show_window_menu(seat, serial, (x, y));
                    }
                    _ => {}
                }
            }
        }
    }

    /// Set the pointer's cursor unless it already shows `icon` (`cursor_icon` is cleared
    /// whenever the compositor forgets it).
    fn apply_cursor(&mut self, icon: CursorIcon) {
        if self.cursor_icon == Some(icon) {
            return;
        }
        if let Some(ptr) = self.pointer.as_ref()
            && ptr.set_cursor(&self.conn, icon).is_ok()
        {
            self.cursor_icon = Some(icon);
        }
    }

    /// Ask the compositor to focus our window: with the notification daemon's token when it
    /// sent one (GNOME, KDE), otherwise with a token we request ourselves, which compositors
    /// treat as "focus" or "demands attention" depending on policy.
    fn activate_window(&mut self, token: Option<String>) {
        let Some(activation) = self.activation.as_ref() else {
            return;
        };
        match token {
            Some(token) => activation.activate::<App>(self.window.wl_surface(), token),
            None => activation.request_token(
                &self.qh,
                RequestData {
                    app_id: Some("iskra".to_string()),
                    seat_and_serial: None,
                    surface: Some(self.window.wl_surface().clone()),
                },
            ),
        }
    }

    /// Scan the outputs the window is on and report the fastest refresh rate.
    fn report_display_refresh(&mut self) {
        let millihertz = self
            .surface_outputs
            .iter()
            .filter_map(|o| self.output_state.info(o))
            .filter_map(|info| {
                info.modes
                    .iter()
                    .find(|m| m.current)
                    .map(|m| m.refresh_rate)
            })
            .max()
            .map_or(0, |r| u32::try_from(r).unwrap_or(0));
        self.core.set_display_refresh(millihertz);
    }

    /// Take the Wayland selection with `text`.
    fn set_selection(&mut self, text: String) {
        self.clipboard_text = text;
        if let Some(dd) = &self.data_device {
            let source = self.data_device_manager.create_copy_paste_source(
                &self.qh,
                ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
            );
            source.set_selection(dd, self.last_serial);
            self.copy_source = Some(source);
            let _ = self.conn.flush();
        }
    }

    /// Read the selection for `target`: the files it lists when it has any, else its text.
    fn start_paste(&mut self, target: PasteTarget) {
        if let Some(dd) = &self.data_device
            && let Some(offer) = dd.data().selection_offer()
            && let Some((mime, kind)) = offer.with_mime_types(pasted::choose_mime)
            && let Ok(pipe) = offer.receive(mime)
        {
            let fallback_text = (kind == PastedKind::UriList)
                .then(|| offer.with_mime_types(pasted::choose_text_mime))
                .flatten();
            let limit = max_bytes(kind, target.max_bytes());
            self.read_pipe(pipe, limit, move |app, bytes| {
                let Some(bytes) = bytes else {
                    return;
                };
                if app.refuse_cut_image(kind, bytes) {
                    return;
                }
                if !bytes.is_empty() {
                    let pasted = Pasted::from_bytes(kind, bytes);
                    let empty_uris =
                        kind == PastedKind::UriList && pasted.clone().into_text().text.is_empty();
                    if !empty_uris {
                        app.core.on_paste(target, pasted);
                        return;
                    }
                }
                if let Some(text_mime) = fallback_text
                    && let Some(dd) = &app.data_device
                    && let Some(offer) = dd.data().selection_offer()
                    && let Ok(pipe) = offer.receive(text_mime)
                {
                    app.read_pipe(pipe, target.max_bytes(), move |app, bytes| {
                        if let Some(bytes) = bytes
                            && !bytes.is_empty()
                        {
                            app.core
                                .on_paste(target, Pasted::from_bytes(PastedKind::Text, bytes));
                        }
                    });
                }
            });
            return;
        }
        // No offer to read: fall back to the text we put on the clipboard ourselves.
        if self.copy_source.is_some() && !self.clipboard_text.is_empty() {
            let text = self.clipboard_text.clone();
            self.core.on_paste(target, Pasted::Text(text));
        }
    }

    /// Whether `bytes` is an image too large to read whole. Unlike text, a part of one is no use.
    fn refuse_cut_image(&mut self, kind: PastedKind, bytes: &[u8]) -> bool {
        let cut = matches!(kind, PastedKind::Image(_)) && bytes.len() > MAX_IMAGE_BYTES;
        if cut {
            self.core.show_toast(
                "Image not pasted",
                format!("It is larger than {} MiB", MAX_IMAGE_BYTES / (1024 * 1024)),
                Duration::from_secs(4),
            );
        }
        cut
    }

    /// Hand `done` what `pipe` delivers (`Some(&bytes)`), up to `max_bytes`, or `None` on a read
    /// error (so callers like drag-and-drop can always release their Wayland offer). The Wayland
    /// request that opened the pipe is flushed at once and the pipe is read asynchronously on the
    /// event loop, so reading (from other apps or from our own selection) can never deadlock.
    fn read_pipe(
        &mut self,
        pipe: ReadPipe,
        max_bytes: usize,
        done: impl FnOnce(&mut App, Option<&[u8]>) + 'static,
    ) {
        let _ = self.conn.flush();
        set_fd_nonblocking(pipe.as_raw_fd());
        let mut buf: Vec<u8> = Vec::new();
        let mut done = Some(done);
        let _ = self
            .loop_handle
            .insert_source(pipe, move |(), file, app: &mut App| {
                let mut chunk = [0u8; 16 * 1024];
                loop {
                    match (&**file).read(&mut chunk) {
                        Ok(n) => {
                            let take = n.min(max_bytes.saturating_sub(buf.len()));
                            buf.extend_from_slice(&chunk[..take]);
                            if n == 0 || buf.len() >= max_bytes {
                                if let Some(done) = done.take() {
                                    done(app, Some(&buf));
                                }
                                return PostAction::Remove;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            return PostAction::Continue;
                        }
                        Err(_) => {
                            if let Some(done) = done.take() {
                                done(app, None);
                            }
                            return PostAction::Remove;
                        }
                    }
                }
            });
    }
}

/// A drag over the window that can be dropped on it: what to ask its offer for, and where the
/// pointer is, in logical surface coordinates.
struct IncomingDrag {
    mime: String,
    kind: PastedKind,
    x: f64,
    y: f64,
}

/// The most worth reading of a drop: a long list of files, or a large piece of text. One more than
/// can be pasted, so what is longer is seen to be.
const MAX_DROP_BYTES: usize = MAX_PASTE_BYTES + 1;

/// The most read of a pasted or dropped image: a PNG of a screenshot of several large displays.
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// How much to read of an offer of `kind`, where `other` is the limit for anything but an image.
fn max_bytes(kind: PastedKind, other: usize) -> usize {
    match kind {
        // One extra byte distinguishes an exact-limit image from one that exceeded it.
        PastedKind::Image(_) => MAX_IMAGE_BYTES + 1,
        PastedKind::Text | PastedKind::UriList => other,
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if surface != self.window.wl_surface() {
            // Cursor surface scale changed; drop cached icon so SHM fallback re-renders at new DPI.
            self.cursor_icon = None;
            return;
        }
        match &self.fractional_scale {
            // This is the scale rounded up.
            Some(fractional) if fractional.told => return,
            Some(_) => {}
            None => self.window.wl_surface().set_buffer_scale(new_factor.max(1)),
        }
        self.core.set_scale(Scale::whole(new_factor));
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        if surface == self.window.wl_surface() {
            self.frame_callback_pending = false;
            self.core.on_frame_callback();
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if surface == self.window.wl_surface() && !self.surface_outputs.contains(output) {
            self.surface_outputs.push(output.clone());
            self.report_display_refresh();
        }
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if surface == self.window.wl_surface() {
            self.surface_outputs.retain(|o| o != output);
            self.report_display_refresh();
        }
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if self.surface_outputs.contains(&output) {
            self.report_display_refresh();
        }
    }
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.surface_outputs.retain(|o| o != &output);
        self.report_display_refresh();
    }
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.core.close_window();
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        self.core.on_configure(
            configure.new_size.0.map(|w| w.get()),
            configure.new_size.1.map(|h| h.get()),
            window_info(&configure),
        );
        self.cover_window();
        if self.next_renderer.is_none()
            && let Err(err) = self.make_renderer()
        {
            panic!("{err}");
        }
        self.request_frame_callback();
        self.core.after_configure();
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.data_device.is_none() {
            self.data_device = Some(self.data_device_manager.get_data_device(qh, &seat));
            self.data_device_seat = Some(seat);
        }
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if self.data_device.is_none() {
            self.data_device = Some(self.data_device_manager.get_data_device(qh, &seat));
            self.data_device_seat = Some(seat.clone());
        }
        if capability == Capability::Keyboard
            && self.keyboard.is_none()
            && let Ok(kbd) = self.seat_state.get_keyboard(qh, &seat, None)
        {
            if self.core.debug_keys {
                eprintln!(
                    "[iskra:keys] +{}ms wl_keyboard bound version={}",
                    self.core.start_time.elapsed().as_millis(),
                    kbd.version()
                );
            }
            self.keyboard = Some(kbd);
            self.keyboard_seat = Some(seat.clone());
        }
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(ptr) = self.seat_state.get_pointer_with_theme(
                qh,
                &seat,
                self.shm.wl_shm(),
                self.compositor.create_surface(qh),
                ThemeSpec::System,
            )
        {
            self.pointer = Some(ptr);
            self.pointer_seat = Some(seat);
            self.cursor_icon = None;
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && self.keyboard_seat.as_ref() == Some(&seat)
            && let Some(kbd) = self.keyboard.take()
        {
            self.keyboard_seat = None;
            self.key_repeat.stop();
            kbd.release();
        }
        if capability == Capability::Pointer && self.pointer_seat.as_ref() == Some(&seat) {
            self.lose_pointer();
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.keyboard_seat.as_ref() == Some(&seat)
            && let Some(kbd) = self.keyboard.take()
        {
            self.keyboard_seat = None;
            self.key_repeat.stop();
            kbd.release();
        }
        if self.pointer_seat.as_ref() == Some(&seat) {
            self.lose_pointer();
        }
        if self.data_device_seat.as_ref() == Some(&seat) {
            self.data_device = None;
            self.data_device_seat = None;
        }
    }
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        serial: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.last_serial = serial;
        self.core.on_focus(true);
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.key_repeat.stop();
        // Wayland sends no key-release or modifier-clear after `wl_keyboard.leave` (e.g. Alt+Tab).
        self.core
            .on_modifiers(iskra_gui::input::InputMods::default());
        self.core.on_focus(false);
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.last_serial = serial;
        self.handle_wl_key(event.clone(), WireKeyAction::Press, "");
        if let Some(delay) = self.key_repeat.press(&event) {
            self.repeat_key_after(delay);
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key_repeat.release(event.raw_code);
        self.handle_wl_key(event, WireKeyAction::Release, "");
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        raw_modifiers: smithay_client_toolkit::seat::keyboard::RawModifiers,
        layout: u32,
    ) {
        if self.core.debug_keys {
            eprintln!(
                "[iskra:keys] modifiers=(c:{} a:{} s:{} l:{} caps:{} num:{}) raw=(dep:{:#x} lat:{:#x} lck:{:#x}) layout={layout}",
                u8::from(modifiers.ctrl),
                u8::from(modifiers.alt),
                u8::from(modifiers.shift),
                u8::from(modifiers.logo),
                u8::from(modifiers.caps_lock),
                u8::from(modifiers.num_lock),
                raw_modifiers.depressed,
                raw_modifiers.latched,
                raw_modifiers.locked,
            );
        }
        let mods = input_mods(modifiers);
        if mods != self.core.modifiers {
            self.key_repeat.modifiers_changed();
        }
        self.core.on_modifiers(mods);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_wl_key(event, WireKeyAction::Repeat, "(wl)");
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        self.key_repeat.set_info(info);
        if self.core.debug_keys {
            eprintln!(
                "[iskra:keys] +{}ms repeat_info={info:?}",
                self.core.start_time.elapsed().as_millis()
            );
        }
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for ev in events {
            match ev.kind {
                // The compositor forgets our cursor whenever the pointer crosses the surface edge.
                PointerEventKind::Enter { .. } | PointerEventKind::Leave { .. } => {
                    self.cursor_icon = None;
                }
                PointerEventKind::Press { serial, .. }
                | PointerEventKind::Release { serial, .. } => self.last_serial = serial,
                _ => {}
            }
            self.core.on_pointer(&pointer_input(ev));
            // Before the next event, so a cursor request can't outlive a later leave.
            self.run_effects();
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl DataDeviceHandler for App {
    /// A drag came over the window: take it as a copy when it holds files or text, and tell
    /// the source so, which is what makes the compositor show that it can be dropped.
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
        x: f64,
        y: f64,
        _: &wl_surface::WlSurface,
    ) {
        self.drag = None;
        let Some(offer) = self
            .data_device
            .as_ref()
            .and_then(|dd| dd.data().drag_offer())
        else {
            return;
        };
        match offer.with_mime_types(pasted::choose_mime) {
            Some((mime, kind)) => {
                offer.accept_mime_type(offer.serial, Some(mime.clone()));
                offer.set_actions(DndAction::Copy, DndAction::Copy);
                self.drag = Some(IncomingDrag { mime, kind, x, y });
            }
            None => offer.accept_mime_type(offer.serial, None),
        }
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice) {
        self.drag = None;
    }
    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
        x: f64,
        y: f64,
    ) {
        if let Some(drag) = self.drag.as_mut() {
            (drag.x, drag.y) = (x, y);
        }
    }
    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
    }
    /// The drag was dropped: read it, tell the source the drop is done, and paste it into the
    /// pane it was dropped on.
    fn drop_performed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        let Some(offer) = self
            .data_device
            .as_ref()
            .and_then(|dd| dd.data().drag_offer())
        else {
            return;
        };
        let IncomingDrag { mime, kind, x, y } = drag;
        match offer.receive(mime) {
            Ok(pipe) => self.read_pipe(pipe, max_bytes(kind, MAX_DROP_BYTES), move |app, bytes| {
                if let Some(bytes) = bytes {
                    offer.finish();
                    offer.destroy();
                    if !bytes.is_empty() && !app.refuse_cut_image(kind, bytes) {
                        app.core.on_drop(x, y, Pasted::from_bytes(kind, bytes));
                    }
                } else {
                    offer.destroy();
                }
            }),
            Err(_) => offer.destroy(),
        }
    }
}

impl DataOfferHandler for App {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer,
        _: smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer,
        _: smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}

impl DataSourceHandler for App {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
        _: Option<String>,
    ) {
    }
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
        _: String,
        mut write_pipe: WritePipe,
    ) {
        let data = self.clipboard_text.as_bytes().to_vec();
        if data.is_empty() {
            return;
        }
        set_fd_nonblocking(write_pipe.as_raw_fd());
        let mut offset = 0usize;
        while offset < data.len() {
            match write_pipe.write(&data[offset..]) {
                Ok(0) => return,
                Ok(n) => offset += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let _ = self.loop_handle.insert_source(
                        write_pipe,
                        move |(), file, _app: &mut App| {
                            while offset < data.len() {
                                match (&**file).write(&data[offset..]) {
                                    Ok(0) => return PostAction::Remove,
                                    Ok(n) => offset += n,
                                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                                        continue;
                                    }
                                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                        return PostAction::Continue;
                                    }
                                    Err(_) => return PostAction::Remove,
                                }
                            }
                            PostAction::Remove
                        },
                    );
                    return;
                }
                Err(_) => return,
            }
        }
    }
    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
    ) {
        if self
            .copy_source
            .as_ref()
            .is_some_and(|cur| cur.inner() == source)
        {
            self.copy_source = None;
        }
    }
    fn dnd_dropped(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
    ) {
    }
    fn dnd_finished(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
    ) {
    }
    fn action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
        _: smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_keyboard!(App);
delegate_pointer!(App);
delegate_data_device!(App);
delegate_xdg_shell!(App);
delegate_xdg_window!(App);
delegate_registry!(App);
delegate_activation!(App);

impl ActivationHandler for App {
    type RequestData = RequestData;

    fn new_token(&mut self, token: String, _data: &Self::RequestData) {
        if let Some(activation) = self.activation.as_ref() {
            activation.activate::<App>(self.window.wl_surface(), token);
        }
    }
}

fn set_fd_nonblocking(fd: std::os::fd::RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn spawn_and_reap(mut cmd: std::process::Command) {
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

fn main() -> std::process::ExitCode {
    if iskra_version::requested() {
        println!(
            "{}",
            iskra_version::line("iskra-gui", iskra_proto::PROTOCOL_VERSION)
        );
        return std::process::ExitCode::SUCCESS;
    }

    // A launcher's `stderr` is read by nobody; ours goes to a file then (ADR-0021). A panic is
    // recorded in that file even when `stderr` stays where it is.
    let log = logs::redirect_unwatched_stderr(logs::gui_log_path());
    match &log {
        Some(_) => {
            logs::install_panic_hook("iskra-gui", None);
            logs::announce("iskra-gui");
        }
        None => logs::install_panic_hook("iskra-gui", logs::gui_log_path()),
    }

    let (session_name, socket_path, config_path, explicit_config) = parse_args();
    let (config, lua, config_files, initial_toast) = match iskra_lua::load_config_file(&config_path)
    {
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
    // The server may not have read this config (named explicitly) or cannot (a `config.lua`,
    // ADR-0022). A config that failed to load is left out: its defaults would replace whatever
    // the server has.
    let send_server_config = initial_toast.is_none()
        && (explicit_config || ConfigFormat::of(&config_path) == ConfigFormat::Lua);

    let config_dir = match explicit_config {
        true => None,
        false => searched_config_dir(),
    };

    let conn = Connection::connect_to_env().expect("connect to Wayland display");
    let (globals, event_queue) = registry_queue_init(&conn).expect("init Wayland registry");
    let qh = event_queue.handle();

    let mut event_loop: EventLoop<App> = EventLoop::try_new().expect("create calloop event loop");
    let loop_handle = event_loop.handle();

    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor unavailable");
    let xdg_shell = XdgShell::bind(&globals, &qh).expect("xdg_wm_base unavailable");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm unavailable");
    let data_device_manager =
        DataDeviceManagerState::bind(&globals, &qh).expect("wl_data_device_manager unavailable");

    let activation = ActivationState::bind(&globals, &qh).ok();
    let (notify_tx, notify_rx) = loop_channel::channel::<NotifierEvent>();
    let notifier = DesktopNotifier::spawn(notify_tx);
    let _ = loop_handle.insert_source(notify_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg(ev) = event {
            app.core.handle_notifier_event(ev);
        }
    });
    let (agent_cli_tx, agent_cli_rx) = loop_channel::channel::<AgentCliDone>();
    let _ = loop_handle.insert_source(agent_cli_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg(done) = event {
            app.core.handle_agent_cli_done(done);
        }
    });
    let (link_failed_tx, link_failed_rx) = loop_channel::channel::<(String, String)>();
    let _ = loop_handle.insert_source(link_failed_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg((url, reason)) = event {
            app.core.link_open_failed(url, &reason);
        }
    });
    let (project_worker_tx, project_worker_rx) =
        loop_channel::channel::<(ServerId, ProjectWorkerEvent)>();
    let _ = loop_handle.insert_source(project_worker_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg((server, ev)) = event {
            app.core.handle_project_worker_event(server, ev);
        }
    });
    let (tunnel_tx, tunnel_rx) =
        loop_channel::channel::<(ServerId, Result<TunnelReady, TunnelError>)>();
    let _ = loop_handle.insert_source(tunnel_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg((server, result)) = event {
            app.core.tunnel_opened(server, result);
        }
    });
    let (staged_paste_tx, staged_paste_rx) = loop_channel::channel::<StagedPaste>();
    let _ = loop_handle.insert_source(staged_paste_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg((server, pane, staged)) = event {
            app.core.paste_staged(server, pane, staged);
        }
    });
    let (agent_send_tx, agent_send_rx) = loop_channel::channel::<AgentSendPrepared>();
    let _ = loop_handle.insert_source(agent_send_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg(done) = event {
            app.core.handle_agent_send_prepared(done);
        }
    });
    let (theme_events_tx, theme_events_rx) = loop_channel::channel::<ThemeWorkerEvent>();
    let _ = loop_handle.insert_source(theme_events_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg(ev) = event {
            app.core.handle_theme_worker_event(ev);
        }
    });

    let surface = compositor.create_surface(&qh);
    let decorations = if config.window.titlebar {
        WindowDecorations::RequestServer
    } else {
        WindowDecorations::RequestClient
    };
    let window = xdg_shell.create_window(surface, decorations, &qh);
    let fractional_scale = FractionalScale::new(&globals, &qh, window.wl_surface());
    let remote = RemoteTarget::from_env();
    window.set_title(initial_window_title(
        &session_name,
        remote.as_ref().map(|r| r.host.as_str()),
    ));
    window.set_app_id("iskra");
    window.set_min_size(Some((240, 160)));
    window.commit();

    // Through `iskra remote` the server lives on another host: never start a local one there.
    let client = match &remote {
        Some(r) => ServerClient::connect(&socket_path).unwrap_or_else(|e| {
            eprintln!(
                "iskra-gui: cannot reach iskra-server on {} through {}: {e}",
                r.host,
                socket_path.display()
            );
            std::process::exit(1);
        }),
        None => {
            ServerClient::connect_or_spawn(&socket_path).expect("connect to or spawn iskra-server")
        }
    };
    // After an upgrade the previous daemon keeps its sessions on its own socket (ADR-0016).
    let initial_toast = initial_toast.or_else(|| {
        if remote.is_some() {
            return None;
        }
        let probes =
            daemons::probe_others(&default_socket_dir(), &socket_path, daemons::PROBE_TIMEOUT);
        daemons::others_summary(&probes, &socket_path).map(|summary| Toast {
            title: "Sessions on another iskra-server".to_string(),
            body: format!("{summary}. `iskra daemons` lists them, with how to attach or stop."),
            expires_at: Instant::now() + Duration::from_secs(12),
        })
    });
    let runner = match &remote {
        Some(r) => CliRunner::Remote(r.clone()),
        None => CliRunner::Local {
            cli: find_sibling_binary("iskra"),
            socket: socket_path.clone(),
        },
    };
    let core = AppCore::start(AppInit {
        config,
        lua,
        config_path: config_path.clone(),
        config_dir,
        config_files,
        send_server_config,
        client,
        socket: socket_path.clone(),
        runner,
        session_name,
        remote_host: remote.as_ref().map(|r| r.host.clone()),
        // A remote daemon's log is on its own host.
        server_log: match &remote {
            Some(_) => None,
            None => logs::server_log_path(&socket_path),
        },
        initial_toast,
        agent_send_tx,
        theme_events_tx,
    })
    .expect("attach to iskra-server");

    let config_watcher = match ConfigWatcher::new(&core.config_files) {
        Ok(w) => w,
        Err(err) => {
            eprintln!(
                "iskra-gui: failed to watch {}: {err}",
                config_path.display()
            );
            None
        }
    };
    if let Some(ref watcher) = config_watcher {
        let watch_fd = watcher.as_raw_fd();
        let watch_source = Generic::new(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(watch_fd) },
            Interest::READ,
            Mode::Level,
        );
        let _ = loop_handle.insert_source(watch_source, move |_, _, app: &mut App| {
            let changed = app
                .config_watcher
                .as_ref()
                .is_some_and(ConfigWatcher::drain_matches);
            if changed {
                app.core.reload_config(None);
            }
            Ok(PostAction::Continue)
        });
    }

    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .expect("register Wayland source");

    let seat_state = SeatState::new(&globals, &qh);
    let (data_device, data_device_seat) = match seat_state.seats().next() {
        Some(seat) => (
            Some(data_device_manager.get_data_device(&qh, &seat)),
            Some(seat),
        ),
        None => (None, None),
    };

    let mut app = App {
        core,
        conn: conn.clone(),
        registry_state: RegistryState::new(&globals),
        seat_state,
        output_state: OutputState::new(&globals, &qh),
        surface_outputs: Vec::new(),
        shm,
        data_device_manager,
        data_device,
        data_device_seat,
        copy_source: None,
        clipboard_text: String::new(),
        drag: None,
        qh,
        last_serial: 0,
        fractional_scale,
        window,
        compositor,
        keyboard: None,
        key_repeat: KeyRepeat::default(),
        key_repeat_timer: None,
        keyboard_seat: None,
        pointer: None,
        pointer_seat: None,
        cursor_icon: None,
        loop_handle,
        config_watcher,
        notifier,
        agent_cli_tx,
        link_failed_tx,
        project_worker_tx,
        tunnel_tx,
        staged_paste_tx,
        server_sources: HashMap::new(),
        activation,
        frame_callback_pending: false,
        next_renderer: None,
    };
    app.watch_server(ServerId::HOME);
    let mut last_log_check = Instant::now();
    while !app.core.exit {
        let timeout = match (app.core.next_idle_timeout(), app.renderer_due()) {
            (Some(idle), Some(renderer)) => Some(idle.min(renderer)),
            (idle, renderer) => idle.or(renderer),
        };
        if let Err(e) = event_loop.dispatch(timeout, &mut app) {
            // The compositor quit, or cut this window off for breaking the protocol.
            match conn.protocol_error() {
                Some(broken) => eprintln!("iskra-gui: the compositor closed the window: {broken}"),
                None => eprintln!("iskra-gui: lost the compositor: {e}"),
            }
            app.core.exit_error = true;
            break;
        }
        let now = Instant::now();
        app.core.tick(now);
        // A window can stay open for weeks; keep the log it writes to bounded meanwhile.
        if let Some(log) = &log
            && now.duration_since(last_log_check) >= logs::CHECK_INTERVAL
        {
            last_log_check = now;
            log.maintain();
        }
        app.run_effects();
        app.core.flush_servers();
        if app.core.exit {
            break;
        }
        app.recover_renderer();
        if app.core.will_draw() {
            app.request_frame_callback();
        }
        app.core.draw_if_needed();
        let _ = conn.flush();
    }

    // Best-effort flush (e.g. `Detach`) before tearing down.
    app.core.flush_servers();
    if app.core.exit_error {
        // The window goes without a word otherwise: let the notification that says why out.
        app.run_effects();
        app.notifier.finish(Duration::from_secs(1));
    }
    // Unregister `BorrowedFd` sources (`watch_source`) before `app` drops and closes their
    // underlying fds!
    drop(event_loop);
    // Drop GPU surface before wl_surface/window (and the viewport of the surface)!
    app.core.renderer.take();
    if app.core.exit_error {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}
