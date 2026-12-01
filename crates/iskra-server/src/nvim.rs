//! Open a file in a Neovim already running in a pane, over its msgpack-rpc server socket.
//!
//! Neovim (0.9+) listens on `$XDG_RUNTIME_DIR/nvim.<pid>.<n>` by default, where `<pid>` is the
//! embedded server process: a child of the TUI process that owns the terminal's foreground
//! process group. We connect and write non-blockingly (`SOCK_NONBLOCK`) with a single
//! msgpack-rpc *notification* (no reply to wait for), verifying socket type and `SO_PEERCRED`,
//! so a wedged or spoofed socket can never stall or hijack the single-threaded daemon.

use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

/// Cap on candidate Neovim sockets probed per pane.
const MAX_CANDIDATE_SOCKETS: usize = 16;

/// Cap on `location` byte length accepted from IPC before path resolution.
pub const MAX_LOCATION_BYTES: usize = 4096;

/// Runs inside Neovim. Leaves floating windows (pickers, popups) for a normal window, edits
/// the file, then places the cursor (`line`/`col` are 1-based; `0` = keep).
const OPEN_LUA: &str = r#"
local path, line, col = ...
if vim.api.nvim_win_get_config(0).relative ~= "" then
  for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    if vim.api.nvim_win_get_config(win).relative == "" then
      vim.api.nvim_set_current_win(win)
      break
    end
  end
end
vim.cmd.edit(vim.fn.fnameescape(path))
if line > 0 then
  local last = vim.api.nvim_buf_line_count(0)
  pcall(vim.api.nvim_win_set_cursor, 0, { math.min(line, last), math.max(col - 1, 0) })
  vim.cmd("normal! zz")
end
"#;

/// Candidate Neovim server sockets and the allowed peer PIDs (`pgid` and its direct children).
pub struct CandidateSockets {
    pub sockets: Vec<PathBuf>,
    pub allowed_pids: Vec<u32>,
}

/// Neovim server sockets owned by the process group leader `pgid` or its direct children.
/// Rejects symlinks, non-sockets, non-numeric suffixes, and sockets not owned by the current UID.
pub fn find_sockets(pgid: i32, runtime_dir: &Path) -> CandidateSockets {
    let Ok(pgid_u32) = u32::try_from(pgid) else {
        return CandidateSockets {
            sockets: Vec::new(),
            allowed_pids: Vec::new(),
        };
    };
    let euid = unsafe { libc::geteuid() };
    let Ok(dir_meta) = std::fs::symlink_metadata(runtime_dir) else {
        return CandidateSockets {
            sockets: Vec::new(),
            allowed_pids: Vec::new(),
        };
    };
    if !dir_meta.is_dir() || dir_meta.uid() != euid {
        return CandidateSockets {
            sockets: Vec::new(),
            allowed_pids: Vec::new(),
        };
    }

    let pids: Vec<u32> = std::iter::once(pgid_u32)
        .chain(child_pids(pgid_u32))
        .collect();
    let Ok(entries) = std::fs::read_dir(runtime_dir) else {
        return CandidateSockets {
            sockets: Vec::new(),
            allowed_pids: pids,
        };
    };
    let mut sockets: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let valid_name = name
                .strip_prefix("nvim.")
                .and_then(|rest| rest.split_once('.'))
                .and_then(|(pid, seq)| {
                    if seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }
                    pid.parse::<u32>().ok()
                })
                .is_some_and(|pid| pids.contains(&pid));
            if !valid_name {
                return false;
            }
            std::fs::symlink_metadata(e.path())
                .is_ok_and(|m| m.file_type().is_socket() && m.uid() == euid)
        })
        .map(|e| e.path())
        .collect();
    sockets.sort();
    sockets.truncate(MAX_CANDIDATE_SOCKETS);
    CandidateSockets {
        sockets,
        allowed_pids: pids,
    }
}

fn child_pids(pid: u32) -> Vec<u32> {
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

/// Connect to a Unix domain socket without ever blocking the caller.
fn connect_nonblocking(socket: &Path) -> io::Result<UnixStream> {
    let path_bytes = socket.as_os_str().as_bytes();
    if path_bytes.is_empty() || path_bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid socket path",
        ));
    }
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if path_bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    unsafe {
        std::ptr::copy_nonoverlapping(
            path_bytes.as_ptr().cast::<libc::c_char>(),
            addr.sun_path.as_mut_ptr(),
            path_bytes.len(),
        );
    }

    let raw_fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let addr_len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_bytes.len() + 1)
        as libc::socklen_t;
    let rc = unsafe {
        libc::connect(
            owned.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            addr_len,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixStream::from(owned))
}

