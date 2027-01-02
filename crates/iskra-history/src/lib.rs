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
mod import;
mod project;
mod search;

use std::fmt;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};

pub use ignore::matches;
pub use import::Import;
pub use project::{main_checkout_of, project_of};
pub use search::{Found, Query, Results, Scope};

/// The number of the format, in `user_version`. Raised only by a change that older builds would
/// misread; a column added with a default is not one.
const FORMAT: i64 = 1;

/// How long to wait for another daemon that is writing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// The same when it can be tried again later.
const ERASE_TIMEOUT: Duration = Duration::from_millis(100);

const SCHEMA: &str = "
CREATE TABLE commands(
    id INTEGER PRIMARY KEY,
    text TEXT NOT NULL UNIQUE
);
CREATE TABLE places(
    id INTEGER PRIMARY KEY,
    host TEXT NOT NULL,
    dir TEXT NOT NULL,
    project TEXT
);
-- A UNIQUE constraint would let a directory without a project in again and again.
CREATE UNIQUE INDEX place ON places(dir, host, ifnull(project, ''));
CREATE TABLE runs(
    -- Never used again after a run was deleted, which can still be running.
    id INTEGER PRIMARY KEY AUTOINCREMENT,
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
    /// The name of the machine it ran on.
    pub host: String,
    /// Empty when it is not known, as in an imported history.
    pub dir: String,
    /// See [`project_of`].
    pub project: Option<String>,
    pub session: Option<String>,
    /// Milliseconds since 1970, or 0 when it is not known.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(i64);

/// What became of imported runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Imported {
    pub added: u64,
    /// Were here without a directory.
    pub completed: u64,
    /// Were here already.
    pub known: u64,
}

