//! Talk to a Neovim already running in an iskra pane over its msgpack-rpc server socket.
//!
//! Neovim (0.9+) listens on `$XDG_RUNTIME_DIR/nvim.<pid>.<n>` by default, where `<pid>` is the
//! embedded server process: a child of the TUI process that owns the terminal's foreground
//! process group. Connections and writes are non-blocking (`SOCK_NONBLOCK`) and verify the socket
//! type and `SO_PEERCRED`, so a spoofed socket cannot hijack the caller. Follow mode sends a
//! msgpack-rpc *notification*; opening a file sends a request and waits a bounded time for it.

// A panic in the daemon ends every session at once, so code it links never unwraps or panics
// (ADR-0017). Tests may; `clippy.toml` allows it there.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::print_stderr
)]

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Cap on candidate Neovim sockets probed per pane.
const MAX_CANDIDATE_SOCKETS: usize = 16;

/// Cap on `location` byte length accepted before path resolution.
pub const MAX_LOCATION_BYTES: usize = 4096;

/// How long [`open_file`] waits for Neovim to have opened the file. One that shows a prompt does
/// not answer until the user does.
const OPEN_REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// Runs inside Neovim for explicit file open (hint `OPEN`). Leaves floating windows
/// (pickers, popups) for a normal window, edits the file, then places the cursor
/// (`line`/`col` are 1-based; `0` = keep).
const OPEN_LUA: &str = r#"
local path, line, col = ...
local function takes_a_file(win)
  if vim.api.nvim_win_get_config(win).relative ~= "" then
    return false
  end
  return vim.fn.exists("+winfixbuf") == 0 or not vim.wo[win].winfixbuf
end
local function shows_a_file(win)
  local bt = vim.bo[vim.api.nvim_win_get_buf(win)].buftype
  return takes_a_file(win) and (bt == "" or bt == "acwrite")
end
local wins = vim.api.nvim_tabpage_list_wins(0)
table.insert(wins, 1, vim.api.nvim_get_current_win())
local win = vim.iter(wins):find(shows_a_file) or vim.iter(wins):find(takes_a_file)
if not win then
  error("no window takes a file", 0)
end
vim.api.nvim_set_current_win(win)
local ok, err = pcall(vim.cmd.edit, vim.fn.fnameescape(path))
-- An autocommand that failed is an error too, with the file open.
local real = function(p) return (vim.uv or vim.loop).fs_realpath(p) or p end
if not ok and real(vim.api.nvim_buf_get_name(0)) ~= real(path) then
  error(err, 0)
end
if line > 0 then
  local last = vim.api.nvim_buf_line_count(0)
  pcall(vim.api.nvim_win_set_cursor, 0, { math.min(line, last), math.max(col - 1, 0) })
  vim.cmd("normal! zz")
end
"#;

/// Runs inside Neovim for follow mode (`iskra editor reveal`).
///
/// 1. If the target file is already loaded and unmodified, runs `:checktime` so the buffer stays
///    fresh on disk even when follow mode is off.
/// 2. If `vim.g.iskra_follow` is enabled (or `force` is true) and the user is in Normal mode,
///    updates a normal (non-floating, non-special) window to show the file, jumps to `start_line`,
///    centers it, and optionally flashes `start_line..=end_line` for `vim.g.iskra_follow_flash_ms`
///    (default 1500 ms). Uses `nvim_win_call` so sidebars/popups are not disturbed.
const REVEAL_LUA: &str = r#"
local path, start_line, end_line, flash, force = ...
local abs = (vim.fs and vim.fs.normalize) and vim.fs.normalize(path) or vim.fn.fnamemodify(path, ":p")
local norm = function(p)
  if p == "" then return "" end
  local full = vim.fn.fnamemodify(p, ":p")
  return (vim.fs and vim.fs.normalize) and vim.fs.normalize(full) or full
end

local bufnr = -1
for _, b in ipairs(vim.api.nvim_list_bufs()) do
  if vim.api.nvim_buf_is_loaded(b) then
    local name = vim.api.nvim_buf_get_name(b)
    if name == abs or norm(name) == abs then
      bufnr = b
      break
    end
  end
end

