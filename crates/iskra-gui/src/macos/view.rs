//! The window's content view and its delegate: AppKit events in, plain [`KeyInput`] and
//! [`PointerInput`] out.
//!
//! AppKit calls these methods from its run loop, and sometimes from inside a call we made
//! (`interpretKeyEvents:` answers through `insertText:` before it returns). What such a
//! nested call needs is kept in the view's own ivars, never in the app state, so it cannot
//! find that state already in use.

use std::cell::{Cell, RefCell};

use iskra_gui::input::{AxisInput, InputMods, KeyInput, PointerButton, PointerInput, PointerKind};
use iskra_gui::platform::CursorIcon;
use iskra_proto::WireKeyAction;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{
    AnyThread, ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
};
use objc2_app_kit::{
    NSApplication, NSApplicationDelegate, NSApplicationTerminateReply, NSCursor, NSEvent,
    NSEventPhase, NSEventType, NSTextInputClient, NSTrackingArea, NSTrackingAreaOptions, NSView,
    NSWindow, NSWindowDelegate,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSAttributedStringKey, NSNotFound, NSNotification, NSObject,
    NSObjectProtocol, NSPoint, NSRange, NSRangePointer, NSRect, NSSize, NSString, NSUInteger,
};

use super::app::{self, with_app};
use super::keys::{self, TextSource};

/// Logical pixels one click of a mouse wheel scrolls, as a Wayland compositor reports it.
const WHEEL_CLICK_PX: f64 = 15.0;

pub struct ViewIvars {
    /// An `interpretKeyEvents:` is in progress: text that comes now is the key's.
    interpreting: Cell<bool>,
    /// Text the input system produced during that `interpretKeyEvents:`.
    inserted: RefCell<String>,
    /// A dead key or an input method is waiting for more keys.
    composing: Cell<bool>,
    /// The cursor the pointer shows over the view.
    cursor: Cell<CursorIcon>,
}

