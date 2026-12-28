//! `iskra projects`: discover project directories and open/create project-rooted sessions
//! (ADR-0025).
//!
//! Runs strictly in `iskra-cli` (and via `CliRunner` from `iskra-gui`), keeping filesystem scans
//! off both `iskra-server` and the GUI render loop and working identically over `iskra remote`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use iskra_config::ProjectsConfig;
use iskra_config::agents::expand_path;
use iskra_proto::{ClientMsg, ServerMsg, SessionOverview};

use serde_json::{Value, json};

use crate::{load_user_config, rpc};

const PROJECTS_USAGE: &str = "usage: iskra projects list [--json]\n       \
     iskra projects open <name|path> [--create] [--json]\n       \
     iskra projects mkdir <name|path> [--json]";

const MAX_PROJECTS: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiscoveredProject {
    pub name: String,
    pub path: String,
    pub display_path: String,
    pub session: Option<String>,
}

pub(crate) fn run(socket: &Path, args: &[String]) -> Result<(), String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(PROJECTS_USAGE.to_string());
    };
    match sub {
        "-h" | "--help" => {
            println!("{PROJECTS_USAGE}");
            Ok(())
        }
        "list" | "ls" => run_list(socket, &args[1..]),
        "open" => run_open(socket, &args[1..]),
        "mkdir" => run_mkdir(socket, &args[1..]),
        other => Err(format!(
            "unknown projects subcommand `{other}`\n{PROJECTS_USAGE}"
        )),
    }
}

fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn home_dir() -> Option<String> {
    std::env::var("HOME").ok().filter(|h| !h.is_empty())
}

fn shorten_home(path: &str, home: Option<&str>) -> String {
    if let Some(home) = home {
        let home = home.trim_end_matches('/');
        if !home.is_empty() {
            if path == home {
                return "~".to_string();
            }
            if let Some(rest) = path.strip_prefix(home)
                && rest.starts_with('/')
            {
                return format!("~{rest}");
            }
        }
    }
    path.to_string()
}

fn expand_configured_dir(raw: &str) -> Option<PathBuf> {
    let expanded = expand_path(raw, &env_lookup).ok()?;
    let p = PathBuf::from(expanded);
    if p.is_absolute() {
        Some(p)
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(p))
    }
}

fn resolve_default_dir(cfg: &ProjectsConfig) -> Option<PathBuf> {
    cfg.default_dir
        .as_deref()
        .or_else(|| cfg.dirs.first().map(String::as_str))
        .and_then(expand_configured_dir)
}

/// Cap directory traversal so huge non-git trees (e.g. `~` with `depth = 4`) can't stall scanning.
const MAX_VISITED_DIRS: usize = 20_000;

enum GitMarker {
    /// Main git repository (`.git/` directory).
    Repo,
    /// Linked git worktree or submodule (`.git` regular file): stop boundary, not a main repo.
    WorktreeOrSubmodule,
    None,
}

fn git_marker(dir: &Path) -> GitMarker {
    // Main git repositories have a `.git/` directory. Linked git worktrees (such as
    // `../<project>__worktrees/<branch>`) and submodules have a `.git` regular file, so
    // checking `is_dir()` naturally skips worktrees without spawning git.
    match std::fs::symlink_metadata(dir.join(".git")) {
        Ok(m) if m.file_type().is_dir() => GitMarker::Repo,
        Ok(m) if m.file_type().is_file() => GitMarker::WorktreeOrSubmodule,
        _ => GitMarker::None,
    }
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn skip_dir_name(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "node_modules" | "target")
}

