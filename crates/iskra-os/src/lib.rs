//! What iskra asks of the operating system beyond `std`: who is on the other end of a Unix
//! socket, what another process is (its working directory, name, binary, children, and its
//! place among the others), which file a path names without blocking on it, and which program
//! opens things on the desktop.
//!
//! Linux answers from `SO_PEERCRED` and `/proc`; macOS from `getpeereid`/`LOCAL_PEERPID` and
//! `libproc`. Every other crate goes through here, so this one is the whole list of places
//! where the two differ below the GUI.

// A panic in the daemon ends every session at once, so code it links never unwraps or panics
// (ADR-0017). Tests may; `clippy.toml` allows it there.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// `open(2)` flags that refuse a symlink at the leaf and never block on a FIFO.
pub const O_NOFOLLOW_NONBLOCK: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// The process on the other end of a connected Unix socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCred {
    pub uid: u32,
    /// `None` when the kernel does not say (the peer is gone).
    pub pid: Option<u32>,
}

/// The effective user id of this process.
pub fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

/// The machine's host name.
pub fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let name = CStr::from_bytes_until_nul(&buf).ok()?.to_str().ok()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// A regular file, held so that code that only takes a path opens this very file, whatever its
/// own path leads to by then.
#[derive(Debug)]
pub struct HeldFile(File);

impl HeldFile {
    /// Hold the file at `path`. `None` unless it is a regular file. Never blocks, as opening a
    /// FIFO nobody writes to would.
    pub fn open(path: &Path) -> Option<Self> {
        let file = imp::open_to_look_at(path).ok()?;
        file.metadata().ok()?.is_file().then_some(Self(file))
    }

    /// The path under which this process opens the file, for as long as `self` lives.
    pub fn path(&self) -> String {
        format!("{}/{}", imp::OPEN_FILES, self.0.as_raw_fd())
    }
}

/// Whether `shm_open` of the object `name` is sure to return.
pub fn shm_open_returns(name: &str) -> bool {
    imp::shm_open_returns(name)
}

/// A non-blocking, close-on-exec Unix stream socket, not yet connected.
pub fn nonblocking_unix_socket() -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    #[cfg(target_os = "linux")]
    let ty = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let ty = libc::SOCK_STREAM;
    // SAFETY: `socket` takes no pointers.
    let raw = unsafe { libc::socket(libc::AF_UNIX, ty, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a descriptor we just opened and own.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
    #[cfg(not(target_os = "linux"))]
    set_cloexec_nonblocking(raw)?;
    Ok(fd)
}

/// A non-blocking, close-on-exec pipe as (read end, write end).
pub fn nonblocking_pipe() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut fds: [libc::c_int; 2] = [-1; 2];
    // SAFETY: `fds` is valid for writes of two descriptors.
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    // SAFETY: as above.
    #[cfg(not(target_os = "linux"))]
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors were just opened and are owned by nobody else.
    let ends = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    #[cfg(not(target_os = "linux"))]
    for fd in fds {
        set_cloexec_nonblocking(fd)?;
    }
    Ok(ends)
}

/// Where `SOCK_CLOEXEC`/`pipe2` do not exist the flags are set after the fact. Another thread
/// forking in between could leak the descriptor to its child, which then holds a pipe or an
/// unconnected socket open a little longer: harmless for how these are used.
#[cfg(not(target_os = "linux"))]
fn set_cloexec_nonblocking(fd: libc::c_int) -> io::Result<()> {
    // SAFETY: `fcntl` with these commands takes an open descriptor and integer flags.
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD);
        if fd_flags < 0 || libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Notices that the reader of a pipe or socket we write to has gone while there is nothing to
/// write to it, as one more entry in a `poll` set.
///
/// Linux's `poll` reports that on the descriptor itself, even with no events asked for, so
/// there the entry is one `poll` ignores. macOS's `poll` says nothing at all about a
/// descriptor it was asked nothing about: there a kqueue watches the write side, which is
/// marked `EV_EOF` when the reader goes, and the entry is that kqueue.
pub struct ReaderGone {
    #[cfg(target_os = "macos")]
    kq: Option<std::os::fd::OwnedFd>,
}

