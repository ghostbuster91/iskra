//! `iskra-gui` Slice 2B entrypoint: multi-pane Wayland + `wgpu` client attached to `iskra-server`.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::Duration;

use iskra_gui::client::{ServerClient, wire_update_to_dirty_frame};
use iskra_gui::keys::{
    KeyDispatcher, KeyDisposition, LocalAction, evdev_to_ghostty_key, to_wire_key_event,
};
use iskra_gui::renderer::{GpuRenderer, SceneChrome, TabHitbox, tab_bar_height};
use iskra_gui::text::TextEngine;
use iskra_proto::{
    ClientMsg, LayoutSnapshot, PROTOCOL_VERSION, PaneId, ServerMsg, WireKeyAction,
    default_socket_path,
};
use iskra_vt::{Frame, Theme};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler;
use smithay_client_toolkit::data_device_manager::data_offer::DataOfferHandler;
use smithay_client_toolkit::data_device_manager::data_source::DataSourceHandler;
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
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
    BTN_LEFT, PointerEvent, PointerEventKind, PointerHandler,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_compositor, delegate_data_device, delegate_keyboard, delegate_output,
    delegate_pointer, delegate_registry, delegate_seat, delegate_shm, delegate_xdg_shell,
    delegate_xdg_window, registry_handlers,
};

const FONT_SIZE_PT: f32 = 12.0;
const PADDING_LOGICAL: f32 = 6.0;

struct App {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    shm: Shm,
    data_device_manager: DataDeviceManagerState,
    data_device: Option<smithay_client_toolkit::data_device_manager::data_device::DataDevice>,
    window: Window,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    loop_handle: smithay_client_toolkit::reexports::calloop::LoopHandle<'static, App>,

    renderer: Option<GpuRenderer>,
    text: TextEngine,
    client: ServerClient,
    session_name: String,
    focused_pane: Option<PaneId>,
    layout: Option<LayoutSnapshot>,
    frames: HashMap<PaneId, Frame>,
    fallback_frame: Frame,
    tab_hitboxes: Vec<TabHitbox>,
    kitty_flags: u8,
    last_title: String,

    logical_width: u32,
    logical_height: u32,
    scale_factor: i32,
    configured: bool,
    focused: bool,
    show_overlay: bool,
    debug_keys: bool,
    modifiers: Modifiers,
    keys: KeyDispatcher,
    needs_redraw: bool,
    exit: bool,
    exit_error: bool,
    detach_requested: bool,
    incoming: Vec<ServerMsg>,
}

impl App {
    fn physical_size(&self) -> (u32, u32) {
        let s = self.scale_factor.max(1) as u32;
        (
            (self.logical_width * s).max(1),
            (self.logical_height * s).max(1),
        )
    }

    fn padding_px(&self) -> f32 {
        (PADDING_LOGICAL * self.scale_factor.max(1) as f32).round()
    }

    fn grid_dimensions(&self) -> (u16, u16, u32, u32) {
        let (pw, ph) = self.physical_size();
        let pad = self.padding_px();
        let m = self.text.metrics();
        let bar_h = tab_bar_height(m.height);
        let avail_w = (pw as f32 - pad * 2.0).max(m.width);
        let avail_h = (ph as f32 - bar_h - pad * 2.0).max(m.height);
        let cols = (avail_w / m.width).floor().max(1.0) as u16;
        let rows = (avail_h / m.height).floor().max(1.0) as u16;
        (cols, rows, m.width.round() as u32, m.height.round() as u32)
    }

    fn send_resize(&mut self) {
        if self.focused_pane.is_none() {
            return;
        }
        let (cols, rows, cw, ch) = self.grid_dimensions();
        let _ = self.client.send(&ClientMsg::ResizeViewport {
            cols,
            rows,
            cell_width_px: cw,
            cell_height_px: ch,
        });
    }

    fn request_redraw(&mut self) {
        self.needs_redraw = true;
    }