/// An open history.
pub struct History {
    db: Connection,
    /// The file, by device and inode.
    path: PathBuf,
    file: (u64, u64),
    /// Of the last searches.
    candidates: Vec<search::Candidates>,
    /// Something was deleted since the database was written anew.
    deleted: bool,
}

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
        // `VACUUM` makes a temporary copy, which is not to be on another disk.
        db.execute_batch(
            "PRAGMA synchronous = NORMAL; PRAGMA secure_delete = ON; PRAGMA temp_store = MEMORY;",
        )?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if format(&tx)? == 0 {
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", FORMAT)?;
        }
        check_format(&tx)?;
        tx.commit()?;
        Ok(Self {
            db,
            path: path.to_path_buf(),
            file: file_at(path)?,
            candidates: Vec::new(),
            deleted: false,
        })
    }

    /// Whether somebody has removed the file, or put another in its place. What is written then is
    /// lost.
    pub fn is_removed(&self) -> bool {
        file_at(&self.path).ok() != Some(self.file)
    }

    /// Record that a command starts.
    pub fn start(&mut self, run: &NewRun) -> Result<RunId, Error> {
        let tx = self.write()?;
        let id = insert(&tx, run)?;
        tx.commit()?;
        Ok(id)
    }

    /// Record how it ended. Nothing happens if the run was deleted meanwhile.
    pub fn end(&mut self, id: RunId, outcome: Outcome) -> Result<(), Error> {
        let tx = self.write()?;
        set_outcome(&tx, id, outcome)?;
        tx.commit()?;
        Ok(())
    }

    /// Take over runs of another history. One that is here already, the same text started in the
    /// same second or the one next to it, is not added again, but gets the directory and the
    /// outcome it did not have. Those without a time are in the order they came in last.
    pub fn import(&mut self, runs: &[Run]) -> Result<Imported, Error> {
        let tx = self.write()?;
        let mut done = Imported::default();
        for run in runs {
            match same_run(&tx, &run.command)? {
                None => {
                    let id = insert(&tx, &run.command)?;
                    if let Some(outcome) = run.outcome {
                        set_outcome(&tx, id, outcome)?;
                    }
                    done.added += 1;
                }
                Some(same) => {
                    let new_dir = same.dir.is_empty() && !run.command.dir.is_empty();
                    if new_dir {
                        let place = place(&tx, &run.command)?;
                        tx.execute(
                            "UPDATE runs SET place = ?2 WHERE id = ?1",
                            [same.id.0, place],
                        )?;
                    }
                    let outcome = run
                        .outcome
                        .filter(|_| new_dir || (!same.ended && same.dir == run.command.dir));
                    if let Some(outcome) = outcome {
                        set_outcome(&tx, same.id, outcome)?;
                    }
                    if new_dir || outcome.is_some() {
                        done.completed += 1;
                    } else {
                        done.known += 1;
                        if run.command.started_ms == 0 && same.started_ms == 0 {
                            move_to_end(&tx, same.id)?;
                        }
                    }
                }
            }
        }
        tx.commit()?;
        Ok(done)
    }

    /// Delete every run of `text`, and say how many there were. It is gone from the disk only
    /// once [`Self::erase_deleted`] has succeeded, too.
    pub fn delete(&mut self, text: &str) -> Result<u32, Error> {
        // What the last search has read has it, too.
        self.forget();
        let tx = self.write()?;
        let runs = tx.execute(
            "DELETE FROM runs WHERE command = (SELECT id FROM commands WHERE text = ?1)",
            [text],
        )?;
        tx.execute("DELETE FROM commands WHERE text = ?1", [text])?;
        tx.commit()?;
        self.deleted = true;
        Ok(u32::try_from(runs).unwrap_or(u32::MAX))
    }

    /// Remove what was deleted from the disk. False when another daemon was in the way: try again
    /// later.
    pub fn erase_deleted(&mut self) -> Result<bool, Error> {
        self.db.busy_timeout(ERASE_TIMEOUT)?;
        let erased = self.try_erase_deleted();
        self.db.busy_timeout(BUSY_TIMEOUT)?;
        match erased {
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => Ok(false),
            erased => Ok(erased?),
        }
    }

    fn try_erase_deleted(&mut self) -> rusqlite::Result<bool> {
        // `secure_delete` misses copies that SQLite left behind when it moved entries from one page
        // to another. This writes all pages anew, a second for 100 MB.
        if self.deleted {
            self.db.execute_batch("VACUUM")?;
            self.deleted = false;
        }
        // The write-ahead log still has the old ones.
        let busy: i64 = self
            .db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        Ok(busy == 0)
    }

    /// A newer daemon can change the database while this one has it open, so every write looks.
    fn write(&mut self) -> Result<Transaction<'_>, Error> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        check_format(&tx)?;
        Ok(tx)
    }
}

fn file_at(path: &Path) -> io::Result<(u64, u64)> {
    let file = std::fs::metadata(path)?;
    Ok((file.dev(), file.ino()))
}

fn insert(tx: &Transaction, run: &NewRun) -> Result<RunId, Error> {
    let place = place(tx, run)?;
    tx.execute(
        "INSERT OR IGNORE INTO commands(text) VALUES (?1)",
        [&run.text],
    )?;
    tx.execute(
        "INSERT INTO runs(command, place, session, started)
         VALUES ((SELECT id FROM commands WHERE text = ?1), ?2, ?3, ?4)",
        params![run.text, place, run.session, run.started_ms],
    )?;
    Ok(RunId(tx.last_insert_rowid()))
}

/// The row of where `run` ran, added if it is new.
fn place(tx: &Transaction, run: &NewRun) -> Result<i64, Error> {
    let place = params![run.dir, run.project, run.host];
    tx.execute(
        "INSERT OR IGNORE INTO places(dir, project, host) VALUES (?1, ?2, ?3)",
        place,
    )?;
    Ok(tx.query_row(
        "SELECT id FROM places
         WHERE dir = ?1 AND ifnull(project, '') = ifnull(?2, '') AND host = ?3",
        place,
        |row| row.get(0),
    )?)
}

