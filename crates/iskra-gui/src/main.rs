//! `iskra-gui` Slice 0 entrypoint: single-pane native Wayland + `wgpu` + `libghostty-vt` terminal.

use std::io::Read;
use std::os::fd::AsRawFd;
use std::time::Duration;

use iskra_gui::keys::{LocalAction, check_local_action, to_key_input};
use iskra_gui::pty::Pty;
use iskra_gui::renderer::GpuRenderer;
use iskra_gui::text::TextEngine;
use iskra_vt::{DirtyState, KeyAction, Terminal};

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
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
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
    terminal: Terminal,
    pty: Pty,

    logical_width: u32,
    logical_height: u32,
    scale_factor: i32,
    configured: bool,
    focused: bool,
    show_overlay: bool,
    modifiers: Modifiers,
    needs_redraw: bool,
    exit: bool,
    read_buf: Vec<u8>,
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

    fn sync_grid_size(&mut self) {
        let (pw, ph) = self.physical_size();
        let pad = self.padding_px();
        let m = self.text.metrics();
        let avail_w = (pw as f32 - pad * 2.0).max(m.width);
        let avail_h = (ph as f32 - pad * 2.0).max(m.height);
        let cols = (avail_w / m.width).floor().max(1.0) as u16;
        let rows = (avail_h / m.height).floor().max(1.0) as u16;

        self.terminal
            .resize(cols, rows, m.width.round() as u32, m.height.round() as u32);
        self.pty.resize(
            cols,
            rows,
            (cols as f32 * m.width) as u16,
            (rows as f32 * m.height) as u16,
        );
        self.needs_redraw = true;
    }

    fn flush_terminal_responses(&mut self) {
        for resp in self.terminal.take_pty_writes() {
            self.pty.queue_write(&resp);
        }
        if let Some(title) = self.terminal.take_title_if_changed() {
            let display = if title.is_empty() {
                "iskra".to_string()
            } else {
                format!("{title} — iskra")
            };
            self.window.set_title(display);
        }
    }

    fn request_redraw(&mut self) {
        self.needs_redraw = true;
    }

    fn draw_if_needed(&mut self) {
        if !self.configured {
            return;
        }
        let dirty = self.terminal.update_render_state();
        if dirty == DirtyState::Clean && !self.needs_redraw {
            return;
        }
        self.needs_redraw = false;

        let frame = self.terminal.snapshot_frame();
        let pad = self.padding_px();
        let kitty_flags = self.terminal.kitty_keyboard_flags();

        if let Some(renderer) = self.renderer.as_mut() {
            renderer.render(
                &frame,
                &mut self.text,
                pad,
                self.focused,
                self.show_overlay,
                kitty_flags,
            );
        }
    }

    fn handle_key(&mut self, event: KeyEvent, action: KeyAction) {
        if matches!(action, KeyAction::Press | KeyAction::Repeat)
            && let Some(local) = check_local_action(&event, &self.modifiers)
        {
            match local {
                LocalAction::ToggleOverlay => {
                    if action == KeyAction::Press {
                        self.show_overlay = !self.show_overlay;
                        self.request_redraw();
                    }
                }
                LocalAction::PasteClipboard => {
                    if action == KeyAction::Press {
                        self.paste_from_clipboard();
                    }
                }
                LocalAction::ScrollUp(d) | LocalAction::ScrollDown(d) => {
                    self.terminal.scroll_delta(d);
                    self.request_redraw();
                }
            }
            return;
        }

        if matches!(action, KeyAction::Press | KeyAction::Repeat) {
            self.terminal.scroll_bottom();
        }

        let input = to_key_input(&event, &self.modifiers, action);
        let bytes = self.terminal.encode_key(&input);
        if !bytes.is_empty() {
            self.pty.queue_write(&bytes);
        }
    }

    fn paste_from_clipboard(&mut self) {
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
                let encoded = self.terminal.encode_paste(&buf);
                self.pty.queue_write(&encoded);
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
            self.sync_grid_size();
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

        self.sync_grid_size();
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
                    state.handle_key(event, KeyAction::Repeat);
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
        if let Some(seq) = self.terminal.encode_focus(true) {
            self.pty.queue_write(&seq);
        }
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
        if let Some(seq) = self.terminal.encode_focus(false) {
            self.pty.queue_write(&seq);
        }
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
        self.handle_key(event, KeyAction::Press);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_key(event, KeyAction::Release);
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _raw_modifiers: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _layout: u32,
    ) {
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
        self.handle_key(event, KeyAction::Repeat);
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
        for ev in events {
            if let PointerEventKind::Axis { vertical, .. } = ev.kind {
                let delta = if vertical.discrete != 0 {
                    vertical.discrete as isize * 3
                } else if vertical.absolute.abs() > 0.5 {
                    (vertical.absolute / 10.0).round() as isize
                } else {
                    0
                };
                if delta != 0 {
                    self.terminal.scroll_delta(delta);
                    self.request_redraw();
                }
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

fn main() {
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
    window.set_title("iskra");
    window.set_app_id("iskra");
    window.set_min_size(Some((240, 160)));
    window.commit();

    let text = TextEngine::new(FONT_SIZE_PT, 1.0);
    let m = text.metrics();
    let init_w = 1000u32;
    let init_h = 680u32;
    let init_cols = ((init_w as f32 - PADDING_LOGICAL * 2.0) / m.width)
        .floor()
        .max(1.0) as u16;
    let init_rows = ((init_h as f32 - PADDING_LOGICAL * 2.0) / m.height)
        .floor()
        .max(1.0) as u16;

    let terminal = Terminal::new(
        init_cols,
        init_rows,
        m.width.round() as u32,
        m.height.round() as u32,
    )
    .expect("create libghostty-vt terminal");
    let pty = Pty::spawn(
        init_cols,
        init_rows,
        (init_cols as f32 * m.width) as u16,
        (init_rows as f32 * m.height) as u16,
    )
    .expect("spawn PTY shell");

    let pty_raw_fd = pty.as_fd().as_raw_fd();
    // Register PTY master fd on the same calloop event loop (zero threads, zero locks).
    let pty_source = Generic::new(
        unsafe { std::os::fd::BorrowedFd::borrow_raw(pty_raw_fd) },
        Interest::READ,
        Mode::Level,
    );
    loop_handle
        .insert_source(pty_source, move |_, _, app: &mut App| {
            app.read_buf.clear();
            match app.pty.read_available(&mut app.read_buf) {
                Ok(Some(n)) if n > 0 => {
                    app.terminal.vt_write(&app.read_buf);
                    app.flush_terminal_responses();
                    app.request_redraw();
                }
                Ok(None) => {
                    app.exit = true;
                    return Ok(PostAction::Remove);
                }
                Ok(Some(_)) => {}
                Err(_) => {
                    app.exit = true;
                    return Ok(PostAction::Remove);
                }
            }
            if app.pty.has_pending_writes() {
                let _ = app.pty.flush_writes();
            }
            Ok(PostAction::Continue)
        })
        .expect("register PTY source");

    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .expect("register Wayland source");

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
        terminal,
        pty,
        logical_width: init_w,
        logical_height: init_h,
        scale_factor: 1,
        configured: false,
        focused: true,
        show_overlay: false,
        modifiers: Modifiers::default(),
        needs_redraw: true,
        exit: false,
        read_buf: Vec::with_capacity(64 * 1024),
    };

    while !app.exit {
        event_loop
            .dispatch(Duration::from_millis(250), &mut app)
            .expect("calloop dispatch");
        if app.pty.has_pending_writes() {
            let _ = app.pty.flush_writes();
        }
        app.draw_if_needed();
        let _ = conn.flush();
        if app.pty.child_exited() {
            app.exit = true;
        }
    }

    // Drop GPU surface before wl_surface/window!
    app.renderer.take();
}