    fn draw_if_needed(&mut self) {
        if !self.configured || !self.needs_redraw {
            return;
        }
        self.needs_redraw = false;

        let pad = self.padding_px();
        let chrome = SceneChrome {
            padding: pad,
            window_focused: self.focused,
            show_overlay: self.show_overlay,
            leader_active: self.keys.is_leader_active(),
            kitty_flags: self.kitty_flags,
            session_name: &self.session_name,
        };
        if let Some(renderer) = self.renderer.as_mut() {
            self.tab_hitboxes = renderer.render_scene(
                self.layout.as_ref(),
                &self.frames,
                &self.fallback_frame,
                &mut self.text,
                &chrome,
            );
        }
    }

    fn pane_at_physical(&self, px: f32, py: f32) -> Option<PaneId> {
        let layout = self.layout.as_ref()?;
        let pad = self.padding_px();
        let m = self.text.metrics();
        // Check floating popup first, then tiled panes.
        for p in layout.panes.iter().rev() {
            let x0 = pad + p.rect.x as f32 * m.width;
            let y0 = pad + p.rect.y as f32 * m.height;
            let x1 = x0 + p.rect.cols as f32 * m.width;
            let y1 = y0 + p.rect.rows as f32 * m.height;
            if px >= x0 && px < x1 && py >= y0 && py < y1 {
                return Some(p.pane);
            }
        }
        None
    }

    fn handle_server_msg(&mut self, msg: ServerMsg) {
        match msg {
            ServerMsg::Welcome { .. }
            | ServerMsg::Ok
            | ServerMsg::Sessions(_)
            | ServerMsg::PaneCreated { .. }
            | ServerMsg::FocusMoved { .. }
            | ServerMsg::CapturedText { .. } => {}
            ServerMsg::Attached {
                session_name, pane, ..
            } => {
                self.session_name = session_name;
                self.focused_pane = Some(pane);
                self.window
                    .set_title(format!("iskra [{}]", self.session_name));
                if self.configured {
                    self.send_resize();
                }
            }
            ServerMsg::LayoutUpdate(layout) => {
                self.session_name = layout.session_name.clone();
                self.focused_pane = Some(layout.focused_pane);
                let visible_ids: HashSet<u64> = layout.panes.iter().map(|p| p.pane.0).collect();
                self.frames.retain(|pid, _| visible_ids.contains(&pid.0));
                self.text.prune_panes(&visible_ids);
                self.layout = Some(layout);
                self.request_redraw();
            }
            ServerMsg::FrameUpdate(upd) => {
                let pane_id = upd.pane;
                if self.focused_pane == Some(pane_id) {
                    self.kitty_flags = upd.kitty_flags;
                    if let Some(ref title) = upd.title
                        && *title != self.last_title
                    {
                        self.last_title = title.clone();
                        self.window
                            .set_title(format!("{title} — iskra [{}]", self.session_name));
                    }
                }
                let dirty = wire_update_to_dirty_frame(upd);
                let frame = self.frames.entry(pane_id).or_insert_with(|| {
                    Frame::blank(dirty.cols, dirty.rows, dirty.default_fg, dirty.default_bg)
                });
                frame.apply_dirty_rows(dirty);
                self.request_redraw();
            }
            ServerMsg::SessionClosed { .. } => {
                self.exit = true;
            }
            ServerMsg::Error { message } => {
                eprintln!("iskra-server error: {message}");
            }
        }
    }

    fn select_relative_tab(&mut self, delta: isize) {
        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let count = layout.tabs.len();
        if count <= 1 {
            return;
        }
        let cur_pos = layout.tabs.iter().position(|t| t.active).unwrap_or(0) as isize;
        let next_pos = (cur_pos + delta).rem_euclid(count as isize) as usize;
        let next_index = layout.tabs[next_pos].index;
        let _ = self.client.send(&ClientMsg::SelectTab {
            session: None,
            index: next_index,
            create_if_missing: false,
        });
    }