fn set_outcome(tx: &Transaction, RunId(id): RunId, outcome: Outcome) -> Result<(), Error> {
    tx.execute(
        "UPDATE runs SET ms = ?2, exit = ?3 WHERE id = ?1",
        params![id, outcome.duration_ms, outcome.exit],
    )?;
    Ok(())
}

/// Runs that started at the same time are in the order of their ids.
fn move_to_end(tx: &Transaction, RunId(id): RunId) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO runs(command, place, session, started, ms, exit)
         SELECT command, place, session, started, ms, exit FROM runs WHERE id = ?1",
        [id],
    )?;
    tx.execute("DELETE FROM runs WHERE id = ?1", [id])?;
    Ok(())
}

/// A run that is here already.
struct Same {
    id: RunId,
    dir: String,
    started_ms: i64,
    ended: bool,
}

/// The run `run` is a second report of. Any run of the text if it is not known when `run` started.
fn same_run(tx: &Transaction, run: &NewRun) -> Result<Option<Same>, Error> {
    let second = run.started_ms.div_euclid(1000);
    let (from, to) = match run.started_ms {
        0 => (i64::MIN, i64::MAX),
        _ => {
            let start_of = |second: i64| second.saturating_mul(1000);
            (
                start_of(second - 1),
                start_of(second + 1).saturating_add(999),
            )
        }
    };
    Ok(tx
        .query_row(
            "SELECT runs.id, dir, started, exit IS NOT NULL FROM runs JOIN places ON places.id = place
             WHERE command = (SELECT id FROM commands WHERE text = ?1)
               AND started BETWEEN ?2 AND ?3
             LIMIT 1",
            params![run.text, from, to],
            |row| {
                Ok(Same {
                    id: RunId(row.get(0)?),
                    dir: row.get(1)?,
                    started_ms: row.get(2)?,
                    ended: row.get(3)?,
                })
            },
        )
        .optional()?)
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
            host: "here".to_string(),
            dir: "/src/app".to_string(),
            project: project.map(str::to_string),
            session: Some("work".to_string()),
            started_ms: 1_700_000_000_000,
        }
    }

    fn every_run() -> Query {
        Query {
            words: String::new(),
            scope: Scope::Everything,
            failed: false,
            every_run: true,
            limit: 100,
            room: usize::MAX,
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
            .and_then(|mut h| h.search(&every_run(), 0))
            .expect("read");
        let runs: Vec<Run> = runs.found.into_iter().map(|found| found.run).collect();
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

        // The same directory of another machine is another place.
        let mut there = run("cargo test", None);
        there.host = "there".to_string();
        let mut history = History::open(&dir.db()).expect("open");
        history.start(&there).expect("start");
        let found = history.search(&every_run(), 0).expect("search").found;
        assert_eq!(found[0].run.command, there);
        // What another daemon does shows in the next search, though the texts are kept.
        assert_eq!(
            history.search(&every_run(), 0).expect("search").found,
            found
        );
        let mut other = History::open(&dir.db()).expect("open again");
        other.delete("cargo test").expect("delete");
        assert_eq!(history.search(&every_run(), 0).expect("search").found, []);
        other.start(&there).expect("start");
        assert_eq!(
            history.search(&every_run(), 0).expect("search").found.len(),
            1
        );
        assert_eq!(count(&dir.db(), "places"), 3);
    }

    #[test]
    fn searches_that_go_from_scope_to_scope_see_what_was_written_between_them() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        let scopes = [
            (Scope::Project("/src/app".to_string()), 1),
            (Scope::Dir("/src".to_string()), 2),
            (Scope::Session("work".to_string()), 2),
            (Scope::Everything, 2),
        ];
        let fifth = Scope::Session("other".to_string());
        let count_in = |history: &mut History, scope: &Scope| -> usize {
            let query = Query {
                scope: scope.clone(),
                ..every_run()
            };
            history.search(&query, 0).expect("search").found.len()
        };
        let found = |history: &mut History| -> Vec<usize> {
            scopes
                .iter()
                .map(|(scope, _)| count_in(history, scope))
                .collect()
        };
        for times in 1..=2 {
            history.start(&run("ls", Some("/src/app"))).expect("start");
            history.start(&run("ls", None)).expect("start");
            let want: Vec<usize> = scopes.iter().map(|(_, runs)| runs * times).collect();
            assert_eq!(found(&mut history), want);
            assert_eq!(found(&mut history), want, "from what was kept");
            // A fifth scope evicts the oldest one; searching again still sees the right runs.
            assert_eq!(count_in(&mut history, &fifth), 0);
            assert_eq!(found(&mut history), want, "read again");
        }
        history.delete("ls").expect("delete");
        assert_eq!(found(&mut history), [0; 4]);
        assert_eq!(count_in(&mut history, &fifth), 0);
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
        assert!(refused(history.search(&every_run(), 0).map(drop)));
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

    const DAY: i64 = 24 * 3600 * 1000;

    /// Texts and counts of what `query` finds on day 100 of a history of runs `(text, dir,
    /// project, session, day, exit)`.
    fn find(query: Query) -> Vec<(String, u32)> {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        for (text, dir, project, session, day, exit) in [
            ("git checkout main", "/a", Some("/a"), "one", 1, 0),
            ("go run ./cmd/main.go", "/a/x", Some("/a"), "one", 2, 1),
            ("cargo test", "/a", Some("/a"), "one", 3, 101),
            ("cargo test", "/a-tree", Some("/a"), "two", 4, 0),
            ("cargo test -p b", "/a/x", Some("/a"), "two", 90, 0),
            ("sleep 9", "/ab", None, "two", 98, 130),
            ("cargo test", "/ab", None, "two", 99, 0),
        ] {
            let run = NewRun {
                text: text.to_string(),
                host: "here".to_string(),
                dir: dir.to_string(),
                project: project.map(str::to_string),
                session: Some(session.to_string()),
                started_ms: day * DAY,
            };
            let id = history.start(&run).expect("start");
            let outcome = Outcome {
                duration_ms: 5,
                exit,
            };
            history.end(id, outcome).expect("end");
        }
        let found = history.search(&query, 100 * DAY).expect("search").found;
        found
            .into_iter()
            .map(|f| (f.run.command.text, f.runs))
            .collect()
    }

    #[test]
    fn a_search_ranks_by_match_and_then_by_age_within_its_scope() {
        let all = Query {
            every_run: false,
            ..every_run()
        };
        let in_scope = |scope| Query {
            scope,
            ..all.clone()
        };
        let words = |words: &str| Query {
            words: words.to_string(),
            ..all.clone()
        };
        let check = |query: Query, want: &[(&str, u32)]| {
            let found = find(query.clone());
            let found: Vec<_> = found.iter().map(|(t, n)| (t.as_str(), *n)).collect();
            assert_eq!(found, want, "{query:?}");
        };
        let go = "go run ./cmd/main.go";
        // Nothing typed: the newest first, whatever they are.
        check(
            all.clone(),
            &[
                ("cargo test", 3),
                ("sleep 9", 1),
                ("cargo test -p b", 1),
                (go, 1),
                ("git checkout main", 1),
            ],
        );
        check(words("gco main"), &[("git checkout main", 1), (go, 1)]);
        check(words("'gco"), &[]);
        check(words("test"), &[("cargo test", 3), ("cargo test -p b", 1)]);
        // In that project the short one is old.
        check(
            Query {
                words: "test".to_string(),
                ..in_scope(Scope::Project("/a".to_string()))
            },
            &[("cargo test -p b", 1), ("cargo test", 2)],
        );
        check(
            in_scope(Scope::Dir("/a".to_string())),
            &[
                ("cargo test -p b", 1),
                ("cargo test", 1),
                (go, 1),
                ("git checkout main", 1),
            ],
        );
        assert_eq!(
            find(in_scope(Scope::Dir("/a/".to_string()))),
            find(in_scope(Scope::Dir("/a".to_string())))
        );
        assert_eq!(find(in_scope(Scope::Dir("/".to_string()))).len(), 5);
        check(
            in_scope(Scope::Session("one".to_string())),
            &[("cargo test", 1), (go, 1), ("git checkout main", 1)],
        );
        check(
            Query {
                failed: true,
                ..all.clone()
            },
            &[("cargo test", 1), (go, 1)],
        );
        check(
            Query {
                limit: 2,
                every_run: true,
                words: "cargo".to_string(),
                ..all.clone()
            },
            &[("cargo test", 1), ("cargo test -p b", 1)],
        );
    }

    #[test]
    fn a_deleted_command_is_gone_from_the_disk() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        for text in ["login --password hunter2", "ls", "login --password hunter2"] {
            history.start(&run(text, None)).expect("start");
        }
        let on_disk = || {
            let files = dir.db().parent().expect("parent").read_dir().expect("list");
            files
                .map(|f| std::fs::read(f.expect("entry").path()).expect("read"))
                .any(|bytes| bytes.windows(7).any(|w| w == b"hunter2"))
        };
        assert!(on_disk());

        // Another daemon in the middle of a search holds the log.
        let other = History::open(&dir.db()).expect("open again");
        other
            .db
            .execute_batch("BEGIN; SELECT * FROM runs;")
            .expect("read");
        assert_eq!(
            history.delete("login --password hunter2").expect("delete"),
            2
        );
        assert!(!history.erase_deleted().expect("try"));
        assert!(on_disk());
        other.db.execute_batch("COMMIT").expect("done reading");
        assert!(history.erase_deleted().expect("erase"));
        assert!(!on_disk());
        assert_eq!(
            history.search(&every_run(), 0).expect("search").found.len(),
            1
        );
        assert_eq!(history.delete("not there").expect("delete"), 0);
    }

    /// SQLite moves entries between pages as they are added and deleted.
    #[test]
    fn of_many_deleted_commands_none_is_left_in_the_database() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        let text = |i: usize| {
            let n = i * 7919 % 1_000_003;
            format!("zq{n:07}x{}", "ab ".repeat(n % 40))
        };
        let runs: Vec<Run> = (0..2000)
            .map(|i| Run {
                command: NewRun {
                    started_ms: 5000 * (i as i64 + 1),
                    ..run(&text(i), None)
                },
                outcome: None,
            })
            .collect();
        for run in &runs {
            history.import(std::slice::from_ref(run)).expect("import");
        }
        let gone: Vec<String> = (0..2000).filter(|i| i % 7 != 0).map(text).collect();
        for text in &gone {
            assert_eq!(history.delete(text).expect("delete"), 1);
        }
        assert!(history.erase_deleted().expect("erase"));
        let on_disk = std::fs::read(dir.db()).expect("read");
        let left: std::collections::HashSet<&[u8]> = on_disk.windows(10).collect();
        let left = |text: &&String| left.contains(&text.as_bytes()[..10]);
        assert_eq!(gone.iter().filter(left).count(), 0);
        assert!(left(&&text(0)));
    }

    /// Import the file at `path`, and say what became of its runs.
    fn import(history: &mut History, path: &Path) -> (Imported, u64) {
        let mut import = Import::open(path, "Here.example.org").expect("open the file");
        let mut total = Imported::default();
        while let Some(batch) = import.next_batch().expect("read") {
            let done = history.import(&batch).expect("import");
            total.added += done.added;
            total.completed += done.completed;
            total.known += done.known;
        }
        (total, import.unusable)
    }

    fn counts(added: u64, completed: u64, known: u64) -> Imported {
        Imported {
            added,
            completed,
            known,
        }
    }

    #[test]
    fn a_named_pipe_is_refused_without_waiting_for_a_writer() {
        let dir = Dir::new();
        let pipe = dir.0.join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("mkfifo").success());
        assert!(Import::open(&pipe, "here").is_err());
    }

    #[test]
    fn what_is_no_history_is_imported_without_reading_it_whole() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        let file = dir.0.join("file");
        // Longer than an entry can be, with the backslash and the line break in different pieces.
        let mut bytes = vec![b'x'; 128 * 1024 - 1];
        bytes.extend(b"\\\nstill the same\\\n");
        bytes.resize(1024 * 1024, b'y');
        bytes.extend(b"\n: 1700000000:0;make\n: 9223372036854775807:0;late\n");
        bytes.resize(bytes.len() + 1024 * 1024, 0);
        std::fs::write(&file, bytes).expect("write");
        assert_eq!(import(&mut history, &file), (counts(2, 0, 0), 2));
        assert_eq!(import(&mut history, &file), (counts(0, 0, 2), 2));
    }

    #[test]
    fn a_zsh_history_and_a_histdb_come_in_once() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        // Recorded here, with a more precise time than theirs.
        let mut recorded = run("make", None);
        recorded.started_ms = 1_700_000_100_900;
        history.start(&recorded).expect("start");

        // What zsh writes for these: `ą` has a byte it escapes in `\x83`.
        let zsh = dir.0.join("zsh_history");
        let file = b": 1700000100:0;make\n\
            : 1700000200:3;for i in 1; do\\\n  echo $i\\\ndone\n\
            : 1700000300:0;echo \xc4\x83\xa5\xc5\xbc\n\
            plain text; with a semicolon\n\
            : not a time;\n\
            \\: a colon first\n\
            : not a time;\n\
            : 1700000400:0;echo \\ \n\
            : 1700000401:0;echo \\  \n\
            : 1700000500:0;bad \xff\n";
        std::fs::write(&zsh, file).expect("write");
        assert_eq!(import(&mut history, &zsh), (counts(7, 0, 2), 1));
        assert_eq!(import(&mut history, &zsh), (counts(0, 0, 9), 1));

        let histdb = dir.0.join("histdb");
        Connection::open(&histdb)
            .and_then(|db| {
                db.execute_batch(
                    "CREATE TABLE commands(id INTEGER PRIMARY KEY AUTOINCREMENT, argv TEXT, UNIQUE(argv) ON CONFLICT IGNORE);
                     CREATE TABLE places(id INTEGER PRIMARY KEY AUTOINCREMENT, host TEXT, dir TEXT, UNIQUE(host, dir) ON CONFLICT IGNORE);
                     CREATE TABLE history(id INTEGER PRIMARY KEY AUTOINCREMENT, session INT, command_id INT, place_id INT, exit_status INT, start_time INT, duration INT);
                     INSERT INTO commands VALUES (1, 'make'), (2, 'echo \\'), (3, 'make -j'), (4, NULL), (5, 'odd');
                     INSERT INTO places VALUES (1, 'here', '/src'), (2, 'there', '/src'), (3, 'here', NULL), (4, x'ff', '/src');
                     INSERT INTO history VALUES
                        (1, 1, 1, 1, 0, 1700000101, 7),
                        (2, 1, 2, 1, 4, 1700000400, 2),
                        (3, 1, 3, 1, NULL, 1700000600, NULL),
                        (4, 1, 3, 2, 0, 1700000700, 1),
                        (5, 1, 4, 1, 0, 1700000800, 1),
                        (6, 1, 3, 3, 0, 1700000900, 1),
                        (7, 1, 5, 1, 0, 'soon', 1.5),
                        (8, 1, 3, 4, 0, 1700001000, 1);",
                )
            })
            .expect("make a histdb");
        assert_eq!(import(&mut history, &histdb), (counts(2, 1, 1), 4));
        assert_eq!(import(&mut history, &histdb), (counts(0, 0, 4), 4));

        let found = history.search(&every_run(), 0).expect("search").found;
        assert!(found[1..].iter().all(|f| f.run.command.host != "there"));
        let found: Vec<_> = found
            .iter()
            .map(|f| {
                let run = &f.run;
                let exit = run.outcome.map(|o| (o.duration_ms, o.exit));
                (
                    run.command.text.as_str(),
                    run.command.dir.as_str(),
                    run.command.started_ms / 1000,
                    exit,
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("make -j", "/src", 1_700_000_600, None),
                ("echo \\ ", "", 1_700_000_401, None),
                ("echo \\", "/src", 1_700_000_400, Some((2000, 4))),
                ("echo ąż", "", 1_700_000_300, None),
                ("for i in 1; do\n  echo $i\ndone", "", 1_700_000_200, None),
                ("make", "/src/app", 1_700_000_100, None),
                ("odd", "/src", 0, None),
                (": not a time;", "", 0, None),
                (": a colon first", "", 0, None),
                ("plain text; with a semicolon", "", 0, None),
            ]
        );
    }

    #[test]
    fn a_run_without_an_outcome_gets_that_of_an_import_from_the_same_directory() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        let imported = |dir: &str| Run {
            command: NewRun {
                dir: dir.to_string(),
                ..run("make", None)
            },
            outcome: Some(Outcome {
                duration_ms: 1000,
                exit: 2,
            }),
        };
        history.start(&run("make", None)).expect("start");
        let mut import = |run| history.import(&[run]).expect("import");
        assert_eq!(import(imported("/elsewhere")), counts(0, 0, 1));
        assert_eq!(import(imported(&run("make", None).dir)), counts(0, 1, 0));
        assert_eq!(import(imported(&run("make", None).dir)), counts(0, 0, 1));
        let found = history.search(&every_run(), 0).expect("search").found;
        assert_eq!(found[0].run.outcome.map(|o| o.exit), Some(2));
    }

    #[test]
    fn a_command_the_user_stopped_or_suspended_has_not_failed() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        let ended = [
            ("ok", 0),
            ("bad", 1),
            ("ctrl+c", 130),
            ("ctrl+z", 148),
            ("ctrl+z on macOS", 146),
        ];
        for (text, exit) in ended {
            let id = history.start(&run(text, None)).expect("start");
            let duration_ms = 1;
            history.end(id, Outcome { duration_ms, exit }).expect("end");
        }
        let query = Query {
            failed: true,
            ..every_run()
        };
        let found = history.search(&query, 0).expect("search").found;
        let texts: Vec<&str> = found.iter().map(|f| f.run.command.text.as_str()).collect();
        assert_eq!(texts, ["bad"]);
    }

    #[test]
    fn a_search_stops_where_there_is_no_room_for_more() {
        let dir = Dir::new();
        let mut history = History::open(&dir.db()).expect("open");
        for text in ["one", "two", "three"] {
            history.start(&run(text, None)).expect("start");
        }
        let mut found = |room, limit| {
            let query = Query {
                room,
                limit,
                ..every_run()
            };
            let results = history.search(&query, 0).expect("search");
            (results.found.len(), results.cut)
        };
        assert_eq!(found(300, 100), (2, true));
        assert_eq!(found(300, 2), (2, false));
        assert_eq!(found(3000, 100), (3, false));
    }

    #[test]
    fn a_file_that_was_removed_or_replaced_is_noticed() {
        let dir = Dir::new();
        let history = History::open(&dir.db()).expect("open");
        assert!(!history.is_removed());
        std::fs::remove_file(dir.db()).expect("remove");
        assert!(history.is_removed());
        let next = History::open(&dir.db()).expect("open the next");
        assert!(history.is_removed());
        assert!(!next.is_removed());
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

        for (dir, project, main_checkout) in [
            ("app/src", Some("app"), None),
            ("tree/src", Some("app"), Some("app")),
            ("link/src", Some("app"), None),
            ("app/vendor", Some("app/vendor"), None),
            ("of-bare", Some("bare.git"), None),
            ("app/src/deleted/since", Some("app"), None),
            ("plain", None, None),
        ] {
            assert_eq!(
                main_checkout_of(&root.join(dir)),
                main_checkout.map(|p| root.join(p)),
                "{dir}"
            );
            assert_eq!(
                project_of(&root.join(dir)),
                project.map(|p| root.join(p)),
                "{dir}"
            );
        }
    }
}