define_class!(
    // SAFETY: `NSView` allows subclassing, and `IskraView` does not implement `Drop`.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "IskraView"]
    #[ivars = ViewIvars]
    pub struct IskraView;

    impl IskraView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        /// The first click on an inactive window is a click, not only an activation.
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        /// Origin at the top left, y growing down, like every coordinate in the GUI.
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            self.addCursorRect_cursor(self.bounds(), &ns_cursor(self.ivars().cursor.get()));
        }

        /// AppKit routes `Cmd+<key>` here instead of `keyDown:`: claim everything except the
        /// menu bar's bare `Cmd+H` and `Cmd+Q` so `super`/`cmd` bindings reach `AppCore`.
        #[unsafe(method(performKeyEquivalent:))]
        fn perform_key_equivalent(&self, event: &NSEvent) -> bool {
            // Only a key event has characters to ask for.
            let claimed = event.r#type() == NSEventType::KeyDown && {
                let ignoring = event.charactersIgnoringModifiers().map(|s| s.to_string());
                keys::claim_key_equivalent(event.modifierFlags().0, ignoring.as_deref())
            };
            if claimed {
                self.keyDown(event);
            }
            claimed
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let flags = event.modifierFlags().0;
            let ignoring = event.charactersIgnoringModifiers().map(|s| s.to_string());
            let characters = || event.characters().map(|s| s.to_string());
            let was_composing = self.ivars().composing.get();
            let mut composed = false;
            let utf8 = match keys::text_source(flags) {
                TextSource::None => None,
                TextSource::Characters => characters(),
                TextSource::IgnoringModifiers => ignoring.clone(),
                TextSource::InputSystem => {
                    self.ivars().inserted.borrow_mut().clear();
                    self.ivars().interpreting.set(true);
                    self.interpretKeyEvents(&NSArray::from_slice(&[event]));
                    self.ivars().interpreting.set(false);
                    let inserted = std::mem::take(&mut *self.ivars().inserted.borrow_mut());
                    if !inserted.is_empty() {
                        composed = was_composing;
                        Some(inserted)
                    } else if was_composing || self.ivars().composing.get() {
                        // The key went into a composition: nothing to send yet.
                        return;
                    } else {
                        // Not text to the input system (Return, arrows, Escape).
                        characters()
                    }
                }
            };
            let input = if composed {
                // The end of a composition is text, not the key that happened to end it.
                keys::text_input(utf8)
            } else {
                keys::key_input(event.keyCode(), flags, ignoring.as_deref(), utf8)
            };
            let action = if event.isARepeat() {
                WireKeyAction::Repeat
            } else {
                WireKeyAction::Press
            };
            send_key(event, input, action);
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            let flags = event.modifierFlags().0;
            let ignoring = event.charactersIgnoringModifiers().map(|s| s.to_string());
            let input = keys::key_input(event.keyCode(), flags, ignoring.as_deref(), None);
            send_key(event, input, WireKeyAction::Release);
        }

        /// A modifier key went down or up.
        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let flags = event.modifierFlags().0;
            match keys::modifier_key(event.keyCode(), flags) {
                Some((key, down)) => {
                    let action = if down {
                        WireKeyAction::Press
                    } else {
                        WireKeyAction::Release
                    };
                    send_key(event, KeyInput::new(key, None, None), action);
                }
                None => {
                    with_app(|app| app.core.on_modifiers(keys::input_mods(flags)));
                }
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Press(PointerButton::Left));
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Release(PointerButton::Left));
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Press(PointerButton::Right));
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Release(PointerButton::Right));
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Press(other_button(event)));
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Release(other_button(event)));
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Motion);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Motion);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Motion);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Motion);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Enter);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, event: &NSEvent) {
            self.pointer(event, PointerKind::Leave);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let precise = event.hasPreciseScrollingDeltas();
            // AppKit's deltas say which way the content moves; ours say which way the view
            // does, as a Wayland axis event has it.
            // The fingers left the trackpad and nothing glides on, or the glide is over.
            let over = |phase: NSEventPhase| {
                phase.contains(NSEventPhase::Ended) || phase.contains(NSEventPhase::Cancelled)
            };
            let stop = over(event.momentumPhase())
                || (over(event.phase()) && event.momentumPhase().is_empty());
            let axis = |delta: f64| scroll_axis(-delta, precise, stop);
            let kind = PointerKind::Axis {
                horizontal: axis(event.scrollingDeltaX()),
                vertical: axis(event.scrollingDeltaY()),
            };
            self.pointer(event, kind);
        }
    }

    unsafe impl NSObjectProtocol for IskraView {}

    // The input system's side of a key press: what `interpretKeyEvents:` calls back with.
    // There is no preedit display yet, so the questions about text positions get the answers
    // of a view with no text in it.
    unsafe impl NSTextInputClient for IskraView {
        #[unsafe(method(insertText:replacementRange:))]
        unsafe fn insert_text(&self, string: &AnyObject, _replacement: NSRange) {
            self.ivars().composing.set(false);
            let text = text_of(string);
            if self.ivars().interpreting.get() {
                self.ivars().inserted.borrow_mut().push_str(&text);
            } else {
                // No key press brought it: the emoji picker, dictation, or a click on an input
                // method's candidate.
                send_text(text);
            }
        }

        /// A key that is a command to a text view (`moveLeft:`, `insertNewline:`): `keyDown:`
        /// sends the key itself.
        #[unsafe(method(doCommandBySelector:))]
        unsafe fn do_command_by_selector(&self, _selector: Sel) {}

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        unsafe fn set_marked_text(
            &self,
            string: &AnyObject,
            _selected: NSRange,
            _replacement: NSRange,
        ) {
            self.ivars().composing.set(!text_of(string).is_empty());
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            self.ivars().composing.set(false);
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            no_range()
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            if self.ivars().composing.get() {
                NSRange::new(0, 1)
            } else {
                no_range()
            }
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            self.ivars().composing.get()
        }

        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        unsafe fn attributed_substring(
            &self,
            _range: NSRange,
            _actual: NSRangePointer,
        ) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes_for_marked_text(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::new()
        }

        /// Where an input method puts its candidate window: the window's bottom-left corner.
        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        unsafe fn first_rect(&self, _range: NSRange, _actual: NSRangePointer) -> NSRect {
            let origin = self
                .window()
                .map_or(NSPoint::new(0.0, 0.0), |w| w.frame().origin);
            NSRect::new(origin, NSSize::new(0.0, 0.0))
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index_for_point(&self, _point: NSPoint) -> NSUInteger {
            NSNotFound as NSUInteger
        }
    }
);