    fn handle_key(&mut self, event: KeyEvent, action: WireKeyAction) {
        let was_leader = self.keys.is_leader_active();
        let disposition = self.keys.process(&event, &self.modifiers, action);
        if self.debug_keys {
            let key = evdev_to_ghostty_key(event.raw_code);
            let m = &self.modifiers;
            eprintln!(
                "[iskra:keys] {action:?} raw={} key={key:?} keysym={:#x} utf8={:?} mods=(c:{} a:{} s:{} l:{} caps:{} num:{}) leader:{}->{} => {disposition:?}",
                event.raw_code,
                event.keysym.raw(),
                event.utf8,
                u8::from(m.ctrl),
                u8::from(m.alt),
                u8::from(m.shift),
                u8::from(m.logo),
                u8::from(m.caps_lock),
                u8::from(m.num_lock),
                u8::from(was_leader),
                u8::from(self.keys.is_leader_active()),
            );
        }
        match disposition {
            KeyDisposition::Consumed { redraw } => {
                if redraw || was_leader != self.keys.is_leader_active() {
                    self.request_redraw();
                }
                return;
            }
            KeyDisposition::Action(local) => {
                if was_leader != self.keys.is_leader_active() {
                    self.request_redraw();
                }
                match local {
                    LocalAction::ToggleOverlay if action == WireKeyAction::Press => {
                        self.show_overlay = !self.show_overlay;
                        self.request_redraw();
                    }
                    LocalAction::PasteClipboard if action == WireKeyAction::Press => {
                        self.paste_from_clipboard();
                    }
                    LocalAction::Detach if action == WireKeyAction::Press => {
                        self.detach_requested = true;
                        let _ = self.client.send(&ClientMsg::Detach);
                        self.exit = true;
                    }
                    LocalAction::ScrollUp(d) | LocalAction::ScrollDown(d) => {
                        if let Some(pane) = self.focused_pane {
                            let _ = self.client.send(&ClientMsg::Scroll { pane, delta: d });
                        }
                    }
                    LocalAction::NewTab if action == WireKeyAction::Press => {
                        let _ = self.client.send(&ClientMsg::NewTab {
                            session: None,
                            name: None,
                            cwd: None,
                            command: None,
                            focus: true,
                        });
                    }
                    LocalAction::NextTab if action == WireKeyAction::Press => {
                        self.select_relative_tab(1);
                    }
                    LocalAction::PrevTab if action == WireKeyAction::Press => {
                        self.select_relative_tab(-1);
                    }
                    LocalAction::SelectTab {
                        index,
                        create_if_missing,
                    } if action == WireKeyAction::Press => {
                        let _ = self.client.send(&ClientMsg::SelectTab {
                            session: None,
                            index,
                            create_if_missing,
                        });
                    }
                    LocalAction::Split(axis) if action == WireKeyAction::Press => {
                        let _ = self.client.send(&ClientMsg::SplitPane {
                            session: None,
                            pane: None,
                            axis,
                            ratio: 0.5,
                            cwd: None,
                            command: None,
                            focus: true,
                        });
                    }
                    LocalAction::ClosePane if action == WireKeyAction::Press => {
                        let _ = self.client.send(&ClientMsg::ClosePane {
                            session: None,
                            pane: self.focused_pane,
                        });
                    }
                    LocalAction::FocusDir(dir) if action == WireKeyAction::Press => {
                        let _ = self
                            .client
                            .send(&ClientMsg::FocusDirection { session: None, dir });
                    }
                    LocalAction::ResizeDir(dir) => {
                        let _ = self.client.send(&ClientMsg::ResizePane {
                            session: None,
                            pane: self.focused_pane,
                            dir,
                            delta: 0.05,
                        });
                    }
                    LocalAction::TogglePopup if action == WireKeyAction::Press => {
                        let has_popup = self
                            .layout
                            .as_ref()
                            .is_some_and(|l| l.panes.iter().any(|p| p.floating));
                        if has_popup {
                            let _ = self.client.send(&ClientMsg::ClosePopup { session: None });
                        } else {
                            let _ = self.client.send(&ClientMsg::OpenPopup {
                                session: None,
                                width_pct: 85,
                                height_pct: 80,
                                cwd: None,
                                command: None,
                            });
                        }
                    }
                    _ => {}
                }
                return;
            }
            KeyDisposition::Forward => {
                if was_leader != self.keys.is_leader_active() {
                    self.request_redraw();
                }
            }
        }

        let Some(pane) = self.focused_pane else {
            return;
        };
        if matches!(action, WireKeyAction::Press | WireKeyAction::Repeat) {
            let _ = self.client.send(&ClientMsg::ScrollBottom { pane });
        }

        let wire_event = to_wire_key_event(&event, &self.modifiers, action);
        let _ = self.client.send(&ClientMsg::KeyInput {
            pane,
            event: wire_event,
        });
    }