fn verify_peer_cred(stream: &UnixStream, allowed_pids: &[u32]) -> io::Result<()> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let euid = unsafe { libc::geteuid() };
    if cred.uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "neovim socket peer uid mismatch",
        ));
    }
    let peer_pid = u32::try_from(cred.pid).ok();
    if allowed_pids.is_empty() || !peer_pid.is_some_and(|p| allowed_pids.contains(&p)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "neovim socket peer pid mismatch",
        ));
    }
    Ok(())
}

/// Ask the Neovim behind `socket` to open `path` at `line`/`col` (1-based, `0` = unset).
/// Fully non-blocking: if connect or write would block, returns immediately with an error so the
/// single-threaded server loop is never stalled.
pub fn open_file(
    socket: &Path,
    allowed_pids: &[u32],
    path: &str,
    line: u32,
    col: u32,
) -> io::Result<()> {
    let mut stream = connect_nonblocking(socket)?;
    verify_peer_cred(&stream, allowed_pids)?;
    let msg = open_notification(path, line, col);
    let written = stream.write(&msg)?;
    if written != msg.len() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "short non-blocking write to neovim socket",
        ));
    }
    Ok(())
}

/// msgpack-rpc notification `[2, "nvim_exec_lua", [OPEN_LUA, [path, line, col]]]`.
fn open_notification(path: &str, line: u32, col: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(OPEN_LUA.len() + path.len() + 32);
    out.push(0x93);
    put_uint(&mut out, 2);
    put_str(&mut out, "nvim_exec_lua");
    out.push(0x92);
    put_str(&mut out, OPEN_LUA);
    out.push(0x93);
    put_str(&mut out, path);
    put_uint(&mut out, line);
    put_uint(&mut out, col);
    out
}

