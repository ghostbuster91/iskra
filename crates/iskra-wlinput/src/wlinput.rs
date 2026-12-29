//! Virtual keyboard and pointer for the Wayland smoke (Slice 9G).
//!
//! `wtype` and `wlrctl` upload a throwaway keymap that gives each character an arbitrary key code.
//! iskra reads the physical key, so their shortcuts never match and some characters arrive as
//! Escape, Enter or Tab. This tool uploads a real US keymap and sends real evdev codes, so the
//! client sees what a physical keyboard would send.
//!
//! ```text
//! iskra-wlinput [--extent WxH] [--layout us:intl] [--mutter] <step>...
//!   type:<text>          type text ("\n" is Enter)
//!   key:<chord>          ctrl+shift+h, enter, tab, escape, ctrl+b, ...
//!   press:<key>          hold a key down, shift included; the client repeats it, or mutter does
//!   release:<key>
//!   mods:<mods>|none     hold modifiers for the pointer steps that follow
//!   ptr:move:<x>,<y>     absolute position in output pixels (see --extent)
//!   ptr:down|up|click    left button
//!   ptr:scroll:<steps>   wheel; negative scrolls up
//!   sleep:<ms>
//! ```
//!
//! `--mutter` is for GNOME's compositor (see `mutter`). It takes keys and sleeps only, and the
//! layout is the compositor's.
//!
//! Run one process per step sequence: a seat switches to a new keyboard on its first key and may
//! drop it, and a client needs time to bind a pointer that just appeared. The tool pays both costs
//! once at start.

use std::io::Write;
use std::os::fd::AsFd;
use std::process::ExitCode;
use std::time::Duration;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};
use xkbcommon::xkb;

// Modifier masks of the US keymap's real modifiers (Shift, Control, Mod1, Mod4).
pub const SHIFT: u32 = 1 << 0;
pub const CTRL: u32 = 1 << 2;
pub const ALT: u32 = 1 << 3;
pub const LOGO: u32 = 1 << 6;

pub const KEY_LEFTSHIFT: u32 = 42;
const BTN_LEFT: u32 = 0x110;
/// Pause after each key or pointer event so the client sees them as separate input.
pub const KEY_GAP: Duration = Duration::from_millis(12);
const POINTER_GAP: Duration = Duration::from_millis(40);
/// Time for clients to bind the virtual pointer before its first event.
const POINTER_WARMUP: Duration = Duration::from_millis(250);

#[derive(Debug)]
pub enum Step {
    Tap { code: u32, mods: u32 },
    Key { code: u32, down: bool },
    Mods(u32),
    Move { x: u32, y: u32 },
    Button(wl_pointer::ButtonState),
    Click,
    Scroll(i32),
    Sleep(Duration),
}

struct Args {
    extent: (u32, u32),
    /// XKB layout and variant. Key names stay those of a US keyboard.
    layout: (String, String),
    mutter: bool,
    steps: Vec<Step>,
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut extent = (1200, 800);
    let mut layout = ("us".to_string(), String::new());
    let mut mutter = false;
    let mut steps = Vec::new();
    let mut args = args;
    while let Some(arg) = args.next() {
        if arg == "--extent" {
            let value = args.next().ok_or("--extent needs WxH")?;
            extent = parse_pair(&value, 'x').ok_or_else(|| format!("bad extent {value:?}"))?;
        } else if arg == "--layout" {
            let value = args.next().ok_or("--layout needs LAYOUT[:VARIANT]")?;
            let (name, variant) = value.split_once(':').unwrap_or((&value, ""));
            layout = (name.to_string(), variant.to_string());
        } else if arg == "--mutter" {
            mutter = true;
        } else {
            parse_step(&arg, &mut steps)?;
        }
    }
    if steps.is_empty() {
        return Err("no steps given".into());
    }
    Ok(Args {
        extent,
        layout,
        mutter,
        steps,
    })
}