impl IskraView {
    pub fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ViewIvars {
            interpreting: Cell::new(false),
            inserted: RefCell::new(String::new()),
            composing: Cell::new(false),
            cursor: Cell::new(CursorIcon::Default),
        });
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer.
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        // Pointer motion and enter/leave over the whole view, whether or not the window is
        // the active one. `InVisibleRect` keeps the area in step with the view's size.
        let owner: &AnyObject = view.as_ref();
        // SAFETY: the owner is the view the area is added to, which outlives it.
        let tracking = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(
                NSTrackingArea::alloc(),
                NSRect::ZERO,
                NSTrackingAreaOptions::MouseEnteredAndExited
                    | NSTrackingAreaOptions::MouseMoved
                    | NSTrackingAreaOptions::ActiveAlways
                    | NSTrackingAreaOptions::InVisibleRect,
                Some(owner),
                None,
            )
        };
        view.addTrackingArea(&tracking);
        view
    }

    /// Show `icon` while the pointer is over the view.
    pub fn set_cursor(&self, icon: CursorIcon) {
        if self.ivars().cursor.replace(icon) == icon {
            return;
        }
        ns_cursor(icon).set();
        // AppKit puts back the cursor of the rect under the pointer whenever it likes.
        if let Some(window) = self.window() {
            window.invalidateCursorRectsForView(self);
        }
    }

    fn pointer(&self, event: &NSEvent, kind: PointerKind) {
        let at = self.convertPoint_fromView(event.locationInWindow(), None);
        let mods = keys::input_mods(event.modifierFlags().0);
        with_app(|app| {
            // The window hears of modifier keys only while it is the key window.
            app.core.on_modifiers(mods);
            app.core.on_pointer(&PointerInput {
                x: at.x,
                y: at.y,
                kind,
            });
        });
        // Now, while this is still the event being handled: a window drag starts from it,
        // and a cursor request must not outlive a later leave.
        app::run_effects();
    }
}

fn send_key(event: &NSEvent, input: KeyInput, action: WireKeyAction) {
    let flags = event.modifierFlags().0;
    with_app(|app| {
        if app.core.debug_keys {
            eprintln!(
                "[iskra:keys] +{}ms {action:?} raw={:#04x} key={:?} flags={flags:#x}",
                app.core.start_time.elapsed().as_millis(),
                event.keyCode(),
                input.key,
            );
        }
        app.core.on_modifiers(keys::input_mods(flags));
        app.core.handle_key_tagged(input, action, "");
    });
}

/// Type `text` that no key press brought.
fn send_text(text: String) {
    let input = keys::text_input(Some(text));
    if input.utf8.is_none() {
        return;
    }
    with_app(|app| {
        if app.core.debug_keys {
            eprintln!(
                "[iskra:keys] +{}ms text without a key",
                app.core.start_time.elapsed().as_millis(),
            );
        }
        // Whatever is held is not held for this. The next event says what is.
        app.core.on_modifiers(InputMods::default());
        app.core.handle_key_tagged(input, WireKeyAction::Press, "");
    });
}

fn other_button(event: &NSEvent) -> PointerButton {
    if event.buttonNumber() == 2 {
        PointerButton::Middle
    } else {
        PointerButton::Other
    }
}

/// A trackpad scrolls smoothly, in logical pixels; a wheel in clicks.
fn scroll_axis(delta: f64, precise: bool, stop: bool) -> AxisInput {
    if precise || delta == 0.0 {
        return AxisInput {
            absolute: delta,
            stop,
            ..AxisInput::default()
        };
    }
    let clicks = delta.abs().round().max(1.0).copysign(delta);
    AxisInput {
        absolute: clicks * WHEEL_CLICK_PX,
        discrete: clicks as i32,
        ..AxisInput::default()
    }
}

/// `insertText:` and `setMarkedText:` are handed an `NSString` or an `NSAttributedString`.
fn text_of(object: &AnyObject) -> String {
    if let Some(s) = object.downcast_ref::<NSString>() {
        s.to_string()
    } else if let Some(s) = object.downcast_ref::<NSAttributedString>() {
        s.string().to_string()
    } else {
        String::new()
    }
}

fn no_range() -> NSRange {
    NSRange::new(NSNotFound as NSUInteger, 0)
}

