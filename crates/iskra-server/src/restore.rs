//! Sessions that come back when the daemon starts again, after a reboot or an upgrade (ADR-0036):
//! what is saved of them, and the file it is in.
//!
//! The file outlives protocol versions, so nothing in it is a wire type. A field added later needs
//! `#[serde(default)]`; anything a build of today would misread needs a new [`FORMAT`].

use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iskra_proto::log_line;
use iskra_proto::{PaneId, SplitAxis, WireAgentSession, WireViewport};
use serde::{Deserialize, Serialize};

use crate::layout::SplitNode;
use crate::pty::PtyExitStatus;

const FORMAT: u32 = 1;

/// How often the sessions are compared with what was saved last.
const SAVE_INTERVAL: Duration = Duration::from_secs(5);

/// More than any tab has, and few enough to put together.
const MAX_LAYOUT: usize = 10_000;

/// Whether a shell ended because the user left it (`exit`, Ctrl+D) for sure, and was not killed. zsh
/// ends with exit code 1 on a hangup, as `exit` does after a command that failed, and a key right
/// before does not tell them apart: it can be the Enter of `reboot`.
pub(crate) fn shell_was_left(status: PtyExitStatus) -> bool {
    status.exit_code == Some(0)
}

#[derive(Serialize, Deserialize)]
struct SavedFile {
    format: u32,
    /// Whose sessions these are: they are left alone while that daemon runs.
    socket: PathBuf,
    #[serde(default)]
    shell: Option<SavedShell>,
    sessions: Vec<SavedSession>,
}

