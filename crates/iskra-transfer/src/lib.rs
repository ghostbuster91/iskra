//! Files and directories as one byte stream, for sending them to another machine through a pipe
//! such as `ssh` ([ADR-0032](../../../docs/adr/0032-file-transfer-over-the-ssh-master.md)).
//!
//! [`pack`] writes the stream and [`unpack`] reads it into a directory. The receiver does not
//! trust the sender: names may not leave the destination, and what arrives is built in a private
//! directory beside its final place and moved there only once all of it has arrived, so a
//! transfer that is cut off leaves nothing behind. [`stage`] is where pasted files are kept.
//!
//! The stream is [`MAGIC`], then entries, each a tag byte and its fields (integers are
//! big-endian, a path is a `u32` length and bytes with `/` between components):
//!
//! | Tag | Entry | Fields |
//! | :-- | :-- | :-- |
//! | `D` | directory, before what is in it | path, `u32` mode |
//! | `F` | file | path, `u32` mode, then chunks (`u32` length, bytes) up to one of length 0 |
//! | `L` | symbolic link | path, target as another path |
//! | `X` | the sender gave up, also in place of a chunk's length as `u32::MAX` | message |
//! | `E` | the end | |

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

pub mod stage;

/// Starts a stream. A login script that prints something puts it in front, so [`unpack`] looks
/// for this first.
const MAGIC: &[u8] = b"\0iskra-transfer 1\n";
/// How much a login script may print before [`MAGIC`].
const MAX_BANNER: usize = 64 * 1024;
const CHUNK: usize = 64 * 1024;
const MAX_CHUNK: u32 = 1024 * 1024;
/// In place of a chunk's length: the sender could not read the rest of the file.
const GAVE_UP: u32 = u32::MAX;
const MAX_PATH: u32 = 64 * 1024;

/// A file or directory to send, and the name it gets on the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub path: PathBuf,
    pub name: String,
}

/// What to do with two sources of the same name (`a/x.png` and `b/x.png`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clash {
    Refuse,
    /// The second becomes `x-2.png`.
    Rename,
}

/// The sources `paths` name, each called as its last component.
pub fn sources(paths: &[PathBuf], clash: Clash) -> Result<Vec<Source>, String> {
    let mut taken = HashSet::new();
    paths
        .iter()
        .map(|path| {
            let name = match path.file_name() {
                Some(name) => name.to_os_string(),
                // `.` and `..` are called as the directory they are.
                None => path
                    .canonicalize()
                    .map_err(|e| format!("{}: {e}", path.display()))?
                    .file_name()
                    .ok_or_else(|| format!("{}: has no name to send it under", path.display()))?
                    .to_os_string(),
            };
            let name = name
                .into_string()
                .map_err(|_| format!("{}: the name is not UTF-8", path.display()))?;
            let name = if !taken.contains(&name) {
                name
            } else if clash == Clash::Refuse {
                return Err(format!("two of the files are called {name}"));
            } else {
                (2..)
                    .map(|n| numbered(&name, n))
                    .find(|n| !taken.contains(n))
                    .unwrap_or(name)
            };
            taken.insert(name.clone());
            Ok(Source {
                path: path.clone(),
                name,
            })
        })
        .collect()
}

/// `x.png` as `x-2.png`, keeping the extension programs know the file by.
fn numbered(name: &str, n: usize) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}-{n}.{ext}"),
        _ => format!("{name}-{n}"),
    }
}

/// Why [`pack`] stopped.
#[derive(Debug)]
pub enum PackError {
    /// A source could not be read, or is not to be sent. The receiver was told.
    Source(String),
    /// The stream could not be written: the receiver is gone, and knows why.
    Stream(io::Error),
}

impl From<io::Error> for PackError {
    fn from(e: io::Error) -> Self {
        Self::Stream(e)
    }
}

impl fmt::Display for PackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(msg) => f.write_str(msg),
            Self::Stream(e) => write!(f, "the connection ended: {e}"),
        }
    }
}

