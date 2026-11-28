//! Desktop notifications over the freedesktop `org.freedesktop.Notifications` D-Bus interface
//! (GNOME, KDE Plasma, mako, dunst, swaync, xfce4-notifyd, ...).
//!
//! One background thread owns the blocking zbus connection and serves `show`/`close` requests;
//! a second one listens for the `ActionInvoked`, `ActivationToken` and `NotificationClosed`
//! signals. Everything the GUI needs to react to arrives as a `NotifierEvent` on a calloop
//! channel, so the Wayland loop never blocks on D-Bus.

use std::collections::HashMap;
use std::sync::mpsc;

use smithay_client_toolkit::reexports::calloop::channel::Sender as LoopSender;
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::Value;

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const IFACE: &str = "org.freedesktop.Notifications";
const APP_NAME: &str = "iskra";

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

enum Request {
    Show(Notification),
    Close(u32),
}

/// Handle to the notifier threads; dropping it ends them once the D-Bus calls return.
pub struct DesktopNotifier {
    requests: mpsc::Sender<Request>,
}

impl DesktopNotifier {
    /// Start the notifier. Without a session bus or notification service it logs once and
    /// every later `show` is a no-op.
    pub fn spawn(events: LoopSender<NotifierEvent>) -> Self {
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("iskra-notify".to_string())
            .spawn(move || {
                if let Err(e) = serve(&rx, &events) {
                    eprintln!("iskra-gui: desktop notifications unavailable: {e}");
                }
            });
        if let Err(e) = spawned {
            eprintln!("iskra-gui: cannot start notification thread: {e}");
        }
        Self { requests: tx }
    }

    pub fn show(&self, notification: Notification) {
        let _ = self.requests.send(Request::Show(notification));
    }

    pub fn close(&self, id: u32) {
        let _ = self.requests.send(Request::Close(id));
    }
}

fn serve(rx: &mpsc::Receiver<Request>, events: &LoopSender<NotifierEvent>) -> zbus::Result<()> {
    let conn = Connection::session()?;
    let caps: Vec<String> = conn
        .call_method(Some(DEST), PATH, Some(IFACE), "GetCapabilities", &())?
        .body()
        .deserialize()?;
    let actions = caps.iter().any(|c| c == "actions");

    let signals = MessageIterator::for_match_rule(
        "type='signal',interface='org.freedesktop.Notifications',path='/org/freedesktop/Notifications'",
        &conn,
        None,
    )?;
    let signal_events = events.clone();
    std::thread::Builder::new()
        .name("iskra-notify-signals".to_string())
        .spawn(move || listen(signals, &signal_events))
        .map_err(|e| zbus::Error::Failure(e.to_string()))?;

    if events.send(NotifierEvent::Ready { actions }).is_err() {
        return Ok(());
    }
    while let Ok(req) = rx.recv() {
        match req {
            Request::Show(n) => {
                let id = notify(&conn, &n, actions)?;
                if let Some(tag) = n.tag
                    && events.send(NotifierEvent::Shown { tag, id }).is_err()
                {
                    return Ok(());
                }
            }
            Request::Close(id) => {
                // The daemon may already have dropped it; nothing to do on error.
                let _ = conn.call_method(Some(DEST), PATH, Some(IFACE), "CloseNotification", &id);
            }
        }
    }
    Ok(())
}

fn notify(conn: &Connection, n: &Notification, actions_supported: bool) -> zbus::Result<u32> {
    let actions: Vec<&str> = if actions_supported {
        n.actions
            .iter()
            .flat_map(|(key, label)| [key.as_str(), label.as_str()])
            .collect()
    } else {
        Vec::new()
    };
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    hints.insert("urgency", Value::U8(n.urgency as u8));
    hints.insert("desktop-entry", Value::from(APP_NAME));
    let body = (
        APP_NAME,
        0u32, // replaces_id
        "utilities-terminal",
        n.summary.as_str(),
        n.body.as_str(),
        actions,
        hints,
        -1i32, // server default timeout
    );
    conn.call_method(Some(DEST), PATH, Some(IFACE), "Notify", &body)?
        .body()
        .deserialize()
}

fn listen(signals: MessageIterator, events: &LoopSender<NotifierEvent>) {
    for msg in signals {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let Some(member) = header.member() else {
            continue;
        };
        let body = msg.body();
        let event = match member.as_str() {
            "ActionInvoked" => body
                .deserialize::<(u32, String)>()
                .ok()
                .map(|(id, key)| NotifierEvent::Action { id, key }),
            "ActivationToken" => body
                .deserialize::<(u32, String)>()
                .ok()
                .map(|(id, token)| NotifierEvent::ActivationToken { id, token }),
            "NotificationClosed" => body
                .deserialize::<(u32, u32)>()
                .ok()
                .map(|(id, _reason)| NotifierEvent::Closed { id }),
            _ => None,
        };
        if let Some(ev) = event
            && events.send(ev).is_err()
        {
            return;
        }
    }
}
