//! Runs from the histories of other programs: a `.zsh_history`, or the database of zsh-histdb.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use crate::{Error, NewRun, Outcome, Run, project_of};

/// How many entries of the file one batch is made of.
const BATCH: usize = 500;

/// The longest entry that is read, in bytes. One of a shell is far shorter, and what is no history
/// at all may have no line break in it.
const MAX_ENTRY: usize = 128 * 1024;

/// A file that is being read.
pub struct Import {
    source: Source,
    host: String,
    /// Projects of directories, `None` for one that has none.
    projects: HashMap<String, Option<String>>,
    /// Entries that can't be taken over: not UTF-8, or run on another host.
    pub unusable: u64,
}

enum Source {
    Zsh(BufReader<File>),
    Histdb {
        db: Connection,
        /// The last entry that was read.
        after: i64,
    },
}

impl Import {
    /// Open the file at `path`, a history of `host`. Of a histdb only the runs of that one are read.
    pub fn open(path: &Path, host: &str) -> Result<Self, Error> {
        // Before it is opened: that would wait for somebody to write to a named pipe.
        if !std::fs::metadata(path)?.is_file() {
            return Err(io::Error::other("not a file").into());
        }
        let mut file = File::open(path)?;
        let mut magic = Vec::new();
        file.by_ref().take(16).read_to_end(&mut magic)?;
        let source = if magic == b"SQLite format 3\0" {
            let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            db.busy_timeout(crate::BUSY_TIMEOUT)?;
            Source::Histdb {
                db,
                after: i64::MIN,
            }
        } else {
            file.rewind()?;
            Source::Zsh(BufReader::new(file))
        };
        Ok(Self {
            source,
            host: host.to_string(),
            projects: HashMap::new(),
            unusable: 0,
        })
    }

    /// The next runs, oldest first, or `None` at the end. A batch can be empty.
    pub fn next_batch(&mut self) -> Result<Option<Vec<Run>>, Error> {
        match &mut self.source {
            Source::Zsh(file) => zsh_batch(file, &self.host, &mut self.unusable),
            Source::Histdb { db, after } => {
                let mut batch = histdb_batch(db, &self.host, after, &mut self.unusable)?;
                for run in batch.iter_mut().flatten() {
                    let dir = &run.command.dir;
                    if !self.projects.contains_key(dir) {
                        let project = project_of(Path::new(dir))
                            .and_then(|p| p.into_os_string().into_string().ok());
                        self.projects.insert(dir.clone(), project);
                    }
                    run.command.project = self.projects.get(dir).cloned().flatten();
                }
                Ok(batch)
            }
        }
    }
}

fn zsh_batch(
    file: &mut impl BufRead,
    host: &str,
    unusable: &mut u64,
) -> Result<Option<Vec<Run>>, Error> {
    let mut batch = Vec::new();
    for read in 0..BATCH {
        let Some(mut entry) = zsh_entry(file)? else {
            *unusable += 1;
            continue;
        };
        if entry.is_empty() {
            return Ok((read > 0).then_some(batch));
        }
        if entry.ends_with(b"\n") {
            entry.pop();
        }
        match String::from_utf8(unmetafy(&entry)) {
            Ok(entry) => batch.push(zsh_run(&entry, host)),
            Err(_) => *unusable += 1,
        }
    }
    Ok(Some(batch))
}

/// The next entry, empty at the end of the file, or `None` for one that is too long.
fn zsh_entry(file: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut entry = Vec::new();
    let mut whole = true;
    loop {
        let mut piece = file.by_ref().take(MAX_ENTRY as u64);
        let read = piece.read_until(b'\n', &mut entry)?;
        // A line break inside a command has a backslash before it.
        if read > 0 && entry.ends_with(b"\\\n") {
            entry.truncate(entry.len() - 2);
            entry.push(b'\n');
        } else if read == 0 || entry.ends_with(b"\n") {
            return Ok(whole.then_some(entry));
        }
        if entry.len() > MAX_ENTRY {
            whole = false;
            // The last byte may be the backslash before a line break.
            entry.drain(..entry.len() - 1);
        }
    }
}

