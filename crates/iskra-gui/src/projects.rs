//! Async `iskra projects` worker and JSON decoder for the GUI's Open Project picker (ADR-0025).
//!
//! Runs `iskra projects list --json` and `iskra projects mkdir --json` through [`CliRunner`] on a
//! short-lived thread so filesystem I/O never touches the GUI render loop or `iskra-server` and
//! works identically over `iskra remote`.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::agent_cli::CliRunner;

/// Maximum concurrent background `iskra projects` worker threads/subprocesses.
const MAX_CONCURRENT_PROJECT_WORKERS: usize = 4;
static ACTIVE_PROJECT_WORKERS: AtomicUsize = AtomicUsize::new(0);

struct WorkerSlot;

impl WorkerSlot {
    fn try_acquire() -> Option<Self> {
        ACTIVE_PROJECT_WORKERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_CONCURRENT_PROJECT_WORKERS).then_some(n + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        ACTIVE_PROJECT_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One project directory discovered under `[projects] dirs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectEntry {
    pub name: String,
    pub path: String,
    pub display_path: String,
    /// Existing live session attached to this project, if any.
    pub session: Option<String>,
}

/// Answer from `iskra projects list --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectList {
    pub default_dir: Option<String>,
    pub default_dir_display: Option<String>,
    /// Names of all live sessions on that server, so the picker can pick a unique session name
    /// even when the sidebar (`OverviewUpdate` subscription) is closed.
    pub sessions: Vec<String>,
    pub projects: Vec<ProjectEntry>,
}

/// Answer from `iskra projects mkdir --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedProject {
    pub name: String,
    pub path: String,
    pub created_dir: bool,
}

/// Asynchronous reply from a background `iskra projects` worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectWorkerEvent {
    Listed(Result<ProjectList, String>),
    Created(Result<CreatedProject, String>),
}

/// Format the dynamic `+ Create ...` picker option for a non-empty `query`.
/// Returns `(label, detail)` when `query` can be resolved to a directory to create.
pub fn create_preview(query: &str, default_dir_display: Option<&str>) -> Option<(String, String)> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with('/') {
        let stripped = trimmed.trim_end_matches('/');
        let name = stripped
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty() && *s != "~" && *s != "." && *s != "..")?;
        return Some((format!("+ Create {name}"), trimmed.to_string()));
    }
    // Reject `..` segments for bare/relative names under `default_dir`.
    if trimmed
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    let base = default_dir_display?.trim_end_matches('/');
    let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
    Some((format!("+ Create {name}"), format!("{base}/{trimmed}")))
}

fn first_error_line(stderr: &str) -> String {
    stderr
        .lines()
        .map(|l| l.trim().trim_start_matches("error:").trim())
        .find(|l| !l.is_empty())
        .unwrap_or("`iskra projects` failed")
        .to_string()
}

/// Spawn `iskra projects list --json` in the background.
pub fn spawn_list(
    runner: &CliRunner,
    config_path: Option<&Path>,
    done: impl FnOnce(ProjectWorkerEvent) + Send + 'static,
) {
    let Some(slot) = WorkerSlot::try_acquire() else {
        done(ProjectWorkerEvent::Listed(Err(
            "a project scan is already in progress".to_string(),
        )));
        return;
    };
    let mut cmd = runner.command(&["projects", "list", "--json"]);
    if matches!(runner, CliRunner::Local { .. })
        && let Some(cfg) = config_path
    {
        cmd.env("ISKRA_CONFIG", cfg);
    }
    let spawned = std::thread::Builder::new()
        .name("iskra-projects-list".to_string())
        .spawn(move || {
            let _slot = slot;
            let res = match cmd.stdin(Stdio::null()).output() {
                Ok(out) if out.status.success() => {
                    parse_project_list(&String::from_utf8_lossy(&out.stdout))
                }
                Ok(out) => Err(first_error_line(&String::from_utf8_lossy(&out.stderr))),
                Err(e) => Err(format!("cannot run iskra projects: {e}")),
            };
            done(ProjectWorkerEvent::Listed(res));
        });
    if let Err(e) = spawned {
        eprintln!("iskra-gui: cannot start project scan thread: {e}");
    }
}

