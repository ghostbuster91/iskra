//! Records the commands typed in the shells of panes (ADR-0038).
//!
//! `contrib/shell/iskra.plugin.zsh` reports each one on a socket beside the daemon's own. A thread
//! reads it and hands the reports to the event loop, which knows the sessions and the settings.
//! What is to be kept goes back to the thread, the only one that touches the database: the event
//! loop never waits for a disk.

use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use calloop::channel::{self, Channel, Sender};
use calloop::generic::Generic;
use calloop::{EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction};
use iskra_config::HistoryConfig;
use iskra_history::{Error, History, NewRun, Outcome, RunId, matches, project_of};
use iskra_proto::PaneId;

/// The longest command that is kept, in bytes. The plugin does not send much longer ones.
const MAX_TEXT: usize = 16 * 1024;

/// A report also has a directory in it. One that is longer is not from the plugin.
const MAX_REPORT: u64 = 128 * 1024;

/// Reports kept until a client has sent the settings of a `config.lua`, commands whose end is
/// awaited, and ends whose start is. The oldest make room.
const MAX_WAITING: usize = 1000;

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

/// What the thread is to write down.
enum Job {
    Start {
        id: String,
        /// Without the project, which the thread looks up.
        run: NewRun,
    },
    End {
        id: String,
        exit: i32,
        at_ms: i64,
    },
}

/// The event loop's side of the history.
pub(crate) struct Recorder {
    socket: PathBuf,
    /// `None`: not known yet, a client has to send those of a `config.lua`.
    settings: Option<HistoryConfig>,
    waiting: VecDeque<Job>,
    thread: Option<(Sender<Job>, JoinHandle<()>)>,
}

impl Recorder {
    /// Listen for reports beside the daemon's `socket` and keep them in `database`. Each comes
    /// back through `reports`.
    pub(crate) fn start(
        socket: &Path,
        database: PathBuf,
        settings: Option<HistoryConfig>,
        reports: Sender<Report>,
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
                if let Err(e) = run_thread(listener, rx, reports, Writer::new(database)) {
                    eprintln!("iskra-server: no command history: {e}");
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

    pub(crate) fn set_settings(&mut self, settings: HistoryConfig) {
        self.settings = Some(settings);
        for job in std::mem::take(&mut self.waiting) {
            self.submit(job);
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
                    dir,
                    project: None,
                    session,
                    started_ms: at_ms,
                },
            },
            Report::Ended { id, exit, at_ms } => Job::End { id, exit, at_ms },
        });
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
        if let Some((jobs, _)) = &self.thread {
            let _ = jobs.send(job);
        }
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
        && !settings.ignore.iter().any(|p| matches(p, text))
}

struct Thread {
    writer: Writer,
    reports: Sender<Report>,
    handle: LoopHandle<'static, Thread>,
    signal: LoopSignal,
}

fn run_thread(
    listener: UnixListener,
    jobs: Channel<Job>,
    reports: Sender<Report>,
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
            channel::Event::Msg(job) => thread.writer.write(job),
            channel::Event::Closed => thread.signal.stop(),
        })
        .map_err(|e| failed(&e))?;
    let mut thread = Thread {
        writer,
        reports,
        handle,
        signal: event_loop.get_signal(),
    };
    event_loop
        .run(None, &mut thread, |_| {})
        .map_err(|e| failed(&e))
}

impl Thread {
    /// Read one report. A shell writes all of it at once, so it is almost always there already.
    fn take_report(&mut self, stream: UnixStream) {
        let mut report = Incoming::default();
        if stream.set_nonblocking(true).is_err() || report.read(&stream, &self.reports) {
            return;
        }
        let source = Generic::new(stream, Interest::READ, Mode::Level);
        let _ = self
            .handle
            .insert_source(source, move |_, stream, thread: &mut Thread| {
                Ok(if report.read(stream, &thread.reports) {
                    PostAction::Remove
                } else {
                    PostAction::Continue
                })
            });
    }
}

#[derive(Default)]
struct Incoming {
    bytes: Vec<u8>,
}

impl Incoming {
    /// Read what there is, and pass the report on when it is whole. False while more may come.
    fn read(&mut self, stream: &UnixStream, reports: &Sender<Report>) -> bool {
        let room = MAX_REPORT.saturating_sub(self.bytes.len() as u64);
        match stream.take(room).read_to_end(&mut self.bytes) {
            Ok(_) if (self.bytes.len() as u64) < MAX_REPORT => {
                if let Some(report) = Report::parse(&self.bytes) {
                    let _ = reports.send(report);
                }
                true
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
            _ => true,
        }
    }
}

/// Keeps the database, opened when there is something to write.
struct Writer {
    path: PathBuf,
    history: Option<History>,
    /// Commands that have not ended, oldest first.
    running: VecDeque<(String, RunId, i64)>,
    /// Ends whose start is not here. It can come later, when the thread was held up between a
    /// shell's connecting and its writing. That of a command not to be kept never does.
    early: VecDeque<(String, i32, i64)>,
    /// A newer iskra changed the format: nothing more is written.
    stopped: bool,
    complained: bool,
}

impl Writer {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            history: None,
            running: VecDeque::new(),
            early: VecDeque::new(),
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
                    eprintln!(
                        "iskra-server: command history not written to {}: {e}",
                        self.path.display()
                    );
                }
            }
        }
    }

    fn try_write(&mut self, job: Job) -> Result<(), Error> {
        let history = match &mut self.history {
            Some(history) => history,
            none => none.insert(History::open(&self.path)?),
        };
        match job {
            Job::Start { id, mut run } => {
                run.project = project_of(Path::new(&run.dir))
                    .and_then(|project| project.into_os_string().into_string().ok());
                let started = run.started_ms;
                let run = history.start(&run)?;
                match take(&mut self.early, &id) {
                    Some((_, exit, ended)) => history.end(run, outcome(started, ended, exit))?,
                    None => push(&mut self.running, (id, run, started)),
                }
            }
            Job::End { id, exit, at_ms } => match take(&mut self.running, &id) {
                Some((_, run, started)) => history.end(run, outcome(started, at_ms, exit))?,
                None => push(&mut self.early, (id, exit, at_ms)),
            },
        }
        Ok(())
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
    use std::io::Write;

    use iskra_history::Run;
    use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
    use iskra_proto::{ClientMsg, RequestId, ServerMsg, WireReply, WireRequest};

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
        };
        assert_eq!(ask(srv, &msg), ServerMsg::Ok);
    }

    /// What is recorded, oldest first.
    fn runs(srv: &TestServer) -> Vec<Run> {
        if !srv.history_path().exists() {
            return Vec::new();
        }
        let mut runs = History::open(&srv.history_path())
            .and_then(|h| h.latest(100))
            .expect("read the history");
        runs.reverse();
        runs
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
        type_text(&srv, pane, " true spaced\n");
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
        let home = home();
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
}