/// zsh writes some bytes as `0x83` and the byte with one bit changed.
fn unmetafy(entry: &[u8]) -> Vec<u8> {
    let mut bytes = entry.iter();
    std::iter::from_fn(|| match bytes.next()? {
        0x83 => bytes.next().map(|b| b ^ 0x20),
        b => Some(*b),
    })
    .collect()
}

/// A command, with `: <start>:<seconds>;` in front when `EXTENDED_HISTORY` is on. The seconds are
/// often 0 for a command that took longer, so they are not taken over.
fn zsh_run(entry: &str, host: &str) -> Run {
    let extended = || {
        let (times, text) = entry.strip_prefix(": ")?.split_once(';')?;
        let (started, took) = times.split_once(':')?;
        took.parse::<u64>().ok()?;
        Some((started.trim().parse::<i64>().ok()?, text))
    };
    // Without the times, a command that starts with a colon has a backslash before it.
    let plain = || {
        entry
            .strip_prefix('\\')
            .filter(|rest| rest.starts_with(':'))
    };
    let (started, text) = extended().unwrap_or_else(|| (0, plain().unwrap_or(entry)));
    // One that ends with a backslash and any number of spaces has a space more, so that it is not a
    // continued line.
    let text = match text.strip_suffix(' ') {
        Some(rest) if rest.trim_end_matches(' ').ends_with('\\') => rest,
        _ => text,
    };
    Run {
        command: NewRun {
            text: text.to_string(),
            host: host.to_string(),
            dir: String::new(),
            project: None,
            session: None,
            started_ms: started.saturating_mul(1000),
        },
        outcome: None,
    }
}

fn histdb_batch(
    db: &Connection,
    host: &str,
    after: &mut i64,
    unusable: &mut u64,
) -> Result<Option<Vec<Run>>, Error> {
    let mut statement = db.prepare(
        "SELECT h.id, CAST(argv AS BLOB), CAST(dir AS BLOB), host, start_time, duration, exit_status
         FROM history AS h
         JOIN commands ON commands.id = h.command_id
         JOIN places ON places.id = h.place_id
         WHERE h.id > ?1 ORDER BY h.id LIMIT ?2",
    )?;
    let mut rows = statement.query(rusqlite::params![*after, BATCH as i64])?;
    let mut batch = None;
    while let Some(row) = rows.next()? {
        let batch = batch.get_or_insert_with(Vec::new);
        *after = row.get(0)?;
        let text = row.get::<_, Option<Vec<u8>>>(1)?.map(String::from_utf8);
        let dir = row.get::<_, Option<Vec<u8>>>(2)?.map(String::from_utf8);
        // SQLite puts anything in any column. What makes no sense is not known.
        let number = |column| row.get::<_, Option<i64>>(column).ok().flatten();
        let ran_on = row.get::<_, Option<String>>(3).ok().flatten();
        let (Some(Ok(text)), Some(Ok(dir)), true) = (
            text,
            dir,
            ran_on.is_some_and(|name| short_name(&name) == short_name(host)),
        ) else {
            *unusable += 1;
            continue;
        };
        batch.push(Run {
            command: NewRun {
                text,
                host: host.to_string(),
                dir,
                project: None,
                session: None,
                started_ms: number(4).unwrap_or(0).saturating_mul(1000),
            },
            outcome: match (number(5), number(6).and_then(|exit| exit.try_into().ok())) {
                (Some(seconds), Some(exit)) => Some(Outcome {
                    duration_ms: seconds.max(0).saturating_mul(1000),
                    exit,
                }),
                _ => None,
            },
        });
    }
    Ok(batch)
}

/// A host's name without its domain, which one shell can know and another not.
fn short_name(host: &str) -> String {
    let name = host.split('.').next().unwrap_or(host);
    name.to_ascii_lowercase()
}
