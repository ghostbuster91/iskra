//! One thread that posts desktop notifications, one after another.
//!
//! Each takes a process of its own (`osascript`) for a good part of a second, and a program in a
//! pane can ask for any number of them. So only so many wait their turn, as in `wayland/`.

// Built for tests on every platform, where nothing but the tests calls it.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::sync::mpsc;
use std::time::Duration;

use iskra_gui::notify::Notification;

/// Upper bound on queued notifications so a spamming PTY cannot take every process the user may
/// have.
const MAX_QUEUED: usize = 64;

pub struct Notifier {
    queue: mpsc::SyncSender<Notification>,
    /// Disconnects when the thread ends.
    done: mpsc::Receiver<()>,
}

impl Notifier {
    /// `post` shows one notification and returns when that is done.
    pub fn spawn(mut post: impl FnMut(&Notification) + Send + 'static) -> Self {
        let (queue, waiting) = mpsc::sync_channel::<Notification>(MAX_QUEUED);
        let (done_tx, done) = mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("iskra-notify".to_string())
            .spawn(move || {
                // Dropped when the thread ends, however it ends.
                let _done = done_tx;
                for notification in waiting {
                    post(&notification);
                }
            });
        if let Err(e) = spawned {
            eprintln!("iskra-gui: cannot start notification thread: {e}");
        }
        Self { queue, done }
    }

    /// Queue a notification. Returns `false` if it was dropped: too many wait already.
    pub fn show(&self, notification: Notification) -> bool {
        self.queue.try_send(notification).is_ok()
    }

    /// Give the notifications already queued up to `timeout` to be shown. For one sent just
    /// before the process exits.
    pub fn finish(self, timeout: Duration) {
        drop(self.queue);
        // An error is the thread ending (the sender dropped) or the timeout; both end the wait.
        let _ = self.done.recv_timeout(timeout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_gui::notify::Urgency;

    fn notification(n: usize) -> Notification {
        Notification {
            summary: n.to_string(),
            body: String::new(),
            actions: Vec::new(),
            urgency: Urgency::Normal,
            tag: None,
        }
    }

    #[test]
    fn a_flood_is_cut_off_and_what_was_queued_is_shown_one_by_one() {
        let (go, gate) = mpsc::channel::<()>();
        let (shown_tx, shown) = mpsc::channel();
        let notifier = Notifier::spawn(move |n| {
            let _ = gate.recv();
            let _ = shown_tx.send(n.summary.clone());
        });
        let taken = (0..1000)
            .take_while(|&n| notifier.show(notification(n)))
            .count();
        // One more when the thread has the first in hand already.
        assert!((MAX_QUEUED..=MAX_QUEUED + 1).contains(&taken), "{taken}");

        drop(go);
        notifier.finish(Duration::from_secs(10));
        let expected: Vec<String> = (0..taken).map(|n| n.to_string()).collect();
        assert_eq!(shown.try_iter().collect::<Vec<_>>(), expected);
    }
}