/// Spawn `iskra projects mkdir --json -- <query>` in the background.
pub fn spawn_create(
    runner: &CliRunner,
    config_path: Option<&Path>,
    query: String,
    done: impl FnOnce(ProjectWorkerEvent) + Send + 'static,
) {
    let Some(slot) = WorkerSlot::try_acquire() else {
        done(ProjectWorkerEvent::Created(Err(
            "too many project operations in progress".to_string(),
        )));
        return;
    };
    let mut cmd = runner.command(&["projects", "mkdir", "--json", "--", &query]);
    if matches!(runner, CliRunner::Local { .. })
        && let Some(cfg) = config_path
    {
        cmd.env("ISKRA_CONFIG", cfg);
    }
    let spawned = std::thread::Builder::new()
        .name("iskra-projects-mkdir".to_string())
        .spawn(move || {
            let _slot = slot;
            let res = match cmd.stdin(Stdio::null()).output() {
                Ok(out) if out.status.success() => {
                    parse_created_project(&String::from_utf8_lossy(&out.stdout))
                }
                Ok(out) => Err(first_error_line(&String::from_utf8_lossy(&out.stderr))),
                Err(e) => Err(format!("cannot run iskra projects: {e}")),
            };
            done(ProjectWorkerEvent::Created(res));
        });
    if let Err(e) = spawned {
        eprintln!("iskra-gui: cannot start project create thread: {e}");
    }
}

/// Skip any non-JSON banner lines (e.g. SSH MOTD / shell rc chatter) before the JSON object.
fn json_payload(raw: &str) -> &str {
    raw.lines()
        .find(|line| line.trim_start().starts_with('{'))
        .unwrap_or(raw)
}

