//! The main thread's `CFRunLoop` as iskra's event loop: file descriptors, one timer, and a
//! callback at the end of every turn. AppKit delivers its own events on the same loop.
//!
//! Everything here is added in the common modes, so it keeps running while AppKit tracks a
//! window resize or a menu in a nested loop.

use std::ffi::c_void;
use std::os::fd::RawFd;
use std::time::Duration;

use objc2_core_foundation::{
    CFAbsoluteTimeGetCurrent, CFFileDescriptor, CFFileDescriptorContext, CFOptionFlags, CFRetained,
    CFRunLoop, CFRunLoopActivity, CFRunLoopObserver, CFRunLoopSource, CFRunLoopTimer,
    kCFFileDescriptorReadCallBack, kCFFileDescriptorWriteCallBack, kCFRunLoopCommonModes,
};

/// Called on the main thread when the descriptor is ready. Readiness is reported once: call
/// [`rearm`] (or [`FdSource::enable`]) to hear of it again.
pub type FdCallback =
    unsafe extern "C-unwind" fn(*mut CFFileDescriptor, CFOptionFlags, *mut c_void);
pub type TimerCallback = unsafe extern "C-unwind" fn(*mut CFRunLoopTimer, *mut c_void);
pub type ObserverCallback =
    unsafe extern "C-unwind" fn(*mut CFRunLoopObserver, CFRunLoopActivity, *mut c_void);

/// Far enough away to mean never, near enough for `CFAbsoluteTime` arithmetic.
const NEVER_SECS: f64 = 1.0e10;

fn main_loop() -> CFRetained<CFRunLoop> {
    CFRunLoop::main().expect("the main run loop")
}

/// A file descriptor watched by the main run loop. Dropping it stops the callbacks; the
/// descriptor itself stays open and is its owner's to close.
pub struct FdSource {
    fd: CFRetained<CFFileDescriptor>,
    _source: CFRetained<CFRunLoopSource>,
}

impl FdSource {
    /// Watch `fd` for reading. `fd` must stay open for as long as this lives.
    pub fn readable(fd: RawFd, callback: FdCallback) -> Self {
        // Nothing to hand the callback: it finds its state in the main thread's own.
        let context = CFFileDescriptorContext {
            version: 0,
            info: std::ptr::null_mut(),
            retain: None,
            release: None,
            copyDescription: None,
        };
        // SAFETY: `callback` matches `CFFileDescriptorCallBack`, and `context` is copied
        // during the call.
        let cf_fd = unsafe { CFFileDescriptor::new(None, fd, false, Some(callback), &context) }
            .expect("CFFileDescriptorCreate");
        let source = CFFileDescriptor::new_run_loop_source(None, Some(&cf_fd), 0)
            .expect("CFFileDescriptorCreateRunLoopSource");
        // SAFETY: the extern static is a constant CoreFoundation string.
        main_loop().add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
        cf_fd.enable_call_backs(kCFFileDescriptorReadCallBack);
        Self {
            fd: cf_fd,
            _source: source,
        }
    }

    /// Ask to be called once more when the descriptor is readable, and also when it is
    /// writable if `write`.
    pub fn enable(&self, write: bool) {
        self.fd.enable_call_backs(flags(write));
    }
}

impl Drop for FdSource {
    fn drop(&mut self) {
        self.fd.invalidate();
    }
}

fn flags(write: bool) -> CFOptionFlags {
    if write {
        kCFFileDescriptorReadCallBack | kCFFileDescriptorWriteCallBack
    } else {
        kCFFileDescriptorReadCallBack
    }
}

/// Inside an [`FdCallback`]: ask for the next readable callback on the descriptor it was
/// called for.
///
/// # Safety
/// `fd` is the pointer the callback was given.
pub unsafe fn rearm(fd: *mut CFFileDescriptor) {
    // SAFETY: the run loop keeps the descriptor alive for the duration of its callback.
    if let Some(fd) = unsafe { fd.as_ref() } {
        fd.enable_call_backs(kCFFileDescriptorReadCallBack);
    }
}

/// Inside an [`FdCallback`]: the descriptor it was called for.
///
/// # Safety
/// `fd` is the pointer the callback was given.
pub unsafe fn descriptor(fd: *mut CFFileDescriptor) -> Option<RawFd> {
    // SAFETY: the run loop keeps the descriptor alive for the duration of its callback.
    unsafe { fd.as_ref() }.map(CFFileDescriptor::native_descriptor)
}

pub fn was_readable(types: CFOptionFlags) -> bool {
    types & kCFFileDescriptorReadCallBack != 0
}

pub fn was_writable(types: CFOptionFlags) -> bool {
    types & kCFFileDescriptorWriteCallBack != 0
}

/// One timer, set again and again: the next moment the GUI has something to do without
/// being asked.
pub struct Timer(CFRetained<CFRunLoopTimer>);

impl Timer {
    pub fn new(callback: TimerCallback) -> Self {
        // A repeating timer stays valid after it fires; the interval only matters as "not
        // again until told".
        // SAFETY: `callback` matches `CFRunLoopTimerCallBack`, and a null context is allowed.
        let timer = unsafe {
            CFRunLoopTimer::new(
                None,
                CFAbsoluteTimeGetCurrent() + NEVER_SECS,
                NEVER_SECS,
                0,
                0,
                Some(callback),
                std::ptr::null_mut(),
            )
        }
        .expect("CFRunLoopTimerCreate");
        // SAFETY: the extern static is a constant CoreFoundation string.
        main_loop().add_timer(Some(&timer), unsafe { kCFRunLoopCommonModes });
        Self(timer)
    }

    /// Fire once after `delay`, or not at all for `None`. Replaces the previous setting.
    pub fn set(&self, delay: Option<Duration>) {
        let secs = delay.map_or(NEVER_SECS, |d| d.as_secs_f64());
        self.0.set_next_fire_date(CFAbsoluteTimeGetCurrent() + secs);
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.invalidate();
    }
}

/// Call `callback` each time the main run loop has handled what was ready and is about to
/// wait: the end of one turn of the event loop. Lives as long as the loop.
pub fn before_waiting(callback: ObserverCallback) {
    // SAFETY: `callback` matches `CFRunLoopObserverCallBack`, and a null context is allowed.
    let observer = unsafe {
        CFRunLoopObserver::new(
            None,
            CFRunLoopActivity::BeforeWaiting.0,
            true,
            0,
            Some(callback),
            std::ptr::null_mut(),
        )
    }
    .expect("CFRunLoopObserverCreate");
    // SAFETY: the extern static is a constant CoreFoundation string.
    main_loop().add_observer(Some(&observer), unsafe { kCFRunLoopCommonModes });
    // The run loop holds it from here on.
    std::mem::forget(observer);
}
