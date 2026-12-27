//! Kitty images sent as a path (`t=f`, `t=t`) or a shared memory name (`t=s`).
//!
//! `libghostty-vt` opens what the command names while it parses, on the daemon's only thread. If
//! that is a FIFO nobody writes to, the open never returns and every session hangs. So the library
//! is kept from loading files by itself: the terminal holds such a command back until it is
//! complete, looks at what it names without opening it, and lets the library load just that one.
//!
//! A command that is not recognized here, or names something that is not a regular file, reaches
//! the library with the medium switched off and is answered with an error.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::ptr;

use memchr::memmem;

use crate::kitty_graphics::KittyGraphicsOptions;
use crate::{Terminal, ffi, osc7501};

/// Start of a Kitty graphics command.
const INTRO: &[u8] = b"\x1b_G";
/// Longest control data (`a=T,f=32,…`) looked at.
const MAX_CONTROL_BYTES: usize = 1024;
/// Longest command naming a file: a path of `PATH_MAX` bytes in base64, and its control data.
const MAX_COMMAND_BYTES: usize = 8 * 1024;
/// `O_PATH`: refer to a file without opening it, which never blocks and has no effect on it.
const O_PATH: i32 = 0o10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Medium {
    File,
    TempFile,
    SharedMemory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Everything is passed on. `matched` bytes of [`INTRO`] ended the previous chunk.
    Pass { matched: usize },
    /// In the control data, or the path, of a graphics command; it is in `held`.
    Hold,
}

#[derive(Debug)]
pub(crate) struct ImageFiles {
    options: KittyGraphicsOptions,
    intro: memmem::Finder<'static>,
    state: State,
    held: Vec<u8>,
}

impl ImageFiles {
    pub(crate) fn new() -> Self {
        Self {
            options: KittyGraphicsOptions::DISABLED,
            intro: memmem::Finder::new(INTRO),
            state: State::Pass { matched: 0 },
            held: Vec::new(),
        }
    }

    pub(crate) fn options(&self) -> KittyGraphicsOptions {
        self.options
    }

    pub(crate) fn set_options(&mut self, options: KittyGraphicsOptions) {
        self.options = options;
    }

    /// Where the control data starts of the next command in `bytes` that names a file, or that is
    /// cut off before it says. Commands that carry their image stay in one write with the text
    /// around them: a program that animates sends hundreds per frame.
    fn next_to_hold(&self, bytes: &[u8]) -> Option<usize> {
        self.intro.find_iter(bytes).find_map(|i| {
            let start = i + INTRO.len();
            let rest = &bytes[start..];
            let looked_at = &rest[..rest.len().min(MAX_CONTROL_BYTES)];
            let end = memchr::memchr2(b';', 0x1b, looked_at);
            let harmless = end.is_some_and(|end| medium_of(&looked_at[..end]).is_none());
            (!harmless).then_some(start)
        })
    }

    fn allows(&self, medium: Medium) -> bool {
        self.options.storage_limit_bytes > 0
            && match medium {
                Medium::File => self.options.allow_file,
                Medium::TempFile => self.options.allow_temp_file,
                Medium::SharedMemory => self.options.allow_shared_mem,
            }
    }
}

/// How the command with this control data transmits its image, unless that is in the command.
fn medium_of(control: &[u8]) -> Option<Medium> {
    let value = control
        .split(|b| *b == b',')
        .rev()
        .find_map(|kv| kv.strip_prefix(b"t="))?;
    match value {
        b"f" => Some(Medium::File),
        b"t" => Some(Medium::TempFile),
        b"s" => Some(Medium::SharedMemory),
        _ => None,
    }
}

/// A file a command may load, and the command to load it with.
struct Checked {
    command: Vec<u8>,
    /// Keeps the descriptor in `command` open until the library has read it.
    _file: Option<File>,
}

/// Look at what the held `command` names. `None` unless it is a regular file.
fn check(command: &[u8], medium: Medium) -> Option<Checked> {
    let control_len = memchr::memchr(b';', command)?;
    let payload = std::str::from_utf8(&command[control_len + 1..]).ok()?;
    let name = osc7501::decode_b64_text(payload, MAX_COMMAND_BYTES, MAX_COMMAND_BYTES)?;
    if medium == Medium::SharedMemory {
        // `shm_open` takes no descriptor, so this only looks at the object first.
        let object = name.trim_start_matches('/');
        let meta = std::fs::symlink_metadata(format!("/dev/shm/{object}")).ok()?;
        return (!object.contains('/') && meta.is_file()).then(|| Checked {
            command: command.to_vec(),
            _file: None,
        });
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH)
        .open(&name)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // Name the file that was checked, not a path that can lead elsewhere by now. The library
    // finds the real path (for its own checks, and to delete a temporary file) from what it opened.
    let mut command = command[..=control_len].to_vec();
    let path = format!("/proc/self/fd/{}", file.as_raw_fd());
    command.extend_from_slice(osc7501::encode_b64(path.as_bytes()).as_bytes());
    Some(Checked {
        command,
        _file: Some(file),
    })
}

