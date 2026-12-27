//! Server-side off-thread path work: opening a hinted path (hint `OPEN`), a file in Neovim, built
//! on `iskra-nvim`, or a directory with `cd`; and finding the file a clicked path names.

use std::path::{Path, PathBuf};

pub use iskra_nvim::MAX_LOCATION_BYTES;

/// Candidate pane snapshot captured on the event loop for off-thread Neovim probing.
pub struct CandidatePane {
    pub pane: iskra_proto::PaneId,
    pub fg_pgid: i32,
    pub child_pid: i32,
}

/// What a hinted location turned out to be.
pub enum OpenTarget {
    /// A file, opened by the Neovim in this pane.
    Editor(iskra_proto::PaneId),
    /// A directory, by its absolute path.
    Directory(PathBuf),
}

/// The line that takes a shell to `dir`, Enter included, or `None` for a path that cannot be
/// typed safely: a control character in it would act as a key at the prompt.
pub fn cd_command(dir: &Path) -> Option<String> {
    if !dir.is_absolute() {
        return None;
    }
    let dir = dir.to_str()?;
    if dir.chars().any(char::is_control) {
        return None;
    }
    Some(format!("cd {}\r", iskra_proto::remote::shell_quote(dir)))
}

/// Off-thread request for opening a hinted location (a file in a same-tab Neovim instance, or a
/// directory), or for finding the file it names.
pub struct OpenInEditorRequest {
    /// To find a file, its whole location: `path[:line[:col]]`.
    pub path: String,
    pub line: u32,
    pub col: u32,
    /// Where Neovim sockets live; without it no Neovim is looked for.
    pub runtime_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub source_osc7_cwd: Option<String>,
    pub source_fg_pgid: Option<i32>,
    pub source_child_pid: i32,
    pub candidates: Vec<CandidatePane>,
    pub debug_osc: bool,
}

/// Resolve `req.path`: a directory is reported back, a file is dispatched to the first
/// Neovim in `req.candidates`.
/// Runs on a worker thread so `/proc`, `std::fs::metadata` (potentially NFS/FUSE),
/// `$XDG_RUNTIME_DIR` scans, and socket probes never touch the server's `calloop` thread.
pub fn run_open_in_editor(req: &OpenInEditorRequest) -> Option<OpenTarget> {
    let path = req.path.as_str();
    let cwd = iskra_nvim::resolve_source_cwd(
        req.source_osc7_cwd.as_deref(),
        req.source_fg_pgid,
        req.source_child_pid,
    );
    let abs = iskra_nvim::resolve_editor_path(path, req.home.as_deref(), cwd.as_deref())?;
    if abs.is_dir() {
        // Drop the `.` of a hint like `./src`, so the `cd` typed reads as a plain path.
        return Some(OpenTarget::Directory(abs.components().collect()));
    }
    let runtime_dir = req.runtime_dir.as_deref()?;
    let abs_str = abs.to_string_lossy();
    for cand in &req.candidates {
        if !iskra_nvim::is_nvim_process(cand.fg_pgid, cand.child_pid) {
            continue;
        }
        let found = iskra_nvim::find_sockets(cand.fg_pgid, runtime_dir);
        for socket in found.sockets {
            match iskra_nvim::open_file(&socket, &found.allowed_pids, &abs_str, req.line, req.col) {
                Ok(()) => return Some(OpenTarget::Editor(cand.pane)),
                Err(e) => {
                    if req.debug_osc {
                        iskra_proto::log_line!("[iskra:nvim] {}: {e}", socket.display());
                    }
                }
            }
        }
    }
    None
}

/// A file or directory [`run_locate`] found, and where in it the location pointed (1-based, 0
/// when it did not say).
pub struct Located {
    pub path: String,
    pub line: u32,
    pub col: u32,
    pub is_dir: bool,
}

/// Find what the location `req.path` names, or say why nothing was. Runs on a worker thread, as
/// [`run_open_in_editor`] does.
pub fn run_locate(req: &OpenInEditorRequest) -> Result<Located, String> {
    let cwd = iskra_nvim::resolve_source_cwd(
        req.source_osc7_cwd.as_deref(),
        req.source_fg_pgid,
        req.source_child_pid,
    );
    let find = |(path, line, col): (&str, u32, u32)| {
        let abs = iskra_nvim::resolve_editor_path(path, req.home.as_deref(), cwd.as_deref())?;
        let is_dir = std::fs::metadata(&abs).ok()?.is_dir();
        // Drop the `.` of a path like `./src`.
        let abs = abs.components().collect::<PathBuf>();
        Some(Located {
            path: abs.into_os_string().into_string().ok()?,
            line,
            col,
            is_dir,
        })
    };
    let split = iskra_nvim::split_location(&req.path);
    // A name may end like a location: `2026-12-25T10:30:00`.
    find((&req.path, 0, 0))
        .or_else(|| find(split))
        .ok_or_else(|| {
            let shown = iskra_proto::truncate_for_error(split.0, 120);
            format!("no such file: {shown}")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cd_command_quotes_the_directory_and_presses_enter() {
        assert_eq!(
            cd_command(Path::new("/srv/app/src")).as_deref(),
            Some("cd /srv/app/src\r")
        );
        assert_eq!(
            cd_command(Path::new("/tmp/it's $(here)")).as_deref(),
            Some("cd '/tmp/it'\\''s $(here)'\r")
        );
    }

    #[test]
    fn cd_command_refuses_a_directory_whose_name_would_press_keys() {
        assert_eq!(cd_command(Path::new("/tmp/a\nrm -rf x")), None);
        assert_eq!(cd_command(Path::new("/tmp/a\x1b[Ab")), None);
        assert_eq!(cd_command(Path::new("/tmp/a\x7fb")), None);
    }
}
