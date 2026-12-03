//! `iskra-gui` Slice 4A entrypoint: configurable, themed multi-pane Wayland + `wgpu` client attached to `iskra-server`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iskra_config::{Config, default_config_path};
use iskra_gui::agent_cli::{self, AgentCliDone};
use iskra_gui::app::{AgentSendPrepared, AppCore, ThemeWorkerEvent, Toast, builtin_theme_entries};
use iskra_gui::client::{ServerClient, find_sibling_binary};
use iskra_gui::flash;
use iskra_gui::images::ImageAssembler;
use iskra_gui::input::InputMods;
use iskra_gui::keys::KeyDispatcher;
use iskra_gui::notify::NotifierEvent;
use iskra_gui::palette::ModalBounds;
use iskra_gui::platform::{PasteTarget, PlatformEffect, WindowInfo, WindowOp};
use iskra_gui::renderer::{GpuRenderer, tab_bar_height};
use iskra_gui::sidebar::SidebarState;
use iskra_gui::text::TextEngine;
use iskra_gui::titlebar::Decorations;
use iskra_proto::{ClientMsg, PROTOCOL_VERSION, WireKeyAction, default_socket_path};

use iskra_vt::{Frame, Rgb};

mod wayland;
use wayland::keys::{evdev_to_ghostty_key, input_mods, key_input};
use wayland::notifier::DesktopNotifier;
use wayland::pointer::pointer_input;
use wayland::watch::ConfigWatcher;
use wayland::window::{window_info, xdg_resize_edge};

use smithay_client_toolkit::activation::{ActivationHandler, ActivationState, RequestData};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler;
use smithay_client_toolkit::data_device_manager::data_offer::DataOfferHandler;
use smithay_client_toolkit::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler,
};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::channel as loop_channel;
use smithay_client_toolkit::reexports::calloop::generic::Generic;
use smithay_client_toolkit::reexports::calloop::{EventLoop, Interest, Mode, PostAction};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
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
    copy_source: Option<CopyPasteSource>,
    clipboard_text: String,
    qh: QueueHandle<App>,
    last_serial: u32,
    window: Window,
    compositor: CompositorState,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    /// Seat owning `pointer`, for `xdg_toplevel` move/resize/menu requests.
    pointer_seat: Option<wl_seat::WlSeat>,
    /// Cursor last set on the pointer (reset on enter, when the compositor forgets it).
    cursor_icon: Option<CursorIcon>,
    loop_handle: smithay_client_toolkit::reexports::calloop::LoopHandle<'static, App>,
    config_watcher: Option<ConfigWatcher>,
    /// freedesktop notifications over D-Bus (agent alerts + OSC 9/777).
    notifier: DesktopNotifier,
    /// Socket of the server this GUI talks to, passed to `iskra` CLI children (Slice 8F).
    socket_path: PathBuf,
    /// Outcomes of agent interop CLI runs, delivered back onto the event loop.
    agent_cli_tx: loop_channel::Sender<AgentCliDone>,
    activation: Option<ActivationState>,
}

