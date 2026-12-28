//! Records the commands typed in the shells of panes (ADR-0038).
//!
//! `contrib/shell/iskra.plugin.zsh` reports each one on a socket beside the daemon's own. A thread
//! reads it and hands the reports to the event loop, which knows the sessions and the settings.
//! What is to be kept goes back to the thread, the only one that touches the database: the event
//! loop never waits for a disk.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, UNIX_EPOCH};

use calloop::channel::{self, Channel, Sender};
use calloop::generic::Generic;
use calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction};
use iskra_config::HistoryConfig;
use iskra_history::{
    Error, Found, History, Import, NewRun, Outcome, Query, RunId, Scope, matches, project_of,
};
use iskra_proto::log_line;
use iskra_proto::{
    PaneId, RequestId, WireHistoryEntry, WireHistoryImport, WireHistoryQuery, WireHistoryScope,
    WireReply, WireRequest,
};

/// The longest command that is kept, in bytes. The plugin does not send much longer ones.
const MAX_TEXT: usize = 16 * 1024;

/// A report also has a directory in it. One that is longer is not from the plugin.
const MAX_REPORT: u64 = 128 * 1024;

/// Reports kept until a client has sent the settings of a `config.lua`, commands whose end is
/// awaited, and ends whose start is. The oldest make room.
const MAX_WAITING: usize = 1000;

/// About how large one answer gets, however many entries were asked for. It has to fit in a frame.
const MAX_ANSWER: usize = iskra_proto::framing::MAX_FRAME_LEN / 4 * 3;

/// Runs whose output can be found again. The oldest make room.
const MAX_FINDABLE: usize = 20_000;

/// How long the texts of a scope stay in memory after a search in them.
const FORGET_AFTER: Duration = Duration::from_secs(10);

/// How often to try to remove deleted text from the disk while another daemon is in the way.
const ERASE_AGAIN: Duration = Duration::from_secs(1);

/// What a search found.
#[derive(Debug, Default)]
pub(crate) struct Answer {
    /// Best first, with what their shells called them.
    pub(crate) found: Vec<(WireHistoryEntry, Option<String>)>,
    /// There were more, which do not fit in one message.
    pub(crate) cut: bool,
}

/// What the thread tells the event loop.
pub(crate) enum FromThread {
    Report(Report),
    Answer(Asker, WireReply),
    /// What a search found, each with the id its shell gave the run.
    Found(Asker, Answer),
    /// A shell asks for a command to put on its line, and waits.
    Pick(ShellId, ShellSearch),
    /// It waits no longer.
    PickDropped(ShellId),
}

/// A shell that waits for an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ShellId(u64);

/// The search a shell asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ShellSearch {
    pub(crate) pane: PaneId,
    pub(crate) dir: String,
    pub(crate) project: Option<String>,
    /// What is on its line.
    pub(crate) line: String,
}

impl ShellSearch {
    /// `search`, time, pane, directory and line, each with a NUL after it: the shell keeps the
    /// connection open for the answer, so that is how the end is seen. Without the project.
    ///
    /// `None` while it is not whole. An `Err` is whole and makes no sense: the shell waits, so it
    /// has to be told.
    fn parse(bytes: &[u8]) -> Option<Result<Self, ()>> {
        let mut fields = bytes.strip_prefix(b"search\0")?.split(|b| *b == 0).skip(1);
        let (pane, dir, line) = (fields.next()?, fields.next()?, fields.next()?);
        let end = fields.next()?;
        // A name or a line in another encoding still finds something.
        let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
        Some(match text(pane).parse() {
            Ok(pane) if end.is_empty() && fields.next().is_none() => Ok(Self {
                pane: PaneId(pane),
                dir: text(dir),
                project: None,
                line: text(line),
            }),
            _ => Err(()),
        })
    }
}

/// What a shell that asked for a search is told.
pub(crate) enum ShellAnswer {
    /// Put this on the line.
    Take(String),
    /// Leave the line as it is.
    Cancelled,
    /// Nobody could show the search.
    Nobody,
}

/// Who waits for an answer: a client and its request.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Asker {
    pub(crate) client: u64,
    pub(crate) request: RequestId,
}

/// What a shell said, with the time by its clock: a report can wait here for a while. In
/// milliseconds since 1970.
#[derive(Debug)]
pub(crate) enum Report {
    Started {
        id: String,
        pane: Option<PaneId>,
        dir: String,
        text: String,
        at_ms: i64,
    },
    Ended {
        id: String,
        exit: i32,
        at_ms: i64,
    },
}

impl Report {
    /// `start`, time, id, pane, directory and text, or `end`, time, id and exit code, separated by
    /// NUL.
    fn parse(bytes: &[u8]) -> Option<Self> {
        let message = std::str::from_utf8(bytes).ok()?;
        let (kind, rest) = message.split_once('\0')?;
        let (at_ms, rest) = rest.split_once('\0')?;
        let at_ms = at_ms.parse().ok()?;
        match kind {
            "start" => {
                let mut fields = rest.splitn(4, '\0');
                let (id, pane) = (fields.next()?, fields.next()?);
                let (dir, text) = (fields.next()?, fields.next()?);
                Some(Self::Started {
                    id: id.to_string(),
                    pane: pane.parse().ok().map(PaneId),
                    dir: dir.to_string(),
                    text: text.trim_end_matches('\n').to_string(),
                    at_ms,
                })
            }
            "end" => {
                let (id, exit) = rest.split_once('\0')?;
                Some(Self::Ended {
                    id: id.to_string(),
                    exit: exit.parse().ok()?,
                    at_ms,
                })
            }
            _ => None,
        }
    }
}

/// What the thread is to do.
enum Job {
    Start {
        id: String,
        /// Without the project and the host, which the thread looks up.
        run: NewRun,
    },
    End {
        id: String,
        exit: i32,
        at_ms: i64,
    },
    Search(Asker, WireHistoryQuery),
    Import(Asker, PathBuf, HistoryConfig),
    Delete(Asker, String),
    /// The window shows the search of this shell.
    SearchOpen(ShellId),
    AnswerShell(ShellId, ShellAnswer),
}

/// The event loop's side of the history.
pub(crate) struct Recorder {
    socket: PathBuf,
    /// `None`: not known yet. A client has to send those of a `config.lua`, or the config has an
    /// error.
    settings: Option<HistoryConfig>,
    waiting: VecDeque<Job>,
    thread: Option<(Sender<Job>, JoinHandle<()>)>,
}

impl Recorder {
    /// Listen for reports beside the daemon's `socket` and keep them in `database`. Each comes
    /// back through `events`.
    pub(crate) fn start(
        socket: &Path,
        database: PathBuf,
        settings: Option<HistoryConfig>,
        events: Sender<FromThread>,
    ) -> io::Result<Self> {
        let socket = socket.with_extension("history");
        // The daemon holds the lock of its own socket, so one that is there is a dead one's.
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let (tx, rx) = channel::channel();
        let thread = std::thread::Builder::new()
            .name("iskra-history".to_string())
            .spawn(move || {
                if let Err(e) = run_thread(listener, rx, events, Writer::new(database)) {
                    log_line!("iskra-server: no command history: {e}");
                }
            })?;
        Ok(Self {
            socket,
            settings,
            waiting: VecDeque::new(),
            thread: Some((tx, thread)),
        })
    }

