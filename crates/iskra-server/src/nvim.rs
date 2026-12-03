//! Server-side off-thread Neovim file opening (hint `OPEN`), built on `iskra-nvim`.

use std::path::PathBuf;

pub use iskra_nvim::MAX_LOCATION_BYTES;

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
    let (path, line, col) = iskra_nvim::split_location(&req.location);
    let cwd = iskra_nvim::resolve_source_cwd(
        req.source_osc7_cwd.as_deref(),
        req.source_fg_pgid,
        req.source_child_pid,
    );
    let abs = iskra_nvim::resolve_editor_path(path, req.home.as_deref(), cwd.as_deref())?;
    let abs_str = abs.to_string_lossy();
    for cand in &req.candidates {
        if !iskra_nvim::is_nvim_process(cand.fg_pgid, cand.child_pid) {
            continue;
        }
        let found = iskra_nvim::find_sockets(cand.fg_pgid, &req.runtime_dir);
        for socket in found.sockets {
            match iskra_nvim::open_file(&socket, &found.allowed_pids, &abs_str, line, col) {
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