impl ReaderGone {
    /// Watch `fd`, which must stay open for as long as this lives. A descriptor that cannot be
    /// watched (not a pipe or socket) is never reported as gone.
    pub fn watch(fd: std::os::fd::RawFd) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self {
                kq: imp::watch_writer(fd),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = fd;
            Self {}
        }
    }

    /// The entry to add to a `poll` set.
    pub fn pollfd(&self) -> libc::pollfd {
        #[cfg(target_os = "macos")]
        let (fd, events) = match &self.kq {
            Some(kq) => (kq.as_raw_fd(), libc::POLLIN),
            None => (-1, 0),
        };
        #[cfg(not(target_os = "macos"))]
        let (fd, events) = (-1, 0);
        libc::pollfd {
            fd,
            events,
            revents: 0,
        }
    }

    /// Whether what `poll` returned for that entry means the reader is gone.
    pub fn is_gone(&self, revents: libc::c_short) -> bool {
        #[cfg(target_os = "macos")]
        {
            revents != 0 && self.kq.as_ref().is_some_and(imp::writer_at_eof)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = revents;
            false
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    /// The directory of this process's open files, by descriptor.
    pub const OPEN_FILES: &str = "/proc/self/fd";

    /// `O_PATH` refers to a file without opening it, which never blocks and has no effect on it.
    pub fn open_to_look_at(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(path)
    }

    /// The objects are files in `/dev/shm`, where anyone can make a FIFO.
    pub fn shm_open_returns(name: &str) -> bool {
        let object = name.trim_start_matches('/');
        !object.contains('/')
            && std::fs::symlink_metadata(format!("/dev/shm/{object}")).is_ok_and(|m| m.is_file())
    }

    pub fn peer_cred(stream: &UnixStream) -> io::Result<PeerCred> {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: u32::MAX,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `cred` and `len` are valid for writes and `len` holds `cred`'s size, as
        // `getsockopt(SO_PEERCRED)` requires; the fd is open for the life of `stream`.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast(),
                &mut len,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(PeerCred {
            uid: cred.uid,
            pid: (cred.pid > 0).then(|| cred.pid.unsigned_abs()),
        })
    }

    pub fn process_cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    pub fn process_name(pid: u32) -> Option<String> {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let comm = comm.trim();
        (!comm.is_empty()).then(|| comm.to_string())
    }

    pub fn process_stat(pid: u32) -> Option<ProcessStat> {
        parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// A line of `/proc/<pid>/stat`. The clock ticks since boot at which the process started
    /// are its `started`.
    pub fn parse_stat(stat: &str) -> Option<ProcessStat> {
        // The name comes second, in parentheses, and may hold any character, `)` included.
        let (_, rest) = stat.rsplit_once(')')?;
        let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
        if matches!(*fields.first()?, "Z" | "X" | "x") {
            return None;
        }
        Some(ProcessStat {
            parent: fields.get(1)?.parse().ok()?,
            group: fields.get(2)?.parse().ok()?,
            session: fields.get(3)?.parse().ok()?,
            terminal: fields.get(4)?.parse().ok()?,
            started: fields.get(19)?.parse().ok()?,
        })
    }

    /// From `status` and not the owner of `/proc/<pid>`, which is root for a process that does
    /// not want to be dumped.
    pub fn process_user(pid: u32) -> Option<u32> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let ids = status.lines().find_map(|l| l.strip_prefix("Uid:"))?;
        ids.split_ascii_whitespace().nth(1)?.parse().ok()
    }

    /// A child gets the `comm` of the thread that forked it.
    pub fn forked_child_name() -> Option<String> {
        let comm = std::fs::read_to_string("/proc/thread-self/comm").ok()?;
        let comm = comm.trim();
        (!comm.is_empty()).then(|| comm.to_string())
    }

    pub fn process_exe(pid: u32) -> Option<ProcessExe> {
        let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        // The kernel marks a binary that was unlinked or written over since it started.
        let raw = link.to_string_lossy();
        Some(match raw.strip_suffix(" (deleted)") {
            Some(path) => ProcessExe {
                path: PathBuf::from(path),
                replaced: true,
            },
            None => ProcessExe {
                path: link,
                replaced: false,
            },
        })
    }

    pub fn child_pids(pid: u32) -> Vec<u32> {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return Vec::new();
        };
        tasks
            .filter_map(Result::ok)
            .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
            .flat_map(|s| {
                s.split_whitespace()
                    .filter_map(|p| p.parse().ok())
                    .collect::<Vec<u32>>()
            })
            .collect()
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::OnceLock;

    /// The directory of this process's open files, by descriptor. Opening one duplicates the
    /// descriptor.
    pub const OPEN_FILES: &str = "/dev/fd";

    /// There is no `O_PATH` here. Opening a device can have an effect on it, so only what is a
    /// regular file is opened, and without blocking in case it is a FIFO by then.
    pub fn open_to_look_at(path: &Path) -> io::Result<File> {
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
    }

    /// The objects are not files, and nothing but shared memory has a name among them.
    pub fn shm_open_returns(_name: &str) -> bool {
        true
    }

    static ARG_MAX: OnceLock<usize> = OnceLock::new();

    thread_local! {
        /// Reused buffer for `KERN_PROCARGS2` so repeated `process_name` queries (e.g. on
        /// passthrough keys and layout snapshots) do not repeatedly allocate/unmap `ARG_MAX` bytes.
        static PROCARGS_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    fn arg_max() -> Option<usize> {
        if let Some(&n) = ARG_MAX.get() {
            return Some(n);
        }
        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        // SAFETY: `val` is valid for writes of `len` bytes, and `mib` names an integer.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                (&raw mut val).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        let n = usize::try_from(val).ok().filter(|&n| n > 0)?;
        let _ = ARG_MAX.set(n);
        Some(n)
    }

    pub fn peer_cred(stream: &UnixStream) -> io::Result<PeerCred> {
        let fd = stream.as_raw_fd();
        let mut uid: libc::uid_t = u32::MAX;
        let mut gid: libc::gid_t = u32::MAX;
        // SAFETY: `uid` and `gid` are valid for writes; the fd is open for the life of `stream`.
        if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: `pid` and `len` are valid for writes and `len` holds `pid`'s size, as
        // `getsockopt(LOCAL_PEERPID)` requires.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut len,
            )
        };
        Ok(PeerCred {
            uid,
            pid: (rc == 0 && pid > 0).then(|| pid.unsigned_abs()),
        })
    }

    /// The bytes before the first NUL as a path.
    fn path_from(buf: &[u8]) -> Option<PathBuf> {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        (end > 0).then(|| PathBuf::from(std::ffi::OsString::from_vec(buf[..end].to_vec())))
    }

    pub fn process_cwd(pid: u32) -> Option<PathBuf> {
        let pid = libc::pid_t::try_from(pid).ok()?;
        // SAFETY: `proc_vnodepathinfo` is plain data; all-zero is a valid value.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        // SAFETY: `info` is valid for writes of `size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if n != size {
            return None;
        }
        // `vip_path` is `MAXPATHLEN` bytes, which `libc` spells as a nested array.
        let path = &info.pvi_cdir.vip_path;
        // SAFETY: the nested array is `size_of_val(path)` contiguous bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), std::mem::size_of_val(path))
        };
        path_from(bytes)
    }

    /// The kernel's own name for a process is its binary's, whatever it was started as:
    /// `sleep` from a multi-call binary is `coreutils`, and a program installed as a symlink
    /// to a versioned file is that version. What it was started as is in its arguments.
    pub fn process_name(pid: u32) -> Option<String> {
        let pid = libc::pid_t::try_from(pid).ok()?;
        argv0(pid)
            .and_then(|argv0| invoked_name(&argv0))
            .or_else(|| executable_name(pid))
    }

    /// `argv[0]` of `pid`, from `KERN_PROCARGS2`.
    fn argv0(pid: i32) -> Option<String> {
        let cap = arg_max()?;
        PROCARGS_BUF.with(|cell| {
            let Ok(mut buf) = cell.try_borrow_mut() else {
                return None;
            };
            if buf.len() < cap {
                buf.resize(cap, 0);
            }
            let mut len = buf.len();
            let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
            // SAFETY: `buf` is valid for writes of `len` bytes.
            let rc = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    mib.len() as libc::c_uint,
                    buf.as_mut_ptr().cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if rc != 0 {
                return None;
            }
            parse_procargs2_argv0(buf.get(..len)?)
        })
    }

    fn executable_name(pid: i32) -> Option<String> {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
        let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        let n = usize::try_from(n).ok().filter(|&n| n > 0)?;
        let name = String::from_utf8_lossy(buf.get(..n.min(buf.len()))?);
        let name = name.trim_end_matches('\0').trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    /// What the kernel keeps about `pid`, a zombie included.
    fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
        let pid = libc::pid_t::try_from(pid).ok()?;
        // SAFETY: `proc_bsdinfo` is plain data; all-zero is a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is valid for writes of `size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        (n == size).then_some(info)
    }

    /// The microseconds since the epoch at which the process started are its `started`.
    pub fn process_stat(pid: u32) -> Option<ProcessStat> {
        /// `e_tdev` of a process without a terminal (`NODEV`).
        const NO_TERMINAL: u32 = u32::MAX;
        let info = bsd_info(pid)?;
        if info.pbi_status == libc::SZOMB {
            return None;
        }
        // SAFETY: `getsid` takes no pointers.
        let session = unsafe { libc::getsid(libc::pid_t::try_from(pid).ok()?) };
        Some(ProcessStat {
            parent: info.pbi_ppid,
            group: info.pbi_pgid,
            session: u32::try_from(session).ok()?,
            terminal: match info.e_tdev {
                NO_TERMINAL => 0,
                dev => dev as i32,
            },
            started: info
                .pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec),
        })
    }

    pub fn process_user(pid: u32) -> Option<u32> {
        Some(bsd_info(pid)?.pbi_uid)
    }

    /// Threads have no names of their own here: a child gets its parent's.
    pub fn forked_child_name() -> Option<String> {
        process_name(std::process::id())
    }

    pub fn process_exe(pid: u32) -> Option<ProcessExe> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
        let n = unsafe {
            libc::proc_pidpath(
                i32::try_from(pid).ok()?,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
            )
        };
        let n = usize::try_from(n).ok().filter(|&n| n > 0)?;
        let path = path_from(buf.get(..n.min(buf.len()))?)?;
        // There is no `(deleted)` marker here, and a file written over in place cannot be told
        // from the original, so only a missing file counts.
        let replaced = !path.exists();
        Some(ProcessExe { path, replaced })
    }

    /// A kqueue that becomes readable when the write side of `fd` changes state: writable
    /// again, or its reader gone.
    pub fn watch_writer(fd: std::os::fd::RawFd) -> Option<std::os::fd::OwnedFd> {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: `kqueue` takes no arguments.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a descriptor we just opened and own.
        let kq = unsafe { OwnedFd::from_raw_fd(raw) };
        let change = libc::kevent {
            ident: usize::try_from(fd).ok()?,
            filter: libc::EVFILT_WRITE,
            // Edge-triggered: a pipe with room in it is not an event every time we look.
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one valid change record in, no events out.
        let rc = unsafe {
            libc::kevent(
                kq.as_raw_fd(),
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        (rc == 0).then_some(kq)
    }

    /// Take the events queued on a [`watch_writer`] kqueue: `true` if one says the reader has
    /// gone.
    pub fn writer_at_eof(kq: &std::os::fd::OwnedFd) -> bool {
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut eof = false;
        loop {
            // SAFETY: `kevent` is plain data; all-zero is a valid value.
            let mut events: [libc::kevent; 4] = unsafe { std::mem::zeroed() };
            // SAFETY: no changes in, room for `events.len()` events out, and a timeout that
            // makes the call return at once.
            let n = unsafe {
                libc::kevent(
                    kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    &zero,
                )
            };
            let Ok(n) = usize::try_from(n) else {
                return eof;
            };
            if n == 0 {
                return eof;
            }
            eof |= events.iter().take(n).any(|ev| ev.flags & libc::EV_EOF != 0);
        }
    }

    pub fn child_pids(pid: u32) -> Vec<u32> {
        const MAX_CHILDREN: usize = 1024;
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return Vec::new();
        };
        let mut buf = vec![0 as libc::pid_t; MAX_CHILDREN];
        let bytes = (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: `buf` is valid for writes of `bytes` bytes.
        let n = unsafe { libc::proc_listchildpids(pid, buf.as_mut_ptr().cast(), bytes) };
        let Ok(n) = usize::try_from(n) else {
            return Vec::new();
        };
        // The return value is a count on some releases and a byte length on others; the buffer
        // started zeroed, so the positive entries within either bound are the children.
        buf.iter()
            .take(n.min(MAX_CHILDREN))
            .filter(|&&p| p > 0)
            .map(|p| p.unsigned_abs())
            .collect()
    }
}

/// `argv[0]` from a macOS `KERN_PROCARGS2` buffer: the argument count, the executable's path,
/// NUL padding, then the arguments, each NUL-terminated.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_procargs2_argv0(bytes: &[u8]) -> Option<String> {
    let (argc, rest) = bytes.split_first_chunk::<4>()?;
    if i32::from_ne_bytes(*argc) < 1 {
        return None;
    }
    let after_path = rest.get(rest.iter().position(|&b| b == 0)?..)?;
    let args = after_path.get(after_path.iter().position(|&b| b != 0)?..)?;
    let end = args.iter().position(|&b| b == 0).unwrap_or(args.len());
    String::from_utf8(args.get(..end)?.to_vec()).ok()
}

/// The name a program was started as, from its `argv[0]`: the file name without its directory
/// and without the `-` a login shell is given. `None` for what is not a name, as when a program
/// has written a title over its arguments (`tmux: server`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn invoked_name(argv0: &str) -> Option<String> {
    // A title can hold a path of its own, so it is looked for before the name is cut out.
    if argv0.contains(':') {
        return None;
    }
    let name = argv0.rsplit('/').next().unwrap_or(argv0);
    let name = name.strip_prefix('-').unwrap_or(name);
    (!name.is_empty() && !name.contains(' ')).then(|| name.to_string())
}