fn scan_root(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    git_only: bool,
    visited: &mut usize,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if out.len() >= MAX_PROJECTS || depth > max_depth || *visited >= MAX_VISITED_DIRS {
        return;
    }
    *visited += 1;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if skip_dir_name(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // Follow symlinks only at depth 1 (e.g. a symlinked workspace entry); avoid cycles deeper.
        let is_dir = if meta.file_type().is_symlink() {
            depth == 1 && path.is_dir()
        } else {
            meta.file_type().is_dir()
        };
        if is_dir {
            children.push(path);
        }
    }
    children.sort();

    for child in children {
        if out.len() >= MAX_PROJECTS || *visited >= MAX_VISITED_DIRS {
            break;
        }
        match git_marker(&child) {
            GitMarker::Repo => {
                let canon = canonical_or_self(&child);
                if seen.insert(canon) {
                    out.push(child);
                }
                // Don't descend inside a discovered git repository.
                continue;
            }
            GitMarker::WorktreeOrSubmodule => {
                // Linked worktrees/submodules are never descended into; only list when `git_only` is off.
                if !git_only {
                    let canon = canonical_or_self(&child);
                    if seen.insert(canon) {
                        out.push(child);
                    }
                }
                continue;
            }
            GitMarker::None => {
                if !git_only {
                    let canon = canonical_or_self(&child);
                    if seen.insert(canon) {
                        out.push(child.clone());
                    }
                }
            }
        }
        if depth < max_depth {
            scan_root(&child, depth + 1, max_depth, git_only, visited, seen, out);
        }
    }
}

pub(crate) fn discover_projects(
    cfg: &ProjectsConfig,
    overview: &[SessionOverview],
) -> (Option<String>, Vec<DiscoveredProject>) {
    let home = home_dir();
    let default_dir = resolve_default_dir(cfg).map(|p| p.to_string_lossy().into_owned());
    let max_depth = cfg.depth.clamp(1, 4);

    let mut visited = 0usize;
    let mut seen = HashSet::new();
    let mut raw_paths = Vec::new();
    for raw_root in &cfg.dirs {
        let Some(root) = expand_configured_dir(raw_root) else {
            continue;
        };
        if !root.is_dir() {
            continue;
        }
        scan_root(
            &root,
            1,
            max_depth,
            cfg.git_only,
            &mut visited,
            &mut seen,
            &mut raw_paths,
        );
    }

    // Index non-hidden live sessions strictly by canonical `cwd` (matching `iskra projects open`,
    // and avoiding false matches against plain `cwd: None` sessions like `"main"`).
    let mut by_cwd: HashMap<PathBuf, String> = HashMap::new();
    for s in overview.iter().filter(|s| !s.hidden) {
        if let Some(ref cwd) = s.cwd {
            by_cwd
                .entry(canonical_or_self(Path::new(cwd)))
                .or_insert_with(|| s.name.clone());
        }
    }

    let mut projects: Vec<DiscoveredProject> = raw_paths
        .into_iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_string_lossy().into_owned();
            let path = p.to_string_lossy().into_owned();
            let canon = canonical_or_self(&p);
            let session = by_cwd.get(&canon).cloned();
            let display_path = shorten_home(&path, home.as_deref());
            Some(DiscoveredProject {
                name,
                path,
                display_path,
                session,
            })
        })
        .collect();

    // Active sessions first, then alphabetical by name and path.
    projects.sort_by(|a, b| {
        b.session
            .is_some()
            .cmp(&a.session.is_some())
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.path.cmp(&b.path))
    });

    (default_dir, projects)
}

fn best_effort_overview(socket: &Path) -> Vec<SessionOverview> {
    match rpc(socket, ClientMsg::GetOverview) {
        Ok(ServerMsg::OverviewUpdate(ov)) => ov,
        _ => Vec::new(),
    }
}

/// Why the project list is empty, short enough for one row of the GUI's picker.
fn empty_list_hint(cfg: &ProjectsConfig) -> &'static str {
    if cfg.dirs.is_empty() {
        "Set `[projects] dirs = [\"~/workspace\"]` in your config."
    } else {
        "No projects found under `[projects] dirs`."
    }
}