/// What the config said about shells. A daemon that cannot read the config itself (a `config.lua`,
/// one with an error) starts the restored panes with it, before a client has sent the settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedShell {
    /// `None` is the user's login shell.
    pub(crate) program: Option<String>,
    pub(crate) integration: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedSession {
    pub(crate) name: String,
    pub(crate) cwd: Option<String>,
    pub(crate) size_pinned: bool,
    pub(crate) last_attached: u64,
    pub(crate) viewport: SavedViewport,
    /// Index into `tabs`.
    pub(crate) active_tab: usize,
    pub(crate) tabs: Vec<SavedTab>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedTab {
    pub(crate) slot: usize,
    /// Only a name the user gave; the others follow the directory.
    pub(crate) name: Option<String>,
    pub(crate) zoomed: bool,
    /// Counted through `layout` from the first pane.
    pub(crate) active_pane: usize,
    pub(crate) layout: SavedNode,
}

/// Written as a list, each split followed by its first and its second part: JSON nested as deep as
/// the splits can be is not read back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(into = "Vec<SavedPart>", try_from = "Vec<SavedPart>")]
pub(crate) enum SavedNode {
    Pane(SavedPane),
    Split {
        axis: SavedAxis,
        /// Of the first part.
        ratio: f32,
        first: Box<SavedNode>,
        second: Box<SavedNode>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SavedPart {
    Pane(SavedPane),
    Split { axis: SavedAxis, ratio: f32 },
}

impl From<SavedNode> for Vec<SavedPart> {
    fn from(node: SavedNode) -> Self {
        let mut parts = Vec::new();
        let mut rest = vec![node];
        while let Some(node) = rest.pop() {
            parts.push(match node {
                SavedNode::Pane(pane) => SavedPart::Pane(pane),
                SavedNode::Split {
                    axis,
                    ratio,
                    first,
                    second,
                } => {
                    rest.extend([*second, *first]);
                    SavedPart::Split { axis, ratio }
                }
            });
        }
        parts
    }
}

impl TryFrom<Vec<SavedPart>> for SavedNode {
    type Error = &'static str;

    fn try_from(parts: Vec<SavedPart>) -> Result<Self, Self::Error> {
        const WRONG: &str = "the layout of a tab is not whole";
        if parts.len() > MAX_LAYOUT {
            return Err("the layout of a tab is too large");
        }
        // From the end, so that the two parts of a split are there when it comes.
        let mut nodes = Vec::new();
        for part in parts.into_iter().rev() {
            let node = match part {
                SavedPart::Pane(pane) => Self::Pane(pane),
                SavedPart::Split { axis, ratio } => {
                    let (Some(first), Some(second)) = (nodes.pop(), nodes.pop()) else {
                        return Err(WRONG);
                    };
                    Self::Split {
                        axis,
                        ratio,
                        first: Box::new(first),
                        second: Box::new(second),
                    }
                }
            };
            nodes.push(node);
        }
        let node = nodes.pop().ok_or(WRONG)?;
        if nodes.is_empty() {
            Ok(node)
        } else {
            Err(WRONG)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedPane {
    pub(crate) cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) agent: Option<SavedAgent>,
}

/// The conversation to resume in a pane. How to do that is in the user's config: nothing here may
/// ever name a program or a flag (ADR-0037).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedAgent {
    app: String,
    id: String,
    transcript: Option<String>,
    cwd: Option<String>,
}

impl From<&WireAgentSession> for SavedAgent {
    fn from(s: &WireAgentSession) -> Self {
        Self {
            app: s.app.clone(),
            id: s.id.clone(),
            transcript: s.transcript.clone(),
            cwd: s.cwd.clone(),
        }
    }
}

impl SavedAgent {
    /// Checked as when it was reported, since anything may have been written to the file.
    pub(crate) fn session(&self) -> Result<WireAgentSession, String> {
        let session = WireAgentSession {
            app: self.app.clone(),
            id: self.id.clone(),
            transcript: self.transcript.clone(),
            cwd: self.cwd.clone(),
        };
        session.validate()?;
        let relative =
            |path: &Option<String>| path.as_ref().is_some_and(|p| !Path::new(p).is_absolute());
        if relative(&session.transcript) || relative(&session.cwd) {
            return Err("a path of an agent session is not absolute".to_string());
        }
        Ok(session)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SavedAxis {
    LeftRight,
    TopBottom,
}

/// The size the session had, so that its shells start with it. A window that attaches sets its own.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct SavedViewport {
    width_px: u32,
    height_px: u32,
    cell_width: u32,
    cell_height: u32,
    padding_px: u32,
}

impl From<WireViewport> for SavedViewport {
    fn from(v: WireViewport) -> Self {
        Self {
            width_px: v.width_px,
            height_px: v.height_px,
            cell_width: v.cell_width,
            cell_height: v.cell_height,
            padding_px: v.padding_px,
        }
    }
}

impl From<SavedViewport> for WireViewport {
    fn from(v: SavedViewport) -> Self {
        Self {
            width_px: v.width_px,
            height_px: v.height_px,
            cell_width: v.cell_width,
            cell_height: v.cell_height,
            padding_px: v.padding_px,
        }
        .sanitized()
    }
}

impl SavedNode {
    pub(crate) fn of(tree: &SplitNode, saved: &impl Fn(PaneId) -> SavedPane) -> Self {
        match tree {
            SplitNode::Leaf(pane) => Self::Pane(saved(*pane)),
            SplitNode::Split {
                axis,
                ratio,
                first,
                second,
            } => Self::Split {
                axis: match axis {
                    SplitAxis::Horizontal => SavedAxis::LeftRight,
                    SplitAxis::Vertical => SavedAxis::TopBottom,
                },
                ratio: *ratio,
                first: Box::new(Self::of(first, saved)),
                second: Box::new(Self::of(second, saved)),
            },
        }
    }

    /// The split tree, with a pane from `open` for each saved one, first to last. The space of one
    /// that can't be opened goes to its neighbour.
    pub(crate) fn build(
        &self,
        open: &mut impl FnMut(&SavedPane) -> Option<PaneId>,
    ) -> Option<SplitNode> {
        match self {
            Self::Pane(pane) => open(pane).map(SplitNode::leaf),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => match (first.build(open), second.build(open)) {
                (Some(first), Some(second)) => Some(SplitNode::split_of(
                    match axis {
                        SavedAxis::LeftRight => SplitAxis::Horizontal,
                        SavedAxis::TopBottom => SplitAxis::Vertical,
                    },
                    *ratio,
                    first,
                    second,
                )),
                (one, other) => one.or(other),
            },
        }
    }
}

/// The file one daemon saves its sessions in.
pub(crate) struct SessionStore {
    file: PathBuf,
    socket: PathBuf,
    /// What the file holds; `None` until the first save.
    saved: Option<(SavedShell, Vec<SavedSession>)>,
    /// Set by the writer when it could not write what it was given.
    failed: Arc<AtomicBool>,
    /// Files sessions were restored from, to be put aside once these are saved again.
    restored_from: Vec<PathBuf>,
    next_save: Instant,
    /// Writes on a thread of its own: a sync to disk can take long.
    writer: Option<(mpsc::Sender<Save>, JoinHandle<()>)>,
}

struct Save {
    file: PathBuf,
    /// `None`: there are no sessions, so no file either.
    contents: Option<Vec<u8>>,
    put_aside: Vec<PathBuf>,
}

impl SessionStore {
    pub(crate) fn new(file: PathBuf, socket: PathBuf) -> Self {
        Self {
            file,
            socket,
            saved: None,
            failed: Arc::default(),
            restored_from: Vec::new(),
            next_save: Instant::now() + SAVE_INTERVAL,
            writer: None,
        }
    }

    /// Remove what [`Self::load`] would have read, so that it does not come back when restoring is
    /// turned on again.
    pub(crate) fn forget(&mut self) {
        self.load();
        for file in std::mem::take(&mut self.restored_from) {
            if let Err(e) = remove_if_there(&file) {
                log_line!("iskra-server: {} not removed: {e}", file.display());
            }
        }
    }

    /// The sessions to open again: this daemon's from its last run, and those of daemons of other
    /// versions in the same directory that no longer run. Newest first, with the shell of the
    /// newest.
    pub(crate) fn load(&mut self) -> (Option<SavedShell>, Vec<SavedSession>) {
        let Some(entries) = self.file.parent().and_then(|dir| dir.read_dir().ok()) else {
            return (None, Vec::new());
        };
        let mut files: Vec<_> = entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        files.sort_by(|a, b| b.cmp(a));
        let mut sessions = Vec::new();
        let mut shell = None;
        for (_, path) in files {
            let saved = match read(&path) {
                Ok(saved) => saved,
                Err(e) => {
                    log_line!("iskra-server: sessions in {}: {e}", path.display());
                    // The next save would write over it.
                    if path == self.file {
                        let aside = path.with_extension("unreadable");
                        match std::fs::rename(&path, &aside) {
                            Ok(()) => log_line!("iskra-server: kept as {}", aside.display()),
                            Err(e) => log_line!("iskra-server: it could not be kept: {e}"),
                        }
                    }
                    continue;
                }
            };
            let ours = saved.socket == self.socket;
            let left_by_another = saved.socket.parent() == self.socket.parent()
                && UnixStream::connect(&saved.socket).is_err();
            if ours || left_by_another {
                shell = shell.or(saved.shell);
                sessions.extend(saved.sessions);
                self.restored_from.push(path);
            }
        }
        (shell, sessions)
    }

    /// Save in this turn of the loop.
    pub(crate) fn save_soon(&mut self) {
        self.next_save = Instant::now();
    }

    pub(crate) fn is_due(&self, now: Instant) -> bool {
        now >= self.next_save
    }

    /// Save `sessions`, if they are not what the file holds already.
    pub(crate) fn save(&mut self, shell: SavedShell, sessions: Vec<SavedSession>, now: Instant) {
        self.next_save = now + SAVE_INTERVAL;
        if self.failed.swap(false, Ordering::Relaxed) {
            self.saved = None;
        }
        let state = (shell, sessions);
        if self.saved.as_ref() == Some(&state) {
            return;
        }
        let (shell, sessions) = &state;
        let contents = if sessions.is_empty() {
            None
        } else {
            let file = SavedFile {
                format: FORMAT,
                socket: self.socket.clone(),
                shell: Some(shell.clone()),
                sessions: sessions.clone(),
            };
            match serde_json::to_vec_pretty(&file) {
                Ok(json) => Some(json),
                Err(e) => {
                    log_line!("iskra-server: sessions not saved: {e}");
                    return;
                }
            }
        };
        let mut save = Save {
            file: self.file.clone(),
            contents,
            put_aside: std::mem::take(&mut self.restored_from),
        };
        if let Some(writer) = self.writer() {
            match writer.send(save) {
                Ok(()) => {
                    self.saved = Some(state);
                    return;
                }
                // The thread is gone. The next save starts another.
                Err(mpsc::SendError(unsent)) => save = unsent,
            }
            self.writer = None;
        }
        self.restored_from = save.put_aside;
    }

    fn writer(&mut self) -> Option<&mpsc::Sender<Save>> {
        if self.writer.is_none() {
            let (tx, rx) = mpsc::channel::<Save>();
            let failed = Arc::clone(&self.failed);
            let thread = std::thread::Builder::new()
                .name("iskra-save".to_string())
                .spawn(move || {
                    // Those a failed write has left for the next one.
                    let mut put_aside = Vec::new();
                    let mut last_error = None;
                    for mut save in rx {
                        put_aside.append(&mut save.put_aside);
                        let error = save.write(&mut put_aside).err().map(|e| e.to_string());
                        if let Some(e) = &error {
                            failed.store(true, Ordering::Relaxed);
                            // Tried every few seconds, so said once.
                            if error != last_error {
                                let file = save.file.display();
                                log_line!("iskra-server: sessions not saved in {file}: {e}");
                            }
                        }
                        last_error = error;
                    }
                })
                .inspect_err(|e| log_line!("iskra-server: sessions not saved: {e}"))
                .ok()?;
            self.writer = Some((tx, thread));
        }
        self.writer.as_ref().map(|(tx, _)| tx)
    }

    /// Wait until everything is written.
    pub(crate) fn finish(&mut self) {
        if let Some((tx, thread)) = self.writer.take() {
            drop(tx);
            let _ = thread.join();
        }
    }
}

impl Save {
    /// At every point there is a file with the sessions in it, so a crash does not lose them.
    /// What was put aside is taken out of `put_aside`.
    fn write(&self, put_aside: &mut Vec<PathBuf>) -> io::Result<()> {
        // Kept, once: with a shell that does not start, say, restored sessions are gone at once.
        // A second name for ours, which stays in place until the new one takes it over.
        if put_aside.contains(&self.file) && self.file.exists() {
            let previous = self.file.with_extension("previous");
            remove_if_there(&previous)?;
            // Not every file system has hard links.
            std::fs::hard_link(&self.file, &previous)
                .or_else(|_| std::fs::copy(&self.file, &previous).map(drop))?;
        }
        match &self.contents {
            Some(contents) => self.replace(contents)?,
            None => remove_if_there(&self.file)?,
        }
        put_aside.retain(|p| *p != self.file);
        while let Some(other) = put_aside.last() {
            unless_gone(std::fs::rename(other, other.with_extension("previous")))?;
            put_aside.pop();
        }
        Ok(())
    }

    fn replace(&self, contents: &[u8]) -> io::Result<()> {
        if let Some(dir) = self.file.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        // Renamed into place when it is on the disk, so a crash leaves the old one or the new one.
        let tmp = self.file.with_extension("new");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &self.file)
    }
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    unless_gone(std::fs::remove_file(path))
}

fn unless_gone(done: io::Result<()>) -> io::Result<()> {
    match done {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn read(path: &Path) -> io::Result<SavedFile> {
    /// Read first, by itself: the rest of another format may look like anything.
    #[derive(Deserialize)]
    struct Header {
        format: u32,
    }
    let contents = std::fs::read(path)?;
    let Header { format } = serde_json::from_slice(&contents)?;
    if format != FORMAT {
        return Err(io::Error::other(format!(
            "written by another version of iskra (format {format})"
        )));
    }
    Ok(serde_json::from_slice(&contents)?)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
    use iskra_proto::{ClientMsg, RequestId, ServerMsg, WireAgentReport, WireReply, WireRequest};

    use super::*;
    use crate::testing::{TestHome, TestServer, wait_until};

    fn request(srv: &TestServer, request: WireRequest) -> WireReply {
        let mut ctl = srv.connect();
        let id = RequestId(1);
        write_frame_blocking(&mut ctl, &ClientMsg::Request { id, request }).expect("send");
        match read_frame_blocking(&mut ctl).expect("read") {
            Some(ServerMsg::Reply { reply, .. }) => reply,
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    fn created(reply: WireReply) -> PaneId {
        match reply {
            WireReply::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        }
    }

    fn new_session(srv: &TestServer, name: &str, cwd: Option<&Path>, hidden: bool) -> PaneId {
        created(request(
            srv,
            WireRequest::NewSession {
                name: name.to_string(),
                cols: 120,
                rows: 40,
                cwd: cwd.map(|d| d.display().to_string()),
                start_cwd: None,
                command: Vec::new(),
                env: Vec::new(),
                pinned: false,
                hidden,
            },
        ))
    }

    fn split(srv: &TestServer, pane: PaneId, axis: SplitAxis, ratio: f32, cwd: &Path) -> PaneId {
        created(request(
            srv,
            WireRequest::SplitPane {
                session: None,
                pane: Some(pane),
                axis,
                ratio,
                cwd: Some(cwd.display().to_string()),
                command: None,
                env: Vec::new(),
                focus: true,
            },
        ))
    }

    /// What a user sees of the sessions, by line: the tabs with their number and name, and the
    /// directory of each pane. `*` is an active tab or pane, `z` a zoomed tab.
    fn describe(srv: &TestServer) -> Vec<String> {
        let WireReply::Overview(mut sessions) = request(srv, WireRequest::GetOverview) else {
            panic!("expected the overview");
        };
        sessions.sort_by(|a, b| a.name.cmp(&b.name));
        let mark = |on: bool, mark: &'static str| if on { mark } else { "" };
        let mut lines = Vec::new();
        for s in &sessions {
            lines.push(format!("{} {}x{} {:?}", s.name, s.cols, s.rows, s.cwd));
            for t in &s.tabs {
                let panes: Vec<String> = t
                    .panes
                    .iter()
                    .map(|p| {
                        let cwd = p.cwd.as_deref().unwrap_or("?");
                        let dir = cwd.rsplit('/').next().unwrap_or(cwd);
                        format!("{dir}{}", mark(p.id == t.active_pane, "*"))
                    })
                    .collect();
                lines.push(format!(
                    "{}:{}{}{} {}",
                    t.index,
                    t.name,
                    mark(t.active, "*"),
                    mark(t.zoomed, "z"),
                    panes.join(" ")
                ));
            }
        }
        lines
    }

    fn saved(srv: &TestServer) -> Vec<SavedSession> {
        read(&srv.saved_sessions_path()).expect("saved").sessions
    }

    /// Directories `a`, `b` and `c` in the server's own.
    fn dirs(srv: &TestServer) -> [PathBuf; 3] {
        ["a", "b", "c"].map(|name| {
            let dir = srv.dir().join(name);
            std::fs::create_dir_all(&dir).expect("create dir");
            dir
        })
    }

    #[test]
    fn sessions_come_back_with_their_tabs_splits_and_directories() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        let [a, b, c] = dirs(&srv);
        let first = new_session(&srv, "work", Some(&a), false);
        let right = split(&srv, first, SplitAxis::Horizontal, 0.7, &b);
        split(&srv, right, SplitAxis::Vertical, 0.25, &c);
        request(&srv, WireRequest::FocusPane { pane: right });
        request(
            &srv,
            WireRequest::NewTab {
                session: Some("work".to_string()),
                name: Some("logs".to_string()),
                cwd: Some(c.display().to_string()),
                command: None,
                env: Vec::new(),
                focus: false,
            },
        );
        let mut ctl = srv.connect();
        let zoom = ClientMsg::ToggleZoom {
            session: Some("work".to_string()),
        };
        write_frame_blocking(&mut ctl, &zoom).expect("send");
        wait_until("the tab to be zoomed", || {
            describe(&srv)
                .iter()
                .any(|l| l.contains("*z "))
                .then_some(())
        });
        new_session(&srv, "other", Some(&b), false);
        new_session(&srv, "harness", Some(&b), true);

        let root = srv.dir().display().to_string();
        let expected = [
            format!("other 120x40 {:?}", Some(format!("{root}/b"))),
            "1:b* b*".to_string(),
            format!("work 120x40 {:?}", Some(format!("{root}/a"))),
            "1:b*z a b* c".to_string(),
            "2:logs c*".to_string(),
        ];
        srv.restart();
        assert_eq!(describe(&srv), expected);
        let before = saved(&srv);
        assert_eq!(before.len(), 2);

        // Again, with nothing lost on the way: the splits have the sizes they had.
        srv.restart();
        assert_eq!(describe(&srv), expected);
        srv.shut_down();
        assert_eq!(saved(&srv), before);
        let SavedNode::Split { ratio, second, .. } = &before[0].tabs[0].layout else {
            panic!("expected a split: {before:?}");
        };
        assert_eq!(*ratio, 0.7);
        assert!(matches!(**second, SavedNode::Split { ratio, .. } if ratio == 0.25));

        // The panes run shells, in those directories.
        srv.restart();
        let WireReply::Overview(sessions) = request(&srv, WireRequest::GetOverview) else {
            panic!("expected the overview");
        };
        let work = sessions.iter().find(|s| s.name == "work").expect("work");
        let pane = work.tabs[1].active_pane;
        let msg = ClientMsg::SendText {
            pane,
            text: "echo in:$PWD:$ISKRA_SESSION\n".to_string(),
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
            require_agent: false,
        };
        write_frame_blocking(&mut srv.connect(), &msg).expect("send");
        srv.wait_capture_contains(pane, "/c:work");
    }

    /// Type `line` into the focused pane of the one session, and wait until that pane is gone.
    fn end_focused_pane(srv: &TestServer, line: &str) {
        let WireReply::Overview(sessions) = request(srv, WireRequest::GetOverview) else {
            panic!("expected the overview");
        };
        let pane = sessions[0].focused_pane;
        let msg = ClientMsg::SendText {
            pane,
            require_agent: false,
            text: format!("{line}\n"),
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
        };
        write_frame_blocking(&mut srv.connect(), &msg).expect("send");
        wait_until("the pane to end", || {
            let WireReply::Overview(sessions) = request(srv, WireRequest::GetOverview) else {
                panic!("expected the overview");
            };
            let mut panes = sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.panes);
            panes.all(|p| p.id != pane).then_some(())
        });
    }

    #[test]
    fn panes_killed_with_the_daemon_come_back_and_those_the_user_left_do_not() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        let [a, b, c] = dirs(&srv);
        let first = new_session(&srv, "work", Some(&a), false);
        let second = split(&srv, first, SplitAxis::Horizontal, 0.5, &b);
        split(&srv, second, SplitAxis::Vertical, 0.5, &c);
        srv.restart();
        assert_eq!(describe(&srv)[1], "1:c* a b c*");

        // Every shell is killed moments before the daemon ends, as at logout.
        for _ in 0..3 {
            end_focused_pane(&srv, "kill -HUP $$");
        }
        assert!(describe(&srv).is_empty());
        srv.restart();
        assert_eq!(describe(&srv)[1], "1:c* a b c*");

        // One the user left is out of the file at once, not when the daemon stops.
        end_focused_pane(&srv, "exit");
        wait_until("the layout to be saved without it", || {
            let sessions = saved(&srv);
            let layout = &sessions.first()?.tabs[0].layout;
            let mut panes = 0;
            layout.build(&mut |_| {
                panes += 1;
                Some(PaneId(panes))
            });
            (panes == 2).then_some(())
        });
        // One that ends with an error may have been killed, like a zsh in which `reboot` was typed.
        end_focused_pane(&srv, "exit 1");
        srv.restart();
        assert_eq!(describe(&srv)[1], "1:b* a b*");
        end_focused_pane(&srv, "exit");

        // And one that was closed from outside.
        request(
            &srv,
            WireRequest::ClosePane {
                session: Some("work".to_string()),
                pane: None,
                if_idle: false,
            },
        );
        srv.restart();
        assert!(describe(&srv).is_empty());
    }

    /// What is saved does not wait for the panes that ended just before.
    #[test]
    fn a_change_right_after_a_pane_was_killed_is_saved() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        let [a, b, c] = dirs(&srv);
        let first = new_session(&srv, "work", Some(&a), false);
        report_shell_as_agent(&srv, first, "ended");
        let other = new_session(&srv, "other", Some(&b), false);
        report_shell_as_agent(&srv, other, "running");
        let killed = split(&srv, first, SplitAxis::Horizontal, 0.5, &c);

        let owner = Some(shell_pid(&srv, first));
        type_line(&srv, killed, "kill -HUP $$");
        wait_until("the pane to end", || (panes(&srv).len() == 2).then_some(()));
        let report = WireAgentReport::Ended { id: None };
        let pane = first;
        send(
            &srv,
            &ClientMsg::SetAgentSession {
                pane,
                report,
                owner,
            },
        );
        new_session(&srv, "third", Some(&a), false);
        srv.shut_down();
        let sessions = saved(&srv);
        let named = |name: &str| sessions.iter().find(|s| s.name == name).expect(name);
        let conversations = |name| named(name).tabs[0].layout.conversations();
        assert_eq!(conversations("other"), ["running"]);
        assert!(conversations("work").is_empty());
        assert_eq!(named("third").tabs.len(), 1);
        srv.restart();
        assert!(describe(&srv).contains(&"1:c* a c*".to_string()));
    }

    #[test]
    fn layouts_of_any_depth_are_read_back_and_broken_ones_are_refused() {
        let pane = |i: usize| {
            SavedNode::Pane(SavedPane {
                cwd: Some(format!("/{i}")),
                agent: None,
            })
        };
        let split = |first, second| SavedNode::Split {
            axis: SavedAxis::TopBottom,
            ratio: 0.3,
            first: Box::new(first),
            second: Box::new(second),
        };
        let left = (1..300).fold(pane(0), |tree, i| split(tree, pane(i)));
        let right = (1..300).fold(pane(0), |tree, i| split(pane(i), tree));
        let tree = split(left, right);
        let json = serde_json::to_string(&tree).expect("json");
        assert_eq!(
            serde_json::from_str::<SavedNode>(&json).expect("read"),
            tree
        );

        let split = r#"{"split":{"axis":"left_right","ratio":0.5}}"#;
        let pane = r#"{"pane":{"cwd":null}}"#;
        for parts in [
            vec![],
            vec![split, pane],
            vec![pane, pane],
            vec![pane, split, pane],
        ] {
            let json = format!("[{}]", parts.join(","));
            assert!(serde_json::from_str::<SavedNode>(&json).is_err(), "{json}");
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_kept() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        let path = srv.saved_sessions_path();
        new_session(&srv, "work", None, false);
        srv.shut_down();
        let mut half = std::fs::read(&path).expect("read");
        half.truncate(half.len() / 2);
        std::fs::write(&path, &half).expect("write");
        srv.restart();
        assert!(describe(&srv).is_empty());
        new_session(&srv, "new", None, false);
        srv.shut_down();
        assert_eq!(saved(&srv)[0].name, "new");
        let kept = std::fs::read(path.with_extension("unreadable")).expect("read");
        assert_eq!(kept, half);
    }

    #[test]
    fn a_save_that_failed_is_tried_again_and_keeps_what_was_restored() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        new_session(&srv, "work", None, false);
        srv.shut_down();
        // The copy can't be made where a directory is.
        let previous = srv.saved_sessions_path().with_extension("previous");
        std::fs::create_dir_all(previous.join("x")).expect("create dir");

        let path = srv.saved_sessions_path();
        let socket = srv.socket().to_path_buf();
        let mut store = SessionStore::new(path.clone(), socket);
        let (shell, sessions) = store.load();
        let shell = shell.expect("a shell");
        let renamed = |name: &str| {
            let mut sessions = sessions.clone();
            sessions[0].name = name.to_string();
            sessions
        };
        let names = |path: &Path| read(path).expect("saved").sessions[0].name.clone();
        store.save(shell.clone(), renamed("new"), Instant::now());
        wait_until("the save to fail", || {
            store.failed.load(Ordering::Relaxed).then_some(())
        });
        assert_eq!(names(&path), "work");
        std::fs::remove_dir_all(&previous).expect("remove dir");
        store.save(shell, renamed("new"), Instant::now());
        store.finish();
        assert_eq!(names(&path), "new");
        assert_eq!(names(&previous), "work");
    }

    #[test]
    fn restored_shells_start_as_a_config_lua_said_before_it_is_sent_again() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let mut srv = TestServer::start_with_zsh_and_lua_config(&home);
        drop(srv.connect());
        let mut cfg = iskra_config::Config::default();
        cfg.terminal.shell = Some("/usr/bin/fish".to_string());
        cfg.terminal.shell_integration = false;
        let config = cfg.server_settings().to_wire();
        let announce = false;
        send(&srv, &ClientMsg::ApplyServerConfig { config, announce });
        new_session(&srv, "work", None, false);
        for _ in 0..2 {
            srv.restart();
            drop(srv.connect());
            let pane = panes(&srv)[0];
            srv.wait_capture_contains(pane, "$");
            type_line(&srv, pane, "print -${+functions[_iskra_precmd]}-");
            srv.wait_capture_contains(pane, "\n-0-");
        }
        srv.shut_down();
        let shell = read(&srv.saved_sessions_path()).expect("saved").shell;
        assert_eq!(
            shell.and_then(|s| s.program).as_deref(),
            Some("/usr/bin/fish")
        );
    }

    /// The conversation `iskra resume` would get in each pane, in the order the panes are in.
    fn take_conversations(srv: &TestServer, panes: &[PaneId]) -> Vec<Option<String>> {
        let take = |&pane| match request(srv, WireRequest::TakeRestoredAgentSession { pane }) {
            WireReply::AgentSession(session) => session.map(|s| s.id),
            other => panic!("expected AgentSession, got {other:?}"),
        };
        panes.iter().map(take).collect()
    }

    impl SavedNode {
        fn conversations(&self) -> Vec<String> {
            let mut ids = Vec::new();
            self.build(&mut |pane| {
                ids.extend(pane.agent.as_ref().map(|a| a.id.clone()));
                None
            });
            ids
        }
    }

    fn panes(srv: &TestServer) -> Vec<PaneId> {
        let WireReply::Overview(sessions) = request(srv, WireRequest::GetOverview) else {
            panic!("expected the overview");
        };
        let tabs = sessions.iter().flat_map(|s| &s.tabs);
        tabs.flat_map(|t| t.panes.iter().map(|p| p.id)).collect()
    }

    fn ask(srv: &TestServer, msg: &ClientMsg) -> ServerMsg {
        let mut ctl = srv.connect();
        write_frame_blocking(&mut ctl, msg).expect("send");
        read_frame_blocking(&mut ctl)
            .expect("read")
            .expect("an answer")
    }

    fn send(srv: &TestServer, msg: &ClientMsg) {
        assert_eq!(ask(srv, msg), ServerMsg::Ok);
    }

    fn type_line(srv: &TestServer, pane: PaneId, line: &str) {
        let text = format!("{line}\n");
        let (refuse_if_waiting, bracketed, require_bracketed) = (false, false, false);
        send(
            srv,
            &ClientMsg::SendText {
                pane,
                text,
                refuse_if_waiting,
                bracketed,
                require_bracketed,
                require_agent: false,
            },
        );
    }

    fn shell_pid(srv: &TestServer, pane: PaneId) -> u32 {
        let pid_file = srv.dir().join(format!("pid-{}", pane.0));
        let _ = std::fs::remove_file(&pid_file);
        type_line(srv, pane, &format!("echo $$ > '{}'", pid_file.display()));
        wait_until("the shell's pid", || {
            std::fs::read_to_string(&pid_file).ok()?.trim().parse().ok()
        })
    }

    /// Conversation `id`, with the shell of `pane` as the agent.
    fn report_shell_as_agent(srv: &TestServer, pane: PaneId, id: &str) {
        assert_eq!(report_agent(srv, pane, id, pane), ServerMsg::Ok);
    }

    /// Conversation `id` in `pane`, with the shell of the pane `agent` as the agent.
    fn report_agent(srv: &TestServer, pane: PaneId, id: &str, agent: PaneId) -> ServerMsg {
        let session = WireAgentSession {
            app: "claude-code".to_string(),
            id: id.to_string(),
            transcript: None,
            cwd: None,
        };
        let owner = Some(shell_pid(srv, agent));
        let report = WireAgentReport::Started(session);
        let msg = ClientMsg::SetAgentSession {
            pane,
            report,
            owner,
        };
        ask(srv, &msg)
    }

    /// As in tmux, whose panes have terminals of their own.
    #[test]
    fn the_conversation_of_an_agent_in_another_terminal_is_shown_and_not_saved() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        let [a, b, _] = dirs(&srv);
        let pane = new_session(&srv, "work", Some(&a), false);
        let tmux = new_session(&srv, "other", Some(&b), false);
        let shown = || {
            let ServerMsg::OverviewUpdate(sessions) = ask(&srv, &ClientMsg::GetOverview) else {
                panic!("expected the overview");
            };
            let panes = sessions
                .into_iter()
                .flat_map(|s| s.tabs)
                .flat_map(|t| t.panes);
            let mut agents = panes
                .filter(|p| p.id == pane)
                .filter_map(|p| p.agent_session);
            agents.next().map(|s| s.id)
        };
        assert_eq!(report_agent(&srv, pane, "inside", tmux), ServerMsg::Ok);
        assert_eq!(shown().as_deref(), Some("inside"));
        report_shell_as_agent(&srv, pane, "own");
        let refused = report_agent(&srv, pane, "inside", tmux);
        assert!(matches!(refused, ServerMsg::Error { .. }), "{refused:?}");
        assert_eq!(shown().as_deref(), Some("own"));
        assert_eq!(report_agent(&srv, tmux, "unsaved", pane), ServerMsg::Ok);
        srv.shut_down();
        let saved = saved(&srv);
        let conversations = saved.iter().flat_map(|s| s.tabs[0].layout.conversations());
        assert_eq!(conversations.collect::<Vec<_>>(), ["own"]);
    }

    #[test]
    fn a_conversation_comes_back_once_and_only_to_a_pane_that_was_not_used() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        let [a, b, c] = dirs(&srv);
        let first = new_session(&srv, "work", Some(&a), false);
        let second = split(&srv, first, SplitAxis::Horizontal, 0.5, &b);
        let third = split(&srv, second, SplitAxis::Horizontal, 0.5, &c);
        // Each shell is its own agent. The first two have the same conversation open.
        for (pane, id) in [(first, "x"), (second, "x"), (third, "y")] {
            report_shell_as_agent(&srv, pane, id);
        }
        let some = |id: &str| Some(id.to_string());
        srv.restart();
        let now = panes(&srv);
        assert_eq!(take_conversations(&srv, &now[..2]), [some("x"), None]);
        // Fetched, and not reported again: it did not work.
        assert_eq!(take_conversations(&srv, &now[..1]), [None]);

        // Nobody has looked at the third yet, which a restart does not change.
        srv.restart();
        assert_eq!(saved(&srv)[0].tabs[0].layout.conversations(), ["y"]);
        let third_pane = panes(&srv)[2];
        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Paste {
                pane: third_pane,
                text: "echo pasted\n".to_string(),
            },
        )
        .expect("send paste");
        srv.wait_capture_contains(third_pane, "pasted");
        srv.restart();
        assert_eq!(take_conversations(&srv, &panes(&srv)), [None, None, None]);
    }

    #[test]
    fn a_saved_conversation_is_checked_before_it_is_used() {
        let agent = |id: &str, cwd: &str| SavedAgent {
            app: "claude-code".to_string(),
            id: id.to_string(),
            transcript: None,
            cwd: Some(cwd.to_string()),
        };
        assert!(agent("abc-1", "/w").session().is_ok());
        assert!(
            agent("--dangerously-skip-permissions", "/w")
                .session()
                .is_err()
        );
        assert!(agent("abc-1", "w").session().is_err());

        // Written by a build that saved no conversations.
        let old: SavedNode = serde_json::from_str(r#"[{"pane":{"cwd":"/w"}}]"#).expect("parse");
        assert!(matches!(
            old,
            SavedNode::Pane(SavedPane { agent: None, .. })
        ));
    }

    #[test]
    fn a_new_version_takes_over_from_a_daemon_that_is_gone_but_not_from_a_running_one() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        let [a, ..] = dirs(&srv);
        new_session(&srv, "mine", Some(&a), false);
        srv.shut_down();

        let mine = srv.saved_sessions_path();
        let dir = mine.parent().expect("a directory").to_path_buf();
        let leave = |socket: &Path, name: &str| {
            let mut file = read(&mine).expect("saved");
            file.sessions[0].name = name.to_string();
            file.socket = socket.to_path_buf();
            let path = dir.join(format!("{name}.json"));
            std::fs::write(&path, serde_json::to_vec(&file).expect("json")).expect("write");
            path
        };
        let gone = leave(&srv.dir().join("server-v1.sock"), "gone");
        let running_socket = srv.dir().join("server-v2.sock");
        let _running = UnixListener::bind(&running_socket).expect("bind");
        let running = leave(&running_socket, "running");
        let elsewhere = leave(Path::new("/nowhere/server-v1.sock"), "elsewhere");
        // After an upgrade both daemons can have a session of the same name.
        let mut file = read(&gone).expect("saved");
        file.sessions.push(file.sessions[0].clone());
        file.sessions[1].name = "mine".to_string();
        std::fs::write(&gone, serde_json::to_vec(&file).expect("json")).expect("write");
        std::fs::write(dir.join("broken.json"), "{").expect("write");
        std::fs::write(dir.join("later.json"), "{\"format\": 99, \"x\": []}").expect("write");

        srv.restart();
        let names: Vec<String> = describe(&srv).into_iter().step_by(2).collect();
        let names: Vec<&str> = names.iter().filter_map(|n| n.split(' ').next()).collect();
        assert_eq!(names, ["gone", "mine", "mine-2"]);

        // They are this daemon's now. What it read stays beside it, once.
        srv.shut_down();
        assert_eq!(saved(&srv).len(), 3);
        assert!(!gone.exists() && gone.with_extension("previous").exists());
        assert!(mine.with_extension("previous").exists());
        assert!(running.exists() && elsewhere.exists());
    }

    #[test]
    fn turned_off_nothing_is_saved_and_what_was_saved_is_forgotten() {
        let mut srv = TestServer::start_with_config("");
        drop(srv.connect());
        let [a, ..] = dirs(&srv);
        new_session(&srv, "work", Some(&a), false);
        srv.shut_down();
        // An older daemon that is gone has left the same, and one that runs keeps its own.
        let mut other = read(&srv.saved_sessions_path()).expect("saved");
        let dir = srv.saved_sessions_path().with_file_name("");
        let mut leave = |version: &str| {
            other.socket = srv.dir().join(format!("server-{version}.sock"));
            let path = dir.join(format!("{version}.json"));
            std::fs::write(&path, serde_json::to_vec(&other).expect("json")).expect("write");
            (path, other.socket.clone())
        };
        let ((gone, _), (running, socket)) = (leave("v1"), leave("v2"));
        let _running = UnixListener::bind(socket).expect("bind");

        std::fs::write(srv.config_path(), "[terminal]\nrestore_sessions = false\n")
            .expect("write config");
        srv.restart();
        assert!(describe(&srv).is_empty());
        new_session(&srv, "work", Some(&a), false);
        srv.shut_down();
        assert!(!srv.saved_sessions_path().exists());
        assert!(!gone.exists() && running.exists());
    }

    #[test]
    fn a_tab_number_that_cannot_be_is_made_one_that_can() {
        let mut srv = TestServer::start();
        drop(srv.connect());
        let [a, ..] = dirs(&srv);
        new_session(&srv, "work", Some(&a), false);
        srv.shut_down();
        let path = srv.saved_sessions_path();
        let mut file = read(&path).expect("saved");
        let tabs = &mut file.sessions[0].tabs;
        tabs[0].slot = usize::MAX;
        tabs.push(tabs[0].clone());
        std::fs::write(&path, serde_json::to_vec(&file).expect("json")).expect("write");

        srv.restart();
        let tabs: Vec<String> = describe(&srv).split_off(1);
        assert_eq!(tabs, ["4294967295:a* a*", "4294967296:a a*"]);
    }
}