fn put_uint(out: &mut Vec<u8>, v: u32) {
    if v < 0x80 {
        out.push(v as u8);
    } else {
        out.push(0xce);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let len = s.len();
    if len < 32 {
        out.push(0xa0 | len as u8);
    } else if len < 0x100 {
        out.extend_from_slice(&[0xd9, len as u8]);
    } else if len < 0x1_0000 {
        out.push(0xda);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xdb);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(s.as_bytes());
}

/// Candidate pane snapshot captured on the event loop for off-thread Neovim probing.
pub struct CandidatePane {
    pub pane: iskra_proto::PaneId,
    pub fg_pgid: i32,
    pub child_pid: i32,
}

/// Off-thread request for opening a hinted location in a same-tab Neovim instance.
pub struct OpenInEditorRequest {
    pub location: String,
    pub runtime_dir: PathBuf,
    pub home: Option<PathBuf>,
    pub source_osc7_cwd: Option<String>,
    pub source_fg_pgid: Option<i32>,
    pub source_child_pid: i32,
    pub candidates: Vec<CandidatePane>,
    pub debug_osc: bool,
}

/// Resolve `req.location` and dispatch to the first Neovim in `req.candidates`.
/// Runs on a worker thread so `/proc`, `std::fs::metadata` (potentially NFS/FUSE),
/// `$XDG_RUNTIME_DIR` scans, and socket probes never touch the server's `calloop` thread.
pub fn run_open_in_editor(req: &OpenInEditorRequest) -> Option<iskra_proto::PaneId> {
    let (path, line, col) = split_location(&req.location);
    if path.is_empty() {
        return None;
    }
    let abs = if let Some(rest) = path.strip_prefix("~/") {
        let rest = rest.trim_start_matches('/');
        if rest.is_empty() {
            return None;
        }
        req.home.as_deref().map(|h| h.join(rest))?
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        let cwd = resolve_source_cwd(
            req.source_osc7_cwd.as_deref(),
            req.source_fg_pgid,
            req.source_child_pid,
        )?;
        cwd.join(path)
    };
    // Never send special files (FIFOs, devices like `/dev/zero`, sockets) to `:edit`.
    if let Ok(meta) = std::fs::metadata(&abs)
        && !meta.is_file()
        && !meta.is_dir()
    {
        return None;
    }
    let abs_str = abs.to_string_lossy();
    for cand in &req.candidates {
        if !foreground_comm(cand.fg_pgid, cand.child_pid).is_some_and(|c| c.contains("nvim")) {
            continue;
        }
        let found = find_sockets(cand.fg_pgid, &req.runtime_dir);
        for socket in found.sockets {
            match open_file(&socket, &found.allowed_pids, &abs_str, line, col) {
                Ok(()) => return Some(cand.pane),
                Err(e) => {
                    if req.debug_osc {
                        eprintln!("[iskra:nvim] {}: {e}", socket.display());
                    }
                }
            }
        }
    }
    None
}

fn resolve_source_cwd(
    osc7_cwd: Option<&str>,
    fg_pgid: Option<i32>,
    child_pid: i32,
) -> Option<PathBuf> {
    if let Some(cwd) = osc7_cwd {
        let p = PathBuf::from(cwd);
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Some(pgid) = fg_pgid
        && pgid > 0
        && let Ok(p) = std::fs::read_link(format!("/proc/{pgid}/cwd"))
        && p.is_dir()
    {
        return Some(p);
    }
    if child_pid > 0
        && let Ok(p) = std::fs::read_link(format!("/proc/{child_pid}/cwd"))
        && p.is_dir()
    {
        return Some(p);
    }
    None
}

fn foreground_comm(fg_pgid: i32, child_pid: i32) -> Option<String> {
    if fg_pgid > 0
        && let Ok(comm) = std::fs::read_to_string(format!("/proc/{fg_pgid}/comm"))
    {
        let trimmed = comm.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if child_pid > 0
        && let Ok(comm) = std::fs::read_to_string(format!("/proc/{child_pid}/comm"))
    {
        let trimmed = comm.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Split a hint like `src/main.rs:42:7` into `("src/main.rs", 42, 7)`; missing parts are `0`.
pub fn split_location(hint: &str) -> (&str, u32, u32) {
    let mut path = hint;
    let mut nums: Vec<u32> = Vec::new();
    while nums.len() < 2 {
        match path.rsplit_once(':') {
            Some((head, tail)) if !head.is_empty() => match tail.parse::<u32>() {
                Ok(n) => {
                    nums.push(n);
                    path = head;
                }
                Err(_) => break,
            },
            _ => break,
        }
    }
    match nums.as_slice() {
        [line] => (path, *line, 0),
        [col, line] => (path, *line, *col),
        _ => (path, 0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_line_and_column_suffixes() {
        assert_eq!(split_location("src/main.rs:42:7"), ("src/main.rs", 42, 7));
        assert_eq!(split_location("src/main.rs:42"), ("src/main.rs", 42, 0));
        assert_eq!(
            split_location("/nix/store/abc-x/lib"),
            ("/nix/store/abc-x/lib", 0, 0)
        );
        assert_eq!(split_location("a:b/c.rs:3"), ("a:b/c.rs", 3, 0));
        assert_eq!(split_location(":12"), (":12", 0, 0));
    }

    #[test]
    fn encodes_msgpack_notification() {
        let msg = open_notification("x.rs", 300, 2);
        assert_eq!(&msg[..2], &[0x93, 0x02]);
        assert_eq!(msg[2], 0xa0 | 13);
        assert_eq!(&msg[3..16], b"nvim_exec_lua");
        // Tail: [ "x.rs", 300 (u32), 2 ]
        let tail = [0x93, 0xa4, b'x', b'.', b'r', b's', 0xce, 0, 0, 1, 44, 0x02];
        assert_eq!(&msg[msg.len() - tail.len()..], &tail);
    }

    #[test]
    fn finds_sockets_of_group_leader_and_rejects_regular_files_and_symlinks() {
        use std::os::unix::net::UnixListener;

        let dir = std::env::temp_dir().join(format!(
            "iskra-nvim-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        let real_sock = dir.join(format!("nvim.{me}.0"));
        let _listener = UnixListener::bind(&real_sock).unwrap();
        // Regular file, symlink to real socket, non-numeric suffix, wrong PID: all rejected.
        std::fs::write(dir.join(format!("nvim.{me}.1")), b"").unwrap();
        std::os::unix::fs::symlink(&real_sock, dir.join(format!("nvim.{me}.2"))).unwrap();
        let non_numeric = dir.join(format!("nvim.{me}.sock"));
        let _listener2 = UnixListener::bind(&non_numeric).unwrap();
        let other_pid = dir.join("nvim.1.0");
        let _listener3 = UnixListener::bind(&other_pid).unwrap();

        let found = find_sockets(me as i32, &dir);
        assert_eq!(found.sockets, vec![real_sock.clone()]);
        assert!(found.allowed_pids.contains(&me));

        // Non-blocking open_file verifies SO_PEERCRED and writes the notification.
        open_file(&real_sock, &found.allowed_pids, "/tmp/demo.rs", 10, 2).unwrap();
        // Wrong PID allowlist is rejected by SO_PEERCRED.
        let err = open_file(&real_sock, &[u32::MAX], "/tmp/demo.rs", 10, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
