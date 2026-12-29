//! Keys for mutter, GNOME's compositor, which has no virtual keyboard protocol. They go through
//! the D-Bus API its remote desktop uses, and mutter repeats a held one itself.

use std::time::Duration;

use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::OwnedObjectPath;

use super::wlinput::{ALT, CTRL, KEY_GAP, KEY_LEFTSHIFT, LOGO, SHIFT, Step};

const SERVICE: &str = "org.gnome.Mutter.RemoteDesktop";
/// Time for clients to bind the keyboard, which the seat has only while the session lasts.
const KEYBOARD_WARMUP: Duration = Duration::from_millis(500);
/// The keys that hold each modifier down.
const MODIFIER_KEYS: [(u32, u32); 4] = [(SHIFT, KEY_LEFTSHIFT), (CTRL, 29), (ALT, 56), (LOGO, 125)];

pub fn run(steps: &[Step]) -> Result<(), String> {
    let keys_only =
        |step: &Step| matches!(step, Step::Tap { .. } | Step::Key { .. } | Step::Sleep(_));
    if let Some(step) = steps.iter().find(|step| !keys_only(step)) {
        return Err(format!("--mutter has keys and sleeps only, not {step:?}"));
    }
    play(steps).map_err(|e| format!("mutter: {e}"))
}

fn play(steps: &[Step]) -> zbus::Result<()> {
    let conn = Connection::session()?;
    let desktop = Proxy::new(&conn, SERVICE, "/org/gnome/Mutter/RemoteDesktop", SERVICE)?;
    let path: OwnedObjectPath = desktop.call("CreateSession", &())?;
    // It ends with the connection.
    let session = Proxy::new(
        &conn,
        SERVICE,
        path,
        "org.gnome.Mutter.RemoteDesktop.Session",
    )?;
    session.call::<_, _, ()>("Start", &())?;
    let key = |code: u32, down: bool| -> zbus::Result<()> {
        session.call::<_, _, ()>("NotifyKeyboardKeycode", &(code, down))?;
        std::thread::sleep(KEY_GAP);
        Ok(())
    };

    // The seat gets its keyboard with the first key, which no client has bound by then.
    key(KEY_LEFTSHIFT, true)?;
    key(KEY_LEFTSHIFT, false)?;
    std::thread::sleep(KEYBOARD_WARMUP);
    for step in steps {
        match *step {
            Step::Tap { code, mods } => {
                let held = MODIFIER_KEYS.iter().filter(|(mask, _)| mods & mask != 0);
                for (_, modifier) in held.clone() {
                    key(*modifier, true)?;
                }
                key(code, true)?;
                key(code, false)?;
                for (_, modifier) in held.rev() {
                    key(*modifier, false)?;
                }
            }
            Step::Key { code, down } => key(code, down)?,
            Step::Sleep(time) => std::thread::sleep(time),
            // `run` let none through.
            Step::Mods(_) | Step::Move { .. } | Step::Button(_) | Step::Click | Step::Scroll(_) => {
            }
        }
    }
    Ok(())
}