    /// Where the shells of panes report, for their environment.
    pub(crate) fn socket(&self) -> &Path {
        &self.socket
    }

    /// False when `[history]` turns it off.
    pub(crate) fn enabled(&self) -> bool {
        self.settings.as_ref().is_none_or(|s| s.enabled)
    }

    /// The window has the keyboard for the search of `shell`: what was typed before that has been
    /// written to the pane. Only the first call counts.
    pub(crate) fn search_is_open(&self, shell: ShellId) {
        self.send(Job::SearchOpen(shell));
    }

    pub(crate) fn answer_shell(&self, shell: ShellId, answer: ShellAnswer) {
        self.send(Job::AnswerShell(shell, answer));
    }

    pub(crate) fn set_settings(&mut self, settings: HistoryConfig) {
        self.settings = Some(settings);
        for job in std::mem::take(&mut self.waiting) {
            self.submit(job);
        }
    }

    /// Whether `text` is recorded. False as long as the settings are not known.
    pub(crate) fn keeps(&self, text: &str) -> bool {
        self.settings.as_ref().is_some_and(|s| is_kept(text, s))
    }

    /// Whether [`Self::keeps`] can become true once they are.
    pub(crate) fn may_keep(&self, text: &str) -> bool {
        match &self.settings {
            Some(settings) => is_kept(text, settings),
            None => is_kept(text, &HistoryConfig::default()),
        }
    }

    /// Keep what a shell reported, if it is to be kept. `session` is the one its pane is in.
    pub(crate) fn record(&mut self, report: Report, session: Option<String>) {
        self.submit(match report {
            Report::Started {
                id,
                dir,
                text,
                at_ms,
                ..
            } => Job::Start {
                id,
                run: NewRun {
                    text,
                    host: String::new(),
                    dir,
                    project: None,
                    session,
                    started_ms: at_ms,
                },
            },
            Report::Ended { id, exit, at_ms } => Job::End { id, exit, at_ms },
        });
    }

    /// Pass on a request about the history. Answered through `events`, or at once with an error.
    pub(crate) fn ask(&mut self, asker: Asker, request: WireRequest) -> Result<(), String> {
        let job = match request {
            WireRequest::SearchHistory(query) => Job::Search(asker, query),
            WireRequest::DeleteFromHistory { text } => {
                self.waiting
                    .retain(|job| !matches!(job, Job::Start { run, .. } if run.text == text));
                Job::Delete(asker, text)
            }
            WireRequest::ImportHistory { path } => match &self.settings {
                None => {
                    return Err(
                        "the daemon has not read `[history]` yet: open a window, or \
                                run `iskra reload-config`, which names an error in the config"
                            .to_string(),
                    );
                }
                Some(settings) if !settings.enabled => {
                    return Err("the history is turned off (`[history] enabled`)".to_string());
                }
                Some(settings) => Job::Import(asker, PathBuf::from(path), settings.clone()),
            },
            _ => return Err("not a request about the history".to_string()),
        };
        self.send(job);
        Ok(())
    }

    fn send(&self, job: Job) {
        if let Some((jobs, _)) = &self.thread {
            let _ = jobs.send(job);
        }
    }

    fn submit(&mut self, job: Job) {
        let Some(settings) = &self.settings else {
            push(&mut self.waiting, job);
            return;
        };
        if let Job::Start { run, .. } = &job
            && !is_kept(&run.text, settings)
        {
            return;
        }
        self.send(job);
    }
}

impl Drop for Recorder {
    /// Waits until everything is written.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
        if let Some((jobs, thread)) = self.thread.take() {
            drop(jobs);
            let _ = thread.join();
        }
    }
}

fn is_kept(text: &str, settings: &HistoryConfig) -> bool {
    settings.enabled
        && !text.trim().is_empty()
        && !text.starts_with(' ')
        && text.len() <= MAX_TEXT
        // It separates the fields of what a shell is told.
        && !text.contains('\0')
        && !deletes_from_history(text)
        && !settings.ignore.iter().any(|p| matches(p, text))
}

/// Whether `text` runs `iskra history delete`: it has the very text in it that is to be gone.
fn deletes_from_history(text: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.windows(3).any(|words| {
        words[1..] == ["history", "delete"]
            && words[0]
                .rsplit('/')
                .next()
                .is_some_and(|name| name == "iskra")
    })
}

struct Thread {
    writer: Writer,
    events: Sender<FromThread>,
    handle: LoopHandle<'static, Thread>,
    /// Done a batch at a time, between other work.
    imports: VecDeque<Importing>,
    /// When to try again to remove deleted text from the disk.
    erase_at: Option<Instant>,
    /// When to free the texts of the last search.
    forget_at: Option<Instant>,
    /// Shells that wait for an answer.
    asking: HashMap<ShellId, Asking>,
    next_shell: u64,
    /// The daemon ends.
    ended: bool,
}

struct Asking {
    stream: UnixStream,
    /// It was told that the search is open.
    told: bool,
}

struct Importing {
    asker: Asker,
    file: Import,
    settings: HistoryConfig,
    done: WireHistoryImport,
}

fn run_thread(
    listener: UnixListener,
    jobs: Channel<Job>,
    events: Sender<FromThread>,
    writer: Writer,
) -> io::Result<()> {
    let failed = |e: &dyn std::fmt::Display| io::Error::other(e.to_string());
    let mut event_loop: EventLoop<Thread> = EventLoop::try_new().map_err(|e| failed(&e))?;
    let handle = event_loop.handle();
    handle
        .insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, thread: &mut Thread| {
                while let Ok((stream, _)) = listener.accept() {
                    thread.take_report(stream);
                }
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| failed(&e))?;
    handle
        .insert_source(jobs, |event, _, thread: &mut Thread| match event {
            channel::Event::Msg(job) => thread.work(job),
            channel::Event::Closed => thread.ended = true,
        })
        .map_err(|e| failed(&e))?;
    let mut thread = Thread {
        writer,
        events,
        handle,
        imports: VecDeque::new(),
        erase_at: None,
        forget_at: None,
        asking: HashMap::new(),
        next_shell: 0,
        ended: false,
    };
    while !thread.ended {
        let timeout = if thread.imports.is_empty() {
            let next = [thread.erase_at, thread.forget_at];
            let next = next.into_iter().flatten().min();
            next.map(|at| at.saturating_duration_since(Instant::now()))
        } else {
            Some(Duration::ZERO)
        };
        event_loop
            .dispatch(timeout, &mut thread)
            .map_err(|e| failed(&e))?;
        thread.import_batch();
        if thread.erase_at.is_some_and(|at| at <= Instant::now())
            && let Err(e) = thread.erase()
        {
            log_line!("iskra-server: deleted commands may still be on the disk: {e}");
        }
        if thread.forget_at.is_some_and(|at| at <= Instant::now()) {
            thread.forget_at = None;
            thread.writer.forget();
        }
    }
    Ok(())
}

