//! The AppKit window around an [`AppCore`]: AppKit events in, [`PlatformEffect`]s out, on the
//! main thread's run loop.
//!
//! AppKit owns the loop (`NSApplication::run`) and calls in: the view and the window delegate
//! for input, and the callbacks below for the server connections, worker threads, the config
//! watcher, the idle timer and the end of each turn. They all find the app in one main-thread
//! cell. AppKit also calls back from inside calls made to it (zooming a window resizes it
//! before `zoom:` returns), so nothing that can do that is called while the cell is borrowed.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use iskra_gui::app::AppCore;
use iskra_gui::notify::{Notification, NotifierEvent};
use iskra_gui::pasted::Pasted;
use iskra_gui::platform::{LoopSender, PasteTarget, PlatformEffect, Scale, WindowInfo, WindowOp};
use iskra_gui::renderer::GpuRenderer;
use iskra_gui::servers::ServerId;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSMenu, NSMenuItem,
    NSPasteboard, NSPasteboardTypeString, NSWindow, NSWindowStyleMask, NSWindowTabbingMode,
};
use objc2_core_foundation::{CFFileDescriptor, CFOptionFlags, CFRunLoopActivity};
use objc2_core_foundation::{CFRunLoopObserver, CFRunLoopTimer};
use objc2_foundation::{
    NSDictionary, NSNumber, NSPoint, NSRect, NSSize, NSString, NSUserDefaults, ns_string,
};
use raw_window_handle::{
    AppKitDisplayHandle, AppKitWindowHandle, RawDisplayHandle, RawWindowHandle,
};

use super::notifier::Notifier;
use super::runloop::{self, FdSource, Timer};
use super::view::{AppDelegate, IskraApplication, IskraView, WindowDelegate};
use super::watch::ConfigWatcher;
use crate::shell::{
    Housekeeping, ShellEffect, Startup, WorkerEvent, Workers, server_ready, server_watch_fd,
};

/// The frame rate assumed for a display that does not say.
const FALLBACK_FPS: u32 = 60;

/// How often to try to get a renderer after a GPU reset.
const RENDERER_RETRY: Duration = Duration::from_secs(1);

thread_local! {
    /// The one window's state, on the main thread. `None` before the window is up and once it
    /// is on its way down.
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub(super) struct App {
    pub(super) core: AppCore,
    housekeeping: Housekeeping,
    /// The effects that need no window system, and the worker threads behind them.
    workers: Workers,
    notifier: Notifier,
    /// What the workers finished, with a byte in `wake` for each.
    worker_rx: mpsc::Receiver<WorkerEvent>,
    /// Run-loop sources declared before `wake` and `config_watcher` so `CFFileDescriptor`s are
    /// invalidated before the descriptors they watch are closed on drop.
    server_watches: HashMap<ServerId, ServerWatch>,
    _wake_source: FdSource,
    _watch_source: Option<FdSource>,
    timer: Timer,
    wake: File,
    config_watcher: Option<ConfigWatcher>,
    window: Retained<NSWindow>,
    view: Retained<IskraView>,
    /// The window and application hold their delegates weakly.
    _delegate: Retained<WindowDelegate>,
    _app_delegate: Retained<AppDelegate>,
    /// When the display wants the next frame of a custom shader's animation: the stand-in
    /// for a Wayland frame callback.
    frame_due: Option<Instant>,
    /// When a renderer may be made in place of one that was lost. `None` before the first.
    next_renderer: Option<Instant>,
    /// Refresh rate of the display the window is on.
    fps: u32,
    /// The window has been put on screen (see [`present`]).
    presented: bool,
}

/// One server's connection on the run loop.
struct ServerWatch {
    /// Declared before `fd`, which it watches: dropped first.
    source: FdSource,
    /// Our own duplicate, so it stays open for as long as `source` lives.
    fd: OwnedFd,
    /// The connection has not ended.
    open: bool,
}

/// Run `f` on the app. `None` when there is no app yet, or any more, or when this is AppKit
/// calling back from inside a call the app is in the middle of making.
pub(super) fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok()?.as_mut().map(f))
}

impl App {
    /// The window's size, scale or screen as AppKit now has them.
    fn configure(&mut self, size: NSSize, scale: f64, fps: Option<u32>, info: WindowInfo) {
        self.core.set_scale(Scale::whole(scale.round() as i32));
        self.core.on_configure(
            Some(size.width.round().max(1.0) as u32),
            Some(size.height.round().max(1.0) as u32),
            info,
        );
        if self.next_renderer.is_none()
            && let Err(err) = self.make_renderer()
        {
            panic!("{err}");
        }
        if let Some(fps) = fps.filter(|&fps| fps > 0) {
            self.fps = fps;
            self.core.set_display_refresh(fps.saturating_mul(1000));
        }
        self.core.after_configure();
        self.schedule_shader_frame();
    }

