//! The history of shell commands (ADR-0038): what ran, where, for how long and how it ended, in a
//! SQLite database that every daemon of the user writes to.
//!
//! Blocking, so the daemon has a thread for it. Knows nothing about IPC or panes.

// Linked by the daemon, where a panic ends every session (ADR-0017).
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

mod ignore;
mod project;

use std::fmt;
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};

pub use ignore::matches;
pub use project::project_of;

/// The number of the format, in `user_version`. Raised only by a change that older builds would
/// misread; a column added with a default is not one.
const FORMAT: i64 = 1;

/// How long to wait for another daemon that is writing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

const SCHEMA: &str = "
CREATE TABLE commands(
    id INTEGER PRIMARY KEY,
    text TEXT NOT NULL UNIQUE
);
CREATE TABLE places(
    id INTEGER PRIMARY KEY,
    dir TEXT NOT NULL,
    project TEXT
);
-- A UNIQUE constraint would let a directory without a project in again and again.
CREATE UNIQUE INDEX place ON places(dir, ifnull(project, ''));
CREATE TABLE runs(
    id INTEGER PRIMARY KEY,
    command INTEGER NOT NULL REFERENCES commands(id),
    place INTEGER NOT NULL REFERENCES places(id),
    session TEXT,
    started INTEGER NOT NULL,
    ms INTEGER,
    exit INTEGER
);
CREATE INDEX runs_by_place ON runs(place, command, started, exit);
CREATE INDEX runs_by_command ON runs(command, started);
";

#[derive(Debug)]
pub enum Error {
    /// A newer iskra changed the database. This one must leave it alone.
    NewerFormat(i64),
    Io(io::Error),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NewerFormat(n) => write!(f, "written by a newer version of iskra (format {n})"),
            Self::Io(e) => e.fmt(f),
            Self::Sqlite(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

/// A command that starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRun {
    /// As typed.
    pub text: String,
    pub dir: String,
    /// See [`project_of`].
    pub project: Option<String>,
    pub session: Option<String>,
    /// Milliseconds since 1970.
    pub started_ms: i64,
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub duration_ms: i64,
    pub exit: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub command: NewRun,
    /// `None` while it runs, and when its end was never seen (`exit`, a closed pane).
    pub outcome: Option<Outcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RunId(i64);

/// An open history.
pub struct History(Connection);

impl History {
    /// Open the database at `path`, or create it, readable by the user only.
    pub fn open(path: &Path) -> Result<Self, Error> {
        if let Some(dir) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        // SQLite gives the files it puts beside this one the same mode.
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)?;
        let mut db = Connection::open(path)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        use_write_ahead_log(&db)?;
        db.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA secure_delete = ON;")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if format(&tx)? == 0 {
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", FORMAT)?;
        }
        check_format(&tx)?;
        tx.commit()?;
        Ok(Self(db))
    }

    /// Record that a command starts.
    pub fn start(&mut self, run: &NewRun) -> Result<RunId, Error> {
        let tx = self.write()?;
        tx.execute(
            "INSERT OR IGNORE INTO commands(text) VALUES (?1)",
            [&run.text],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO places(dir, project) VALUES (?1, ?2)",
            params![run.dir, run.project],
        )?;
        tx.execute(
            "INSERT INTO runs(command, place, session, started) VALUES (
                (SELECT id FROM commands WHERE text = ?1),
                (SELECT id FROM places WHERE dir = ?2 AND ifnull(project, '') = ifnull(?3, '')),
                ?4, ?5)",
            params![run.text, run.dir, run.project, run.session, run.started_ms],
        )?;
        let id = RunId(tx.last_insert_rowid());
        tx.commit()?;
        Ok(id)
    }

    /// Record how it ended. Nothing happens if the run was deleted meanwhile.
    pub fn end(&mut self, RunId(id): RunId, outcome: Outcome) -> Result<(), Error> {
        let tx = self.write()?;
        tx.execute(
            "UPDATE runs SET ms = ?2, exit = ?3 WHERE id = ?1",
            params![id, outcome.duration_ms, outcome.exit],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The last `limit` runs, newest first.
    pub fn latest(&self, limit: u32) -> Result<Vec<Run>, Error> {
        let mut query = self.0.prepare(
            "SELECT text, dir, project, session, started, ms, exit
             FROM runs JOIN commands ON commands.id = command JOIN places ON places.id = place
             ORDER BY runs.id DESC LIMIT ?1",
        )?;
        let runs = query.query_map([limit], |row| {
            let ended: (Option<i64>, Option<i32>) = (row.get(5)?, row.get(6)?);
            Ok(Run {
                command: NewRun {
                    text: row.get(0)?,
                    dir: row.get(1)?,
                    project: row.get(2)?,
                    session: row.get(3)?,
                    started_ms: row.get(4)?,
                },
                outcome: match ended {
                    (Some(duration_ms), Some(exit)) => Some(Outcome { duration_ms, exit }),
                    _ => None,
                },
            })
        })?;
        Ok(runs.collect::<Result<_, _>>()?)
    }

    /// A newer daemon can change the database while this one has it open, so every write looks.
    fn write(&mut self) -> Result<Transaction<'_>, Error> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_format(&tx)?;
        Ok(tx)
    }
}

/// SQLite does not wait for another connection here, whatever `busy_timeout` says. It matters
/// once, when two daemons create the database at the same time.
fn use_write_ahead_log(db: &Connection) -> Result<(), Error> {
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        match db.execute_batch("PRAGMA journal_mode = WAL;") {
            Err(e)
                if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            done => return Ok(done?),
        }
    }
}