if bufnr ~= -1 and not vim.bo[bufnr].modified then
  pcall(vim.cmd, "silent! checktime " .. bufnr)
end

local follow = vim.g.iskra_follow
local enabled = follow == true
  or (type(follow) == "number" and follow ~= 0)
  or (type(follow) == "string" and follow ~= "" and follow ~= "0" and follow ~= "false" and follow ~= "off")
if not force and not enabled then
  return
end

if type(_G._iskra_follow_reveal) == "function" then
  pcall(_G._iskra_follow_reveal, abs, start_line, end_line, flash)
  return
end

local mode = vim.api.nvim_get_mode().mode
if mode ~= "n" then
  return
end

local function is_normal_win(win)
  if vim.api.nvim_win_get_config(win).relative ~= "" then
    return false
  end
  local b = vim.api.nvim_win_get_buf(win)
  local bt = vim.bo[b].buftype
  return bt == "" or bt == "acwrite"
end

local target_win = nil
if bufnr ~= -1 then
  for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    if vim.api.nvim_win_get_config(win).relative == "" and vim.api.nvim_win_get_buf(win) == bufnr then
      target_win = win
      break
    end
  end
end

if not target_win then
  local cur = vim.api.nvim_get_current_win()
  if is_normal_win(cur) then
    target_win = cur
  else
    for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if is_normal_win(win) then
        target_win = win
        break
      end
    end
  end
end

if not target_win then
  return
end

local cur_buf = vim.api.nvim_win_get_buf(target_win)
if cur_buf ~= bufnr and vim.bo[cur_buf].modified and not vim.o.hidden then
  return
end

vim.api.nvim_win_call(target_win, function()
  if vim.api.nvim_win_get_buf(target_win) ~= bufnr then
    if not pcall(vim.cmd, { cmd = "edit", args = { vim.fn.fnameescape(abs) }, mods = { silent = true } }) then
      return
    end
    if norm(vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(target_win))) ~= abs then
      return
    end
  end
  local target_buf = vim.api.nvim_win_get_buf(target_win)
  local last = math.max(vim.api.nvim_buf_line_count(target_buf), 1)
  if start_line > 0 then
    local s = math.min(start_line, last)
    local e = end_line >= start_line and math.min(end_line, last) or s
    pcall(vim.api.nvim_win_set_cursor, target_win, { s, 0 })
    pcall(vim.cmd, "normal! zz")
    if flash then
      local ns = vim.api.nvim_create_namespace("iskra_follow")
      vim.api.nvim_buf_clear_namespace(target_buf, ns, 0, -1)
      local hl = "IncSearch"
      local ok, def = pcall(vim.api.nvim_get_hl, 0, { name = "IskraFollowFlash" })
      if ok and type(def) == "table" and next(def) ~= nil then
        hl = "IskraFollowFlash"
      end
      for row = s - 1, e - 1 do
        pcall(vim.api.nvim_buf_set_extmark, target_buf, ns, row, 0, {
          line_hl_group = hl,
          priority = 200,
        })
      end
      local gen = (vim.b[target_buf].iskra_follow_gen or 0) + 1
      vim.b[target_buf].iskra_follow_gen = gen
      local ms = tonumber(vim.g.iskra_follow_flash_ms) or 1500
      if ms > 0 then
        vim.defer_fn(function()
          if vim.api.nvim_buf_is_valid(target_buf) and vim.b[target_buf].iskra_follow_gen == gen then
            vim.api.nvim_buf_clear_namespace(target_buf, ns, 0, -1)
          end
        end, ms)
      end
    end
  end
end)
pcall(vim.cmd, "redraw")
"#;

/// A scalar argument encoded into an `nvim_exec_lua` msgpack-rpc notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgpackArg<'a> {
    Str(&'a str),
    Uint(u32),
    Bool(bool),
}

/// Candidate Neovim server sockets and the allowed peer PIDs (`pgid` and its direct children).
pub struct CandidateSockets {
    pub sockets: Vec<PathBuf>,
    pub allowed_pids: Vec<u32>,
}