impl Thread {
    fn work(&mut self, job: Job) {
        match job {
            Job::Search(asker, query) => {
                match self.writer.search(query) {
                    Ok(answer) => {
                        let _ = self.events.send(FromThread::Found(asker, answer));
                    }
                    Err(e) => self.answer(asker, Err(e)),
                }
                self.forget_at = Some(Instant::now() + FORGET_AFTER);
            }
            Job::Import(asker, path, settings) => match Import::open(&path, &self.writer.host) {
                Ok(file) => self.imports.push_back(Importing {
                    asker,
                    file,
                    settings,
                    done: WireHistoryImport::default(),
                }),
                Err(e) => self.answer(asker, Err(e)),
            },
            Job::Delete(asker, text) => {
                let deleted = self.writer.delete(&text).map(|runs| {
                    let erased = if runs > 0 { self.erase() } else { Ok(()) };
                    match erased {
                        Ok(()) => WireReply::HistoryDeleted {
                            runs,
                            erased: self.erase_at.is_none(),
                        },
                        Err(e) => WireReply::Error {
                            message: format!("deleted, but it may still be on the disk: {e}"),
                        },
                    }
                });
                self.answer(asker, deleted);
            }
            Job::SearchOpen(shell) => {
                if let Some(asking) = self.asking.get_mut(&shell).filter(|a| !a.told) {
                    asking.told = true;
                    let _ = asking.stream.write_all(b"open\0");
                }
            }
            Job::AnswerShell(shell, answer) => {
                if let Some(Asking { mut stream, .. }) = self.asking.remove(&shell) {
                    let answer = match answer {
                        ShellAnswer::Take(text) => format!("take\0{text}\0"),
                        ShellAnswer::Cancelled => "cancelled\0".to_string(),
                        ShellAnswer::Nobody => String::new(),
                    };
                    // At once: half of it would be of no use.
                    let _ = stream.write_all(answer.as_bytes());
                    // Ends the watch of its other end, too.
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
            Job::Start { .. } | Job::End { .. } => self.writer.write(job),
        }
    }

    fn answer(&self, asker: Asker, reply: Result<WireReply, Error>) {
        let reply = reply.unwrap_or_else(|e| WireReply::Error {
            message: e.to_string(),
        });
        let _ = self.events.send(FromThread::Answer(asker, reply));
    }

    /// Remove what was deleted from the disk, or try again later if another daemon is reading. An
    /// error would come again, so then it is left to SQLite, which reuses the log.
    fn erase(&mut self) -> Result<(), Error> {
        self.erase_at = None;
        if !self.writer.history().and_then(History::erase_deleted)? {
            self.erase_at = Some(Instant::now() + ERASE_AGAIN);
        }
        Ok(())
    }

    /// Go on with the import that is under way.
    fn import_batch(&mut self) {
        let Some(import) = self.imports.front_mut() else {
            return;
        };
        let reply = match import.next(&mut self.writer) {
            Ok(false) => return,
            Ok(true) => Ok(WireReply::HistoryImported(import.done)),
            Err(e) => Err(e),
        };
        if let Some(import) = self.imports.pop_front() {
            self.answer(import.asker, reply);
        }
    }

    /// Read one report. A shell writes all of it at once, so it is almost always there already.
    fn take_report(&mut self, stream: UnixStream) {
        let mut incoming = Incoming::default();
        if stream.set_nonblocking(true).is_err() || self.read(&mut incoming, &stream) {
            return;
        }
        let source = Generic::new(stream, Interest::READ, Mode::Level);
        let _ = self
            .handle
            .insert_source(source, move |_, stream, thread: &mut Thread| {
                Ok(if thread.read(&mut incoming, stream) {
                    PostAction::Remove
                } else {
                    PostAction::Continue
                })
            });
    }

    /// Read what there is, and pass on what is whole. True when nothing more is to come.
    fn read(&mut self, incoming: &mut Incoming, stream: &UnixStream) -> bool {
        let ended = incoming.read(stream);
        if incoming.asked.is_none()
            && let Some(search) = ShellSearch::parse(&incoming.bytes)
        {
            // Hanging up is the answer that nobody can search.
            let (Ok(mut search), Ok(stream)) = (search, stream.try_clone()) else {
                return true;
            };
            search.project = project(&search.dir);
            let shell = ShellId(self.next_shell);
            self.next_shell += 1;
            let told = false;
            self.asking.insert(shell, Asking { stream, told });
            incoming.asked = Some(shell);
            let _ = self.events.send(FromThread::Pick(shell, search));
        }
        if !ended {
            return false;
        }
        if let Some(shell) = incoming.asked {
            if self.asking.remove(&shell).is_some() {
                let _ = self.events.send(FromThread::PickDropped(shell));
            }
        } else if (incoming.bytes.len() as u64) < MAX_REPORT
            && let Some(report) = Report::parse(&incoming.bytes)
        {
            let _ = self.events.send(FromThread::Report(report));
        }
        true
    }
}

#[derive(Default)]
struct Incoming {
    bytes: Vec<u8>,
    /// It was a search, and this shell waits for the answer.
    asked: Option<ShellId>,
}

impl Incoming {
    /// False while more may come.
    fn read(&mut self, stream: &UnixStream) -> bool {
        let room = MAX_REPORT.saturating_sub(self.bytes.len() as u64);
        let read = stream.take(room).read_to_end(&mut self.bytes);
        !read.is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock)
    }
}

/// Keeps the database, opened when there is something to write.
struct Writer {
    path: PathBuf,
    /// The name of this machine.
    host: String,
    history: Option<History>,
    /// Commands that have not ended, oldest first.
    running: VecDeque<(String, RunId, i64)>,
    /// Ends whose start is not here. It can come later, when the thread was held up between a
    /// shell's connecting and its writing. That of a command not to be kept never does.
    early: VecDeque<(String, i32, i64)>,
    /// What the shells called the runs they reported.
    ids: BTreeMap<RunId, String>,
    /// A newer iskra changed the format: nothing more is written.
    stopped: bool,
    complained: bool,
}

impl Writer {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            host: iskra_vt::host_name().unwrap_or_default(),
            history: None,
            running: VecDeque::new(),
            early: VecDeque::new(),
            ids: BTreeMap::new(),
            stopped: false,
            complained: false,
        }
    }

    fn write(&mut self, job: Job) {
        if self.stopped {
            return;
        }
        match self.try_write(job) {
            Ok(()) => self.complained = false,
            Err(e) => {
                self.stopped = matches!(e, Error::NewerFormat(_));
                if !std::mem::replace(&mut self.complained, true) {
                    log_line!(
                        "iskra-server: command history not written to {}: {e}",
                        self.path.display()
                    );
                }
            }
        }
    }

    /// Start anew when somebody has removed the file. The runs the old one had numbers for are not
    /// in the next.
    fn drop_removed(&mut self) {
        if self.history.as_ref().is_some_and(History::is_removed) {
            self.history = None;
            self.ids.clear();
            self.running.clear();
        }
    }

    fn history(&mut self) -> Result<&mut History, Error> {
        self.drop_removed();
        match &mut self.history {
            Some(history) => Ok(history),
            none => Ok(none.insert(History::open(&self.path)?)),
        }
    }

    fn forget(&mut self) {
        if let Some(history) = &mut self.history {
            history.forget();
        }
    }

    fn search(&mut self, query: WireHistoryQuery) -> Result<Answer, Error> {
        // Looking for something does not start a history.
        self.drop_removed();
        if self.history.is_none() && !self.path.exists() {
            return Ok(Answer::default());
        }
        let query = Query {
            words: query.words,
            scope: match query.scope {
                WireHistoryScope::Everything => Scope::Everything,
                WireHistoryScope::Dir(dir) => Scope::Dir(dir),
                WireHistoryScope::Session(session) => Scope::Session(session),
                WireHistoryScope::ProjectOf(dir) => match project(&dir) {
                    Some(project) => Scope::Project(project),
                    None => Scope::Dir(dir),
                },
            },
            failed: query.failed,
            every_run: query.every_run,
            limit: usize::try_from(query.limit).unwrap_or(usize::MAX),
            room: MAX_ANSWER,
        };
        let now = UNIX_EPOCH.elapsed().unwrap_or_default().as_millis();
        let results = self
            .history()?
            .search(&query, i64::try_from(now).unwrap_or(i64::MAX))?;
        let found = results.found.into_iter().map(|f| {
            let id = self.ids.get(&f.id).cloned();
            (entry(f), id)
        });
        Ok(Answer {
            found: found.collect(),
            cut: results.cut,
        })
    }

    fn delete(&mut self, text: &str) -> Result<u32, Error> {
        self.drop_removed();
        if self.history.is_none() && !self.path.exists() {
            return Ok(0);
        }
        self.history()?.delete(text)
    }

    fn try_write(&mut self, job: Job) -> Result<(), Error> {
        self.history()?;
        let Some(history) = &mut self.history else {
            return Ok(());
        };
        match job {
            Job::Start { id, mut run } => {
                run.project = project(&run.dir);
                run.host.clone_from(&self.host);
                let started = run.started_ms;
                let run = history.start(&run)?;
                if self.ids.len() >= MAX_FINDABLE {
                    self.ids.pop_first();
                }
                self.ids.insert(run, id.clone());
                match take(&mut self.early, &id) {
                    Some((_, exit, ended)) => history.end(run, outcome(started, ended, exit))?,
                    None => push(&mut self.running, (id, run, started)),
                }
            }
            Job::End { id, exit, at_ms } => match take(&mut self.running, &id) {
                Some((_, run, started)) => history.end(run, outcome(started, at_ms, exit))?,
                None => push(&mut self.early, (id, exit, at_ms)),
            },
            Job::Search(..)
            | Job::Import(..)
            | Job::Delete(..)
            | Job::SearchOpen(..)
            | Job::AnswerShell(..) => {}
        }
        Ok(())
    }
}

