//! Desktop notification requests and the events that come back for them, as plain data.
//!
//! The GUI logic builds a [`Notification`] and reacts to [`NotifierEvent`]s; delivering them (over
//! D-Bus on Linux) is the windowing backend's job.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    Low = 0,
    Normal = 1,
    Critical = 2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub summary: String,
    pub body: String,
    /// `(action key, button label)`; the key `"default"` is a click on the notification itself.
    pub actions: Vec<(String, String)>,
    pub urgency: Urgency,
    /// Echoed back in `NotifierEvent::Shown` so the caller can map the server-assigned id.
    pub tag: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifierEvent {
    /// Connected to the notification service; `actions` = it can show buttons.
    Ready {
        actions: bool,
    },
    /// The notification sent with `tag` got server id `id`.
    Shown {
        tag: u64,
        id: u32,
    },
    /// Sending the notification with `tag` failed (daemon error/unavailable); caller should drop it.
    Failed {
        tag: u64,
    },
    /// Sent just before `Action` by daemons implementing spec 1.2 (GNOME, KDE): an
    /// xdg-activation token that lets us raise our own window.
    ActivationToken {
        id: u32,
        token: String,
    },
    Action {
        id: u32,
        key: String,
    },
    Closed {
        id: u32,
    },
}