/// The binary a process runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessExe {
    pub path: PathBuf,
    /// The file at `path` is no longer the one the process started from (removed, or written
    /// over by a new build), so whatever sits next to it belongs to another build.
    pub replaced: bool,
}

/// Where a process is among the others: enough to tell which one an agent's hook belongs to,
/// and whether that one is still there (ADR-0037).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessStat {
    pub parent: u32,
    pub group: u32,
    /// Id of its session, which is the pid of the process that started the session.
    pub session: u32,
    /// Its controlling terminal, as the device number the OS has for it; 0 when it has none.
    pub terminal: i32,
    /// When it started, in a unit of the OS's own. With the pid it names one process for good.
    pub started: u64,
}

/// The program that hands an address or a file to the desktop's handler for it.
#[cfg(target_os = "macos")]
pub const DESKTOP_OPENER: &str = "open";
#[cfg(not(target_os = "macos"))]
pub const DESKTOP_OPENER: &str = "xdg-open";

/// Whether this process has a desktop [`DESKTOP_OPENER`] can open things on. A Linux session
/// names its display; on macOS there is nothing to tell by, and the opener says so itself.
pub fn has_desktop() -> bool {
    cfg!(target_os = "macos")
        || ["WAYLAND_DISPLAY", "DISPLAY"]
            .iter()
            .any(|v| std::env::var_os(v).is_some_and(|d| !d.is_empty()))
}