/// Parse the JSON emitted by `iskra projects list --json`.
pub fn parse_project_list(raw: &str) -> Result<ProjectList, String> {
    let val = JsonParser::new(json_payload(raw)).parse_root()?;
    let obj = val
        .as_object()
        .ok_or_else(|| "expected JSON object from `iskra projects list`".to_string())?;
    let default_dir = obj.str_field("default_dir").map(str::to_string);
    let default_dir_display = obj.str_field("default_dir_display").map(str::to_string);
    let sessions = obj
        .get("sessions")
        .and_then(JsonVal::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| match v {
                    JsonVal::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let arr = obj
        .get("projects")
        .and_then(JsonVal::as_array)
        .ok_or_else(|| "missing `projects` array".to_string())?;
    let mut projects = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(pobj) = item.as_object() else {
            continue;
        };
        let Some(name) = pobj.str_field("name") else {
            continue;
        };
        let Some(path) = pobj.str_field("path") else {
            continue;
        };
        let display_path = pobj.str_field("display_path").unwrap_or(path).to_string();
        let session = pobj.str_field("session").map(str::to_string);
        projects.push(ProjectEntry {
            name: name.to_string(),
            path: path.to_string(),
            display_path,
            session,
        });
    }
    Ok(ProjectList {
        default_dir,
        default_dir_display,
        sessions,
        projects,
    })
}

/// The array of strings `key` holds in the JSON object `raw`, as in `iskra upload --json`.
pub(crate) fn parse_string_list(raw: &str, key: &str) -> Option<Vec<String>> {
    let val = JsonParser::new(json_payload(raw)).parse_root().ok()?;
    val.as_object()?
        .get(key)?
        .as_array()?
        .iter()
        .map(|item| match item {
            JsonVal::Str(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

/// Parse the JSON emitted by `iskra projects mkdir --json`.
pub fn parse_created_project(raw: &str) -> Result<CreatedProject, String> {
    let val = JsonParser::new(json_payload(raw)).parse_root()?;
    let obj = val
        .as_object()
        .ok_or_else(|| "expected JSON object from `iskra projects mkdir`".to_string())?;
    let name = obj
        .str_field("name")
        .ok_or_else(|| "missing `name` in project receipt".to_string())?
        .to_string();
    let path = obj
        .str_field("path")
        .ok_or_else(|| "missing `path` in project receipt".to_string())?
        .to_string();
    let created_dir = obj.bool_field("created_dir").unwrap_or(false);
    Ok(CreatedProject {
        name,
        path,
        created_dir,
    })
}

// ---------------------------------------------------------------------------------------------
// Minimal zero-dependency JSON parser for `iskra projects` receipts
// ---------------------------------------------------------------------------------------------

enum JsonVal {
    Null,
    Bool(bool),
    Str(String),
    Arr(Vec<JsonVal>),
    Obj(Vec<(String, JsonVal)>),
    Other,
}

struct JsonObj<'a>(&'a [(String, JsonVal)]);

impl<'a> JsonObj<'a> {
    fn get(&self, key: &str) -> Option<&'a JsonVal> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn str_field(&self, key: &str) -> Option<&'a str> {
        match self.get(key) {
            Some(JsonVal::Str(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    fn bool_field(&self, key: &str) -> Option<bool> {
        match self.get(key) {
            Some(JsonVal::Bool(b)) => Some(*b),
            _ => None,
        }
    }
}

impl JsonVal {
    fn as_object(&self) -> Option<JsonObj<'_>> {
        match self {
            Self::Obj(pairs) => Some(JsonObj(pairs)),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonVal]> {
        match self {
            Self::Arr(items) => Some(items),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn parse_root(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        let v = self.parse_value(0)?;
        self.skip_ws();
        Ok(v)
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonVal, String> {
        if depth > 32 {
            return Err("JSON nesting too deep".to_string());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b't') if self.eat(b"true") => Ok(JsonVal::Bool(true)),
            Some(b'f') if self.eat(b"false") => Ok(JsonVal::Bool(false)),
            Some(b'n') if self.eat(b"null") => Ok(JsonVal::Null),
            Some(b'-') | Some(b'0'..=b'9') => {
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
                    )
                {
                    self.pos += 1;
                }
                Ok(JsonVal::Other)
            }
            _ => Err("unexpected token in JSON".to_string()),
        }
    }

    fn eat(&mut self, lit: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonVal, String> {
        self.pos += 1; // `{`
        self.skip_ws();
        let mut pairs = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(pairs));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("expected string key in JSON object".to_string());
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected `:` in JSON object".to_string());
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            pairs.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(pairs));
                }
                _ => return Err("expected `,` or `}` in JSON object".to_string()),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonVal, String> {
        self.pos += 1; // `[`
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(items));
                }
                _ => return Err("expected `,` or `]` in JSON array".to_string()),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // opening `"`
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = *self
                        .bytes
                        .get(self.pos)
                        .ok_or_else(|| "unterminated escape".to_string())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(
                                self.bytes
                                    .get(self.pos..self.pos + 4)
                                    .ok_or_else(|| "truncated \\u escape".to_string())?,
                            )
                            .map_err(|_| "invalid \\u escape".to_string())?;
                            let code = u32::from_str_radix(hex, 16)
                                .map_err(|_| "invalid hex in \\u escape".to_string())?;
                            self.pos += 4;
                            if (0xD800..=0xDBFF).contains(&code)
                                && self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u")
                                && let Some(low_hex) = self
                                    .bytes
                                    .get(self.pos + 2..self.pos + 6)
                                    .and_then(|s| std::str::from_utf8(s).ok())
                                && let Ok(low) = u32::from_str_radix(low_hex, 16)
                                && (0xDC00..=0xDFFF).contains(&low)
                            {
                                self.pos += 6;
                                let combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                if let Some(ch) = char::from_u32(combined) {
                                    out.push(ch);
                                }
                            } else if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => return Err("unknown JSON escape".to_string()),
                    }
                }
                _ => {
                    // `self.input` is already valid UTF-8 and `self.pos - 1` is on a char boundary.
                    let Some(ch) = self.input[self.pos - 1..].chars().next() else {
                        return Err("unexpected EOF in JSON string".to_string());
                    };
                    out.push(ch);
                    self.pos += ch.len_utf8() - 1;
                }
            }
        }
        Err("unterminated JSON string".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_project_list_and_created_receipts() {
        let raw = r#"{"default_dir":"/home/u/workspace","default_dir_display":"~/workspace","projects":[{"name":"iskra","path":"/home/u/workspace/iskra","display_path":"~/workspace/iskra","session":"iskra"},{"name":"demo","path":"/home/u/workspace/demo","display_path":"~/workspace/demo","session":null}]}"#;
        let list = parse_project_list(raw).unwrap();
        assert_eq!(list.default_dir.as_deref(), Some("/home/u/workspace"));
        assert_eq!(list.default_dir_display.as_deref(), Some("~/workspace"));
        assert_eq!(list.projects.len(), 2);
        assert_eq!(list.projects[0].name, "iskra");
        assert_eq!(list.projects[0].session.as_deref(), Some("iskra"));
        assert_eq!(list.projects[1].session, None);

        let created = parse_created_project(
            r#"{"name":"new-app","path":"/home/u/workspace/new-app","created_dir":true}"#,
        )
        .unwrap();
        assert_eq!(created.name, "new-app");
        assert_eq!(created.path, "/home/u/workspace/new-app");
        assert!(created.created_dir);
    }

    #[test]
    fn create_preview_handles_bare_names_and_explicit_paths() {
        assert_eq!(
            create_preview("my-tool", Some("~/workspace")),
            Some((
                "+ Create my-tool".to_string(),
                "~/workspace/my-tool".to_string()
            ))
        );
        assert_eq!(
            create_preview("~/scratch/repro", Some("~/workspace")),
            Some(("+ Create repro".to_string(), "~/scratch/repro".to_string()))
        );
        assert_eq!(create_preview("foo/../bar", Some("~/workspace")), None);
        assert_eq!(create_preview("my-tool", None), None);
        assert_eq!(
            create_preview("/tmp/demo", None),
            Some(("+ Create demo".to_string(), "/tmp/demo".to_string()))
        );
    }
}
