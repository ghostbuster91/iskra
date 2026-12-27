//! Async `iskra projects` worker and JSON decoder for the GUI's Open Project picker (ADR-0025).
//!
//! Runs `iskra projects list --json` and `iskra projects mkdir --json` through [`CliRunner`] on a
//! short-lived thread so filesystem I/O never touches the GUI render loop or `iskra-server` and
//! works identically over `iskra remote`.

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Map, Value};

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
    /// Why `projects` is empty, for the picker to show in place of rows.
    pub hint: Option<String>,
}

/// Answer from `iskra projects mkdir --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedProject {
    pub name: String,
    pub path: String,
    pub created_dir: bool,
    /// The live session of the project, if it has one.
    pub session: Option<String>,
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

/// The JSON object `iskra` printed on a line of `raw`, past any banner lines (e.g. SSH MOTD / shell
/// rc chatter).
fn json_object(raw: &str) -> Option<Map<String, Value>> {
    raw.lines().find_map(|line| serde_json::from_str(line).ok())
}

fn str_field(obj: &Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)?.as_str().map(str::to_string)
}

/// Parse the JSON emitted by `iskra projects list --json`.
pub fn parse_project_list(raw: &str) -> Result<ProjectList, String> {
    let obj = json_object(raw).ok_or("expected JSON object from `iskra projects list`")?;
    let sessions = obj
        .get("sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let projects = obj
        .get("projects")
        .and_then(Value::as_array)
        .ok_or("missing `projects` array")?
        .iter()
        .filter_map(|item| {
            let item = item.as_object()?;
            let path = str_field(item, "path")?;
            Some(ProjectEntry {
                name: str_field(item, "name")?,
                display_path: str_field(item, "display_path").unwrap_or_else(|| path.clone()),
                session: str_field(item, "session"),
                path,
            })
        })
        .collect();
    Ok(ProjectList {
        default_dir: str_field(&obj, "default_dir"),
        default_dir_display: str_field(&obj, "default_dir_display"),
        sessions,
        projects,
        hint: str_field(&obj, "hint"),
    })
}

/// The array of strings `key` holds in the JSON object `raw`, as in `iskra upload --json`.
pub(crate) fn parse_string_list(raw: &str, key: &str) -> Option<Vec<String>> {
    json_object(raw)?
        .get(key)?
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_string))
        .collect()
}

/// Parse the JSON emitted by `iskra projects mkdir --json`.
pub fn parse_created_project(raw: &str) -> Result<CreatedProject, String> {
    let obj = json_object(raw).ok_or("expected JSON object from `iskra projects mkdir`")?;
    Ok(CreatedProject {
        name: str_field(&obj, "name").ok_or("missing `name` in project receipt")?,
        path: str_field(&obj, "path").ok_or("missing `path` in project receipt")?,
        created_dir: obj
            .get("created_dir")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        session: str_field(&obj, "session"),
    })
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

        // A banner before the receipt, even one that starts like JSON.
        let created =
            parse_created_project("Welcome\n{ box }\n{\"name\":\"za\\u017c\",\"path\":\"/p\"}\n")
                .unwrap();
        assert_eq!(created.name, "zaż");
        assert!(!created.created_dir);
        assert!(parse_created_project("Welcome\n").is_err());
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