/// Write `sources` to `out`, refusing more than `limit` bytes of file contents.
///
/// A source that is a symbolic link is sent as what it points to; links inside a directory are
/// sent as links. Sockets, pipes and devices inside a directory are left out and passed to
/// `skipped`.
pub fn pack(
    sources: &[Source],
    limit: Option<u64>,
    out: impl Write,
    skipped: &mut dyn FnMut(&Path),
) -> Result<(), PackError> {
    let mut packer = Packer {
        out: BufWriter::with_capacity(CHUNK, out),
        limit,
        sent: 0,
        skipped,
        buf: vec![0u8; CHUNK],
    };
    packer.out.write_all(MAGIC)?;
    for source in sources {
        match packer.source(source) {
            Ok(()) => {}
            Err(PackError::Source(msg)) => {
                packer.out.write_all(b"X")?;
                packer.bytes(truncate_reason(&msg))?;
                packer.out.flush()?;
                return Err(PackError::Source(msg));
            }
            Err(e) => return Err(e),
        }
    }
    packer.out.write_all(b"E")?;
    packer.out.flush()?;
    Ok(())
}

/// Truncate an error message to fit in `MAX_PATH` on a UTF-8 character boundary.
fn truncate_reason(msg: &str) -> &[u8] {
    let max = MAX_PATH as usize;
    if msg.len() <= max {
        return msg.as_bytes();
    }
    let mut end = max;
    while !msg.is_char_boundary(end) {
        end -= 1;
    }
    &msg.as_bytes()[..end]
}

struct Packer<'a, W: Write> {
    out: BufWriter<W>,
    limit: Option<u64>,
    sent: u64,
    skipped: &'a mut dyn FnMut(&Path),
    buf: Vec<u8>,
}

fn unreadable(path: &Path) -> impl FnOnce(io::Error) -> PackError + '_ {
    move |e| PackError::Source(format!("{}: {e}", path.display()))
}

fn check_len(b: &[u8]) -> Result<u32, PackError> {
    u32::try_from(b.len())
        .ok()
        .filter(|len| *len <= MAX_PATH)
        .ok_or_else(|| PackError::Source("a path is too long to send".to_string()))
}

impl<W: Write> Packer<'_, W> {
    fn bytes(&mut self, b: &[u8]) -> Result<(), PackError> {
        let len = check_len(b)?;
        self.out.write_all(&len.to_be_bytes())?;
        self.out.write_all(b)?;
        Ok(())
    }

    fn header(&mut self, tag: u8, name: &[u8]) -> Result<(), PackError> {
        let len = check_len(name)?;
        self.out.write_all(&[tag])?;
        self.out.write_all(&len.to_be_bytes())?;
        self.out.write_all(name)?;
        Ok(())
    }

    fn mode(&mut self, meta: &fs::Metadata) -> io::Result<()> {
        let mode = meta.permissions().mode() & 0o777;
        self.out.write_all(&mode.to_be_bytes())
    }

    fn source(&mut self, source: &Source) -> Result<(), PackError> {
        let path = &source.path;
        let meta = fs::metadata(path).map_err(unreadable(path))?;
        let name = source.name.as_bytes();
        if meta.is_dir() {
            self.dir(path, name, &meta)
        } else if meta.is_file() {
            self.file(path, name)
        } else {
            Err(PackError::Source(format!(
                "{}: not a file or a directory",
                path.display()
            )))
        }
    }

    fn dir(&mut self, path: &Path, name: &[u8], meta: &fs::Metadata) -> Result<(), PackError> {
        let mut entries = fs::read_dir(path)
            .and_then(Iterator::collect::<io::Result<Vec<_>>>)
            .map_err(unreadable(path))?;
        entries.sort_by_key(fs::DirEntry::file_name);
        self.header(b'D', name)?;
        self.mode(meta)?;
        for entry in entries {
            let path = entry.path();
            let name = [name, b"/", entry.file_name().as_bytes()].concat();
            let meta = entry.metadata().map_err(unreadable(&path))?;
            if meta.is_dir() {
                self.dir(&path, &name, &meta)?;
            } else if meta.is_file() {
                self.file(&path, &name)?;
            } else if meta.is_symlink() {
                let target = fs::read_link(&path).map_err(unreadable(&path))?;
                let target = target.as_os_str().as_bytes();
                // Validate both lengths before emitting `L`, so a failure never leaves a half-entry.
                check_len(&name)?;
                check_len(target)?;
                self.header(b'L', &name)?;
                self.bytes(target)?;
            } else {
                (self.skipped)(&path);
            }
        }
        Ok(())
    }

    fn file(&mut self, path: &Path, name: &[u8]) -> Result<(), PackError> {
        let mut file = File::open(path).map_err(unreadable(path))?;
        let meta = file.metadata().map_err(unreadable(path))?;
        self.header(b'F', name)?;
        self.mode(&meta)?;
        loop {
            let read = match file.read(&mut self.buf) {
                Ok(n) => self.within_limit(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => Err(unreadable(path)(e)),
            };
            let n = match read {
                Ok(n) => n,
                Err(e) => {
                    // The receiver expects a chunk here; `pack` sends the reason next.
                    self.out.write_all(&GAVE_UP.to_be_bytes())?;
                    return Err(e);
                }
            };
            // `n` is at most `CHUNK`. A length of 0 ends the file.
            self.out.write_all(&(n as u32).to_be_bytes())?;
            self.out.write_all(&self.buf[..n])?;
            if n == 0 {
                return Ok(());
            }
        }
    }

    fn within_limit(&mut self, n: usize) -> Result<usize, PackError> {
        const MIB: u64 = 1024 * 1024;
        self.sent += n as u64;
        match self.limit {
            Some(limit) if self.sent > limit => {
                let text = if limit >= MIB && limit.is_multiple_of(MIB) {
                    format!("more than {} MiB", limit / MIB)
                } else {
                    format!("more than {limit} bytes")
                };
                Err(PackError::Source(text))
            }
            _ => Ok(n),
        }
    }
}