fn parse_step(arg: &str, steps: &mut Vec<Step>) -> Result<(), String> {
    if let Some(text) = arg.strip_prefix("type:") {
        for ch in text.chars() {
            let (code, shift) = us_code(ch).ok_or_else(|| format!("cannot type {ch:?}"))?;
            steps.push(Step::Tap {
                code,
                mods: if shift { SHIFT } else { 0 },
            });
        }
    } else if let Some(chord) = arg.strip_prefix("key:") {
        let (mods, key) = match chord.rsplit_once('+') {
            Some((mods, key)) if !key.is_empty() => (parse_mods(mods)?, key),
            // A chord ending in '+' names the plus key itself, as in "ctrl++".
            _ => match chord.strip_suffix("++") {
                Some(mods) => (parse_mods(mods)?, "+"),
                None => (0, chord),
            },
        };
        let (code, shift) = named(key)
            .map(|code| (code, false))
            .or_else(|| {
                let mut chars = key.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) => us_code(ch),
                    _ => None,
                }
            })
            .ok_or_else(|| format!("unknown key {key:?} in {arg:?}"))?;
        steps.push(Step::Tap {
            code,
            mods: mods | if shift { SHIFT } else { 0 },
        });
    } else if let Some((action, key)) = arg
        .split_once(':')
        .filter(|(action, _)| matches!(*action, "press" | "release"))
    {
        let mut chars = key.chars();
        let code = match (named(key), chars.next(), chars.next()) {
            (Some(code), ..) => code,
            _ if key == "shift" => KEY_LEFTSHIFT,
            (None, Some(ch), None) => us_code(ch).ok_or("unknown key")?.0,
            _ => return Err(format!("unknown key {key:?} in {arg:?}")),
        };
        steps.push(Step::Key {
            code,
            down: action == "press",
        });
    } else if let Some(names) = arg.strip_prefix("mods:") {
        steps.push(Step::Mods(if names == "none" {
            0
        } else {
            parse_mods(names)?
        }));
    } else if let Some(action) = arg.strip_prefix("ptr:") {
        steps.push(if let Some(pos) = action.strip_prefix("move:") {
            let (x, y) = parse_pair(pos, ',').ok_or_else(|| format!("bad position {pos:?}"))?;
            Step::Move { x, y }
        } else if let Some(n) = action.strip_prefix("scroll:") {
            Step::Scroll(n.parse().map_err(|_| format!("bad scroll {n:?}"))?)
        } else {
            match action {
                "down" => Step::Button(wl_pointer::ButtonState::Pressed),
                "up" => Step::Button(wl_pointer::ButtonState::Released),
                "click" => Step::Click,
                _ => return Err(format!("unknown pointer action {action:?}")),
            }
        });
    } else if let Some(ms) = arg.strip_prefix("sleep:") {
        let ms = ms.parse().map_err(|_| format!("bad sleep {ms:?}"))?;
        steps.push(Step::Sleep(Duration::from_millis(ms)));
    } else {
        return Err(format!("unknown step {arg:?}"));
    }
    Ok(())
}