fn run_list(socket: &Path, args: &[String]) -> Result<(), String> {
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!("{PROJECTS_USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown argument `{other}`\n{PROJECTS_USAGE}")),
        }
    }
    let (cfg, _warnings) = load_user_config()?;
    let overview = best_effort_overview(socket);
    let (default_dir, projects) = discover_projects(&cfg.projects, &overview);
    let home = home_dir();
    let default_display = default_dir
        .as_deref()
        .map(|d| shorten_home(d, home.as_deref()));
    let hint = projects.is_empty().then(|| empty_list_hint(&cfg.projects));

    if as_json {
        let items: Vec<Value> = projects
            .iter()
            .map(|p| {
                json!({
                    "name": p.name,
                    "path": p.path,
                    "display_path": p.display_path,
                    "session": p.session,
                })
            })
            .collect();
        let sessions: Vec<&str> = overview.iter().map(|s| s.name.as_str()).collect();
        println!(
            "{}",
            json!({
                "default_dir": default_dir,
                "default_dir_display": default_display,
                "sessions": sessions,
                "projects": items,
                "hint": hint,
            })
        );
        return Ok(());
    }

    if let Some(hint) = hint {
        println!("{hint}");
        return Ok(());
    }

    println!("{:<24} {:<20} PATH", "NAME", "SESSION");
    for p in &projects {
        let sess = p.session.as_deref().unwrap_or("-");
        println!("{:<24} {:<20} {}", p.name, sess, p.display_path);
    }
    Ok(())
}

/// Sanitize a directory name into a valid non-empty, non-numeric iskra session name.
pub(crate) fn session_name_for_path(path: &Path) -> String {
    let raw = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_string());
    let cleaned: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
    if cleaned.is_empty() {
        "project".to_string()
    } else if cleaned.bytes().all(|b| b.is_ascii_digit()) {
        format!("p-{cleaned}")
    } else {
        cleaned
    }
}

/// Resolve `<name|path>` against configured projects and `default_dir`.
fn resolve_target_path(
    cfg: &ProjectsConfig,
    spec: &str,
    discovered: &[DiscoveredProject],
) -> Result<PathBuf, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("project name or path cannot be empty".to_string());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("project name or path cannot contain control characters".to_string());
    }

    // Explicit home/absolute/relative path: `~`, `~/...`, `/...`, `./...`, `../...`.
    if trimmed == "~"
        || trimmed.starts_with("~/")
        || trimmed.starts_with('/')
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
    {
        let expanded = expand_path(trimmed, &env_lookup)?;
        let p = PathBuf::from(expanded);
        return if p.is_absolute() {
            Ok(p)
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(p))
                .map_err(|e| format!("cannot determine current directory: {e}"))
        };
    }

    // Exact match against an already-discovered project name (if no `/` separator).
    if !trimmed.contains('/') {
        let named: Vec<&DiscoveredProject> =
            discovered.iter().filter(|p| p.name == trimmed).collect();
        match named[..] {
            [] => {}
            [found] => return Ok(PathBuf::from(&found.path)),
            _ => {
                let paths: Vec<&str> = named.iter().map(|p| p.display_path.as_str()).collect();
                return Err(format!(
                    "{} projects are called `{trimmed}`; give the path of one: {}",
                    named.len(),
                    paths.join(", ")
                ));
            }
        }
    }

    // Otherwise resolve under `default_dir` (or `dirs[0]`). Reject `.` / `..` / root components
    // so a bare name cannot resolve to `default_dir` itself or escape it unexpectedly.
    let rel = Path::new(trimmed);
    for comp in rel.components() {
        if matches!(
            comp,
            std::path::Component::CurDir
                | std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        ) {
            return Err(format!("invalid relative project name `{trimmed}`"));
        }
    }
    let base = resolve_default_dir(cfg).ok_or_else(|| {
        "no `[projects] default_dir` or `[projects] dirs` configured; pass an absolute or `~/...` path"
            .to_string()
    })?;
    Ok(base.join(rel))
}