/// Read a stream from `input` into the directory `dest`, and return the names of what is new
/// there. A name `dest` already has is refused; with `overwrite` a file replaces a file, but
/// nothing ever replaces a directory. On an error `dest` is as it was, unless moving the
/// finished files into place is what failed.
///
/// `asked_for` is what this side asked the sender for. The sender may be a host that is not to be
/// trusted, so anything else at the top of the stream is refused.
pub fn unpack(
    input: impl Read,
    dest: &Path,
    overwrite: bool,
    asked_for: Option<&AskedFor>,
) -> Result<Vec<String>, String> {
    let mut unnamed = asked_for.map_or(0, |a| a.unnamed);
    let mut input = BufReader::with_capacity(CHUNK, input);
    find_magic(&mut input)?;
    let partial = Partial::create(dest)?;
    let mut names: Vec<String> = Vec::new();
    // Made last, so no file is ever written through one.
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let tag = read_array::<1>(&mut input)?[0];
        match tag {
            b'E' => break,
            b'X' => return Err(read_reason(&mut input)),
            b'D' | b'F' | b'L' => {}
            _ => return Err("the stream is damaged".to_string()),
        }
        let rel = relative_path(read_bytes(&mut input)?)?;
        if rel.components().count() == 1 {
            let name = rel
                .to_str()
                .ok_or_else(|| format!("{}: the name is not UTF-8", rel.display()))?;
            if tag == b'L' {
                // `pack` sends what was named itself, never a link to it.
                return Err(format!("refused {name}: a link in place of a file"));
            }
            if asked_for.is_some_and(|a| !a.names.contains(name)) {
                if tag != b'D' || name.starts_with('.') || unnamed == 0 {
                    return Err(format!("refused {name}: it was not asked for"));
                }
                unnamed -= 1;
            }
            check_free(dest, name, tag == b'D', overwrite)?;
            names.push(name.to_string());
        }
        let path = partial.0.join(&rel);
        let failed = |e: io::Error| format!("{}: {e}", rel.display());
        match tag {
            b'D' => {
                // Writable by its owner, or nothing could be put into it.
                let mode = read_u32(&mut input)? & 0o777 | 0o700;
                DirBuilder::new().mode(mode).create(&path).map_err(failed)?;
            }
            b'F' => {
                let mode = read_u32(&mut input)? & 0o777;
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(mode)
                    .open(&path)
                    .map_err(failed)?;
                read_file(&mut input, &mut file, &rel, &mut buf)?;
            }
            _ => {
                let target = std::ffi::OsString::from_vec(read_bytes(&mut input)?);
                links.push((path, target.into()));
            }
        }
    }
    for (path, target) in &links {
        symlink(target, path).map_err(|e| {
            let name = path.strip_prefix(&partial.0).unwrap_or(path);
            format!("{}: {e}", name.display())
        })?;
    }
    // Check all destinations before moving any entry, so a late collision leaves `dest` untouched.
    for name in &names {
        let from = partial.0.join(name);
        let is_dir = fs::symlink_metadata(&from)
            .map_err(|e| format!("{name}: {e}"))?
            .is_dir();
        check_free(dest, name, is_dir, overwrite)?;
    }
    for name in &names {
        let from = partial.0.join(name);
        fs::rename(&from, dest.join(name)).map_err(|e| format!("{name}: {e}"))?;
    }
    Ok(names)
}

