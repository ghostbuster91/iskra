//! The Linux desktop side of the GUI, used only by the `iskra-gui` binary: the SCTK window and
//! event loop, key and pointer translation, D-Bus notifications and the inotify config watcher.

mod app;
pub mod keys;
pub mod notifier;
pub mod pointer;
pub mod repeat;
pub mod scale;
pub mod watch;
pub mod window;

pub use app::run;