    fn make_renderer(&mut self) -> Result<(), String> {
        self.next_renderer = Some(Instant::now() + RENDERER_RETRY);
        let (pw, ph) = self.core.physical_size();
        let view = NonNull::from(&*self.view).cast();
        // SAFETY: this is the main thread, and the renderer is dropped before the view
        // (`wind_down`).
        let gpu = unsafe {
            GpuRenderer::new(
                RawDisplayHandle::AppKit(AppKitDisplayHandle::new()),
                RawWindowHandle::AppKit(AppKitWindowHandle::new(view)),
                pw,
                ph,
            )
        }?;
        if self.core.debug_render {
            eprintln!("[iskra:render] gpu {}", gpu.backend_summary());
        }
        self.core.renderer = Some(gpu);
        Ok(())
    }

    /// After a GPU reset: let go of the renderer, then make a new one as soon as there is a
    /// device again. The window shows its last frame meanwhile.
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

    /// Arm the next shader animation tick after a draw, unless the window is minimized.
    fn schedule_shader_frame(&mut self) {
        if self.core.wants_frame_callback()
            && self.frame_due.is_none()
            && !self.window.isMiniaturized()
        {
            let frame = Duration::from_secs(1) / self.fps.max(1);
            self.frame_due = Some(Instant::now() + frame);
        }
    }

    /// Carry out `effect` if it touches no window, and hand it back for [`run_window_op`] if it
    /// does.
    fn run_effect(&mut self, effect: PlatformEffect) -> Option<WindowOp> {
        match self.workers.run_effect(&self.core, effect)? {
            ShellEffect::SetTitle(title) => self.window.setTitle(&NSString::from_str(&title)),
            ShellEffect::SetCursor(icon) => self.view.set_cursor(icon),
            ShellEffect::SetClipboard(text) => {
                let pasteboard = NSPasteboard::generalPasteboard();
                pasteboard.clearContents();
                // SAFETY: the extern static is a constant string.
                pasteboard.setString_forType(&NSString::from_str(&text), unsafe {
                    NSPasteboardTypeString
                });
            }
            ShellEffect::RequestPaste(target) => self.paste(target),
            ShellEffect::Notify(notification) => {
                let tag = notification.tag;
                self.notifier.show(notification);
                // Shown or dropped, there is no id to follow it by: it is not ours to close, and
                // a click on it is not reported.
                if let Some(tag) = tag {
                    self.core
                        .handle_notifier_event(NotifierEvent::Failed { tag });
                }
            }
            ShellEffect::CloseNotification(_) => {}
            ShellEffect::WatchConfigFiles(files) => {
                if let Some(watcher) = self.config_watcher.as_mut()
                    && let Err(err) = watcher.watch(&files)
                {
                    eprintln!("iskra-gui: failed to watch the config's files: {err}");
                }
            }
            ShellEffect::WatchServer(server) => self.watch_server(server),
            ShellEffect::UnwatchServer(server) => {
                self.server_watches.remove(&server);
            }
            ShellEffect::Window(op) => return Some(op),
        }
        None
    }

    /// Read `server`'s connection when it is readable, and flush it when it is writable.
    fn watch_server(&mut self, server: ServerId) {
        self.server_watches.remove(&server);
        if let Some(fd) = server_watch_fd(&self.core, server) {
            let watch = ServerWatch {
                source: FdSource::readable(fd.as_raw_fd(), connection_ready),
                fd,
                open: true,
            };
            self.server_watches.insert(server, watch);
        }
    }

    /// The pasteboard answers at once; there is no offer to wait for.
    fn paste(&mut self, target: PasteTarget) {
        // SAFETY: the extern static is a constant string.
        let text = NSPasteboard::generalPasteboard()
            .stringForType(unsafe { NSPasteboardTypeString })
            .map(|s| s.to_string());
        let Some(mut text) = text.filter(|t| !t.is_empty()) else {
            return;
        };
        let mut end = text.len().min(target.max_bytes());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        self.core.on_paste(target, Pasted::Text(text));
    }

    /// Take what the workers finished.
    fn drain_workers(&mut self) {
        let mut sink = [0u8; 256];
        while matches!(self.wake.read(&mut sink), Ok(n) if n > 0) {}
        while let Ok(event) = self.worker_rx.try_recv() {
            event.deliver(&mut self.core);
        }
    }