impl Importing {
    /// Take over the next batch. True when there was none left.
    fn next(&mut self, writer: &mut Writer) -> Result<bool, Error> {
        let Some(mut runs) = self.file.next_batch()? else {
            self.done.unusable = self.file.unusable;
            return Ok(true);
        };
        let read = runs.len();
        for run in &mut runs {
            let text = run.command.text.trim_end_matches('\n').len();
            run.command.text.truncate(text);
        }
        runs.retain(|run| is_kept(&run.command.text, &self.settings));
        let taken = writer.history()?.import(&runs)?;
        self.done.ignored += (read - runs.len()) as u64;
        self.done.added += taken.added;
        self.done.completed += taken.completed;
        self.done.known += taken.known;
        Ok(false)
    }
}

fn project(dir: &str) -> Option<String> {
    let project = project_of(Path::new(dir))?;
    project.into_os_string().into_string().ok()
}

fn entry(found: Found) -> WireHistoryEntry {
    let command = found.run.command;
    WireHistoryEntry {
        text: command.text,
        host: command.host,
        dir: Some(command.dir).filter(|dir| !dir.is_empty()),
        project: command.project,
        session: command.session,
        started_ms: Some(command.started_ms).filter(|&ms| ms != 0),
        duration_ms: found.run.outcome.map(|o| o.duration_ms),
        exit: found.run.outcome.map(|o| o.exit),
        runs: found.runs,
        score: found.score,
        output: None,
    }
}

fn outcome(started_ms: i64, ended_ms: i64, exit: i32) -> Outcome {
    Outcome {
        // The clock can have been set back meanwhile.
        duration_ms: ended_ms.saturating_sub(started_ms).max(0),
        exit,
    }
}

/// Take out the entry with this id.
fn take<A, B>(list: &mut VecDeque<(String, A, B)>, id: &str) -> Option<(String, A, B)> {
    let i = list.iter().position(|(other, ..)| other == id)?;
    list.remove(i)
}

fn push<T>(list: &mut VecDeque<T>, entry: T) {
    if list.len() >= MAX_WAITING {
        list.pop_front();
    }
    list.push_back(entry);
}

#[cfg(test)]
mod tests {
    use iskra_history::Run;
    use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
    use iskra_proto::{
        ClientMsg, RequestId, ServerMsg, WireReply, WireRequest, WireUiPromptKind, WireViewport,
    };

    use super::*;
    use crate::testing::{TestHome, TestServer, wait_until};

    fn ask(srv: &TestServer, msg: &ClientMsg) -> ServerMsg {
        let mut ctl = srv.connect();
        write_frame_blocking(&mut ctl, msg).expect("send");
        read_frame_blocking(&mut ctl).expect("read").expect("reply")
    }

    fn open(srv: &TestServer, name: &str, cwd: Option<&Path>, hidden: bool) -> PaneId {
        let request = WireRequest::NewSession {
            name: name.to_string(),
            cols: 100,
            rows: 24,
            cwd: cwd.map(|dir| dir.display().to_string()),
            start_cwd: None,
            command: Vec::new(),
            // Without a UTF-8 locale, zsh itself loses the letters that are not ASCII.
            env: vec![("LC_ALL".to_string(), "C.UTF-8".to_string())],
            pinned: false,
            hidden,
        };
        let id = RequestId(1);
        match ask(srv, &ClientMsg::Request { id, request }) {
            ServerMsg::Reply {
                reply: WireReply::PaneCreated { pane, .. },
                ..
            } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        }
    }

    fn type_text(srv: &TestServer, pane: PaneId, text: &str) {
        let msg = ClientMsg::SendText {
            pane,
            text: text.to_string(),
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
            require_agent: false,
        };
        assert_eq!(ask(srv, &msg), ServerMsg::Ok);
    }

    /// What is recorded, oldest first.
    fn runs(srv: &TestServer) -> Vec<Run> {
        if !srv.history_path().exists() {
            return Vec::new();
        }
        let query = Query {
            words: String::new(),
            scope: Scope::Everything,
            failed: false,
            every_run: true,
            limit: 100,
            room: usize::MAX,
        };
        // With the disk busy, the server can hold the database for longer than SQLite waits.
        let runs = wait_until("the history to be read", || {
            History::open(&srv.history_path())
                .and_then(|mut h| h.search(&query, 0))
                .map_err(|e| log_line!("the history cannot be read: {e}"))
                .ok()
        });
        runs.found.into_iter().rev().map(|f| f.run).collect()
    }

    fn texts(srv: &TestServer) -> Vec<String> {
        runs(srv).into_iter().map(|r| r.command.text).collect()
    }