/// The Wayland side of `App`: carries out what the GUI logic queued in `effects`.
impl App {
    /// Entry point for Wayland key events: log the raw event, then hand it on platform-neutral.
    fn handle_wl_key(&mut self, event: KeyEvent, action: WireKeyAction, tag: &str) {
        if self.core.debug_keys {
            eprintln!(
                "[iskra:keys] +{}ms {action:?}{tag} raw={} key={:?} keysym={:#x}",
                self.core.start_time.elapsed().as_millis(),
                event.raw_code,
                evdev_to_ghostty_key(event.raw_code),
                event.keysym.raw(),
            );
        }
        self.core.handle_key_tagged(key_input(event), action, tag);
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
            PlatformEffect::OpenUrl(uri) => spawn_open_url(&uri),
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
            PlatformEffect::RunAgentCli { kind, pane } => {
                let tx = self.agent_cli_tx.clone();
                agent_cli::spawn(
                    find_sibling_binary("iskra"),
                    self.socket_path.clone(),
                    kind,
                    pane,
                    move |done| {
                        let _ = tx.send(done);
                    },
                );
            }
            PlatformEffect::ApplyLayout {
                layout,
                session,
                cwd,
            } => {
                let mut cmd = std::process::Command::new(find_sibling_binary("iskra"));
                cmd.arg("layout-apply")
                    .arg(layout)
                    .arg("--session")
                    .arg(session);
                if let Some(cwd) = cwd {
                    cmd.arg("--cwd").arg(cwd);
                }
                let _ = cmd
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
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

    /// Read the selection for `target`. The Wayland request is flushed at once and the pipe is
    /// read asynchronously on the event loop, so pasting (from other apps or from our own
    /// selection) can never deadlock.
    fn start_paste(&mut self, target: PasteTarget) {
        if let Some(dd) = &self.data_device
            && let Some(offer) = dd.data().selection_offer()
            && let Some(mime) = offer.with_mime_types(choose_text_mime)
            && let Ok(pipe) = offer.receive(mime)
        {
            let _ = self.conn.flush();
            set_fd_nonblocking(pipe.as_raw_fd());
            let max_bytes = target.max_bytes();
            let mut buf: Vec<u8> = Vec::new();
            let _ = self
                .loop_handle
                .insert_source(pipe, move |(), file, app: &mut App| {
                    let mut chunk = [0u8; 16 * 1024];
                    loop {
                        match (&**file).read(&mut chunk) {
                            Ok(0) => {
                                app.finish_paste(target, &buf);
                                return PostAction::Remove;
                            }
                            Ok(n) => {
                                let take = n.min(max_bytes.saturating_sub(buf.len()));
                                buf.extend_from_slice(&chunk[..take]);
                                if buf.len() >= max_bytes {
                                    app.finish_paste(target, &buf);
                                    return PostAction::Remove;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                return PostAction::Continue;
                            }
                            Err(_) => return PostAction::Remove,
                        }
                    }
                });
            return;
        }
        // No offer to read: fall back to the text we put on the clipboard ourselves.
        if self.copy_source.is_some() && !self.clipboard_text.is_empty() {
            let text = self.clipboard_text.clone();
            self.core.on_paste(target, text);
        }
    }

    fn finish_paste(&mut self, target: PasteTarget, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.core
                .on_paste(target, String::from_utf8_lossy(bytes).into_owned());
        }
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
        let new_factor = new_factor.max(1);
        if self.core.scale_factor != new_factor {
            self.core.scale_factor = new_factor;
            self.window.wl_surface().set_buffer_scale(new_factor);
            let eff_pt = self.core.effective_font_size_pt();
            self.core.text.reconfigure(
                self.core.config.font.family.as_deref(),
                eff_pt,
                self.core.config.font.line_height,
                new_factor as f32,
            );
            let (pw, ph) = self.core.physical_size();
            if let Some(renderer) = self.core.renderer.as_mut() {
                renderer.resize(pw, ph);
            }
            self.core.send_resize();
            self.core.request_redraw();
        }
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
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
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
        conn: &Connection,
        _qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let new_w = configure
            .new_size
            .0
            .map(|w| w.get())
            .unwrap_or(self.core.logical_width);
        let new_h = configure
            .new_size
            .1
            .map(|h| h.get())
            .unwrap_or(self.core.logical_height);
        self.core.logical_width = new_w.max(64);
        self.core.logical_height = new_h.max(64);
        self.core.configured = true;
        self.core.window_info = window_info(&configure);

        let (pw, ph) = self.core.physical_size();
        if self.core.renderer.is_none() {
            let display_ptr = conn.backend().display_ptr().cast();
            let surface_ptr = self.window.wl_surface().id().as_ptr().cast();
            let gpu = unsafe { GpuRenderer::new(display_ptr, surface_ptr, pw, ph) };
            if self.core.debug_render {
                eprintln!("[iskra:render] gpu {}", gpu.backend_summary());
            }
            self.core.renderer = Some(gpu);
        } else if let Some(renderer) = self.core.renderer.as_mut() {
            renderer.resize(pw, ph);
        }

        self.core.send_resize();
        self.core.request_redraw();
        self.core.draw_if_needed();
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.data_device.is_none() {
            self.data_device = Some(self.data_device_manager.get_data_device(qh, &seat));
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
        }
        if capability == Capability::Keyboard
            && self.keyboard.is_none()
            && let Ok(kbd) = self.seat_state.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.loop_handle.clone(),
                Box::new(move |state, _wl_kbd, event| {
                    state.handle_wl_key(event, WireKeyAction::Repeat, "(timer)");
                }),
            )
        {
            if self.core.debug_keys {
                eprintln!(
                    "[iskra:keys] +{}ms wl_keyboard bound version={}",
                    self.core.start_time.elapsed().as_millis(),
                    kbd.version()
                );
            }
            self.keyboard = Some(kbd);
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
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(kbd) = self.keyboard.take()
        {
            kbd.release();
        }
        if capability == Capability::Pointer
            && let Some(ptr) = self.pointer.take()
        {
            ptr.pointer().release();
            self.pointer_seat = None;
            self.cursor_icon = None;
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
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
        self.core.focused = true;
        let _ = self
            .core
            .client
            .send(&ClientMsg::WindowFocus { focused: true });
        self.core.request_redraw();
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.core.focused = false;
        self.core.keys.cancel_leader();
        let _ = self
            .core
            .client
            .send(&ClientMsg::WindowFocus { focused: false });
        self.core.request_redraw();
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
        self.handle_wl_key(event, WireKeyAction::Press, "");
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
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
        let ctrl_changed = modifiers.ctrl != self.core.modifiers.ctrl;
        self.core.modifiers = input_mods(modifiers);
        if ctrl_changed {
            self.core.refresh_hovered_link();
        }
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
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
        _: f64,
        _: f64,
        _: &wl_surface::WlSurface,
    ) {
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice) {}
    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
        _: f64,
        _: f64,
    ) {
    }
    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
    }
    fn drop_performed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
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

fn choose_text_mime(mimes: &[String]) -> Option<String> {
    for wanted in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
        if let Some(m) = mimes.iter().find(|m| m.eq_ignore_ascii_case(wanted)) {
            return Some(m.clone());
        }
    }
    mimes
        .iter()
        .find(|m| m.to_ascii_lowercase().starts_with("text/plain"))
        .cloned()
}

fn spawn_open_url(uri: &str) {
    if !flash::is_openable_url(uri) {
        return;
    }
    let _ = std::process::Command::new("xdg-open")
        .arg(uri)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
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

fn main() -> std::process::ExitCode {
    let (session_name, socket_path, config_path, explicit_config) = parse_args();
    let (config, initial_toast) = match Config::load_from_path(&config_path) {
        Ok((cfg, warnings)) => {
            for w in &warnings {
                eprintln!("iskra-gui config warning ({}): {w}", config_path.display());
            }
            (cfg, None)
        }
        Err(err) => {
            eprintln!("iskra-gui config error ({}): {err}", config_path.display());
            (
                Config::default(),
                Some(Toast {
                    title: "Config error".to_string(),
                    body: err,
                    expires_at: Instant::now() + Duration::from_secs(5),
                }),
            )
        }
    };
    let chrome_colors = config.chrome_colors();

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
    let window_title = format!("iskra [{session_name}]");
    window.set_title(window_title.clone());
    window.set_app_id("iskra");
    window.set_min_size(Some((240, 160)));
    window.commit();

    let text = TextEngine::with_options(
        config.font.family.as_deref(),
        config.font.size,
        config.font.line_height,
        1.0,
    );
    let m = text.metrics();
    let bar_h = tab_bar_height(m.height);
    let init_w = config.window.width;
    let init_h = config.window.height;
    let init_pad = config.window.padding;
    let init_cols = ((init_w as f32 - init_pad * 2.0) / m.width)
        .floor()
        .max(1.0) as u16;
    // First guess assumes we draw the title bar; the first configure corrects it.
    let init_titlebar_h = if config.window.titlebar {
        Decorations::titlebar_height(1.0, m.height)
    } else {
        0.0
    };
    let init_rows = ((init_h as f32 - bar_h - init_titlebar_h - init_pad * 2.0) / m.height)
        .floor()
        .max(1.0) as u16;

    let mut client =
        ServerClient::connect_or_spawn(&socket_path).expect("connect to or spawn iskra-server");
    client
        .send(&ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .expect("send Hello");
    client
        .send(&ClientMsg::Attach {
            session: Some(session_name.clone()),
            cols: init_cols,
            rows: init_rows,
            cell_width_px: m.width.round() as u32,
            cell_height_px: m.height.round() as u32,
        })
        .expect("send Attach");
    // Agent status changes across every session drive desktop notifications.
    let _ = client.send(&ClientMsg::SubscribeEvents {
        enabled: true,
        session: None,
        filters: vec!["status.changed".to_string(), "pane.exited".to_string()],
    });
    if explicit_config {
        let _ = client.send(&ClientMsg::SetTheme {
            theme: config.wire_theme(),
        });
    }

    let config_watcher = match ConfigWatcher::new(&config_path) {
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
                app.core.reload_config(true);
            }
            Ok(PostAction::Continue)
        });
    }