impl Terminal {
    /// Pass PTY output to the library, with commands that name a file checked on the way.
    pub(crate) fn feed_vt(&mut self, bytes: &[u8]) {
        if self.image_files.options.storage_limit_bytes == 0
            && self.image_files.state != State::Hold
        {
            self.write_raw(bytes);
            return;
        }
        let mut rest = bytes;
        while !rest.is_empty() {
            rest = match self.image_files.state {
                State::Pass { matched } => self.pass(rest, matched),
                State::Hold => self.hold(rest),
            };
        }
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            unsafe { ffi::ghostty_terminal_vt_write(self.raw, bytes.as_ptr(), bytes.len()) };
        }
    }

    /// Pass `bytes` on up to the next graphics command. Returns what follows its start.
    fn pass<'a>(&mut self, bytes: &'a [u8], matched: usize) -> &'a [u8] {
        let wanted = &INTRO[matched..];
        let start = if matched > 0 && bytes.starts_with(wanted) {
            Some(wanted.len())
        } else if matched > 0 && wanted.starts_with(bytes) {
            self.write_raw(bytes);
            self.image_files.state = State::Pass {
                matched: matched + bytes.len(),
            };
            return &[];
        } else {
            self.image_files.next_to_hold(bytes)
        };
        let Some(start) = start else {
            self.write_raw(bytes);
            let matched = (1..INTRO.len())
                .rev()
                .find(|n| bytes.ends_with(&INTRO[..*n]))
                .unwrap_or(0);
            self.image_files.state = State::Pass { matched };
            return &[];
        };
        self.write_raw(&bytes[..start]);
        self.image_files.state = State::Hold;
        self.image_files.held.clear();
        &bytes[start..]
    }

    /// Take in more of the command in `held`. Returns what of `bytes` is not part of it.
    fn hold<'a>(&mut self, bytes: &'a [u8]) -> &'a [u8] {
        let files = &mut self.image_files;
        // ESC (of the terminator), CAN and SUB end the command.
        let end = memchr::memchr3(0x1b, 0x18, 0x1a, bytes);
        let part = &bytes[..end.unwrap_or(bytes.len())];
        let mut taken = 0;
        let control_len = match memchr::memchr(b';', &files.held) {
            Some(i) => Some(i),
            None => {
                let semicolon = memchr::memchr(b';', part);
                taken = semicolon.map_or(part.len(), |i| i + 1);
                files.held.extend_from_slice(&part[..taken]);
                semicolon.map(|_| files.held.len() - 1)
            }
        };
        let Some(control_len) = control_len else {
            if end.is_some() || files.held.len() > MAX_CONTROL_BYTES {
                self.release();
            }
            return &bytes[taken..];
        };
        let Some(medium) = medium_of(&files.held[..control_len]) else {
            self.release();
            return &bytes[taken..];
        };
        files.held.extend_from_slice(&part[taken..]);
        let Some(end) = end else {
            if files.held.len() > MAX_COMMAND_BYTES {
                self.release();
            }
            return &[];
        };
        let checked = files
            .allows(medium)
            .then(|| check(&files.held, medium))
            .flatten();
        match checked {
            Some(mut checked) => {
                // The library loads the image when the command ends, so with this byte.
                checked.command.push(bytes[end]);
                self.set_medium(medium, true);
                self.write_raw(&checked.command);
                self.set_medium(medium, false);
                self.image_files.held.clear();
                self.image_files.state = State::Pass {
                    matched: usize::from(bytes[end] == INTRO[0]),
                };
                &bytes[end + 1..]
            }
            None => {
                self.release();
                &bytes[end..]
            }
        }
    }

    /// Pass on what was held, as it came.
    fn release(&mut self) {
        let held = std::mem::take(&mut self.image_files.held);
        self.write_raw(&held);
        self.image_files.held = held;
        self.image_files.held.clear();
        self.image_files.state = State::Pass { matched: 0 };
    }

    pub(crate) fn forbid_image_files(&mut self) {
        for medium in [Medium::File, Medium::TempFile, Medium::SharedMemory] {
            self.set_medium(medium, false);
        }
    }

    fn set_medium(&mut self, medium: Medium, allowed: bool) {
        let flag = (&allowed as *const bool).cast::<c_void>();
        let temp_dir = std::env::temp_dir();
        let temp_dir = temp_dir.to_string_lossy();
        let temp_dir = ffi::GhosttyString {
            ptr: temp_dir.as_ptr(),
            len: temp_dir.len(),
        };
        let (option, value) = match medium {
            Medium::File => (ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE, flag),
            Medium::SharedMemory => (
                ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_SHARED_MEM,
                flag,
            ),
            Medium::TempFile => (
                ffi::GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_TEMP_FILE,
                if allowed {
                    (&temp_dir as *const ffi::GhosttyString).cast()
                } else {
                    ptr::null()
                },
            ),
        };
        unsafe {
            ffi::ghostty_terminal_set(self.raw, option, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tty-graphics-protocol-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn pixels(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, [7u8; 16]).unwrap();
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A 2x2 RGBA image with id 5, named by `path`.
    fn command(medium: &str, path: &Path) -> Vec<u8> {
        let path = osc7501::encode_b64(path.to_str().unwrap().as_bytes());
        format!("\x1b_Ga=t,i=5,f=32,s=2,v=2,t={medium};{path}\x1b\\").into_bytes()
    }

    fn terminal() -> Terminal {
        Terminal::new(20, 4, 10, 20).unwrap()
    }

    fn reply(term: &mut Terminal) -> String {
        String::from_utf8(term.take_pty_writes().concat()).unwrap()
    }

    #[test]
    fn files_are_loaded_however_the_command_is_split() {
        let dir = Dir::new("split");
        let bytes = command("f", &dir.pixels("a.raw"));
        for at in 0..=bytes.len() {
            let mut term = terminal();
            term.vt_write(&bytes[..at]);
            term.vt_write(&bytes[at..]);
            term.vt_write(b"after");
            assert!(reply(&mut term).contains("OK"), "split at {at}");
            assert_eq!(term.kitty_image(5).unwrap().data, [7u8; 16]);
            assert_eq!(term.capture_plain_lines(None).trim(), "after");
        }
        let mut term = terminal();
        for b in &bytes {
            term.vt_write(&[*b]);
        }
        assert!(reply(&mut term).contains("OK"));
    }

    #[test]
    fn a_temporary_file_is_deleted_and_a_command_without_a_file_is_untouched() {
        let dir = Dir::new("temp");
        let path = dir.pixels("b.raw");
        let mut term = terminal();
        term.vt_write(&command("t", &path));
        assert!(reply(&mut term).contains("OK"));
        assert!(!path.exists());

        let data = osc7501::encode_b64(&[9u8; 16]);
        term.vt_write(format!("\x1b_Ga=t,i=6,f=32,s=2,v=2;{data}\x1b\\x").as_bytes());
        assert!(reply(&mut term).contains("OK"));
        assert_eq!(term.kitty_image(6).unwrap().data, [9u8; 16]);
        assert_eq!(term.capture_plain_lines(None).trim(), "x");
    }

    #[test]
    fn what_is_not_a_regular_file_is_refused_without_opening_it() {
        let (done, finished) = std::sync::mpsc::channel();
        // Opening the FIFO would block this thread for good.
        std::thread::spawn(move || {
            let dir = Dir::new("fifo");
            let fifo = dir.0.join("fifo");
            let shm = PathBuf::from(format!("/dev/shm/iskra-fifo-{}", std::process::id()));
            for path in [&fifo, &shm] {
                let made = std::process::Command::new("mkfifo").arg(path).status();
                assert!(made.unwrap().success());
            }
            let shm_name = Path::new("/").join(shm.file_name().unwrap());
            let mut replies = Vec::new();
            for (medium, path) in [
                ("f", fifo.as_path()),
                ("t", &fifo),
                ("s", &shm_name),
                ("f", &dir.0),
                ("f", Path::new("/dev/zero")),
                ("f", &dir.0.join("missing")),
            ] {
                let mut term = terminal();
                term.vt_write(&command(medium, path));
                replies.push(reply(&mut term));
                assert!(term.kitty_image(5).is_none());
            }
            let _ = std::fs::remove_file(&shm);
            done.send(replies).unwrap();
        });
        let replies = finished
            .recv_timeout(Duration::from_secs(10))
            .expect("the terminal is blocked opening a FIFO");
        for r in replies {
            assert!(r.starts_with("\x1b_Gi=5;E"), "{r:?}");
        }
    }

    #[test]
    fn a_medium_that_is_switched_off_loads_nothing() {
        let dir = Dir::new("off");
        let path = dir.pixels("c.raw");
        let mut term = terminal();
        term.set_kitty_graphics(&KittyGraphicsOptions {
            allow_file: false,
            ..KittyGraphicsOptions::default()
        });
        term.vt_write(&command("f", &path));
        assert!(reply(&mut term).starts_with("\x1b_Gi=5;E"));
        term.vt_write(&command("t", &path));
        assert!(reply(&mut term).contains("OK"));
    }
}