fn ensure_project_dir(path: &Path, create: bool) -> Result<bool, String> {
    if path.is_dir() {
        return Ok(false);
    }
    if path.exists() {
        return Err(format!("{} exists and is not a directory", path.display()));
    }
    if !create {
        return Err(format!(
            "{} does not exist (pass --create to create it)",
            path.display()
        ));
    }
    std::fs::create_dir_all(path)
        .map_err(|e| format!("failed to create {}: {e}", path.display()))?;
    Ok(true)
}

fn run_mkdir(socket: &Path, args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!("{PROJECTS_USAGE}");
                return Ok(());
            }
            "--" => {
                let rest = &args[i + 1..];
                if target.is_some() || rest.len() > 1 {
                    return Err(format!(
                        "unexpected extra argument after `--`\n{PROJECTS_USAGE}"
                    ));
                }
                if let Some(next) = rest.first() {
                    target = Some(next.clone());
                }
                break;
            }
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string());
            }
            other => return Err(format!("unknown argument `{other}`\n{PROJECTS_USAGE}")),
        }
        i += 1;
    }
    let Some(spec) = target else {
        return Err(format!("missing project name or path\n{PROJECTS_USAGE}"));
    };
    let (cfg, _warnings) = load_user_config()?;
    let path = resolve_target_path(&cfg.projects, &spec, &[])?;
    let created_dir = ensure_project_dir(&path, true)?;
    let abs = canonical_or_self(&path);
    let name = session_name_for_path(&abs);
    let abs_str = abs.to_string_lossy().into_owned();
    if as_json {
        println!(
            "{}",
            json!({
                "name": name,
                "path": abs_str,
                "created_dir": created_dir,
                "session": session_of_project(&abs, &best_effort_overview(socket)),
            })
        );
    } else {
        println!("{abs_str}");
    }
    Ok(())
}

/// The session a person has open on the project at `path`, a canonical one.
fn session_of_project(path: &Path, overview: &[SessionOverview]) -> Option<String> {
    let is_here = |cwd: &str| canonical_or_self(Path::new(cwd)) == path;
    overview
        .iter()
        .find(|s| !s.hidden && s.cwd.as_deref().is_some_and(is_here))
        .map(|s| s.name.clone())
}

fn pick_unique_session_name(base: &str, existing: &[SessionOverview]) -> String {
    if !existing.iter().any(|s| s.name == base) {
        return base.to_string();
    }
    for n in 2..=1000 {
        let candidate = format!("{base}-{n}");
        if !existing.iter().any(|s| s.name == candidate) {
            return candidate;
        }
    }
    format!("{base}-{}", std::process::id())
}

