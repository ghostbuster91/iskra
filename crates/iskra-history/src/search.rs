//! Finding commands.

use iskra_fuzzy::Pattern;
use rusqlite::{ToSql, params_from_iter};

use crate::{Error, History, NewRun, Outcome, Run, RunId};

/// The matcher takes long for a very long text, and what it is about comes early.
const MATCHED_BYTES: usize = 1024;

/// What a run started now adds to the score of its text: less than letters that are together do.
const RECENT: f64 = 30.0;

/// After this long it adds half of that.
const RECENT_HALF_MS: f64 = 7.0 * 24.0 * 3600.0 * 1000.0;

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The latest one of the runs looked at.
    pub run: Run,
    /// How many of those have this text.
    pub runs: u32,
    /// Comparable with those of other histories.
    pub score: i32,
}

struct Candidate {
    id: RunId,
    text: String,
    started_ms: i64,
    runs: u32,
}

impl History {
    /// The runs that match best at `now_ms`, best first. With no words the newest first.
    pub fn search(&self, query: &Query, now_ms: i64) -> Result<Vec<Found>, Error> {
        let pattern = Pattern::new(&query.words);
        let mut found: Vec<(i32, Candidate)> = self
            .candidates(query)?
            .into_iter()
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
        found
            .into_iter()
            .map(|(score, c)| {
                let runs = c.runs;
                Ok(Found {
                    run: self.run(c)?,
                    runs,
                    score,
                })
            })
            .collect()
    }

    fn candidates(&self, query: &Query) -> Result<Vec<Candidate>, Error> {
        let below;
        let mut conditions = Vec::new();
        let mut values: Vec<&dyn ToSql> = Vec::new();
        match &query.scope {
            Scope::Everything => {}
            Scope::Project(project) => {
                conditions.push("place IN (SELECT id FROM places WHERE project = ?)");
                values.push(project);
            }
            Scope::Dir(dir) => {
                below = format!("{}/", dir.trim_end_matches('/'));
                conditions.push(
                    "place IN (SELECT id FROM places
                               WHERE dir = ?1 OR substr(dir, 1, length(?2)) = ?2)",
                );
                values.push(dir);
                values.push(&below);
            }
            Scope::Session(session) => {
                conditions.push("session = ?");
                values.push(session);
            }
        }
        if query.failed {
            conditions.push("exit NOT IN (0, 130)");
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
        let mut statement = self.0.prepare(&format!(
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

    fn run(&self, candidate: Candidate) -> Result<Run, Error> {
        let run = self.0.query_row(
            "SELECT dir, project, session, ms, exit, host FROM runs JOIN places ON places.id = place
             WHERE runs.id = ?1",
            [candidate.id.0],
            |row| {
                Ok(Run {
                    command: NewRun {
                        text: candidate.text,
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
}

fn start_of(text: &str) -> &str {
    let end = text.floor_char_boundary(MATCHED_BYTES);
    &text[..end]
}

fn recency(started_ms: i64, now_ms: i64) -> i32 {
    let age = now_ms.saturating_sub(started_ms).max(0) as f64;
    (RECENT / (1.0 + age / RECENT_HALF_MS)) as i32
}