fn parse_pair(s: &str, sep: char) -> Option<(u32, u32)> {
    let (a, b) = s.split_once(sep)?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn parse_mods(names: &str) -> Result<u32, String> {
    names.split('+').try_fold(0, |acc, m| {
        Ok(acc
            | match m {
                "ctrl" => CTRL,
                "shift" => SHIFT,
                "alt" => ALT,
                "logo" | "super" => LOGO,
                other => return Err(format!("unknown modifier {other:?}")),
            })
    })
}

/// Evdev code of `ch` on a US layout, and whether it needs Shift.
fn us_code(ch: char) -> Option<(u32, bool)> {
    const ROWS: [(&str, u32); 3] = [("qwertyuiop", 16), ("asdfghjkl", 30), ("zxcvbnm", 44)];
    let lower = ch.to_ascii_lowercase();
    for (row, first) in ROWS {
        if let Some(i) = row.find(lower) {
            return Some((first + i as u32, ch.is_ascii_uppercase()));
        }
    }
    Some(match ch {
        '1'..='9' => (2 + (ch as u32 - '1' as u32), false),
        '0' => (11, false),
        '!' => (2, true),
        '@' => (3, true),
        '#' => (4, true),
        '$' => (5, true),
        '%' => (6, true),
        '^' => (7, true),
        '&' => (8, true),
        '*' => (9, true),
        '(' => (10, true),
        ')' => (11, true),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        '\\' => (43, false),
        '|' => (43, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        ' ' => (57, false),
        '\n' => (28, false),
        _ => return None,
    })
}

fn named(key: &str) -> Option<u32> {
    Some(match key {
        "esc" | "escape" => 1,
        "backspace" => 14,
        "tab" => 15,
        "enter" | "return" => 28,
        "space" => 57,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        "home" => 102,
        "up" => 103,
        "page_up" | "pageup" => 104,
        "left" => 105,
        "right" => 106,
        "end" => 107,
        "down" => 108,
        "page_down" | "pagedown" => 109,
        "insert" => 110,
        "delete" => 111,
        _ => return None,
    })
}

/// The keymap as a file the compositor can map. Compiled here rather than checked in, so it
/// always matches the xkeyboard-config the compositor uses.
fn keymap_file((layout, variant): &(String, String)) -> Result<(std::fs::File, u32), String> {
    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(
        &context,
        "evdev",
        "pc105",
        layout,
        variant,
        None,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )
    .ok_or("cannot compile the keymap (is xkeyboard-config installed?)")?;
    let mut text = keymap
        .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
        .into_bytes();
    text.push(0);

    let dir = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
    let path = std::path::Path::new(&dir).join(format!("iskra-wlinput-{}.xkb", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // The open descriptor is all the compositor needs.
    let _ = std::fs::remove_file(&path);
    file.write_all(&text).map_err(|e| e.to_string())?;
    let size = u32::try_from(text.len()).map_err(|_| "keymap too large")?;
    Ok((file, size))
}

struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore wl_seat::WlSeat);
delegate_noop!(State: ZwpVirtualKeyboardManagerV1);
delegate_noop!(State: ZwpVirtualKeyboardV1);
delegate_noop!(State: ZwlrVirtualPointerManagerV1);
delegate_noop!(State: ZwlrVirtualPointerV1);

struct Injector {
    conn: Connection,
    keyboard: ZwpVirtualKeyboardV1,
    pointer: ZwlrVirtualPointerV1,
    extent: (u32, u32),
    held_mods: u32,
    time: u32,
}

impl Injector {
    fn now(&mut self) -> u32 {
        self.time += 8;
        self.time
    }

    fn flush(&self, gap: Duration) -> Result<(), String> {
        self.conn.flush().map_err(|e| e.to_string())?;
        std::thread::sleep(gap);
        Ok(())
    }

    fn tap(&mut self, code: u32, mods: u32) -> Result<(), String> {
        self.keyboard.modifiers(self.held_mods | mods, 0, 0, 0);
        let t = self.now();
        self.keyboard.key(t, code, 1);
        self.flush(KEY_GAP)?;
        let t = self.now();
        self.keyboard.key(t, code, 0);
        self.keyboard.modifiers(self.held_mods, 0, 0, 0);
        self.flush(KEY_GAP)
    }

    fn pointer_frame(&self) -> Result<(), String> {
        self.pointer.frame();
        self.flush(POINTER_GAP)
    }

    fn button(&mut self, state: wl_pointer::ButtonState) -> Result<(), String> {
        let t = self.now();
        self.pointer.button(t, BTN_LEFT, state);
        self.pointer_frame()
    }

    fn run(&mut self, step: &Step) -> Result<(), String> {
        match *step {
            Step::Tap { code, mods } => self.tap(code, mods),
            Step::Key { code, down } => {
                let t = self.now();
                self.keyboard.key(t, code, u32::from(down));
                if code == KEY_LEFTSHIFT {
                    self.held_mods = if down {
                        self.held_mods | SHIFT
                    } else {
                        self.held_mods & !SHIFT
                    };
                    self.keyboard.modifiers(self.held_mods, 0, 0, 0);
                }
                self.flush(KEY_GAP)
            }
            Step::Mods(mods) => {
                self.held_mods = mods;
                self.keyboard.modifiers(mods, 0, 0, 0);
                self.flush(KEY_GAP)
            }
            Step::Move { x, y } => {
                let t = self.now();
                self.pointer
                    .motion_absolute(t, x, y, self.extent.0, self.extent.1);
                self.pointer_frame()
            }
            Step::Button(state) => self.button(state),
            Step::Click => {
                self.button(wl_pointer::ButtonState::Pressed)?;
                self.button(wl_pointer::ButtonState::Released)
            }
            Step::Scroll(steps) => {
                let t = self.now();
                self.pointer.axis_discrete(
                    t,
                    wl_pointer::Axis::VerticalScroll,
                    f64::from(steps) * 15.0,
                    steps,
                );
                self.pointer_frame()
            }
            Step::Sleep(d) => {
                std::thread::sleep(d);
                Ok(())
            }
        }
    }
}

fn run(args: &Args) -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
    let (globals, mut queue) =
        registry_queue_init::<State>(&conn).map_err(|e| format!("registry: {e}"))?;
    let qh = queue.handle();
    fn bind_err(name: &'static str) -> impl Fn(wayland_client::globals::BindError) -> String {
        move |e| format!("{name}: {e}")
    }
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).map_err(bind_err("wl_seat"))?;
    let keyboards: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(bind_err("zwp_virtual_keyboard_manager_v1"))?;
    let pointers: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 1..=2, ())
        .map_err(bind_err("zwlr_virtual_pointer_manager_v1"))?;
    let keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());
    let pointer = pointers.create_virtual_pointer(Some(&seat), &qh, ());

    let (keymap, size) = keymap_file(&args.layout)?;
    keyboard.keymap(xkb::KEYMAP_FORMAT_TEXT_V1, keymap.as_fd(), size);
    queue.roundtrip(&mut State).map_err(|e| e.to_string())?;

    let mut injector = Injector {
        conn,
        keyboard,
        pointer,
        extent: args.extent,
        held_mods: 0,
        time: 0,
    };
    // Spend the key a seat may drop while it switches to this keyboard on a bare Shift.
    injector.tap(KEY_LEFTSHIFT, 0)?;
    std::thread::sleep(POINTER_WARMUP);
    for step in &args.steps {
        injector.run(step)?;
    }
    queue.roundtrip(&mut State).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn main() -> ExitCode {
    let result = parse_args(std::env::args().skip(1)).and_then(|args| {
        if args.mutter {
            super::mutter::run(&args.steps)
        } else {
            run(&args)
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("iskra-wlinput: {e}");
            ExitCode::FAILURE
        }
    }
}