/// Neovim server sockets owned by the process group leader `pgid` or its direct children.
/// Rejects symlinks, non-sockets, non-numeric suffixes, and sockets not owned by the current UID.
pub fn find_sockets(pgid: i32, runtime_dir: &Path) -> CandidateSockets {
    if pgid <= 0 {
        return CandidateSockets {
            sockets: Vec::new(),
            allowed_pids: Vec::new(),
        };
    }
    let pgid_u32 = pgid as u32;
    let euid = unsafe { libc::geteuid() };
    let Ok(dir_meta) = std::fs::symlink_metadata(runtime_dir) else {
        return CandidateSockets {
            sockets: Vec::new(),
            allowed_pids: Vec::new(),
        };
    };
    if !dir_meta.is_dir() || dir_meta.uid() != euid || (dir_meta.mode() & 0o022) != 0 {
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
            // `<$NVIM_APPNAME, or nvim>.<pid>.<n>`
            let valid_name = name
                .rsplit_once('.')
                .filter(|(_, seq)| !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|(rest, _)| rest.rsplit_once('.'))
                .and_then(|(_, pid)| pid.parse::<u32>().ok())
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
    loop {
        let rc = unsafe {
            libc::connect(
                owned.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                addr_len,
            )
        };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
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
    let peer_pid = if cred.pid > 0 {
        Some(cred.pid as u32)
    } else {
        None
    };
    if allowed_pids.is_empty() || !peer_pid.is_some_and(|p| allowed_pids.contains(&p)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "neovim socket peer pid mismatch",
        ));
    }
    Ok(())
}

fn validate_editor_path_arg(path: &str) -> io::Result<()> {
    if path.is_empty()
        || path.len() > MAX_LOCATION_BYTES
        || path.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid editor path",
        ));
    }
    Ok(())
}

/// Send one non-blocking msgpack-rpc `nvim_exec_lua` notification to `socket`.
/// If connect or write would block, returns immediately with an error so callers never stall.
pub fn exec_lua(
    socket: &Path,
    allowed_pids: &[u32],
    lua: &str,
    args: &[MsgpackArg<'_>],
) -> io::Result<()> {
    let msg = try_exec_lua_notification(lua, args).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "msgpack payload exceeds u32 length limit",
        )
    })?;
    send(socket, allowed_pids, &msg).map(drop)
}

/// Write `msg` to the Neovim behind `socket` without blocking, and return the connection.
fn send(socket: &Path, allowed_pids: &[u32], msg: &[u8]) -> io::Result<UnixStream> {
    let mut stream = connect_nonblocking(socket)?;
    verify_peer_cred(&stream, allowed_pids)?;
    let written = loop {
        match stream.write(msg) {
            Ok(n) => break n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    };
    if written != msg.len() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "short non-blocking write to neovim socket",
        ));
    }
    Ok(stream)
}

/// Ask the Neovim behind `socket` to open `path` at `line`/`col` (1-based, `0` = unset).
///
/// This is a request, and waits up to [`OPEN_REPLY_TIMEOUT`] for the answer: Neovim drops what it
/// has not run yet when a connection closes, so of several files opened in a row, or while it
/// starts, only the first would show. An error when Neovim says it did not open the file, or does
/// not answer: at a prompt of its own it never runs the request. Never call it on the daemon's
/// event loop.
pub fn open_file(
    socket: &Path,
    allowed_pids: &[u32],
    path: &str,
    line: u32,
    col: u32,
) -> io::Result<()> {
    validate_editor_path_arg(path)?;
    let msg = exec_lua_request(
        OPEN_LUA,
        &[
            MsgpackArg::Str(path),
            MsgpackArg::Uint(line),
            MsgpackArg::Uint(col),
        ],
    )
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "msgpack payload exceeds u32 length limit",
        )
    })?;
    let mut stream = send(socket, allowed_pids, &msg)?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(OPEN_REPLY_TIMEOUT))?;
    // `[1, id, error, result]`, with nil for no error.
    let mut answer = [0; 4];
    stream.read_exact(&mut answer)?;
    match answer {
        [0x94, 1, 1, 0xc0] => Ok(()),
        _ => Err(io::Error::other("neovim did not open the file")),
    }
}