// The replacements for the two resize cursors need macOS 15.
#[allow(deprecated)]
fn ns_cursor(icon: CursorIcon) -> Retained<NSCursor> {
    match icon {
        CursorIcon::Text | CursorIcon::VerticalText => NSCursor::IBeamCursor(),
        CursorIcon::Pointer => NSCursor::pointingHandCursor(),
        CursorIcon::Grab => NSCursor::openHandCursor(),
        CursorIcon::Grabbing => NSCursor::closedHandCursor(),
        CursorIcon::Crosshair => NSCursor::crosshairCursor(),
        CursorIcon::NotAllowed | CursorIcon::NoDrop => NSCursor::operationNotAllowedCursor(),
        CursorIcon::ColResize
        | CursorIcon::EwResize
        | CursorIcon::EResize
        | CursorIcon::WResize => NSCursor::resizeLeftRightCursor(),
        CursorIcon::RowResize
        | CursorIcon::NsResize
        | CursorIcon::NResize
        | CursorIcon::SResize => NSCursor::resizeUpDownCursor(),
        _ => NSCursor::arrowCursor(),
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `WindowDelegate` does not
    // implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IskraWindowDelegate"]
    pub struct WindowDelegate;

    unsafe impl NSObjectProtocol for WindowDelegate {}

    unsafe impl NSWindowDelegate for WindowDelegate {
        /// The close button ends up here: detach and let the event loop wind the window down,
        /// so the server hears of it first. (`Cmd+Q` and Dock Quit go through `AppDelegate`.)
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            with_app(|app| app.core.close_window());
            false
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            app::sync_window();
        }

        /// The window moved to a display with another scale factor.
        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_did_change_backing_properties(&self, _notification: &NSNotification) {
            app::sync_window();
        }

        #[unsafe(method(windowDidChangeScreen:))]
        fn window_did_change_screen(&self, _notification: &NSNotification) {
            app::sync_window();
        }

        #[unsafe(method(windowDidEnterFullScreen:))]
        fn window_did_enter_full_screen(&self, _notification: &NSNotification) {
            app::sync_window();
        }

        #[unsafe(method(windowDidExitFullScreen:))]
        fn window_did_exit_full_screen(&self, _notification: &NSNotification) {
            app::sync_window();
        }

        #[unsafe(method(windowDidDeminiaturize:))]
        fn window_did_deminiaturize(&self, _notification: &NSNotification) {
            app::sync_window();
        }

        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            with_app(|app| app.core.on_focus(true));
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            with_app(|app| app.core.on_focus(false));
        }
    }
);

impl WindowDelegate {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: `init` is `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `AppDelegate` does not
    // implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "IskraAppDelegate"]
    pub struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        /// `Cmd+Q` and Dock → Quit end up here (even while the window is minimized), and so do
        /// logging out, restarting and shutting down, which any other answer would call off.
        #[unsafe(method(applicationShouldTerminate:))]
        fn application_should_terminate(
            &self,
            _sender: &NSApplication,
        ) -> NSApplicationTerminateReply {
            app::quit();
            NSApplicationTerminateReply::TerminateNow
        }
    }
);

define_class!(
    // SAFETY: `NSApplication` may be subclassed, and `IskraApplication` does not implement
    // `Drop`.
    #[unsafe(super(NSApplication))]
    #[thread_kind = MainThreadOnly]
    #[name = "IskraApplication"]
    pub struct IskraApplication;

    impl IskraApplication {
        /// `NSApplication` keeps to itself that a key went up while Command is held. Hand that to
        /// the window as well: a program that follows keys would think it is still down.
        #[unsafe(method(sendEvent:))]
        fn send_event(&self, event: &NSEvent) {
            if event.r#type() == NSEventType::KeyUp
                && keys::input_mods(event.modifierFlags().0).logo
                && let Some(window) = self.keyWindow()
            {
                window.sendEvent(event);
                return;
            }
            // SAFETY: the superclass's own method, with the argument it was called with.
            unsafe { msg_send![super(self), sendEvent: event] }
        }
    }
);

impl IskraApplication {
    /// The process's application. The first call decides its class, so this has to come before
    /// any `NSApplication::sharedApplication`.
    pub fn shared(_mtm: MainThreadMarker) -> Retained<NSApplication> {
        // SAFETY: this is the main thread, and `sharedApplication` makes an instance of the
        // class it is first sent to.
        let app: Retained<NSApplication> = unsafe { msg_send![Self::class(), sharedApplication] };
        app
    }
}

impl AppDelegate {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: `init` is `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}
