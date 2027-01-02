//! Finding commands.

use iskra_fuzzy::Pattern;
use rusqlite::{Connection, ToSql, params_from_iter};

use crate::{Error, History, NewRun, Outcome, Run, RunId, check_format};

/// The matcher takes long for a very long text, and what it is about comes early.
const MATCHED_BYTES: usize = 1024;

/// What a run started now adds to the score of its text: less than letters that are together do.
const RECENT: f64 = 30.0;

/// After this long it adds half of that.
const RECENT_HALF_MS: f64 = 7.0 * 24.0 * 3600.0 * 1000.0;

/// How many scopes' texts are kept. A search in the window that finds nothing goes through a
/// project, a directory, a session and everything, with every letter typed.
const KEPT_SCOPES: usize = 4;

/// Which runs to look at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Everything,
    /// See [`crate::project_of`].
    Project(String),
    /// A directory and what is below it.
    Dir(String),
    Session(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    /// As [`Pattern::new`] takes it.
    pub words: String,
    pub scope: Scope,
    /// Only runs that failed.
    pub failed: bool,
    /// Every run by itself, not one row for each text.
    pub every_run: bool,
    pub limit: usize,
    /// About how many bytes the runs found may have in all.
    pub room: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Results {
    /// Best first.
    pub found: Vec<Found>,
    /// There are more within [`Query::limit`], and no room for them.
    pub cut: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub id: RunId,
    /// The latest one of the runs looked at.
    pub run: Run,
    /// How many of those have this text.
    pub runs: u32,
    /// Comparable with those of other histories.
    pub score: i32,
}

/// The texts of one scope, kept from one search to the next: a search is repeated with every letter
/// typed.
pub(crate) struct Candidates {
    query: Query,
    /// Of the database when they were read, see [`History::version`].
    version: (i64, u64),
    list: Vec<Candidate>,
}

struct Candidate {
    id: RunId,
    text: String,
    started_ms: i64,
    runs: u32,
}

impl History {
    /// The runs that match best at `now_ms`. With no words the newest first. Keeps the
    /// texts it looked at in memory until [`Self::forget`].
    pub fn search(&mut self, query: &Query, now_ms: i64) -> Result<Results, Error> {
        // So that no other daemon deletes a run between finding it and reading it.
        let _snapshot = self.db.unchecked_transaction()?;
        // A newer daemon can have changed the database while this one has it open.
        if let Err(e) = check_format(&self.db) {
            self.candidates = Vec::new();
            return Err(e);
        }
        let version = self.version()?;
        self.candidates.retain(|kept| kept.version == version);
        let kept = self
            .candidates
            .iter()
            .position(|c| c.query.same_runs(query));
        let candidates = match kept {
            Some(at) => self.candidates.remove(at),
            None => {
                // Free the oldest before reading another so memory never peaks past KEPT_SCOPES.
                self.candidates.truncate(KEPT_SCOPES - 1);
                Candidates {
                    query: query.clone(),
                    version,
                    list: self.candidates(query)?,
                }
            }
        };
        // The one searched last is the first.
        self.candidates.insert(0, candidates);
        let candidates = &self.candidates[0];
        let pattern = Pattern::new(&query.words);
        let mut found: Vec<(i32, &Candidate)> = candidates
            .list
            .iter()
            .filter_map(|c| {
                let score = pattern.score(start_of(&c.text), None)?;
                Some((score + recency(c.started_ms, now_ms), c))
            })
            .collect();
        found.sort_unstable_by_key(|(score, c)| {
            let score = if pattern.is_empty() { 0 } else { *score };
            std::cmp::Reverse((score, c.started_ms, c.id))
        });
        found.truncate(query.limit);
        let mut results = Results {
            found: Vec::new(),
            cut: false,
        };
        let mut room = query.room;
        for (score, c) in found {
            let run = run(&self.db, c)?;
            room = room.saturating_sub(size(&run.command));
            if room == 0 {
                results.cut = true;
                break;
            }
            let (id, runs) = (c.id, c.runs);
            results.found.push(Found {
                id,
                run,
                runs,
                score,
            });
        }
        Ok(results)
    }

    /// Free the texts that [`Self::search`] keeps.
    pub fn forget(&mut self) {
        self.candidates = Vec::new();
    }

    /// Changes with every write to the database, by another daemon or by this one.
    fn version(&self) -> Result<(i64, u64), Error> {
        let others = self
            .db
            .query_row("PRAGMA data_version", [], |row| row.get(0))?;
        Ok((others, self.db.total_changes()))
    }

    fn candidates(&self, query: &Query) -> Result<Vec<Candidate>, Error> {
        let (itself, below);
        let mut conditions = Vec::new();
        let mut values: Vec<&dyn ToSql> = Vec::new();
        match &query.scope {
            Scope::Everything => {}
            Scope::Project(project) => {
                conditions.push("place IN (SELECT id FROM places WHERE project = ?)");
                values.push(project);
            }
            Scope::Dir(dir) => {
                let trimmed = dir.trim_end_matches('/');
                below = format!("{trimmed}/");
                itself = if trimmed.is_empty() { "/" } else { trimmed };
                conditions.push(
                    "place IN (SELECT id FROM places
                               WHERE dir = ?1 OR substr(dir, 1, length(?2)) = ?2)",
                );
                values.push(&itself);
                values.push(&below);
            }
            Scope::Session(session) => {
                conditions.push("session = ?");
                values.push(session);
            }
        }
        if query.failed {
            // As `WireHistoryEntry::failed` has it: not one stopped with Ctrl+C or Ctrl+Z.
            conditions.push("exit NOT IN (0, 130, 146, 148)");
        }
        let conditions = match conditions.as_slice() {
            [] => String::new(),
            some => format!("WHERE {}", some.join(" AND ")),
        };
        // With `max`, SQLite takes the other columns from the row that has it.
        let (started, runs, group) = if query.every_run {
            ("started", "1", "")
        } else {
            ("max(started)", "count(*)", "GROUP BY command")
        };
        let mut statement = self.db.prepare(&format!(
            "SELECT run, text, started, runs
             FROM (SELECT id AS run, command, {started} AS started, {runs} AS runs
                   FROM runs {conditions} {group})
             JOIN commands ON commands.id = command"
        ))?;
        let rows = statement.query_map(params_from_iter(values), |row| {
            Ok(Candidate {
                id: RunId(row.get(0)?),
                text: row.get(1)?,
                started_ms: row.get(2)?,
                runs: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

impl Query {
    /// Whether `other` looks at the same runs, whatever it finds in them.
    fn same_runs(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.failed == other.failed
            && self.every_run == other.every_run
    }
}

/// About how many bytes it takes to pass on what is known of `run`.
fn size(run: &NewRun) -> usize {
    let project = run.project.as_ref().map_or(0, String::len);
    let session = run.session.as_ref().map_or(0, String::len);
    // The rest are a few numbers.
    run.text.len() + run.host.len() + run.dir.len() + project + session + 100
}

fn run(db: &Connection, candidate: &Candidate) -> Result<Run, Error> {
    let run = db.query_row(
        "SELECT dir, project, session, ms, exit, host FROM runs JOIN places ON places.id = place
             WHERE runs.id = ?1",
        [candidate.id.0],
        |row| {
            Ok(Run {
                command: NewRun {
                    text: candidate.text.clone(),
                    host: row.get(5)?,
                    dir: row.get(0)?,
                    project: row.get(1)?,
                    session: row.get(2)?,
                    started_ms: candidate.started_ms,
                },
                outcome: match (row.get(3)?, row.get(4)?) {
                    (Some(duration_ms), Some(exit)) => Some(Outcome { duration_ms, exit }),
                    _ => None,
                },
            })
        },
    )?;
    Ok(run)
}

fn start_of(text: &str) -> &str {
    let end = text.floor_char_boundary(MATCHED_BYTES);
    &text[..end]
}

fn recency(started_ms: i64, now_ms: i64) -> i32 {
    let age = now_ms.saturating_sub(started_ms).max(0) as f64;
    (RECENT / (1.0 + age / RECENT_HALF_MS)) as i32
}