    /// The end of a turn of the event loop: send, draw, and say when to wake next.
    fn finish_turn(&mut self) {
        self.core.flush_servers();
        if self.core.exit {
            return;
        }
        self.server_watches.retain(|_, watch| watch.open);
        for (&server, watch) in &self.server_watches {
            // What did not fit in the socket goes out when it has room again.
            let pending = self
                .core
                .servers
                .get(server)
                .and_then(|s| s.client.as_ref())
                .is_some_and(|client| client.has_pending_writes());
            watch.source.enable(pending);
        }
        self.recover_renderer();
        let drew = self.core.will_draw();
        self.core.draw_if_needed();
        if drew {
            self.schedule_shader_frame();
        }
        let until_frame = self
            .frame_due
            .map(|due| due.saturating_duration_since(Instant::now()));
        let waits = [
            self.core.next_idle_timeout(),
            until_frame,
            self.renderer_due(),
        ];
        self.timer.set(waits.into_iter().flatten().min());
    }
}

/// Carry out queued effects, including any that doing so queues in turn. Called with the app
/// not borrowed: a window operation makes AppKit call the delegate before it returns.
pub(super) fn run_effects() {
    loop {
        let Some(batch) = with_app(|app| std::mem::take(&mut app.core.effects)) else {
            return;
        };
        if batch.is_empty() {
            return;
        }
        for effect in batch {
            // Outside `with_app`: a window operation can call back into the delegate.
            if let Some(op) = with_app(|app| app.run_effect(effect)).flatten() {
                run_window_op(op);
            }
        }
    }
}

fn run_window_op(op: WindowOp) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(window) = with_app(|app| app.window.clone()) else {
        return;
    };
    match op {
        WindowOp::SetMaximized(maximized) => {
            if window.isZoomed() != maximized {
                window.zoom(None);
            }
        }
        WindowOp::Minimize => window.miniaturize(None),
        // Follows the pointer until the button goes up, in a loop of AppKit's own.
        WindowOp::Move => {
            if let Some(event) = NSApplication::sharedApplication(mtm).currentEvent() {
                window.performWindowDragWithEvent(&event);
            }
        }
        WindowOp::Raise { .. } => {
            #[allow(deprecated)] // `activate` needs macOS 14.
            NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
            window.makeKeyAndOrderFront(None);
        }
        // The title bar, the resize edges and the window menu are the system's here.
        WindowOp::RequestDecorations { .. } | WindowOp::Resize(_) | WindowOp::ShowMenu { .. } => {}
    }
}

/// Bring the app in line with the window: its size, scale factor, screen and state.
pub(super) fn sync_window() {
    let Some((window, view)) = with_app(|app| (app.window.clone(), app.view.clone())) else {
        return;
    };
    let size = view.bounds().size;
    let scale = window.backingScaleFactor();
    let fps = window
        .screen()
        .and_then(|screen| u32::try_from(screen.maximumFramesPerSecond()).ok());
    let info = WindowInfo {
        // The title bar and the resize edges are the system's.
        client_decorations: false,
        fullscreen: window.styleMask().contains(NSWindowStyleMask::FullScreen),
        maximized: window.isZoomed(),
        tiled_top: false,
        tiled_bottom: false,
        tiled_left: false,
        tiled_right: false,
        can_minimize: true,
        can_maximize: true,
        can_window_menu: false,
    };
    with_app(|app| app.configure(size, scale, fps, info));
}

/// Post `notification`, and wait until that is done.
fn post_notification(notification: &Notification) {
    let posted = notification_command(notification)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if let Err(e) = posted {
        eprintln!("iskra-gui: desktop notification failed: {e}");
    }
}

/// `display notification` through `osascript`: the one way to post a notification that works
/// for a program that is not an app bundle. It shows the title and the text and nothing
/// else; there are no buttons and no word of a click.
fn notification_command(notification: &Notification) -> std::process::Command {
    let mut cmd = std::process::Command::new("osascript");
    // The texts go in as arguments, so nothing in them is read as AppleScript.
    cmd.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 2 of argv) with title (item 1 of argv)",
        "-e",
        "end run",
        "--",
    ])
    .arg(&notification.summary)
    .arg(&notification.body);
    cmd
}