    fn paste_from_clipboard(&mut self) {
        let Some(pane) = self.focused_pane else {
            return;
        };
        let Some(dd) = &self.data_device else {
            return;
        };
        let Some(offer) = dd.data().selection_offer() else {
            return;
        };
        let mime = offer.with_mime_types(|mimes| {
            for wanted in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
                if mimes.iter().any(|m| m == wanted) {
                    return Some(wanted.to_string());
                }
            }
            None
        });
        let Some(mime) = mime else {
            return;
        };
        if let Ok(mut pipe) = offer.receive(mime) {
            let mut buf = String::new();
            if pipe.read_to_string(&mut buf).is_ok() && !buf.is_empty() {
                let _ = self.client.send(&ClientMsg::Paste { pane, text: buf });
            }
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        let new_factor = new_factor.max(1);
        if self.scale_factor != new_factor {
            self.scale_factor = new_factor;
            self.window.wl_surface().set_buffer_scale(new_factor);
            self.text.set_scale(FONT_SIZE_PT, new_factor as f32);
            let (pw, ph) = self.physical_size();
            if let Some(renderer) = self.renderer.as_mut() {
                renderer.resize(pw, ph);
            }
            self.send_resize();
            self.request_redraw();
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
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.detach_requested = true;
        let _ = self.client.send(&ClientMsg::Detach);
        self.exit = true;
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
            .unwrap_or(self.logical_width);
        let new_h = configure
            .new_size
            .1
            .map(|h| h.get())
            .unwrap_or(self.logical_height);
        self.logical_width = new_w.max(64);
        self.logical_height = new_h.max(64);
        self.configured = true;

        let (pw, ph) = self.physical_size();
        if self.renderer.is_none() {
            let display_ptr = conn.backend().display_ptr().cast();
            let surface_ptr = self.window.wl_surface().id().as_ptr().cast();
            self.renderer = Some(unsafe { GpuRenderer::new(display_ptr, surface_ptr, pw, ph) });
        } else if let Some(renderer) = self.renderer.as_mut() {
            renderer.resize(pw, ph);
        }

        self.send_resize();
        self.request_redraw();
        self.draw_if_needed();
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
        if capability == Capability::Keyboard
            && self.keyboard.is_none()
            && let Ok(kbd) = self.seat_state.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.loop_handle.clone(),
                Box::new(move |state, _wl_kbd, event| {
                    state.handle_key(event, WireKeyAction::Repeat);
                }),
            )
        {
            self.keyboard = Some(kbd);
        }
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(ptr) = self.seat_state.get_pointer(qh, &seat)
        {
            self.pointer = Some(ptr);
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
            ptr.release();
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
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.focused = true;
        let _ = self.client.send(&ClientMsg::WindowFocus { focused: true });
        self.request_redraw();
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.focused = false;
        self.keys.cancel_leader();
        let _ = self.client.send(&ClientMsg::WindowFocus { focused: false });
        self.request_redraw();
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event, WireKeyAction::Press);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event, WireKeyAction::Release);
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
        if self.debug_keys {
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
        self.modifiers = modifiers;
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event, WireKeyAction::Repeat);
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _info: RepeatInfo,
    ) {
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
        let scale = self.scale_factor.max(1) as f32;
        for ev in events {
            let px = ev.position.0 as f32 * scale;
            let py = ev.position.1 as f32 * scale;
            match ev.kind {
                PointerEventKind::Press { button, .. } if button == BTN_LEFT => {
                    // Check bottom tab pills first.
                    if let Some(hit) = self
                        .tab_hitboxes
                        .iter()
                        .find(|h| px >= h.x0 && px <= h.x1 && py >= h.y0 && py <= h.y1)
                    {
                        let _ = self.client.send(&ClientMsg::SelectTab {
                            session: None,
                            index: hit.index,
                            create_if_missing: false,
                        });
                    } else if let Some(pane) = self.pane_at_physical(px, py)
                        && self.focused_pane != Some(pane)
                    {
                        let _ = self.client.send(&ClientMsg::FocusPane { pane });
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    let delta = if vertical.discrete != 0 {
                        vertical.discrete as isize * 3
                    } else if vertical.absolute.abs() > 0.5 {
                        (vertical.absolute / 10.0).round() as isize
                    } else {
                        0
                    };
                    if delta != 0
                        && let Some(pane) = self.pane_at_physical(px, py).or(self.focused_pane)
                    {
                        let _ = self.client.send(&ClientMsg::Scroll { pane, delta });
                    }
                }
                _ => {}
            }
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
        _: WritePipe,
    ) {
    }
    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
    ) {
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

fn parse_args() -> (String, PathBuf) {
    let mut args = std::env::args().skip(1);
    let mut session = "main".to_string();
    let mut socket: Option<PathBuf> = None;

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
            _ => {}
        }
    }
    (session, socket.unwrap_or_else(default_socket_path))
}