fn run_open(socket: &Path, args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut create = false;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--create" => create = true,
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!("{PROJECTS_USAGE}");
                return Ok(());
            }
            "--" => {
                let rest = &args[i + 1..];
                if target.is_some() || rest.len() > 1 {
                    return Err(format!(
                        "unexpected extra argument after `--`\n{PROJECTS_USAGE}"
                    ));
                }
                if let Some(next) = rest.first() {
                    target = Some(next.clone());
                }
                break;
            }
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string());
            }
            other => return Err(format!("unknown argument `{other}`\n{PROJECTS_USAGE}")),
        }
        i += 1;
    }
    let Some(spec) = target else {
        return Err(format!("missing project name or path\n{PROJECTS_USAGE}"));
    };
    let (cfg, _warnings) = load_user_config()?;
    let overview = match rpc(socket, ClientMsg::GetOverview)? {
        ServerMsg::OverviewUpdate(ov) => ov,
        ServerMsg::Error { message } => return Err(message),
        other => return Err(format!("unexpected reply: {other:?}")),
    };
    let (_, discovered) = discover_projects(&cfg.projects, &overview);
    let path = resolve_target_path(&cfg.projects, &spec, &discovered)?;
    let created_dir = ensure_project_dir(&path, create)?;
    let abs = canonical_or_self(&path);
    let abs_str = abs.to_string_lossy().into_owned();

    let existing_session = session_of_project(&abs, &overview);

    let (session_name, created_session) = if let Some(name) = existing_session {
        (name, false)
    } else {
        let base_name = session_name_for_path(&abs);
        let name = pick_unique_session_name(&base_name, &overview);
        match rpc(
            socket,
            ClientMsg::NewSession {
                name: name.clone(),
                cols: 80,
                rows: 24,
                cwd: Some(abs_str.clone()),
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        )? {
            ServerMsg::PaneCreated { .. } => (name, true),
            ServerMsg::Error { message } => return Err(message),
            other => return Err(format!("unexpected reply: {other:?}")),
        }
    };

    if as_json {
        println!(
            "{}",
            json!({
                "session": session_name,
                "path": abs_str,
                "created_dir": created_dir,
                "created_session": created_session,
            })
        );
    } else {
        let action = if created_session {
            "created"
        } else {
            "existing"
        };
        println!("session `{session_name}` ({action}) at {abs_str}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{PaneId, SessionId, TabId};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("iskra-projects-test-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fake_session(id: u64, name: &str, cwd: Option<&str>) -> SessionOverview {
        SessionOverview {
            id: SessionId(id),
            name: name.to_string(),
            cwd: cwd.map(str::to_string),
            active_tab: TabId(1),
            focused_pane: PaneId(1),
            last_used: false,
            cols: 80,
            rows: 24,
            attached_clients: 0,
            hidden: false,
            tabs: Vec::new(),
            floating: None,
        }
    }

    #[test]
    fn a_session_started_through_a_symlink_is_the_projects() {
        let root = TempDir::new("symlink-session");
        let project = root.0.join("project");
        std::fs::create_dir(&project).unwrap();
        let link = root.0.join("link");
        std::os::unix::fs::symlink(&project, &link).unwrap();
        let sessions = [
            fake_session(1, "none", None),
            fake_session(2, "elsewhere", root.0.to_str()),
            fake_session(3, "linked", link.to_str()),
        ];
        let project = canonical_or_self(&project);
        assert_eq!(
            session_of_project(&project, &sessions).as_deref(),
            Some("linked")
        );
        assert_eq!(session_of_project(&project, &sessions[..2]), None);
    }

    #[test]
    fn git_only_lists_real_git_repos_and_skips_empty_dirs_and_worktrees() {
        let root = TempDir::new("git-only");
        // Real git repo
        std::fs::create_dir_all(root.0.join("alpha/.git")).unwrap();
        std::fs::create_dir_all(root.0.join("beta/.git")).unwrap();
        // Empty dir -> must NOT be listed
        std::fs::create_dir_all(root.0.join("empty-project")).unwrap();
        // Non-git dir with files -> must NOT be listed
        std::fs::create_dir_all(root.0.join("notes")).unwrap();
        std::fs::write(root.0.join("notes/readme.md"), "hi").unwrap();
        // Linked git worktree (`.git` is a file, not a dir) -> must NOT be listed
        std::fs::create_dir_all(root.0.join("alpha-wt")).unwrap();
        std::fs::write(
            root.0.join("alpha-wt/.git"),
            "gitdir: ../alpha/.git/worktrees/wt",
        )
        .unwrap();
        // Hidden dir with `.git` -> skipped
        std::fs::create_dir_all(root.0.join(".hidden/.git")).unwrap();

        let cfg = ProjectsConfig {
            dirs: vec![root.0.to_string_lossy().into_owned()],
            depth: 1,
            git_only: true,
            default_dir: None,
        };
        let beta_path = std::fs::canonicalize(root.0.join("beta"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let overview = vec![fake_session(1, "custom-beta", Some(&beta_path))];

        let (default_dir, projects) = discover_projects(&cfg, &overview);
        assert_eq!(default_dir, Some(root.0.to_string_lossy().into_owned()));
        // Active session (`beta`) sorted before inactive (`alpha`).
        let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["beta", "alpha"]);
        assert_eq!(projects[0].session.as_deref(), Some("custom-beta"));
        assert_eq!(projects[1].session, None);
    }

    #[test]
    fn depth_scans_nested_repos_and_stops_at_repo_boundary() {
        let root = TempDir::new("depth");
        std::fs::create_dir_all(root.0.join("org/service/.git")).unwrap();
        // Repo inside a repo (e.g. vendored) must not be scanned once parent matched
        std::fs::create_dir_all(root.0.join("top/.git")).unwrap();
        std::fs::create_dir_all(root.0.join("top/sub/.git")).unwrap();
        // Worktrees folder at depth 1 containing linked worktree at depth 2
        std::fs::create_dir_all(root.0.join("top__worktrees/feat")).unwrap();
        std::fs::write(
            root.0.join("top__worktrees/feat/.git"),
            "gitdir: ../../top/.git/worktrees/feat",
        )
        .unwrap();

        let cfg = ProjectsConfig {
            dirs: vec![root.0.to_string_lossy().into_owned()],
            depth: 2,
            git_only: true,
            default_dir: None,
        };
        let (_, projects) = discover_projects(&cfg, &[]);
        let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["service", "top"]);
    }

    #[test]
    fn a_name_that_several_projects_have_names_none_of_them() {
        let project = |path: &str| DiscoveredProject {
            name: path.rsplit('/').next().unwrap().to_string(),
            path: path.to_string(),
            display_path: path.to_string(),
            session: None,
        };
        let all = ["/a/api", "/b/api", "/b/web"].map(project);
        let resolve = |spec| resolve_target_path(&ProjectsConfig::default(), spec, &all);
        assert_eq!(resolve("web").unwrap(), PathBuf::from("/b/web"));
        assert_eq!(resolve("/b/api").unwrap(), PathBuf::from("/b/api"));
        let refused = resolve("api").unwrap_err();
        assert!(refused.contains("/a/api, /b/api"), "{refused}");
    }

    #[test]
    fn resolve_target_path_creates_under_default_dir_and_rejects_traversal() {
        let root = TempDir::new("resolve");
        let cfg = ProjectsConfig {
            dirs: vec![root.0.to_string_lossy().into_owned()],
            depth: 1,
            git_only: true,
            default_dir: None,
        };
        assert_eq!(
            resolve_target_path(&cfg, "new-app", &[]).unwrap(),
            root.0.join("new-app")
        );
        assert!(resolve_target_path(&cfg, "foo/../bar", &[]).is_err());
        assert!(resolve_target_path(&cfg, ".", &[]).is_err());
        assert_eq!(
            resolve_target_path(&cfg, "/tmp/custom-proj", &[]).unwrap(),
            PathBuf::from("/tmp/custom-proj")
        );
    }

    #[test]
    fn git_only_false_respects_depth_and_worktrees_stop_descent() {
        let root = TempDir::new("depth-non-git");
        std::fs::create_dir_all(root.0.join("group/notes")).unwrap();
        std::fs::create_dir_all(root.0.join("top__worktrees/feat/vendor/inner/.git")).unwrap();
        std::fs::write(
            root.0.join("top__worktrees/feat/.git"),
            "gitdir: ../../top/.git/worktrees/feat",
        )
        .unwrap();

        let cfg_non_git = ProjectsConfig {
            dirs: vec![root.0.to_string_lossy().into_owned()],
            depth: 2,
            git_only: false,
            default_dir: None,
        };
        let (_, non_git) = discover_projects(&cfg_non_git, &[]);
        let names: Vec<&str> = non_git.iter().map(|p| p.name.as_str()).collect();
        assert!(
            names.contains(&"group") && names.contains(&"notes"),
            "{names:?}"
        );
        assert!(
            !names.contains(&"inner"),
            "must not descend into worktree: {names:?}"
        );

        let cfg_git = ProjectsConfig {
            dirs: vec![root.0.to_string_lossy().into_owned()],
            depth: 4,
            git_only: true,
            default_dir: None,
        };
        let (_, git_only) = discover_projects(&cfg_git, &[]);
        assert!(
            git_only.is_empty(),
            "depth 4 must not descend inside linked worktree: {git_only:?}"
        );
    }
}