    /// Wait until the command `text` has ended.
    fn wait_ended(srv: &TestServer, text: &str) -> Run {
        wait_until(&format!("{text:?} to be recorded with its end"), || {
            runs(srv)
                .into_iter()
                .find(|r| r.command.text == text && r.outcome.is_some())
        })
    }

    fn home() -> TestHome {
        TestHome::with(&[
            (
                ".zshrc",
                "setopt nounset ksh_arrays sh_word_split\nPS1='$ '\n\
                 alias print='print aliased' ll='true aliased'\n",
            ),
            ("repo/.git/HEAD", "ref: refs/heads/main\n"),
            ("repo/a dir/file", ""),
        ])
    }

    const PLUGIN: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../contrib/shell/iskra.plugin.zsh"
    );

    #[test]
    fn commands_are_recorded_as_typed_with_where_they_ran_and_how_they_ended() {
        let home = home();
        let repo = home.path().canonicalize().expect("home").join("repo");
        let dir = repo.join("a dir");
        let srv = TestServer::start_with_zsh(&home, "[history]\nignore = [\"*secret*\"]\n");
        let pane = open(&srv, "work", Some(&dir), false);

        type_text(&srv, pane, "ll 'zażółć  *'; (exit 3)\n");
        let run = wait_ended(&srv, "ll 'zażółć  *'; (exit 3)");
        assert_eq!(run.command.dir, dir.display().to_string());
        assert_eq!(run.command.project, Some(repo.display().to_string()));
        assert_eq!(run.command.session.as_deref(), Some("work"));
        assert_eq!(run.command.host, iskra_vt::host_name().unwrap_or_default());
        assert!(!run.command.host.is_empty());
        assert_eq!(run.outcome.expect("ended").exit, 3);
        let now = std::time::UNIX_EPOCH
            .elapsed()
            .expect("after 1970")
            .as_millis() as i64;
        let age = now - run.command.started_ms;
        assert!((0..10_000).contains(&age), "started {age} ms ago");

        type_text(&srv, pane, "for i in 1 2; do\nsleep 0.02\ndone\n");
        let run = wait_ended(&srv, "for i in 1 2; do\nsleep 0.02\ndone");
        let took = run.outcome.expect("ended").duration_ms;
        assert!((40..3000).contains(&took), "took {took} ms");

        // Not these. Nor what only looks like a command in the output.
        type_text(&srv, pane, " setopt hist_reduce_blanks\n");
        type_text(&srv, pane, " true  spaced\n");
        type_text(&srv, pane, "true secret\n");
        type_text(&srv, pane, "\n");
        type_text(
            &srv,
            pane,
            "true '\\e]133;C\\a'; printf '\\e]133;C\\adone\\n'\n",
        );
        type_text(&srv, pane, "cd /\n");
        type_text(&srv, pane, "true elsewhere\n");
        let run = wait_ended(&srv, "true elsewhere");
        assert_eq!((run.command.dir.as_str(), run.command.project), ("/", None));
        assert_eq!(
            texts(&srv)[2..],
            [
                "true '\\e]133;C\\a'; printf '\\e]133;C\\adone\\n'",
                "cd /",
                "true elsewhere"
            ]
        );
        assert_eq!(runs(&srv)[3].command.dir, dir.display().to_string());
    }

    #[test]
    fn a_shell_in_a_shell_has_its_own_runs_and_a_hidden_session_none() {
        // The inner one loads the plugin by its own .zshrc.
        let zshrc = format!("PS1='$ '\nsource '{PLUGIN}'\n");
        let home = TestHome::with(&[(".zshrc", &zshrc)]);
        let srv = TestServer::start_with_zsh(&home, "");
        let hidden = open(&srv, "agent", None, true);
        type_text(&srv, hidden, "true hidden; echo seen-$ISKRA_HISTORY-\n");
        srv.wait_capture_contains(hidden, "seen--");

        let pane = open(&srv, "work", None, false);
        type_text(&srv, pane, "zsh -i\n");
        type_text(&srv, pane, "(exit 4)\n");
        assert_eq!(wait_ended(&srv, "(exit 4)").outcome.expect("ended").exit, 4);
        assert_eq!(runs(&srv)[0].outcome, None, "the inner shell still runs");
        type_text(&srv, pane, "exit 5\n");
        assert_eq!(wait_ended(&srv, "zsh -i").outcome.expect("ended").exit, 5);
        assert_eq!(texts(&srv), ["zsh -i", "(exit 4)", "exit 5"]);
        assert_eq!(runs(&srv)[2].outcome, None);

        // The daemon that comes after it goes on in the same file.
        let mut srv = srv;
        srv.restart();
        let pane = open(&srv, "again", None, false);
        type_text(&srv, pane, "true later\n");
        wait_ended(&srv, "true later");
        assert_eq!(texts(&srv).len(), 4);
    }

    #[test]
    fn nothing_is_written_before_the_settings_are_known_or_when_turned_off() {
        let mut srv = TestServer::start_with_lua_config("return {}");
        let report = |bytes: &[u8]| {
            let socket = srv.socket().with_extension("history");
            let mut stream = wait_until("the history socket", || UnixStream::connect(&socket).ok());
            stream.write_all(bytes).expect("report");
            stream
        };
        // One that never says what it wants keeps nobody waiting.
        let silent = report(b"start\x001000\0x\0");
        drop(report(b"start\x001000\0a\0\0/\0true secret"));
        drop(report(b"end\x003500\0b\x007"));
        drop(report(b"start\x001000\0b\0\0/\0true kept"));
        drop(report(b"nonsense"));
        drop(report(b"start\x001000\0c\0\0/\0not UTF-8 \xff"));

        let mut cfg = iskra_config::Config::default();
        cfg.history.ignore = vec!["*secret".to_string()];
        let settings = |cfg: &iskra_config::Config| {
            let config = cfg.server_settings().to_wire();
            ask(
                &srv,
                &ClientMsg::ApplyServerConfig {
                    config,
                    announce: false,
                },
            )
        };
        settings(&cfg);
        // Its end was read first.
        let ended = Outcome {
            duration_ms: 2500,
            exit: 7,
        };
        assert_eq!(wait_ended(&srv, "true kept").outcome, Some(ended));
        assert_eq!(texts(&srv), ["true kept"]);

        cfg.history.enabled = false;
        settings(&cfg);
        drop(report(b"start\x001000\0d\0\0/\0true off"));
        drop(silent);
        srv.shut_down();
        assert_eq!(texts(&srv), ["true kept"]);
    }

    #[test]
    fn nothing_is_written_with_a_config_that_has_an_error_until_it_is_mended() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let ignore = "[history]\nignore = [\"*secret*\"]\n";
        let srv = TestServer::start_with_zsh(&home, &format!("{ignore}[terminal]\nshell = \n"));
        let pane = open(&srv, "work", None, false);
        type_text(&srv, pane, "print a-secret\nprint other\n");
        srv.wait_capture_contains(pane, "\nother");
        found(&srv, "", WireHistoryScope::Everything);
        assert!(!srv.history_path().exists() || texts(&srv).is_empty());

        std::fs::write(srv.config_path(), ignore).expect("write config");
        assert_eq!(ask(&srv, &ClientMsg::ReloadConfig), ServerMsg::Ok);
        type_text(&srv, pane, "print last\n");
        wait_ended(&srv, "print last");
        assert_eq!(texts(&srv), ["print other", "print last"]);
    }

    #[test]
    fn ctrl_r_still_works_after_the_completion_for_iskra() {
        let completion = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../contrib/shell/site-functions")
            .display()
            .to_string();
        let zshrc = format!(
            "PS1='$ '\nfpath=('{completion}' $fpath)\nautoload -Uz compinit && compinit -u\n"
        );
        let home = TestHome::with(&[(".zshrc", &zshrc)]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open(&srv, "work", None, false);
        srv.wait_capture_contains(pane, "$");
        type_text(&srv, pane, "iskra reload-con\t");
        srv.wait_capture_contains(pane, "iskra reload-config");
        type_text(&srv, pane, "\x15\x12");
        srv.wait_capture_contains(pane, "bck-i-search: _");
    }

    #[test]
    fn ctrl_r_is_zshs_own_search_without_a_window_and_another_programs_stays() {
        let zshrc = "PS1='$ '\nmine() { BUFFER='echo mine'; zle accept-line }\nzle -N mine\n\
             [[ $ISKRA_SESSION == bound ]] && bindkey '^R' mine\n";
        let home = TestHome::with(&[(".zshrc", zshrc)]);
        let srv = TestServer::start_with_zsh(&home, "");
        let bindings = "bindkey -M emacs '^R'; bindkey -M viins '^R'; print done\n";

        let pane = open(&srv, "work", None, false);
        type_text(&srv, pane, bindings);
        // Before the next prompt the terminal is not zsh's, and takes a Ctrl+R for itself.
        srv.wait_capture_contains(pane, "\"^R\" iskra-history\n\"^R\" iskra-history\ndone\n$");
        type_text(&srv, pane, "\x12");
        srv.wait_capture_contains(pane, "bck-i-search: _");
        type_text(&srv, pane, "print d\n");
        srv.wait_capture_contains(pane, "print done\n\"^R\" iskra-history");

        let bound = open(&srv, "bound", None, false);
        srv.wait_capture_contains(bound, "$");
        type_text(&srv, bound, "\x12");
        srv.wait_capture_contains(bound, "\nmine");

        // Bound in a .zshrc, it is there in a session that is not recorded, too.
        let hidden = open(&srv, "hidden", None, true);
        type_text(&srv, hidden, "bindkey '^R' iskra-history; print bound\n");
        srv.wait_capture_contains(hidden, "\nbound\n$");
        type_text(&srv, hidden, "\x12");
        srv.wait_capture_contains(hidden, "bck-i-search: _");
    }

    /// A window that shows the session `work`, and the next prompt it is asked to show or drop.
    fn window(srv: &TestServer) -> impl FnMut() -> ServerMsg + use<> {
        let mut window = srv.connect();
        let attach = ClientMsg::Attach {
            session: Some("work".to_string()),
            viewport: WireViewport::for_grid(80, 24, 10, 20),
        };
        write_frame_blocking(&mut window, &attach).expect("attach");
        move || loop {
            let msg = read_frame_blocking(&mut window)
                .expect("read")
                .expect("a prompt");
            if matches!(
                msg,
                ServerMsg::UiPromptRequest { .. } | ServerMsg::UiPromptCancel { .. }
            ) {
                return msg;
            }
        }
    }

    #[test]
    fn an_interrupted_shell_takes_its_search_along() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open(&srv, "work", None, false);
        type_text(&srv, pane, "print re''ady\n");
        srv.wait_capture_contains(pane, "\nready\n$");
        let mut next = window(&srv);

        // At a continuation prompt it is zsh's own.
        type_text(&srv, pane, "print 'one\n\x12");
        srv.wait_capture_contains(pane, "bck-i-search: _");
        type_text(&srv, pane, "\x07two'\n");
        // Only then does the terminal leave Ctrl+R to zsh.
        srv.wait_capture_contains(pane, "\none\ntwo\n$");

        type_text(&srv, pane, "\x12");
        let ServerMsg::UiPromptRequest { id, .. } = next() else {
            panic!("expected a prompt");
        };
        type_text(&srv, pane, "\x03");
        assert_eq!(next(), ServerMsg::UiPromptCancel { id });
        type_text(&srv, pane, "print al''ive\n");
        srv.wait_capture_contains(pane, "\nalive");
    }

    #[test]
    fn ctrl_r_is_zshs_own_search_with_the_history_turned_off() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let srv = TestServer::start_with_zsh(&home, "[history]\nenabled = false\n");
        let pane = open(&srv, "work", None, false);
        type_text(&srv, pane, "print re''ady\n");
        srv.wait_capture_contains(pane, "\nready\n$");
        let _window = window(&srv);
        type_text(&srv, pane, "\x12");
        srv.wait_capture_contains(pane, "bck-i-search: _");
    }

    #[test]
    fn a_search_that_makes_no_sense_leaves_no_shell_waiting() {
        let home = home();
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open(&srv, "work", None, false);
        let mut next = window(&srv);
        let socket = srv.socket().with_extension("history");
        let shell = |fields: &[u8]| {
            let mut shell = wait_until("the history socket", || UnixStream::connect(&socket).ok());
            shell.write_all(b"search\x001000\0").expect("ask");
            shell.write_all(fields).expect("ask");
            shell
        };
        for fields in [&b"\0/srv\0x\0"[..], b"one\0/srv\0x\0", b"1\0/srv\0a\0b\0"] {
            let mut answer = Vec::new();
            shell(fields).read_to_end(&mut answer).expect("read");
            assert!(answer.is_empty(), "{answer:?}");
        }
        // A line in another encoding is searched for.
        let mut fields = pane.0.to_string().into_bytes();
        fields.extend(b"\0/srv\0caf\xe9\0");
        let _waits = shell(&fields);
        let ServerMsg::UiPromptRequest { prompt, .. } = next() else {
            panic!("expected a prompt");
        };
        assert!(
            matches!(&prompt, WireUiPromptKind::History { words, .. } if words == "caf\u{fffd}"),
            "{prompt:?}"
        );
    }

    /// A window that shows the session `work`: the exit code and name of the next command that it
    /// hears has ended.
    fn finished(srv: &TestServer) -> impl FnMut() -> (Option<i32>, Option<String>) + use<> {
        let mut window = srv.connect();
        let attach = ClientMsg::Attach {
            session: Some("work".to_string()),
            viewport: WireViewport::for_grid(80, 24, 10, 20),
        };
        write_frame_blocking(&mut window, &attach).expect("attach");
        move || loop {
            if let ServerMsg::CommandFinished {
                exit_code, command, ..
            } = read_frame_blocking(&mut window)
                .expect("read")
                .expect("an end")
            {
                return (exit_code, command);
            }
        }
    }

    #[test]
    fn a_window_hears_the_name_of_a_command_that_is_recorded() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\niskra() { sleep 0.3 }\n")]);
        let srv = TestServer::start_with_zsh(&home, "[history]\nignore = [\"*secret*\"]\n");
        let pane = open(&srv, "work", None, false);
        srv.wait_capture_contains(pane, "$");
        let mut next = finished(&srv);
        for (typed, named) in [
            ("sleep 0.3; (exit 3)", true),
            ("sleep 0.3; : secret", false),
            (" sleep 0.3", false),
            ("iskra history delete x", false),
            ("sleep 0.3; : last", true),
        ] {
            type_text(&srv, pane, &format!("{typed}\n"));
            assert_eq!(next().1, named.then(|| typed.to_string()), "{typed}");
        }
    }

    #[test]
    fn a_window_does_not_hear_of_what_was_deleted_is_hidden_or_runs_in_a_full_screen_program() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open(&srv, "work", None, false);
        let hidden = open(&srv, "hidden", None, true);
        srv.wait_capture_contains(pane, "$");
        srv.wait_capture_contains(hidden, "$");
        let mut next = finished(&srv);

        type_text(&srv, hidden, "(exit 9); print do''ne\n");
        srv.wait_capture_contains(hidden, "\ndone");
        // A shell in it that marks its own command.
        let inner = "\\e]133;A\\a\\e]133;C\\a\\e]133;D;5\\a";
        let tui = format!("printf '\\e[?1049h{inner}\\e[?1049l'; sleep 0.3; (exit 2)");
        type_text(&srv, pane, &format!("{tui}\n"));
        assert_eq!(next(), (Some(2), Some(tui)));

        type_text(&srv, pane, "print sta''rted; read; : secret\n");
        srv.wait_capture_contains(pane, "\nstarted");
        let text = "print sta''rted; read; : secret".to_string();
        wait_until("the command to be recorded", || {
            texts(&srv).contains(&text).then_some(())
        });
        let delete = WireRequest::DeleteFromHistory { text };
        assert!(matches!(
            request(&srv, delete),
            WireReply::HistoryDeleted { runs: 1, .. }
        ));
        type_text(&srv, pane, "\n");
        assert_eq!(next(), (Some(0), None));
    }

    #[test]
    fn the_line_stays_when_the_answer_to_ctrl_r_is_cut_off() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
        let srv = TestServer::start_with_zsh(&home, "");
        let socket = home.path().join("cut-off");
        let listener = UnixListener::bind(&socket).expect("bind");
        let pane = open(&srv, "work", None, false);
        type_text(&srv, pane, &format!("ISKRA_HISTORY={}\n", socket.display()));
        let answered = std::thread::spawn(move || {
            for shell in listener.incoming() {
                let mut shell = shell.expect("accept");
                let mut start = [0; 6];
                if shell.read_exact(&mut start).is_ok() && &start == b"search" {
                    shell.write_all(b"take\0print ot").expect("answer");
                    return;
                }
            }
        });
        type_text(&srv, pane, "print mi''ne");
        srv.wait_capture_contains(pane, "$ print mi''ne");
        type_text(&srv, pane, "\x12");
        answered.join().expect("the search");
        type_text(&srv, pane, "\n");
        srv.wait_capture_contains(pane, "\nmine");
    }

    #[test]
    fn a_zshrc_with_other_options_can_load_the_plugin_and_keeps_its_hooks() {
        let zshrc = format!(
            "PS1='$ '\none() {{ : }}\ntwo() {{ : }}\npreexec_functions=(one two)\n\
             alias printf=false exec=false\nsetopt ksh_arrays nounset sh_glob err_return\n\
             bindkey -D emacs\nsource '{PLUGIN}'\nsetopt no_err_return\nIFS=.\nREPLY=kept\n"
        );
        let home = TestHome::with(&[(".zshrc", &zshrc)]);
        let toml = "[terminal]\nshell_integration = false\n";
        let srv = TestServer::start_with_zsh(&home, toml);
        let pane = open(&srv, "work", None, false);
        let screen = srv.wait_capture_contains(pane, "$");
        assert!(!screen.contains("keymap"), "{screen}");
        type_text(
            &srv,
            pane,
            "cd /; echo \"${preexec_functions[@]} $REPLY\"; false\n",
        );
        srv.wait_capture_contains(pane, "\none two _iskra_preexec kept");
        let text = "cd /; echo \"${preexec_functions[@]} $REPLY\"; false";
        assert_eq!(wait_ended(&srv, text).outcome.map(|o| o.exit), Some(1));
    }

    #[test]
    fn an_answer_that_would_not_fit_in_a_frame_has_the_first_entries() {
        let srv = TestServer::start();
        let run = |i: usize| Run {
            command: NewRun {
                text: format!("run {i}"),
                host: "here".to_string(),
                dir: format!("/{}", "x".repeat(100_000)),
                project: None,
                session: None,
                started_ms: 1,
            },
            outcome: None,
        };
        let many: Vec<Run> = (0..400).map(run).collect();
        History::open(&srv.history_path())
            .and_then(|mut h| h.import(&many))
            .expect("fill the history");
        let query = WireHistoryQuery {
            words: String::new(),
            scope: WireHistoryScope::Everything,
            failed: false,
            every_run: false,
            limit: 1000,
        };
        let WireReply::History { found, cut } = request(&srv, WireRequest::SearchHistory(query))
        else {
            panic!("expected what was found");
        };
        assert!(cut);
        assert!((200..400).contains(&found.len()), "{}", found.len());
    }

    #[test]
    fn an_end_is_named_after_its_own_command_once_the_settings_are_known() {
        let srv = TestServer::start_with_lua_config("return {}");
        let pane = open(&srv, "work", None, false);
        let mut next = finished(&srv);
        // A report is through once a later one of another connection has been written, or, as long
        // as nothing is, once the daemon has answered a search.
        let start = |id: &str, text: &str| {
            let socket = srv.socket().with_extension("history");
            let mut shell = wait_until("the history socket", || UnixStream::connect(&socket).ok());
            let report = format!("start\x001000\0{id}\0{}\0/\0{text}", pane.0);
            shell.write_all(report.as_bytes()).expect("report");
            drop(shell);
            for _ in 0..2 {
                found(&srv, "", WireHistoryScope::Everything);
            }
        };
        let mark = |mark: &str| type_text(&srv, pane, &format!("printf '\\033]133;{mark}\\007'\n"));

        start("a", "make early");
        mark("C;iskra=a");
        let mut cfg = iskra_config::Config::default();
        cfg.history.ignore = vec!["*secret".to_string()];
        let config = cfg.server_settings().to_wire();
        let announce = false;
        ask(&srv, &ClientMsg::ApplyServerConfig { config, announce });
        mark("D;1");
        assert_eq!(next(), (Some(1), Some("make early".to_string())));

        // Another shell takes over, and marks only prompts and ends.
        start("b", "exec bash");
        mark("C;iskra=b");
        mark("A");
        mark("D;2");
        // One that marks starts, but has no name for them.
        mark("C");
        mark("D;3");
        assert_eq!(next(), (Some(3), None), "the end before has no start");
    }

    #[test]
    fn a_split_from_the_history_has_its_command_on_the_line_with_a_plugin_of_the_user() {
        let plugin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contrib/shell");
        let zshrc = format!("PS1='$ '\nsource '{}/iskra.plugin.zsh'\n", plugin.display());
        let home = TestHome::with(&[(".zshrc", &zshrc)]);
        for toml in ["", "[terminal]\nshell_integration = false\n"] {
            let srv = TestServer::start_with_zsh(&home, toml);
            let request = WireRequest::NewSession {
                name: "work".to_string(),
                cols: 100,
                rows: 24,
                cwd: None,
                start_cwd: None,
                command: Vec::new(),
                env: vec![("ISKRA_PREFILL".to_string(), "print one".to_string())],
                pinned: false,
                hidden: false,
            };
            let WireReply::PaneCreated { pane, .. } = self::request(&srv, request) else {
                panic!("expected a pane");
            };
            srv.wait_capture_contains(pane, "$ print one");
            type_text(&srv, pane, "-${ISKRA_PREFILL-gone}\n");
            srv.wait_capture_contains(pane, "\none-gone");
        }
    }

    #[test]
    fn a_command_that_deletes_from_the_history_is_not_in_it() {
        let home = TestHome::with(&[(".zshrc", "PS1='$ '\niskra() { true }\n")]);
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open(&srv, "work", None, false);
        type_text(&srv, pane, "iskra history delete 'curl hunter2'\n");
        type_text(&srv, pane, "LC_ALL=C ./bin/iskra  history delete hunter2\n");
        type_text(&srv, pane, "iskra history deleted\n");
        wait_ended(&srv, "iskra history deleted");
        let texts: Vec<String> = runs(&srv).into_iter().map(|r| r.command.text).collect();
        assert_eq!(texts, ["iskra history deleted"]);
    }

    #[test]
    fn a_shell_that_no_longer_waits_takes_its_search_along() {
        let home = home();
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open(&srv, "work", None, false);
        let mut next = window(&srv);
        let socket = srv.socket().with_extension("history");
        let shell = |line: &str| {
            let mut shell = wait_until("the history socket", || UnixStream::connect(&socket).ok());
            let search = format!("search\x001000\0{}\0/srv\0{line}\0", pane.0);
            shell.write_all(search.as_bytes()).expect("ask");
            shell
        };
        let first = shell("one\ntwo");
        let mut second = shell("");
        let ServerMsg::UiPromptRequest { id, prompt } = next() else {
            panic!("expected a prompt");
        };
        let want = WireUiPromptKind::History {
            pane,
            session: "work".to_string(),
            dir: "/srv".to_string(),
            project: None,
            words: "one\ntwo".to_string(),
        };
        assert_eq!(prompt, want);
        // The one after it had to wait, and is shown now.
        drop(first);
        assert_eq!(next(), ServerMsg::UiPromptCancel { id });
        assert!(matches!(next(), ServerMsg::UiPromptRequest { .. }));
        drop(next);
        let mut answer = String::new();
        second.read_to_string(&mut answer).expect("read");
        assert_eq!(answer, "cancelled\0");
    }

    fn request(srv: &TestServer, request: WireRequest) -> WireReply {
        let id = RequestId(1);
        match ask(srv, &ClientMsg::Request { id, request }) {
            ServerMsg::Reply { reply, .. } => reply,
            other => panic!("expected a reply, got {other:?}"),
        }
    }

    fn found(srv: &TestServer, words: &str, scope: WireHistoryScope) -> Vec<String> {
        let query = WireHistoryQuery {
            words: words.to_string(),
            scope,
            failed: false,
            every_run: false,
            limit: 10,
        };
        match request(srv, WireRequest::SearchHistory(query)) {
            WireReply::History { found, .. } => found.into_iter().map(|e| e.text).collect(),
            other => panic!("expected History, got {other:?}"),
        }
    }

    #[test]
    fn a_history_whose_file_is_removed_starts_anew() {
        let home = home();
        let srv = TestServer::start_with_zsh(&home, "");
        let pane = open(&srv, "work", None, false);
        type_text(&srv, pane, "true before\n");
        wait_ended(&srv, "true before");
        let recorded = |words: &str| found(&srv, words, WireHistoryScope::Everything);
        assert_eq!(recorded("true"), ["true before"]);
        std::fs::remove_file(srv.history_path()).expect("remove");
        assert!(recorded("true").is_empty());
        assert!(!srv.history_path().exists());
        type_text(&srv, pane, "true after\n");
        wait_ended(&srv, "true after");
        assert_eq!(texts(&srv), ["true after"]);
        assert_eq!(recorded("true"), ["true after"]);
    }

    #[test]
    fn what_was_typed_and_imported_is_found_until_it_is_deleted() {
        let home = home();
        let srv = TestServer::start_with_zsh(&home, "[history]\nignore = [\"*secret*\"]\n");
        let everything = || WireHistoryScope::Everything;
        assert!(found(&srv, "", everything()).is_empty());
        assert!(!srv.history_path().exists(), "a search starts no history");

        let repo = home.path().join("repo/a dir");
        let pane = open(&srv, "work", Some(&repo), false);
        type_text(&srv, pane, "true checkout main\n");
        wait_ended(&srv, "true checkout main");

        // More than a batch, with a command typed meanwhile.
        let old = home.path().join("old");
        let mut lines: String = (0..3000)
            .map(|n| format!(": {}:0;old command {n}\n", 1_600_000_000 + n))
            .collect();
        lines += ": 1600009999:0;a secret\n: 1600009999:0; spaced\n";
        std::fs::write(&old, lines).expect("write");
        let import = || WireRequest::ImportHistory {
            path: old.display().to_string(),
        };
        let want = |added, known| {
            WireReply::HistoryImported(WireHistoryImport {
                added,
                completed: 0,
                known,
                ignored: 2,
                unusable: 0,
            })
        };
        std::thread::scope(|scope| {
            let importing = scope.spawn(|| request(&srv, import()));
            type_text(&srv, pane, "true meanwhile\n");
            wait_ended(&srv, "true meanwhile");
            assert_eq!(importing.join().expect("import"), want(3000, 0));
        });
        assert_eq!(request(&srv, import()), want(0, 3000));
        let missing = request(
            &srv,
            WireRequest::ImportHistory {
                path: "/nonexistent".to_string(),
            },
        );
        assert!(matches!(missing, WireReply::Error { .. }), "{missing:?}");

        assert_eq!(found(&srv, "tcm", everything()), ["true checkout main"]);
        assert_eq!(found(&srv, "'2999", everything()), ["old command 2999"]);
        assert_eq!(found(&srv, "", everything()).len(), 10);
        // From another directory of the same repository.
        let elsewhere = home.path().join("repo").display().to_string();
        assert_eq!(
            found(&srv, "", WireHistoryScope::ProjectOf(elsewhere)),
            ["true meanwhile", "true checkout main"]
        );
        // Outside a repository it is the directory.
        let outside = home.path().join("bin").display().to_string();
        assert!(found(&srv, "", WireHistoryScope::ProjectOf(outside)).is_empty());

        let delete = || WireRequest::DeleteFromHistory {
            text: "true checkout main".to_string(),
        };
        let deleted = |runs| WireReply::HistoryDeleted { runs, erased: true };
        assert_eq!(request(&srv, delete()), deleted(1));
        assert_eq!(request(&srv, delete()), deleted(0));
        assert!(found(&srv, "tcm", everything()).is_empty());
    }
}