unsafe extern "C-unwind" fn connection_ready(
    fd: *mut CFFileDescriptor,
    types: CFOptionFlags,
    _info: *mut std::ffi::c_void,
) {
    // SAFETY: `fd` is the pointer this callback was given.
    let ready = unsafe { runloop::descriptor(fd) };
    let open = with_app(|app| {
        let Some((&server, watch)) = app
            .server_watches
            .iter_mut()
            .find(|(_, watch)| ready == Some(watch.fd.as_raw_fd()))
        else {
            return false;
        };
        // One that is finished is dropped at the end of the turn, not from inside its own
        // callback.
        watch.open = server_ready(
            &mut app.core,
            server,
            runloop::was_readable(types),
            runloop::was_writable(types),
        );
        watch.open
    });
    // A connection that is finished is not listened to again.
    if open != Some(false) {
        // SAFETY: `fd` is the pointer this callback was given.
        unsafe { runloop::rearm(fd) };
    }
}

unsafe extern "C-unwind" fn workers_ready(
    fd: *mut CFFileDescriptor,
    _types: CFOptionFlags,
    _info: *mut std::ffi::c_void,
) {
    with_app(App::drain_workers);
    // SAFETY: `fd` is the pointer this callback was given.
    unsafe { runloop::rearm(fd) };
}

unsafe extern "C-unwind" fn config_changed(
    fd: *mut CFFileDescriptor,
    _types: CFOptionFlags,
    _info: *mut std::ffi::c_void,
) {
    with_app(|app| {
        if app
            .config_watcher
            .as_mut()
            .is_some_and(ConfigWatcher::drain_matches)
        {
            app.core.reload_config(None);
        }
    });
    // SAFETY: `fd` is the pointer this callback was given.
    unsafe { runloop::rearm(fd) };
}

/// The idle timer went off. Whatever was being waited for is looked at by the end of the
/// turn that follows; only a shader frame needs to be told.
unsafe extern "C-unwind" fn timer_fired(_timer: *mut CFRunLoopTimer, _info: *mut std::ffi::c_void) {
    with_app(|app| {
        if app.frame_due.is_some_and(|due| Instant::now() >= due) {
            app.frame_due = None;
            app.core.on_frame_callback();
        }
    });
}

/// The run loop has handled what was ready and is about to wait: one turn of the event loop
/// is over.
unsafe extern "C-unwind" fn turn_over(
    _observer: *mut CFRunLoopObserver,
    _activity: CFRunLoopActivity,
    _info: *mut std::ffi::c_void,
) {
    let Some(presented) = with_app(|app| {
        app.housekeeping.tick(&mut app.core);
        std::mem::replace(&mut app.presented, true)
    }) else {
        return;
    };
    if !presented {
        present();
    }
    run_effects();
    with_app(App::finish_turn);
    if with_app(|app| app.core.exit) == Some(true) {
        shutdown();
    }
}

/// Leave, when the window goes.
fn shutdown() -> ! {
    let Some(app) = APP.with(|cell| cell.take()) else {
        std::process::exit(1);
    };
    std::process::exit(i32::from(wind_down(app)));
}

/// The application is about to be terminated: detach and take everything down now, since AppKit
/// ends the process once it has the answer. Holding that up or refusing it would call off a
/// logout or a restart of the machine.
pub(super) fn quit() {
    // Nothing to do before there is an app, or once it is on its way down.
    let Some(mut app) = APP.with(|cell| cell.try_borrow_mut().ok()?.take()) else {
        return;
    };
    app.core.close_window();
    // It is being called right now.
    std::mem::forget(app._app_delegate.clone());
    wind_down(app);
}

/// Let the server hear the last of it, say why if the window is going by itself, and take the
/// GPU surface down before the view it draws on. Returns whether the window ended in an error.
fn wind_down(mut app: App) -> bool {
    // Best-effort flush (e.g. `Detach`) before tearing down.
    app.core.flush_servers();
    let failed = app.core.exit_error;
    if failed {
        // The window goes without a word otherwise: let the notification that says why out.
        for effect in std::mem::take(&mut app.core.effects) {
            if let PlatformEffect::Notify(notification) = effect {
                app.notifier.show(notification);
            }
        }
    }
    app.core.renderer.take();
    let App { notifier, .. } = app;
    if failed {
        notifier.finish(Duration::from_secs(2));
    }
    failed
}

/// The menu bar's one menu. Without it Cmd+Q and Cmd+H do nothing.
fn install_menu(ns_app: &NSApplication, mtm: MainThreadMarker) {
    let item = |title: &str, action: Sel, key: &str| {
        // SAFETY: the actions are AppKit's own, sent to whatever in the responder chain
        // answers them.
        unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(action),
                &NSString::from_str(key),
            )
        }
    };
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("iskra"));
    app_menu.addItem(&item("Hide iskra", sel!(hide:), "h"));
    // `AppDelegate::applicationShouldTerminate:` detaches first, whether this comes from Cmd+Q
    // (including while minimized) or the Dock.
    app_menu.addItem(&item("Quit iskra", sel!(terminate:), "q"));
    let app_item = NSMenuItem::new(mtm);
    app_item.setSubmenu(Some(&app_menu));
    let bar = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));
    bar.addItem(&app_item);
    ns_app.setMainMenu(Some(&bar));
}

