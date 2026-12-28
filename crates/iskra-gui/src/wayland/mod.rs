//! The Linux desktop side of the GUI, used only by the `iskra-gui` binary: SCTK event
//! translation, D-Bus notifications and the inotify config watcher.

pub mod keys;
pub mod notifier;
pub mod pointer;
pub mod repeat;
pub mod scale;
pub mod watch;
pub mod window;