fn format(db: &Connection) -> Result<i64, Error> {
    let found = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .optional()?;
    Ok(found.unwrap_or(0))
}

fn check_format(db: &Connection) -> Result<(), Error> {
    match format(db)? {
        FORMAT => Ok(()),
        other => Err(Error::NewerFormat(other)),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    /// A directory of a test, removed when dropped.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("iskra-history-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create");
            Self(dir.canonicalize().expect("real path"))
        }

        fn db(&self) -> PathBuf {
            self.0.join("state/history.db")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run(text: &str, project: Option<&str>) -> NewRun {
        NewRun {
            text: text.to_string(),
            dir: "/src/app".to_string(),
            project: project.map(str::to_string),
            session: Some("work".to_string()),
            started_ms: 1_700_000_000_000,
        }
    }

    fn count(path: &Path, table: &str) -> i64 {
        Connection::open(path)
            .and_then(|db| db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)))
            .expect("count")
    }

    #[test]
    fn runs_of_two_daemons_are_kept_apart_and_come_back_after_reopening() {
        let dir = Dir::new();
        let (mut one, mut other) = (
            History::open(&dir.db()).expect("open"),
            History::open(&dir.db()).expect("open again"),
        );
        let failed = Outcome {
            duration_ms: 1200,
            exit: 101,
        };
        let first = one.start(&run("cargo test", Some("/src"))).expect("start");
        let second = other.start(&run("cargo test", None)).expect("start");
        other.start(&run("cargo test", None)).expect("start");
        assert_ne!(first, second);
        one.end(first, failed).expect("end");
        drop((one, other));

        let runs = History::open(&dir.db())
            .and_then(|h| h.latest(10))
            .expect("read");
        let of = |project, outcome| Run {
            command: run("cargo test", project),
            outcome,
        };
        assert_eq!(
            runs,
            [
                of(None, None),
                of(None, None),
                of(Some("/src"), Some(failed))
            ]
        );
        assert_eq!(count(&dir.db(), "commands"), 1);
        assert_eq!(count(&dir.db(), "places"), 2);
    }

    #[test]
    fn daemons_that_create_it_at_the_same_time_wait_for_each_other() {
        for _ in 0..20 {
            let dir = Dir::new();
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        History::open(&dir.db())
                            .and_then(|mut h| h.start(&run("ls", None)))
                            .expect("record")
                    });
                }
            });
            assert_eq!(count(&dir.db(), "runs"), 4);
        }
    }

    #[test]
    fn only_the_user_can_read_it() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        history.start(&run("ls", None)).expect("start");
        let mut names = Vec::new();
        for entry in dir.db().parent().expect("parent").read_dir().expect("list") {
            let entry = entry.expect("entry");
            let mode = entry.metadata().expect("metadata").permissions().mode();
            assert_eq!(mode & 0o077, 0, "{:?}", entry.file_name());
            names.push(entry.file_name());
        }
        assert!(names.iter().any(|n| n == "history.db-wal"), "{names:?}");
    }

    #[test]
    fn a_format_raised_by_a_newer_daemon_stops_the_older_one() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        history.start(&run("ls", None)).expect("start");
        Connection::open(dir.db())
            .and_then(|db| db.pragma_update(None, "user_version", 9))
            .expect("raise");
        let refused = |r: Result<(), Error>| matches!(r, Err(Error::NewerFormat(9)));
        assert!(refused(history.start(&run("pwd", None)).map(drop)));
        assert!(refused(History::open(&dir.db()).map(drop)));
        assert_eq!(count(&dir.db(), "runs"), 1);
    }

    #[test]
    fn ignore_patterns_cover_the_whole_text() {
        for (pattern, text, want) in [
            ("ls", "ls", true),
            ("ls", "ls -l", false),
            ("ls*", "ls -l", true),
            ("*token*", "export GH_TOKEN=x token\nnext", true),
            ("*a*b", "xaab ab", true),
            ("*a*b", "xaab a", false),
            ("c?", "cż", true),
            ("c?", "c", false),
            ("", "", true),
            ("", "x", false),
            ("**", "", true),
        ] {
            assert_eq!(matches(pattern, text), want, "{pattern:?} on {text:?}");
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
            .args(["-c", "protocol.file.allow=always"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    #[test]
    fn worktrees_belong_to_their_repository_and_submodules_to_themselves() {
        let Dir(root) = &Dir::new();
        for name in ["app", "lib"] {
            std::fs::create_dir(root.join(name)).expect("create");
            git(&root.join(name), &["init", "-q"]);
            git(
                &root.join(name),
                &["commit", "-q", "--allow-empty", "-m", "first"],
            );
        }
        let app = root.join("app");
        git(&app, &["worktree", "add", "-q", "../tree"]);
        git(&app, &["submodule", "--quiet", "add", "../lib", "vendor"]);
        git(root, &["clone", "-q", "--bare", "app", "bare.git"]);
        git(
            &root.join("bare.git"),
            &["worktree", "add", "-q", "-b", "x", "../of-bare"],
        );
        for dir in ["app/src", "tree/src", "plain"] {
            std::fs::create_dir_all(root.join(dir)).expect("create");
        }
        std::os::unix::fs::symlink(&app, root.join("link")).expect("link");

        for (dir, project) in [
            ("app/src", Some("app")),
            ("tree/src", Some("app")),
            ("link/src", Some("app")),
            ("app/vendor", Some("app/vendor")),
            ("of-bare", Some("bare.git")),
            ("app/src/deleted/since", Some("app")),
            ("plain", None),
        ] {
            assert_eq!(
                project_of(&root.join(dir)),
                project.map(|p| root.join(p)),
                "{dir}"
            );
        }
    }
}