/// Open the window for `startup` and run it until it closes.
pub fn run(startup: Startup) -> std::process::ExitCode {
    let mtm = MainThreadMarker::new().expect("iskra-gui starts on the main thread");
    let ns_app = IskraApplication::shared(mtm);
    // A plain binary is not an app until it says so: no Dock icon, no menu bar, no focus.
    ns_app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let app_delegate = AppDelegate::new(mtm);
    ns_app.setDelegate(Some(ProtocolObject::from_ref(&*app_delegate)));
    install_menu(&ns_app, mtm);
    // A held key repeats, as in every terminal. The system default for apps that take text
    // is a menu of accented letters instead.
    let no: &AnyObject = &NSNumber::new_bool(false);
    let defaults = NSDictionary::from_slices(&[ns_string!("ApplePressAndHoldEnabled")], &[no]);
    // SAFETY: the value is a property-list object (a number).
    unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&defaults) };

    // Worker threads hand their results over a channel and wake the run loop through a pipe.
    let (wake_r, wake_w) = iskra_os::nonblocking_pipe().expect("create wake pipe");
    let (wake, wake_w) = (File::from(wake_r), File::from(wake_w));
    let (worker_tx, worker_rx) = mpsc::channel::<WorkerEvent>();
    let workers = Workers::new(LoopSender::new(move |event| {
        // A full pipe already holds a wake-up.
        if worker_tx.send(event).is_ok() {
            let _ = (&wake_w).write(&[1]);
        }
    }));

    let title = startup.window_title();
    let config_path = startup.config_path.clone();
    let (agent_send_tx, theme_events_tx) = workers.core_senders();
    let (mut core, housekeeping) = startup.start_core(agent_send_tx, theme_events_tx);
    // No buttons on these notifications (see `notification_command`).
    core.handle_notifier_event(NotifierEvent::Ready { actions: false });

    let frame = NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(
            f64::from(core.logical_width),
            f64::from(core.logical_height),
        ),
    );
    // SAFETY: `initWithContentRect:styleMask:backing:defer:` is `NSWindow`'s designated
    // initializer; `setReleasedWhenClosed(false)` leaves its lifetime to `Retained`.
    let window = unsafe {
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Titled
                | NSWindowStyleMask::Closable
                | NSWindowStyleMask::Miniaturizable
                | NSWindowStyleMask::Resizable,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window
    };
    window.setTitle(&NSString::from_str(&title));
    window.setContentMinSize(NSSize::new(240.0, 160.0));
    // iskra has tabs of its own.
    window.setTabbingMode(NSWindowTabbingMode::Disallowed);
    let view = IskraView::new(mtm, frame);
    window.setContentView(Some(&view));
    window.makeFirstResponder(Some(&view));
    let delegate = WindowDelegate::new(mtm);
    window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
    window.center();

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
    let wake_source = FdSource::readable(wake.as_raw_fd(), workers_ready);
    let watch_source = config_watcher
        .as_ref()
        .map(|w| FdSource::readable(w.as_raw_fd(), config_changed));
    let timer = Timer::new(timer_fired);
    runloop::before_waiting(turn_over);

    APP.with(|cell| {
        *cell.borrow_mut() = Some(App {
            core,
            housekeeping,
            workers,
            notifier: Notifier::spawn(post_notification),
            worker_rx,
            server_watches: HashMap::new(),
            _wake_source: wake_source,
            _watch_source: watch_source,
            timer,
            wake,
            config_watcher,
            window: window.clone(),
            view,
            _delegate: delegate,
            _app_delegate: app_delegate,
            frame_due: None,
            next_renderer: None,
            fps: FALLBACK_FPS,
            presented: false,
        });
    });
    with_app(|app| app.watch_server(ServerId::HOME));

    // The first configure: creates the renderer and draws.
    sync_window();

    // Returns only if something stops the application; closing the window ends in `shutdown`.
    ns_app.run();
    shutdown()
}

/// Put the window on screen and make the app the active one. Done from the first turn of the
/// run loop: an app that activates itself before it has finished launching gets a menu bar
/// that does not answer until the user switches away and back.
fn present() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(window) = with_app(|app| app.window.clone()) else {
        return;
    };
    window.makeKeyAndOrderFront(None);
    #[allow(deprecated)] // `activate` needs macOS 14.
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}
