//! Open a file in a Neovim already running in a pane, over its msgpack-rpc server socket.
//!
//! Neovim (0.9+) listens on `$XDG_RUNTIME_DIR/nvim.<pid>.<n>` by default, where `<pid>` is the
//! embedded server process: a child of the TUI process that owns the terminal's foreground
//! process group. We send a single msgpack-rpc *notification* (no reply to wait for), so a
//! busy editor never stalls the server; errors surface inside Neovim itself.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// Neovim server sockets owned by the process group leader `pgid` or its direct children.
pub fn find_sockets(pgid: i32, runtime_dir: &Path) -> Vec<PathBuf> {
    let pids: Vec<u32> = std::iter::once(pgid as u32)
        .chain(child_pids(pgid as u32))
        .collect();
    let Ok(entries) = std::fs::read_dir(runtime_dir) else {
        return Vec::new();
    };
    let mut sockets: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.strip_prefix("nvim.")
                .and_then(|rest| rest.split_once('.'))
                .and_then(|(pid, _)| pid.parse::<u32>().ok())
                .is_some_and(|pid| pids.contains(&pid))
        })
        .map(|e| e.path())
        .collect();
    sockets.sort();
    sockets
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

/// Ask the Neovim behind `socket` to open `path` at `line`/`col` (1-based, `0` = unset).
pub fn open_file(socket: &Path, path: &str, line: u32, col: u32) -> std::io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(Duration::from_millis(200)))?;
    stream.write_all(&open_notification(path, line, col))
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
    fn finds_sockets_of_group_leader() {
        let dir = std::env::temp_dir().join(format!("iskra-nvim-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        std::fs::write(dir.join(format!("nvim.{me}.0")), b"").unwrap();
        std::fs::write(dir.join("nvim.1.0"), b"").unwrap();
        std::fs::write(dir.join(format!("nvim-mcp.{me}.sock")), b"").unwrap();
        let found = find_sockets(me as i32, &dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, vec![dir.join(format!("nvim.{me}.0"))]);
    }
}