fn main() -> std::process::ExitCode {
    let (session_name, socket_path) = parse_args();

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

    let surface = compositor.create_surface(&qh);
    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title(format!("iskra [{session_name}]"));
    window.set_app_id("iskra");
    window.set_min_size(Some((240, 160)));
    window.commit();

    let text = TextEngine::new(FONT_SIZE_PT, 1.0);
    let m = text.metrics();
    let bar_h = tab_bar_height(m.height);
    let init_w = 1000u32;
    let init_h = 680u32;
    let init_cols = ((init_w as f32 - PADDING_LOGICAL * 2.0) / m.width)
        .floor()
        .max(1.0) as u16;
    let init_rows = ((init_h as f32 - bar_h - PADDING_LOGICAL * 2.0) / m.height)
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

    let server_raw_fd = client.as_fd().as_raw_fd();
    let server_source = Generic::new(
        unsafe { std::os::fd::BorrowedFd::borrow_raw(server_raw_fd) },
        Interest::READ,
        Mode::Level,
    );
    let socket_path_log = socket_path.clone();
    loop_handle
        .insert_source(server_source, move |_, _, app: &mut App| {
            app.incoming.clear();
            match app.client.read_messages(&mut app.incoming) {
                Ok(eof) => {
                    let msgs = std::mem::take(&mut app.incoming);
                    for msg in msgs {
                        app.handle_server_msg(msg);
                    }
                    if eof {
                        if !app.detach_requested && !app.exit {
                            eprintln!(
                                "iskra-gui: server at {} closed the connection unexpectedly",
                                socket_path_log.display()
                            );
                            app.exit_error = true;
                        }
                        app.exit = true;
                        return Ok(PostAction::Remove);
                    }
                }
                Err(err) => {
                    eprintln!(
                        "iskra-gui: IPC error on {}: {err} (protocol mismatch with running iskra-server?)",
                        socket_path_log.display()
                    );
                    app.exit_error = true;
                    app.exit = true;
                    return Ok(PostAction::Remove);
                }
            }
            Ok(PostAction::Continue)
        })
        .expect("register server socket source");

    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .expect("register Wayland source");

    let theme = Theme::kanagawa();
    let fallback_frame = Frame::blank(init_cols, init_rows, theme.foreground, theme.background);

    let debug_keys = std::env::var("ISKRA_DEBUG_KEYS")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);

    let mut app = App {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        shm,
        data_device_manager,
        data_device: None,
        window,
        keyboard: None,
        pointer: None,
        loop_handle,
        renderer: None,
        text,
        client,
        session_name,
        focused_pane: None,
        layout: None,
        frames: HashMap::new(),
        fallback_frame,
        tab_hitboxes: Vec::new(),
        kitty_flags: 0,
        last_title: String::new(),
        logical_width: init_w,
        logical_height: init_h,
        scale_factor: 1,
        configured: false,
        focused: true,
        show_overlay: false,
        debug_keys,
        modifiers: Modifiers::default(),
        keys: KeyDispatcher::new(),
        needs_redraw: true,
        exit: false,
        exit_error: false,
        detach_requested: false,
        incoming: Vec::with_capacity(32),
    };

    while !app.exit {
        event_loop
            .dispatch(Duration::from_millis(250), &mut app)
            .expect("calloop dispatch");
        let _ = app.client.flush();
        app.draw_if_needed();
        let _ = conn.flush();
    }

    // Drop GPU surface before wl_surface/window!
    app.renderer.take();
    if app.exit_error {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}