/// Uid and pid of the process on the other end of `stream`.
pub fn peer_cred(stream: &UnixStream) -> io::Result<PeerCred> {
    imp::peer_cred(stream)
}

// No process has the pid 0, which some of the calls below take to mean the caller or the kernel:
// every question about it goes unanswered, on both systems.

/// Working directory of `pid`. Never stats the result, so a stale network mount cannot stall
/// the caller.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    (pid > 0).then(|| imp::process_cwd(pid)).flatten()
}

/// Short name of the program `pid` runs, as it was started: `comm` on Linux, the last part of
/// `argv[0]` on macOS. They agree except for a script run through its `#!` line, which is named
/// after the script on Linux and after its interpreter on macOS.
pub fn process_name(pid: u32) -> Option<String> {
    (pid > 0).then(|| imp::process_name(pid)).flatten()
}

/// The [`process_name`] a child forked by the calling thread has until it execs. A process
/// with that name and no `exec` behind it yet runs nothing of its own.
pub fn forked_child_name() -> Option<String> {
    imp::forked_child_name()
}

/// Where `pid` is among the other processes. `None` when there is no such process, or only its
/// exit status is left.
pub fn process_stat(pid: u32) -> Option<ProcessStat> {
    (pid > 0).then(|| imp::process_stat(pid)).flatten()
}