/// Ask the Neovim behind `socket` to checktime `path` and, if follow mode is active (or `force`),
/// reveal `start_line..=end_line` (1-based, `0` = unset) with an optional transient flash.
pub fn reveal_file(
    socket: &Path,
    allowed_pids: &[u32],
    path: &str,
    start_line: u32,
    end_line: u32,
    flash: bool,
    force: bool,
) -> io::Result<()> {
    validate_editor_path_arg(path)?;
    exec_lua(
        socket,
        allowed_pids,
        REVEAL_LUA,
        &[
            MsgpackArg::Str(path),
            MsgpackArg::Uint(start_line),
            MsgpackArg::Uint(end_line),
            MsgpackArg::Bool(flash),
            MsgpackArg::Bool(force),
        ],
    )
}

/// msgpack-rpc notification `[2, "nvim_exec_lua", [lua, [args...]]]`, or `None` if any string
/// or the argument slice exceeds msgpack's `u32` length limit.
pub fn try_exec_lua_notification(lua: &str, args: &[MsgpackArg<'_>]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(lua.len().saturating_add(64));
    out.extend_from_slice(&[0x93, 2]);
    put_exec_lua(&mut out, lua, args)?;
    Some(out)
}

/// msgpack-rpc request `[0, 1, "nvim_exec_lua", [lua, [args...]]]`, or `None` as for
/// [`try_exec_lua_notification`].
fn exec_lua_request(lua: &str, args: &[MsgpackArg<'_>]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(lua.len().saturating_add(64));
    out.extend_from_slice(&[0x94, 0, 1]);
    put_exec_lua(&mut out, lua, args)?;
    Some(out)
}

/// The method and params that end a request or a notification.
fn put_exec_lua(out: &mut Vec<u8>, lua: &str, args: &[MsgpackArg<'_>]) -> Option<()> {
    put_str(out, "nvim_exec_lua")?;
    out.push(0x92);
    put_str(out, lua)?;
    put_array_len(out, args.len())?;
    for arg in args {
        match *arg {
            MsgpackArg::Str(s) => put_str(out, s)?,
            MsgpackArg::Uint(v) => put_uint(out, v),
            MsgpackArg::Bool(b) => out.push(if b { 0xc3 } else { 0xc2 }),
        }
    }
    Some(())
}

/// msgpack-rpc notification `[2, "nvim_exec_lua", [lua, [args...]]]`.
/// Returns an empty `Vec` if any string or the argument slice exceeds msgpack's `u32` length limit.
pub fn exec_lua_notification(lua: &str, args: &[MsgpackArg<'_>]) -> Vec<u8> {
    try_exec_lua_notification(lua, args).unwrap_or_default()
}

fn put_array_len(out: &mut Vec<u8>, len: usize) -> Option<()> {
    if len < 16 {
        out.push(0x90 | len as u8);
    } else if len < 0x1_0000 {
        out.push(0xdc);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        let len = u32::try_from(len).ok()?;
        out.push(0xdd);
        out.extend_from_slice(&len.to_be_bytes());
    }
    Some(())
}

fn put_uint(out: &mut Vec<u8>, v: u32) {
    if v < 0x80 {
        out.push(v as u8);
    } else {
        out.push(0xce);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) -> Option<()> {
    let len = s.len();
    if len < 32 {
        out.push(0xa0 | len as u8);
    } else if len < 0x100 {
        out.extend_from_slice(&[0xd9, len as u8]);
    } else if len < 0x1_0000 {
        out.push(0xda);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        let len = u32::try_from(len).ok()?;
        out.push(0xdb);
        out.extend_from_slice(&len.to_be_bytes());
    }
    out.extend_from_slice(s.as_bytes());
    Some(())
}

/// Resolve a file path (`~/...`, absolute, or relative to `cwd`) and reject special files
/// (FIFOs, devices like `/dev/zero`, sockets) so Neovim never hangs on `:edit`.
pub fn resolve_editor_path(path: &str, home: Option<&Path>, cwd: Option<&Path>) -> Option<PathBuf> {
    if path.is_empty()
        || path.len() > MAX_LOCATION_BYTES
        || path.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return None;
    }
    let abs = if let Some(rest) = path.strip_prefix("~/") {
        let rest = rest.trim_start_matches('/');
        if rest.is_empty() {
            return None;
        }
        home.map(|h| h.join(rest))?
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd?.join(path)
    };
    if let Ok(meta) = std::fs::metadata(&abs)
        && !meta.is_file()
        && !meta.is_dir()
    {
        return None;
    }
    Some(abs)
}

/// Resolve the source pane's working directory from OSC 7 cwd or `/proc/<pid>/cwd`.
pub fn resolve_source_cwd(
    osc7_cwd: Option<&str>,
    fg_pgid: Option<i32>,
    child_pid: i32,
) -> Option<PathBuf> {
    if let Some(cwd) = osc7_cwd {
        let p = PathBuf::from(cwd);
        if p.is_absolute() && p.is_dir() {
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

/// Read the foreground process name from `/proc/<pgid>/comm` (falling back to `child_pid`).
pub fn foreground_comm(fg_pgid: i32, child_pid: i32) -> Option<String> {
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

/// Whether the pane's foreground process looks like Neovim.
pub fn is_nvim_process(fg_pgid: i32, child_pid: i32) -> bool {
    foreground_comm(fg_pgid, child_pid).is_some_and(|c| c.contains("nvim"))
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
    fn encodes_open_and_reveal_msgpack_notifications() {
        let msg = exec_lua_notification(
            OPEN_LUA,
            &[
                MsgpackArg::Str("x.rs"),
                MsgpackArg::Uint(300),
                MsgpackArg::Uint(2),
            ],
        );
        assert_eq!(&msg[..2], &[0x93, 0x02]);
        assert_eq!(msg[2], 0xa0 | 13);
        assert_eq!(&msg[3..16], b"nvim_exec_lua");
        // Tail: [ "x.rs", 300 (u32), 2 ]
        let tail = [0x93, 0xa4, b'x', b'.', b'r', b's', 0xce, 0, 0, 1, 44, 0x02];
        assert_eq!(&msg[msg.len() - tail.len()..], &tail);

        let rev = exec_lua_notification(
            REVEAL_LUA,
            &[
                MsgpackArg::Str("a.rs"),
                MsgpackArg::Uint(10),
                MsgpackArg::Uint(15),
                MsgpackArg::Bool(true),
                MsgpackArg::Bool(false),
            ],
        );
        // Tail: [ "a.rs", 10, 15, true, false ]
        let rev_tail = [0x95, 0xa4, b'a', b'.', b'r', b's', 10, 15, 0xc3, 0xc2];
        assert_eq!(&rev[rev.len() - rev_tail.len()..], &rev_tail);
    }

    #[test]
    fn resolves_paths_and_rejects_control_chars_and_devices() {
        let home = Path::new("/home/alice");
        let cwd = Path::new("/work/repo");
        assert_eq!(
            resolve_editor_path("~/src/lib.rs", Some(home), Some(cwd)),
            Some(PathBuf::from("/home/alice/src/lib.rs"))
        );
        assert_eq!(
            resolve_editor_path("src/lib.rs", Some(home), Some(cwd)),
            Some(PathBuf::from("/work/repo/src/lib.rs"))
        );
        assert_eq!(
            resolve_editor_path("/tmp/demo.rs", Some(home), None),
            Some(PathBuf::from("/tmp/demo.rs"))
        );
        assert_eq!(
            resolve_editor_path("bad\npath", Some(home), Some(cwd)),
            None
        );
        assert_eq!(resolve_editor_path("", Some(home), Some(cwd)), None);
        assert_eq!(
            resolve_editor_path("/dev/null", Some(home), Some(cwd)),
            None
        );
    }

    #[test]
    fn finds_sockets_of_group_leader_and_rejects_regular_files_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;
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
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let me = std::process::id();
        let real_sock = dir.join(format!("nvim.{me}.0"));
        let listener = UnixListener::bind(&real_sock).unwrap();
        // Regular file, symlink to real socket, non-numeric suffix, wrong PID: all rejected.
        std::fs::write(dir.join(format!("nvim.{me}.1")), b"").unwrap();
        std::os::unix::fs::symlink(&real_sock, dir.join(format!("nvim.{me}.2"))).unwrap();
        let non_numeric = dir.join(format!("nvim.{me}.sock"));
        let _listener2 = UnixListener::bind(&non_numeric).unwrap();
        // With `NVIM_APPNAME=lazy.vim`.
        let named = dir.join(format!("lazy.vim.{me}.0"));
        let _named = UnixListener::bind(&named).unwrap();
        let other_pid = dir.join("nvim.1.0");
        let _listener3 = UnixListener::bind(&other_pid).unwrap();

        let found = find_sockets(me as i32, &dir);
        assert_eq!(found.sockets, vec![named, real_sock.clone()]);
        assert!(found.allowed_pids.contains(&me));

        // `open_file` keeps the connection until its request is answered.
        let neovim = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut head = [0; 3];
            conn.read_exact(&mut head).unwrap();
            assert_eq!(head, [0x94, 0, 1], "a request");
            conn.set_nonblocking(true).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            let mut rest = Vec::new();
            let open = conn.read_to_end(&mut rest).unwrap_err();
            assert_eq!(open.kind(), io::ErrorKind::WouldBlock, "still connected");
            conn.write_all(&[0x94, 1, 1, 0xc0, 0xc0]).unwrap();
            let (mut conn, _) = listener.accept().unwrap();
            conn.write_all(&[0x94, 1, 1, 0x92, 0, 0xa1, b'E', 0xc0])
                .unwrap();
            listener
        });
        open_file(&real_sock, &found.allowed_pids, "/tmp/demo.rs", 10, 2).unwrap();
        open_file(&real_sock, &found.allowed_pids, "/tmp/demo.rs", 10, 2)
            .expect_err("Neovim answered with an error");
        let _listener = neovim.join().unwrap();

        // `reveal_file` sends a notification. Both verify SO_PEERCRED.
        reveal_file(
            &real_sock,
            &found.allowed_pids,
            "/tmp/demo.rs",
            10,
            14,
            true,
            false,
        )
        .unwrap();
        // Wrong PID allowlist is rejected by SO_PEERCRED.
        let err = open_file(&real_sock, &[u32::MAX], "/tmp/demo.rs", 10, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ends the Neovim of a test with it.
    struct Ended(std::process::Child);

    impl Drop for Ended {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_file_opens_in_a_window_that_takes_one_and_a_failed_open_is_an_error() {
        let dir = std::env::temp_dir().join(format!("iskra-nvim-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        for file in ["one.txt", "two.txt", "three.txt"] {
            std::fs::write(dir.join(file), "a\nb\nc\n").unwrap();
        }
        let at = |file: &str| dir.join(file).to_string_lossy().into_owned();
        let sock = dir.join("nvim.sock");
        let neovim = Ended(
            std::process::Command::new("nvim")
                .args(["--clean", "--headless", "--listen"])
                .arg(&sock)
                // A sidebar that keeps its buffer has the cursor.
                .args(["-c", "vnew | setlocal buftype=nofile winfixbuf"])
                .args(["-c", "autocmd BufReadPost two.txt throw 'a broken plugin'"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("run nvim"),
        );
        let pids = [neovim.0.id()];
        let ask = |expr: &str| {
            let out = std::process::Command::new("nvim")
                .args(["--clean", "--server"])
                .arg(&sock)
                .args(["--remote-expr", expr])
                .output()
                .unwrap();
            // Newer versions print the answer on stdout, older ones on stderr.
            let said = [out.stdout, out.stderr].concat();
            String::from_utf8(said).unwrap().trim().to_string()
        };
        let started = std::time::Instant::now();
        while ask("winnr('$')") != "2" {
            assert!(started.elapsed() < Duration::from_secs(20), "no Neovim");
            std::thread::sleep(Duration::from_millis(20));
        }

        open_file(&sock, &pids, &at("one.txt"), 2, 1).unwrap();
        assert_eq!(ask("expand('%:t') . line('.') . winnr('$')"), "one.txt22");
        // It is open, whatever a plugin did about it.
        open_file(&sock, &pids, &at("two.txt"), 3, 1).unwrap();
        assert_eq!(ask("expand('%:t') . line('.')"), "two.txt3");
        // Unsaved changes with 'nohidden': Neovim refuses to leave the file.
        assert_eq!(ask("execute('set nohidden') . setline(1, 'changed')"), "0");
        open_file(&sock, &pids, &at("three.txt"), 1, 1).expect_err("two.txt has changes");
        assert_eq!(ask("expand('%:t')"), "two.txt");

        drop(neovim);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