    let server_raw_fd = client.as_fd().as_raw_fd();
    let server_source = Generic::new(
        unsafe { std::os::fd::BorrowedFd::borrow_raw(server_raw_fd) },
        Interest::READ,
        Mode::Level,
    );
    let socket_path_log = socket_path.clone();
    loop_handle
        .insert_source(server_source, move |_, _, app: &mut App| {
            let ipc_t0 = if app.core.debug_render {
                Some(Instant::now())
            } else {
                None
            };
            app.core.incoming.clear();
            match app.core.client.read_messages(&mut app.core.incoming) {
                Ok(eof) => {
                    let mut msgs = std::mem::take(&mut app.core.incoming);
                    let count = msgs.len();
                    for msg in msgs.drain(..) {
                        app.core.handle_server_msg(msg);
                    }
                    app.core.incoming = msgs;
                    if let Some(t0) = ipc_t0 {
                        app.core.last_ipc_ms += t0.elapsed().as_secs_f64() * 1000.0;
                        app.core.last_ipc_msgs += count;
                    }
                    if eof {
                        if !app.core.detach_requested && !app.core.exit {
                            eprintln!(
                                "iskra-gui: server at {} closed the connection unexpectedly",
                                socket_path_log.display()
                            );
                            app.core.exit_error = true;
                        }
                        app.core.exit = true;
                        return Ok(PostAction::Remove);
                    }
                }
                Err(err) => {
                    eprintln!(
                        "iskra-gui: IPC error on {}: {err} (protocol mismatch with running iskra-server?)",
                        socket_path_log.display()
                    );
                    app.core.exit_error = true;
                    app.core.exit = true;
                    return Ok(PostAction::Remove);
                }
            }
            Ok(PostAction::Continue)
        })
        .expect("register server socket source");

    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .expect("register Wayland source");