/// The effective user id `pid` runs as.
pub fn process_user(pid: u32) -> Option<u32> {
    (pid > 0).then(|| imp::process_user(pid)).flatten()
}

/// The binary `pid` runs.
pub fn process_exe(pid: u32) -> Option<ProcessExe> {
    (pid > 0).then(|| imp::process_exe(pid)).flatten()
}

/// Direct children of `pid`.
pub fn child_pids(pid: u32) -> Vec<u32> {
    if pid == 0 {
        return Vec::new();
    }
    imp::child_pids(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_has_a_parent_a_session_and_a_start_until_it_ends() {
        let me = std::process::id();
        let own = process_stat(me).expect("this process");
        assert_eq!(process_stat(me), Some(own));
        assert_eq!(own.parent, std::os::unix::process::parent_id());
        assert_eq!(own.group, unsafe { libc::getpgrp() }.unsigned_abs());
        assert_eq!(own.session, unsafe { libc::getsid(0) }.unsigned_abs());
        assert_eq!(process_user(me), Some(current_uid()));

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let born = process_stat(child.id()).expect("the child");
        assert_eq!((born.parent, born.session), (me, own.session));
        assert_eq!(born.terminal, own.terminal);
        assert!(born.started >= own.started);
        assert_eq!(process_user(child.id()), Some(current_uid()));

        // Killed and not yet collected, only its exit status is left.
        child.kill().unwrap();
        let killed = std::time::Instant::now();
        while process_stat(child.id()).is_some() {
            assert!(killed.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.wait().unwrap();
        assert_eq!(process_stat(child.id()), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_the_stat_line_of_a_process_whatever_its_name_is() {
        let line = |name: &str, state: &str| {
            format!(
                "42 ({name}) {state} 7 42 40 34817 42 4194304 1 0 0 0 0 0 0 0 20 0 1 0 98765 1 2"
            )
        };
        let expected = ProcessStat {
            parent: 7,
            group: 42,
            session: 40,
            terminal: 34817,
            started: 98765,
        };
        assert_eq!(imp::parse_stat(&line("claude", "S")), Some(expected));
        assert_eq!(imp::parse_stat(&line("a) Z 1 (b", "R")), Some(expected));
        assert_eq!(imp::parse_stat(&line("claude", "Z")), None);
        assert_eq!(imp::parse_stat("42 (claude) S"), None);
    }

    #[test]
    fn this_process_is_described_and_a_socket_pair_names_it_as_its_own_peer() {
        let me = std::process::id();
        assert_eq!(
            process_cwd(me).unwrap(),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        let exe = process_exe(me).unwrap();
        assert!(!exe.replaced);
        assert_eq!(
            exe.path.canonicalize().unwrap(),
            std::env::current_exe().unwrap().canonicalize().unwrap()
        );
        assert!(!process_name(me).unwrap().is_empty());
        assert!(hostname().is_some());

        let (a, _b) = UnixStream::pair().unwrap();
        let cred = peer_cred(&a).unwrap();
        assert_eq!(cred.uid, current_uid());
        assert_eq!(cred.pid, Some(me));
    }

    #[test]
    fn a_child_is_listed_until_it_is_reaped_and_dead_pids_have_no_answers() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        assert!(child_pids(std::process::id()).contains(&child.id()));
        // `spawn` can return a moment before the kernel renames the child at `exec`: until then
        // it has the name of the thread that forked it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut name = process_name(child.id());
        while name.as_deref() != Some("sleep") && std::time::Instant::now() < deadline {
            std::thread::yield_now();
            name = process_name(child.id());
        }
        assert_eq!(
            name.as_deref(),
            Some("sleep"),
            "a child's name is its program"
        );
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!child_pids(std::process::id()).contains(&child.id()));
        assert_eq!(process_cwd(child.id()), None);
        assert_eq!(process_cwd(0), None);
        assert_eq!(process_name(0), None);
        assert_eq!(process_stat(0), None);
        assert_eq!(process_user(0), None);
        assert_eq!(process_exe(0), None);
        assert!(child_pids(0).is_empty());
    }

    #[test]
    fn a_forked_child_has_the_name_it_was_forked_with_until_it_execs() {
        // SAFETY: the child only calls `pause`, which is async-signal-safe, until it is killed.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            loop {
                // SAFETY: as above.
                unsafe { libc::pause() };
            }
        }
        let name = process_name(pid.unsigned_abs());
        // SAFETY: `pid` is our child; it is killed and reaped here and nowhere else.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        assert!(name.is_some());
        assert_eq!(name, forked_child_name());
    }

    #[test]
    fn a_program_is_named_as_it_was_started() {
        assert_eq!(invoked_name("sleep").as_deref(), Some("sleep"));
        assert_eq!(invoked_name("/opt/bin/nvim").as_deref(), Some("nvim"));
        // A login shell.
        assert_eq!(invoked_name("-zsh").as_deref(), Some("zsh"));
        // A title written over the arguments, and nothing at all.
        assert_eq!(invoked_name("tmux: server (/tmp/tmux-501/default)"), None);
        assert_eq!(invoked_name(""), None);
        assert_eq!(invoked_name("/usr/bin/"), None);
    }

    #[test]
    fn procargs2_extracts_argv0_past_exec_path_and_padding() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&2i32.to_ne_bytes());
        buf.extend_from_slice(b"/nix/store/abc-coreutils/bin/coreutils\0\0\0");
        buf.extend_from_slice(b"/run/current-system/sw/bin/sleep\0");
        buf.extend_from_slice(b"30\0");
        assert_eq!(
            parse_procargs2_argv0(&buf).as_deref(),
            Some("/run/current-system/sw/bin/sleep")
        );

        let mut empty_argc = Vec::new();
        empty_argc.extend_from_slice(&0i32.to_ne_bytes());
        empty_argc.extend_from_slice(b"/bin/sh\0sh\0");
        assert_eq!(parse_procargs2_argv0(&empty_argc), None);
        assert_eq!(parse_procargs2_argv0(&[0, 1]), None);
    }

    #[test]
    fn a_reader_that_goes_away_is_noticed_with_nothing_to_write() {
        let (r, w) = nonblocking_pipe().unwrap();
        let gone = ReaderGone::watch(w.as_raw_fd());
        // What a caller does: the descriptor itself with no events asked for, and the watch.
        let reader_gone = |timeout_ms: libc::c_int| {
            let mut pfds = [
                libc::pollfd {
                    fd: w.as_raw_fd(),
                    events: 0,
                    revents: 0,
                },
                gone.pollfd(),
            ];
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
            assert!(rc >= 0);
            (pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                || gone.is_gone(pfds[1].revents)
        };
        assert!(!reader_gone(0), "the reader is still there");
        assert!(!reader_gone(0));
        drop(r);
        assert!(reader_gone(5000), "the reader closed its end");
    }

    #[test]
    fn pipes_and_sockets_come_back_non_blocking() {
        use std::io::Read;
        let (r, _w) = nonblocking_pipe().unwrap();
        let mut r = std::fs::File::from(r);
        let err = r.read(&mut [0u8; 1]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        nonblocking_unix_socket().unwrap();
    }
}
