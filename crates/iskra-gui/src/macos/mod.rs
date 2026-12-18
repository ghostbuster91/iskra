//! The macOS side of the GUI, used only by the `iskra-gui` binary: an AppKit window and run
//! loop around the `AppCore`, key and pointer translation, the pasteboard, and the kqueue
//! config watcher (ADR-0029).
//!
//! `keys` is plain data in, plain data out, and is built for tests on every platform. The rest
//! talks to AppKit and exists only on macOS.

pub mod keys;

#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod runloop;
#[cfg(target_os = "macos")]
mod view;
#[cfg(target_os = "macos")]
mod watch;

#[cfg(target_os = "macos")]
pub use app::run;