    let fallback_frame = Frame::blank(
        init_cols,
        init_rows,
        Rgb::new(
            config.theme.foreground.r,
            config.theme.foreground.g,
            config.theme.foreground.b,
        ),
        Rgb::new(
            config.theme.background.r,
            config.theme.background.g,
            config.theme.background.b,
        ),
    );
    let sidebar = SidebarState::new(config.sidebar.enabled, config.sidebar.width_cols);
    let keys = KeyDispatcher::with_config(config.keys.clone());

    let debug_keys = std::env::var("ISKRA_DEBUG_KEYS")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);
    let debug_mouse = std::env::var("ISKRA_DEBUG_MOUSE")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);
    let debug_render = std::env::var("ISKRA_DEBUG_RENDER")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);

    let seat_state = SeatState::new(&globals, &qh);
    let data_device = seat_state
        .seats()
        .next()
        .map(|seat| data_device_manager.get_data_device(&qh, &seat));

    let core = AppCore {
        reported_refresh_mhz: 0,
        window_info: WindowInfo::INITIAL,
        effects: Vec::new(),
        window_title,
        titlebar_hover: None,
        titlebar_pressed: None,
        last_titlebar_click: None,
        config_path,
        config,
        chrome_colors,
        font_size_offset_pt: 0.0,
        renderer: None,
        text,
        client,
        session_name,
        focused_pane: None,
        layout: None,
        frames: HashMap::new(),
        pane_scrollbars: HashMap::new(),
        pane_mouse_tracking: HashMap::new(),
        pane_placements: HashMap::new(),
        images: ImageAssembler::default(),
        fallback_frame,
        tab_hitboxes: Vec::new(),
        sidebar_hitboxes: Vec::new(),
        attention_jump_pending: false,
        agent_send: None,
        focus_recency: HashMap::new(),
        focus_seq: 0,
        preview_captured: None,
        agent_clock_tick: Instant::now(),
        notifier_actions: None,
        agent_send_tx,
        theme_events_tx,
        theme_catalog: builtin_theme_entries(),
        theme_cache: HashMap::new(),
        theme_loading: HashSet::new(),
        theme_commit_pending: None,
        resync_requested: false,
        agent_seen: HashMap::new(),
        agent_notices: HashMap::new(),
        pane_notice: HashMap::new(),
        pending_notices: HashMap::new(),
        next_notice_tag: 1,
        activation_tokens: HashMap::new(),
        modal_rows: Vec::new(),
        modal_bounds: ModalBounds::default(),
        sidebar,
        modal: None,
        overview_subscribed: false,
        pending_focus_moves: VecDeque::new(),
        kitty_flags: 0,
        last_title: String::new(),
        mouse_drag: None,
        copy_mode: None,
        pending_extract_exits: VecDeque::new(),
        yank_highlight: None,
        last_click: None,
        pointer_buttons_down: 0,
        mouse_captured_pane: None,
        rename_tab: None,
        pane_pick: None,
        attention_tabs: HashSet::new(),
        pane_progress: HashMap::new(),
        hovered_link: None,
        last_link_query: None,
        last_pointer_pos: None,
        pending_hyperlink_hint: None,
        toast: initial_toast,
        logical_width: init_w,
        logical_height: init_h,
        scale_factor: 1,
        configured: false,
        focused: true,
        show_overlay: false,
        debug_keys,
        debug_mouse,
        debug_render,
        start_time: Instant::now(),
        modifiers: InputMods::default(),
        keys,
        needs_redraw: true,
        theme_preview: None,
        pending_frame_ack: None,
        last_ipc_ms: 0.0,
        last_ipc_msgs: 0,
        last_frame_seq: 0,
        exit: false,
        exit_error: false,
        detach_requested: false,
        incoming: Vec::with_capacity(32),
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
        copy_source: None,
        clipboard_text: String::new(),
        qh,
        last_serial: 0,
        window,
        compositor,
        keyboard: None,
        pointer: None,
        pointer_seat: None,
        cursor_icon: None,
        loop_handle,
        config_watcher,
        notifier,
        socket_path: socket_path.clone(),
        agent_cli_tx,
        activation,
    };
    app.core.spawn_theme_catalog_refresh();

    while !app.core.exit {
        let timeout = app.core.next_idle_timeout();
        event_loop
            .dispatch(timeout, &mut app)
            .expect("calloop dispatch");
        let now = Instant::now();
        if let Some(ref t) = app.core.toast
            && now >= t.expires_at
        {
            app.core.toast = None;
            app.core.request_redraw();
        }
        if let Some((_, expires_at)) = app.core.yank_highlight
            && now >= expires_at
        {
            app.core.yank_highlight = None;
            app.core.request_redraw();
        }
        app.core.tick_agent_clock();
        app.run_effects();
        let _ = app.core.client.flush();
        app.core.draw_if_needed();
        let _ = conn.flush();
    }

    // Drop GPU surface before wl_surface/window!
    app.core.renderer.take();
    if app.core.exit_error {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_text_mime_prefers_utf8_and_handles_variants() {
        let mimes = vec![
            "image/png".to_string(),
            "text/plain".to_string(),
            "text/plain;charset=utf-8".to_string(),
        ];
        assert_eq!(
            choose_text_mime(&mimes).as_deref(),
            Some("text/plain;charset=utf-8")
        );

        let spaced = vec!["text/plain; charset=utf-8".to_string()];
        assert_eq!(
            choose_text_mime(&spaced).as_deref(),
            Some("text/plain; charset=utf-8")
        );

        let utf8_str = vec!["UTF8_STRING".to_string()];
        assert_eq!(choose_text_mime(&utf8_str).as_deref(), Some("UTF8_STRING"));

        let none = vec!["image/png".to_string()];
        assert_eq!(choose_text_mime(&none), None);
    }
}