/// The names the sender of a download may use at the top of its stream.
#[derive(Debug, Default)]
pub struct AskedFor {
    names: HashSet<String>,
    /// How many of the paths have a name only the sender knows (`.`, `..`, `~`). Each is one
    /// directory, and not a hidden one: `.git` or `.ssh` must be asked for by name.
    unnamed: usize,
}

impl AskedFor {
    /// What `paths`, as given to the sender, are called when they arrive (see [`sources`]).
    pub fn new(paths: &[String]) -> Self {
        let mut asked = Self::default();
        for path in paths {
            match Path::new(path).file_name().and_then(OsStr::to_str) {
                Some(name) if Path::new(path) != Path::new("~") => {
                    asked.names.insert(name.to_string());
                }
                _ => asked.unnamed += 1,
            }
        }
        asked
    }
}

/// The directory a transfer is built in, inside its destination so that moving is a rename.
/// Removed with whatever is still in it.
struct Partial(PathBuf);

impl Partial {
    fn create(dest: &Path) -> Result<Self, String> {
        let meta = fs::metadata(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        if !meta.is_dir() {
            return Err(format!("{}: not a directory", dest.display()));
        }
        let path = dest.join(format!(".iskra-transfer-{}", stage::unique()));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| format!("cannot write to {}: {e}", dest.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn check_free(dest: &Path, name: &str, is_dir: bool, overwrite: bool) -> Result<(), String> {
    let path = dest.join(name);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
        Ok(there) if overwrite && !is_dir && !there.is_dir() => Ok(()),
        Ok(_) => Err(format!("{} already exists", path.display())),
    }
}

/// A path the sender gave, if it stays inside the directory it is relative to.
fn relative_path(raw: Vec<u8>) -> Result<PathBuf, String> {
    let inside = raw
        .split(|b| *b == b'/')
        .all(|part| !part.is_empty() && part != b"." && part != b".." && !part.contains(&0));
    let path = PathBuf::from(OsStr::from_bytes(&raw));
    if inside {
        Ok(path)
    } else {
        Err(format!("refused the path {path:?}"))
    }
}

fn find_magic(input: &mut impl Read) -> Result<(), String> {
    let mut seen = Vec::new();
    while !seen.ends_with(MAGIC) {
        if seen.len() > MAX_BANNER {
            return Err("the other side did not send files".to_string());
        }
        seen.push(read_array::<1>(input)?[0]);
    }
    Ok(())
}

fn read_error(e: io::Error) -> String {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        "the transfer was cut off".to_string()
    } else {
        format!("cannot read the transfer: {e}")
    }
}

fn read_array<const N: usize>(input: &mut impl Read) -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    input.read_exact(&mut buf).map_err(read_error)?;
    Ok(buf)
}

fn read_u32(input: &mut impl Read) -> Result<u32, String> {
    read_array(input).map(u32::from_be_bytes)
}

fn read_bytes(input: &mut impl Read) -> Result<Vec<u8>, String> {
    let len = read_u32(input)?;
    if len > MAX_PATH {
        return Err("the stream is damaged".to_string());
    }
    let mut buf = vec![0u8; len as usize];
    input.read_exact(&mut buf).map_err(read_error)?;
    Ok(buf)
}

/// Why the sender gave up, or why that cannot be read.
fn read_reason(input: &mut impl Read) -> String {
    read_bytes(input).map_or_else(|e| e, |msg| String::from_utf8_lossy(&msg).into_owned())
}

fn read_file(
    input: &mut impl Read,
    file: &mut File,
    rel: &Path,
    buf: &mut Vec<u8>,
) -> Result<(), String> {
    loop {
        match read_u32(input)? {
            0 => return Ok(()),
            GAVE_UP => {
                read_array::<1>(input)?;
                return Err(read_reason(input));
            }
            len if len > MAX_CHUNK => return Err("the stream is damaged".to_string()),
            len => {
                buf.resize(len as usize, 0);
                input.read_exact(buf).map_err(read_error)?;
                file.write_all(buf)
                    .map_err(|e| format!("{}: {e}", rel.display()))?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("iskra-transfer-{}", stage::unique()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn sub(&self, name: &str) -> PathBuf {
            let dir = self.0.join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn packed(paths: &[PathBuf], limit: Option<u64>) -> (Vec<u8>, Result<(), PackError>) {
        let mut out = Vec::new();
        let sources = sources(paths, Clash::Rename).unwrap();
        let result = pack(&sources, limit, &mut out, &mut |_| {});
        (out, result)
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A stream of one entry with `path`, then its end.
    fn entry(tag: u8, path: &[u8], rest: &[u8]) -> Vec<u8> {
        let len = (path.len() as u32).to_be_bytes();
        [MAGIC, &[tag], &len, path, rest, b"E"].concat()
    }

    #[test]
    fn a_tree_arrives_as_it_was_sent() {
        let dir = Dir::new();
        let (src, dest) = (dir.sub("src"), dir.sub("dest"));
        let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        fs::create_dir_all(src.join("tree/empty")).unwrap();
        fs::write(src.join("tree/big file.bin"), &big).unwrap();
        fs::write(src.join("tree/run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("tree/run.sh"), fs::Permissions::from_mode(0o700)).unwrap();
        symlink("run.sh", src.join("tree/link")).unwrap();
        symlink("tree/run.sh", src.join("top-link")).unwrap();
        let _socket = UnixListener::bind(src.join("tree/sock")).unwrap();
        fs::write(src.join("zero"), "").unwrap();

        let mut skipped = Vec::new();
        let mut stream = b"Welcome to box\n".to_vec();
        let paths = ["tree", "top-link", "zero"].map(|n| src.join(n));
        pack(
            &sources(&paths, Clash::Refuse).unwrap(),
            None,
            &mut stream,
            &mut |p| skipped.push(p.to_path_buf()),
        )
        .unwrap();
        assert_eq!(skipped, [src.join("tree/sock")]);
        assert_eq!(
            unpack(&stream[..], &dest, false, None).unwrap(),
            ["tree", "top-link", "zero"]
        );

        assert_eq!(listing(&dest), ["top-link", "tree", "zero"]);
        assert_eq!(
            listing(&dest.join("tree")),
            ["big file.bin", "empty", "link", "run.sh"]
        );
        assert_eq!(fs::read(dest.join("tree/big file.bin")).unwrap(), big);
        let mode = |p: &str| fs::metadata(dest.join(p)).unwrap().permissions().mode();
        assert_eq!(mode("tree/run.sh") & 0o777, 0o700);
        assert_eq!(
            fs::read_link(dest.join("tree/link")).unwrap(),
            Path::new("run.sh")
        );
        // What was named is sent itself, not a link that leads nowhere on the other side.
        assert!(!dest.join("top-link").is_symlink());
        assert_eq!(fs::read(dest.join("zero")).unwrap(), b"");
    }

    #[test]
    fn a_download_takes_only_what_was_asked_for() {
        let dir = Dir::new();
        let dest = dir.sub("dest");
        let file = [&0o644u32.to_be_bytes()[..], &0u32.to_be_bytes()].concat();
        let mode = 0o755u32.to_be_bytes();
        let get = |asked: &[&str], tag: u8, name: &str| {
            let asked: Vec<String> = asked.iter().map(|s| s.to_string()).collect();
            let rest = if tag == b'D' { &mode[..] } else { &file };
            let stream = entry(tag, name.as_bytes(), rest);
            let got = unpack(&stream[..], &dest, true, Some(&AskedFor::new(&asked)));
            for name in listing(&dest) {
                let path = dest.join(name);
                let _ = fs::remove_dir(&path).or_else(|_| fs::remove_file(&path));
            }
            got.is_ok()
        };
        assert!(get(&["logs/a.txt"], b'F', "a.txt"));
        assert!(get(&["b", "/srv/tree/"], b'D', "tree"));
        assert!(get(&["~/x"], b'F', "x"));
        assert!(get(&[".bashrc"], b'F', ".bashrc"));
        assert!(!get(&["logs/a.txt"], b'F', ".bashrc"));
        assert!(!get(&["logs/a.txt"], b'D', ".git"));
        assert!(!get(&["logs/a.txt"], b'D', "logs"));
        // The sender names these, within limits.
        for unnamed in ["~", "~/", ".", "..", "a/.."] {
            assert!(get(&[unnamed], b'D', "home"), "{unnamed}");
            assert!(!get(&[unnamed], b'F', "home"), "{unnamed}");
            assert!(!get(&[unnamed], b'D', ".git"), "{unnamed}");
        }
        assert!(!get(&["~"], b'D', "~x/y"));
    }

    #[test]
    fn a_transfer_that_is_cut_off_leaves_nothing() {
        let dir = Dir::new();
        let (src, dest) = (dir.sub("src"), dir.sub("dest"));
        fs::write(src.join("a"), "first").unwrap();
        fs::write(src.join("b"), "second").unwrap();
        let (stream, result) = packed(&[src.join("a"), src.join("b")], None);
        result.unwrap();
        for len in 0..stream.len() {
            assert_eq!(
                unpack(&stream[..len], &dest, false, None),
                Err("the transfer was cut off".to_string()),
                "{len} of {} bytes",
                stream.len()
            );
            assert!(listing(&dest).is_empty(), "after {len} bytes");
        }
    }

    #[test]
    fn the_receiver_learns_why_the_sender_gave_up() {
        let dir = Dir::new();
        let (src, dest) = (dir.sub("src"), dir.sub("dest"));
        fs::write(src.join("a"), vec![1u8; 3 * 1024 * 1024]).unwrap();

        let (stream, result) = packed(&[src.join("a")], Some(2 * 1024 * 1024));
        assert!(matches!(result, Err(PackError::Source(_))));
        assert_eq!(
            unpack(&stream[..], &dest, false, None),
            Err("more than 2 MiB".to_string())
        );

        let (stream, result) = packed(&[src.join("a")], Some(10));
        assert!(matches!(result, Err(PackError::Source(_))));
        assert_eq!(
            unpack(&stream[..], &dest, false, None),
            Err("more than 10 bytes".to_string())
        );

        let (stream, result) = packed(&[src.join("missing")], None);
        assert!(matches!(result, Err(PackError::Source(_))));
        let err = unpack(&stream[..], &dest, false, None).unwrap_err();
        assert!(err.contains("missing: No such file"), "{err}");
        assert!(listing(&dest).is_empty());

        // An oversized path fails cleanly with an `X` reason instead of corrupting the stream.
        let mut out = Vec::new();
        let huge = Source {
            path: src.join("a"),
            name: "x".repeat(MAX_PATH as usize + 1),
        };
        let result = pack(&[huge], None, &mut out, &mut |_| {});
        assert!(matches!(result, Err(PackError::Source(_))));
        assert_eq!(
            unpack(&out[..], &dest, false, None),
            Err("a path is too long to send".to_string())
        );
        assert!(listing(&dest).is_empty());
    }

    #[test]
    fn existing_files_are_kept_unless_told_otherwise_and_directories_always() {
        let dir = Dir::new();
        let (src, dest) = (dir.sub("src"), dir.sub("dest"));
        fs::write(src.join("a"), "new").unwrap();
        fs::write(dest.join("a"), "old").unwrap();
        let (stream, _) = packed(&[src.join("a")], None);
        let err = unpack(&stream[..], &dest, false, None).unwrap_err();
        assert!(err.ends_with("/a already exists"), "{err}");
        assert_eq!(fs::read(dest.join("a")).unwrap(), b"old");
        unpack(&stream[..], &dest, true, None).unwrap();
        assert_eq!(fs::read(dest.join("a")).unwrap(), b"new");

        fs::create_dir(src.join("d")).unwrap();
        fs::create_dir(dest.join("d")).unwrap();
        fs::write(dest.join("d/kept"), "").unwrap();
        let (stream, _) = packed(&[src.join("d")], None);
        assert!(unpack(&stream[..], &dest, true, None).is_err());
        assert_eq!(listing(&dest), ["a", "d"]);
        assert!(dest.join("d/kept").exists());

        // If a second entry appears in `dest` while the transfer is in flight, neither is moved.
        let race_dest = dir.sub("race-dest");
        fs::write(src.join("b"), "second").unwrap();
        let (stream, result) = packed(&[src.join("a"), src.join("b")], None);
        result.unwrap();
        struct MidRace<'a> {
            data: &'a [u8],
            pos: usize,
            collide: Option<PathBuf>,
        }
        impl Read for MidRace<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.pos + 1 >= self.data.len()
                    && let Some(path) = self.collide.take()
                {
                    fs::write(path, "appeared").unwrap();
                }
                let rem = &self.data[self.pos..];
                let n = rem.len().min(out.len()).min(1);
                out[..n].copy_from_slice(&rem[..n]);
                self.pos += n;
                Ok(n)
            }
        }
        let reader = MidRace {
            data: &stream,
            pos: 0,
            collide: Some(race_dest.join("b")),
        };
        let err = unpack(reader, &race_dest, false, None).unwrap_err();
        assert!(err.ends_with("/b already exists"), "{err}");
        assert_eq!(listing(&race_dest), ["b"]);
        assert_eq!(fs::read(race_dest.join("b")).unwrap(), b"appeared");
    }

    #[test]
    fn a_sender_cannot_write_outside_the_destination() {
        let dir = Dir::new();
        let dest = dir.sub("dest");
        let empty_file = [&0o644u32.to_be_bytes()[..], &0u32.to_be_bytes()].concat();
        for path in [
            "../x",
            "/x",
            "a/../../x",
            "",
            ".",
            "..",
            "a//x",
            "a/",
            "a\0b",
        ] {
            let err = unpack(
                &entry(b'F', path.as_bytes(), &empty_file)[..],
                &dest,
                true,
                None,
            )
            .expect_err(path);
            assert!(err.starts_with("refused the path"), "{path:?}: {err}");
        }

        // A link out of the destination, then a file through it (top-level and inside a dir).
        let out = dir.0.to_str().unwrap().as_bytes();
        let link = entry(
            b'L',
            b"out",
            &[&(out.len() as u32).to_be_bytes()[..], out].concat(),
        );
        let file = entry(b'F', b"out/x", &empty_file);
        let stream = [&link[..link.len() - 1], &file[MAGIC.len()..]].concat();
        assert!(unpack(&stream[..], &dest, true, None).is_err());
        assert!(!dir.0.join("x").exists());
        assert!(listing(&dest).is_empty());

        let sub = entry(b'D', b"sub", &0o755u32.to_be_bytes());
        let nested_link = entry(
            b'L',
            b"sub/out",
            &[&(out.len() as u32).to_be_bytes()[..], out].concat(),
        );
        let nested_file = entry(b'F', b"sub/out/x", &empty_file);
        let stream = [
            &sub[..sub.len() - 1],
            &nested_link[MAGIC.len()..nested_link.len() - 1],
            &nested_file[MAGIC.len()..],
        ]
        .concat();
        assert!(unpack(&stream[..], &dest, true, None).is_err());
        assert!(!dir.0.join("x").exists());
        assert!(listing(&dest).is_empty());
    }

    #[test]
    fn sources_of_one_name_are_refused_or_numbered() {
        let paths = [
            "/a/x.tar.gz",
            "/b/x.tar.gz",
            "/c/.env",
            "/d/.env",
            "/e/x.tar-2.gz",
        ]
        .map(PathBuf::from);
        assert!(sources(&paths, Clash::Refuse).is_err());
        let names: Vec<String> = sources(&paths, Clash::Rename)
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(
            names,
            ["x.tar.gz", "x.tar-2.gz", ".env", ".env-2", "x.tar-2-2.gz"]
        );
        assert!(sources(&[PathBuf::from("/")], Clash::Refuse).is_err());
    }
}
