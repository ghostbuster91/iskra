//! Lightweight native git worktree manager (`iskra wt`).
//!
//! Runs strictly inside `iskra-cli` — git subprocesses, file copies/symlinks, and `post_create`
//! hooks never touch `iskra-server`'s single-threaded event loop.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use iskra_config::agents::expand_path;
use iskra_config::{Config, LayoutPaneSpec, LayoutSpec, MergeStrategy, WorktreeConfig};
use iskra_proto::{
    ClientMsg, PaneId, PaneOverview, ServerMsg, SessionOverview, SplitAxis, TabId, TabOverview,
};

use serde_json::{Value, json};

use crate::git::{
    branch_exists, current_branch, default_branch, git_bytes, git_dir, git_output, is_ancestor,
    is_ignored, is_merged, local_branch, merge_conflicts, merge_target, record_merge_target,
    retarget_merges, toplevel,
};
use crate::target::TakeFocus;
use crate::{
    AgentLaunch, LayoutTab, env_session, is_agent_command, pane_option, rpc, spawn_layout_tab,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub bare: bool,
}

impl GitWorktree {
    pub fn handle(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Convert a git branch name (e.g. `feat/auth-flow`) into a filesystem-safe handle (`feat-auth-flow`).
pub fn slugify_branch(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    let mut prev_dash = false;
    for ch in branch.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "wt".to_string()
    } else {
        out
    }
}

/// Parse `git worktree list --porcelain` output into structured `GitWorktree` entries.
pub fn parse_worktree_porcelain(stdout: &str) -> Vec<GitWorktree> {
    let mut out = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut head = String::new();
    let mut branch: Option<String> = None;
    let mut bare = false;

    let flush = |out: &mut Vec<GitWorktree>,
                 path: &mut Option<PathBuf>,
                 head: &mut String,
                 branch: &mut Option<String>,
                 bare: &mut bool| {
        if let Some(p) = path.take() {
            out.push(GitWorktree {
                path: p,
                head: std::mem::take(head),
                branch: branch.take(),
                bare: std::mem::replace(bare, false),
            });
        }
    };

    for line in stdout.lines() {
        if line.trim().is_empty() {
            flush(&mut out, &mut path, &mut head, &mut branch, &mut bare);
        } else if let Some(p) = line.strip_prefix("worktree ") {
            flush(&mut out, &mut path, &mut head, &mut branch, &mut bare);
            path = Some(PathBuf::from(p.trim()));
        } else if let Some(h) = line.strip_prefix("HEAD ") {
            head = h.trim().to_string();
        } else if let Some(b) = line.strip_prefix("branch ") {
            let trimmed = b.trim();
            branch = Some(
                trimmed
                    .strip_prefix("refs/heads/")
                    .unwrap_or(trimmed)
                    .to_string(),
            );
        } else if line.trim() == "bare" {
            bare = true;
        }
    }
    flush(&mut out, &mut path, &mut head, &mut branch, &mut bare);
    out
}

fn list_git_worktrees(cwd: &Path) -> Result<Vec<GitWorktree>, String> {
    let raw = git_output(cwd, &["worktree", "list", "--porcelain"])?;
    Ok(parse_worktree_porcelain(&raw))
}

/// The checkout that stands for the repository: its config, the files new worktrees get, and the
/// branch merged into when nothing else says one. Of a bare repository, which has no checkout of
/// its own, it is the worktree on `[worktree] base_branch`, else on the repository's `HEAD`.
fn main_worktree_root(cwd: &Path) -> Result<PathBuf, String> {
    let wts = list_git_worktrees(cwd)?;
    let Some(first) = wts.first() else {
        return Err("not inside a git repository".to_string());
    };
    if !first.bare {
        return Ok(first.path.clone());
    }
    let base = crate::agent::load_config()?.worktree.base_branch;
    let branch = base
        .or_else(|| current_branch(&first.path))
        .unwrap_or_else(|| "main".to_string());
    wts.iter()
        .find(|w| w.branch.as_deref() == Some(branch.as_str()))
        .map(|w| w.path.clone())
        .ok_or_else(|| {
            format!(
                "{} is a bare repository and has no worktree on `{branch}`; make one with \
                 `git worktree add`, or set `[worktree] base_branch` to a branch that has one",
                first.path.display()
            )
        })
}

/// Where a relative `[worktree] dir` starts, and what `{project}` stands for: the main checkout,
/// or a bare repository. One in a hidden directory (`project/.bare`) goes by the directory that is
/// in.
fn worktree_anchor(main_root: &Path) -> (PathBuf, String) {
    let bare = list_git_worktrees(main_root)
        .ok()
        .and_then(|wts| wts.into_iter().next())
        .filter(|w| w.bare)
        .map(|w| w.path);
    let is_bare = bare.is_some();
    let mut anchor = bare.unwrap_or_else(|| main_root.to_path_buf());
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    if is_bare && name(&anchor).is_some_and(|n| n.starts_with('.')) {
        anchor.pop();
    }
    let project = name(&anchor).unwrap_or_else(|| "repo".to_string());
    let project = match project.strip_suffix(".git") {
        Some(stem) if is_bare => stem.to_string(),
        _ => project,
    };
    (anchor, project)
}

fn load_effective_config(repo_root: &Path) -> Result<Config, String> {
    let mut cfg = crate::agent::load_config()?;
    let project_cfg = repo_root.join(".iskra.toml");
    let proj_warnings = cfg.apply_project_override_trusted(&project_cfg)?;
    for w in proj_warnings {
        eprintln!("iskra project config warning: {w}");
    }
    Ok(cfg)
}

/// Validate a relative path from `.iskra.toml` (`copy_files`/`symlink_files`) so it cannot escape
/// the repository/worktree via absolute paths or `..` segments.
fn validate_relative_subpath(rel: &str, field: &str) -> Result<PathBuf, String> {
    if rel.is_empty() || rel.contains('\0') {
        return Err(format!("invalid empty or NUL path in `{field}`"));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(format!(
            "`{field}` entry `{rel}` must be relative to the repository root"
        ));
    }
    let mut clean = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "`{field}` entry `{rel}` must not escape the repository root"
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("`{field}` entry `{rel}` resolves to empty path"));
    }
    Ok(clean)
}

/// Validate a git branch/ref name before passing it as a positional CLI argument to `git`.
fn validate_git_ref(val: &str, label: &str) -> Result<(), String> {
    if val.is_empty() || val.starts_with('-') || val.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!(
            "invalid {label} `{val}`: must be non-empty, not start with `-`, and contain no control characters"
        ));
    }
    Ok(())
}

/// Validate a worktree handle so `--name` cannot escape `wt_parent`.
fn validate_dir_component(val: &str, label: &str) -> Result<(), String> {
    if val.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if val == "."
        || val == ".."
        || val.contains('/')
        || val.contains('\\')
        || val.contains('\0')
        || val.starts_with('-')
    {
        return Err(format!(
            "invalid {label} `{val}`: must be a single safe path segment"
        ));
    }
    Ok(())
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Directory the worktrees of a repository are created in (`[worktree] dir`), given its
/// [`worktree_anchor`].
fn worktree_parent(
    (anchor, project): (&Path, &str),
    cfg: &WorktreeConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    let raw = cfg.dir.as_str();
    let invalid = |why: &str| format!("invalid worktree.dir `{raw}`: {why}");
    // `{project}` goes in last, so a `$` in the repository's name is not expanded.
    let expanded = expand_path(raw, env).map_err(|e| invalid(&e))?;
    if expanded.replace("{project}", "").contains(['{', '}']) {
        return Err(invalid("the only placeholder is `{project}`"));
    }
    let dir = PathBuf::from(expanded.replace("{project}", project));
    if !dir.components().any(|c| matches!(c, Component::Normal(_))) {
        return Err(invalid("must name a directory"));
    }
    if expanded.starts_with('~') || dir.to_string_lossy().contains(char::is_control) {
        return Err(invalid("not a usable path"));
    }
    // Resolve `..` here: the path goes into tab directories, which are compared by component.
    let mut parent = PathBuf::new();
    for c in anchor.join(dir).components() {
        match c {
            Component::ParentDir => {
                parent.pop();
            }
            c => parent.push(c),
        }
    }
    if !parent
        .components()
        .any(|c| matches!(c, Component::Normal(_)))
    {
        return Err(invalid("must name a directory"));
    }
    Ok(parent)
}

/// Whether `path` is a checkout git lists for the repository at `main_root`.
fn is_worktree_of(main_root: &Path, path: &Path) -> Result<bool, String> {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let path = real(path);
    Ok(list_git_worktrees(main_root)?
        .iter()
        .any(|w| real(&w.path) == path))
}

/// First free `<prefix>/<source>-<n>` branch whose worktree directory doesn't exist either.
/// `<source>` is the source checkout's directory name (a worktree's handle when forking a fork).
pub(crate) fn next_free_branch(src_root: &Path, prefix: &str) -> Result<String, String> {
    let main_root = main_worktree_root(src_root)?;
    let cfg = load_effective_config(&main_root)?;
    let (anchor, project) = worktree_anchor(&main_root);
    let wt_parent = worktree_parent((&anchor, &project), &cfg.worktree, &env_var)?;
    let source = slugify_branch(
        &src_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    let existing: HashSet<String> = git_output(
        &main_root,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            &format!("refs/heads/{prefix}/"),
        ],
    )
    .unwrap_or_default()
    .lines()
    .map(str::to_string)
    .collect();
    (1..1000)
        .map(|n| format!("{prefix}/{source}-{n}"))
        .find(|b| !existing.contains(b) && !wt_parent.join(slugify_branch(b)).exists())
        .ok_or_else(|| format!("no free {prefix}/{source}-N branch name"))
}

fn default_worktree_layout() -> LayoutSpec {
    LayoutSpec {
        panes: vec![
            LayoutPaneSpec {
                split: None,
                target: None,
                ratio: 0.5,
                command: Some("<agent>".to_string()),
                focus: true,
            },
            LayoutPaneSpec {
                split: Some(SplitAxis::Horizontal),
                target: None,
                ratio: 0.55,
                command: None,
                focus: false,
            },
        ],
    }
}

fn copy_path_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let link = std::fs::read_link(src)?;
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::os::unix::fs::symlink(link, dst)?;
    } else if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_path_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else if meta.is_file() {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

/// Verify that no existing directory on the way to `wt_root/<clean>` is a symlink and that any
/// existing one resolves inside `wt_canon`. Prevents a tracked symlink in the worktree from directing
/// `copy_files`/`symlink_files` outside `wt_root`.
fn ensure_safe_worktree_dst(
    wt_root: &Path,
    wt_canon: &Path,
    clean: &Path,
    rel: &str,
    key: &str,
) -> Result<(), String> {
    let mut cur = wt_root.to_path_buf();
    for comp in clean.parent().into_iter().flat_map(Path::components) {
        let Component::Normal(seg) = comp else {
            return Err(format!("invalid relative path `{rel}` in {key}"));
        };
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing to write `{rel}` ({key}): destination traverses symlink `{}`",
                        cur.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => {
                return Err(format!(
                    "failed to inspect destination `{}` ({key}): {e}",
                    cur.display()
                ));
            }
        }
    }
    if let Some(parent) = wt_root.join(clean).parent()
        && parent.exists()
    {
        let parent_canon = std::fs::canonicalize(parent).map_err(|e| {
            format!(
                "failed to canonicalize destination parent `{}` ({key}): {e}",
                parent.display()
            )
        })?;
        if !parent_canon.starts_with(wt_canon) {
            return Err(format!(
                "refusing to write `{rel}` ({key}): destination resolves outside worktree root"
            ));
        }
    }
    Ok(())
}

fn apply_file_ops(main_root: &Path, wt_root: &Path, cfg: &Config) -> Result<(), String> {
    let main_canon = std::fs::canonicalize(main_root)
        .map_err(|e| format!("failed to canonicalize {}: {e}", main_root.display()))?;
    let wt_canon = std::fs::canonicalize(wt_root)
        .map_err(|e| format!("failed to canonicalize {}: {e}", wt_root.display()))?;
    let place = |rel: &str,
                 key: &str,
                 verb: &str,
                 put: &dyn Fn(&Path, &Path) -> std::io::Result<()>| {
        let clean = validate_relative_subpath(rel, &format!("worktree.{key}"))?;
        let src = main_root.join(&clean);
        let dst = wt_root.join(&clean);
        ensure_safe_worktree_dst(wt_root, &wt_canon, &clean, rel, &format!("worktree.{key}"))?;
        // What is there already stays, whatever it is: a tracked file, or a link that was carried.
        if src.symlink_metadata().is_err() || dst.symlink_metadata().is_ok() {
            return Ok(None);
        }
        match std::fs::canonicalize(&src) {
            Ok(src_canon) if src_canon.starts_with(&main_canon) => {}
            Ok(_) => {
                return Err(format!(
                    "refusing to {verb} `{rel}`: resolves outside repository root"
                ));
            }
            Err(_) => {
                return Err(format!(
                    "refusing to {verb} `{rel}`: target cannot be resolved inside repository root"
                ));
            }
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create parent for {verb} `{rel}`: {e}"))?;
            let parent_canon = std::fs::canonicalize(parent)
                .map_err(|e| format!("failed to canonicalize parent for {verb} `{rel}`: {e}"))?;
            if !parent_canon.starts_with(&wt_canon) {
                return Err(format!(
                    "refusing to {verb} `{rel}`: destination resolves outside worktree root"
                ));
            }
        }
        put(&src, &dst).map_err(|e| format!("failed to {verb} `{rel}` into worktree: {e}"))?;
        Ok(Some(clean))
    };
    for rel in &cfg.worktree.copy_files {
        place(rel, "copy_files", "copy", &copy_path_recursive)?;
    }
    for rel in &cfg.worktree.symlink_files {
        let link = |src: &Path, dst: &Path| std::os::unix::fs::symlink(src, dst);
        if let Some(clean) = place(rel, "symlink_files", "symlink", &link)? {
            exclude_symlink(main_root, wt_root, &clean)?;
        }
    }
    Ok(())
}

/// Keep a `symlink_files` link out of `git add -A`. A pattern such as `node_modules/` ignores only
/// a directory, so git reports the link in its place as untracked; committed and merged, it would
/// replace the real directory in the main checkout. Entries the main checkout does not ignore are
/// left alone: excluding those would hide them from its `git status` as well.
fn exclude_symlink(main_root: &Path, wt_root: &Path, clean: &Path) -> Result<(), String> {
    let Some(rel) = clean.to_str() else {
        return Ok(());
    };
    if !is_ignored(main_root, rel) || is_ignored(wt_root, rel) {
        return Ok(());
    }
    let mut line = String::from("/");
    for ch in rel.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ' ') {
            line.push('\\');
        }
        line.push(ch);
    }
    // Shared by every worktree of the repository; git has no such file for one worktree.
    let file = wt_root.join(git_output(
        wt_root,
        &["rev-parse", "--git-path", "info/exclude"],
    )?);
    let failed = |e: std::io::Error| format!("failed to update {}: {e}", file.display());
    let mut contents = match std::fs::read(&file) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(failed(e)),
    };
    if contents
        .split(|b| *b == b'\n')
        .any(|l| l == line.as_bytes())
    {
        return Ok(());
    }
    if !contents.is_empty() && !contents.ends_with(b"\n") {
        contents.push(b'\n');
    }
    contents.extend_from_slice(line.as_bytes());
    contents.push(b'\n');
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    std::fs::write(&file, contents).map_err(failed)
}

/// Ignored files in `checkout` that merging `branch` into `target` would destroy. Git refuses to
/// overwrite untracked files, but replaces ignored ones, whole directories included, without a word.
fn ignored_files_lost_by_merge(
    checkout: &Path,
    target: &str,
    branch: &str,
) -> Result<Vec<String>, String> {
    let out = git_bytes(
        checkout,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            "--diff-filter=A",
            "-z",
            &format!("{target}...{branch}"),
            "--",
        ],
    )?;
    let mut lost = Vec::new();
    for raw in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let rel = String::from_utf8_lossy(raw).into_owned();
        // What is in the way: something at the path itself, or a file where it needs a directory.
        let mut at = PathBuf::new();
        let in_the_way = Path::new(&rel).components().find_map(|comp| {
            at.push(comp);
            let meta = checkout.join(&at).symlink_metadata().ok()?;
            (!meta.is_dir() || at == Path::new(&rel)).then(|| at.clone())
        });
        let Some(path) = in_the_way.as_deref().and_then(Path::to_str) else {
            continue;
        };
        if is_ignored(checkout, path)
            && !(path == rel && same_as_commit(checkout, branch, path))
            && !lost.iter().any(|l| l == path)
        {
            lost.push(path.to_string());
        }
    }
    Ok(lost)
}

fn run_post_create_hooks(wt_root: &Path, cfg: &Config) -> Result<(), String> {
    for cmd_str in &cfg.worktree.post_create {
        let status = Command::new("/bin/sh")
            .args(["-c", cmd_str])
            .current_dir(wt_root)
            // Stdout is for the command's own answer (`--json`).
            .stdout(std::io::stderr())
            .status()
            .map_err(|e| format!("failed to execute post_create hook `{cmd_str}`: {e}"))?;
        if !status.success() {
            return Err(format!(
                "post_create hook `{cmd_str}` exited with status {}",
                status.code().unwrap_or(1)
            ));
        }
    }
    Ok(())
}

fn fetch_overview_best_effort(socket: &Path) -> Vec<SessionOverview> {
    match rpc(socket, ClientMsg::GetOverview) {
        Ok(ServerMsg::OverviewUpdate(ov)) => ov,
        _ => Vec::new(),
    }
}

/// The tab of a worktree.
#[derive(Debug, Clone)]
struct WorktreeTab {
    session: String,
    id: TabId,
    name: String,
    agent: Option<String>,
    /// Some of its panes are somewhere else, so it is not the worktree's alone.
    shared: bool,
}

impl WorktreeTab {
    /// Close it, unless it is shared. Best effort: what it was opened for is gone already.
    fn close_after_worktree(&self, socket: &Path) {
        if self.shared {
            println!("{}", self.why_left_open());
            return;
        }
        let _ = rpc(
            socket,
            ClientMsg::CloseTab {
                session: Some(self.session.clone()),
                tab: Some(self.id),
            },
        );
    }

    fn why_left_open(&self) -> String {
        format!(
            "left the tab `{}` of session `{}` open: it also has panes outside the worktree",
            self.name, self.session
        )
    }
}

/// The tab of the worktree at `wt_path`, or without one the tab called `handle`. A tab that has
/// nothing else in it comes before one that is shared, and then the current session's.
fn find_tab_for_handle(
    overview: &[SessionOverview],
    handle: &str,
    wt_path: Option<&Path>,
) -> Option<WorktreeTab> {
    let cur_session = env_session();
    let elsewhere = |s: &SessionOverview| cur_session.as_deref() != Some(s.name.as_str());
    let found = |s: &SessionOverview, t: &TabOverview, shared: bool| WorktreeTab {
        session: s.name.clone(),
        id: t.id,
        name: t.name.clone(),
        agent: t.agent.as_ref().map(|a| a.display_state().to_string()),
        shared,
    };
    let tabs = || {
        overview
            .iter()
            .flat_map(|s| s.tabs.iter().map(move |t| (s, t)))
    };

    // No worktree of that name: go by the name of the tab.
    let Some(wt_path) = wt_path else {
        return tabs()
            .filter(|(_, t)| t.name == handle)
            .min_by_key(|(s, _)| elsewhere(s))
            .map(|(s, t)| found(s, t, false));
    };
    // Only a tab working in it: another repository can have a worktree of the same name, and
    // callers close or select what is found here.
    let inside = |cwd: &str| Path::new(cwd).starts_with(wt_path);
    tabs()
        .filter_map(|(s, t)| {
            let mut cwds = t.panes.iter().filter_map(|pane| pane.cwd.as_deref());
            let shared = !cwds.clone().all(inside);
            cwds.any(inside).then_some((s, t, shared))
        })
        .min_by_key(|(s, _, shared)| (*shared, elsewhere(s)))
        .map(|(s, t, shared)| found(s, t, shared))
        // A tab that says where none of its panes are may still be it.
        .or_else(|| {
            tabs()
                .filter(|(_, t)| t.name == handle && t.panes.iter().all(|p| p.cwd.is_none()))
                .min_by_key(|(s, _)| elsewhere(s))
                .map(|(s, t)| found(s, t, false))
        })
}

/// The worktree called `handle_or_branch`, else the one on that branch: a worktree can be on a
/// branch that has the name of another one.
fn find_worktree<'a>(wts: &'a [GitWorktree], handle_or_branch: &str) -> Option<&'a GitWorktree> {
    wts.iter()
        .find(|w| w.handle() == handle_or_branch)
        .or_else(|| {
            wts.iter()
                .find(|w| w.branch.as_deref() == Some(handle_or_branch))
        })
        .or_else(|| {
            let slug = slugify_branch(handle_or_branch);
            wts.iter().find(|w| w.handle() == slug)
        })
}

pub fn wt_usage() {
    eprintln!("{WT_USAGE}");
}

/// `iskra wt` usage. `skill::tests` checks every `iskra wt` command in the agent skill against it.
pub(crate) const WT_USAGE: &str = "Usage: iskra wt <subcommand> [options]\n\n\
         Subcommands:\n  \
           iskra wt add <branch> [--base B] [--name HANDLE] [--layout L] [--agent A]\n               \
                         [--session S] [-b | --focus] [-p TEXT | -P FILE] [--no-hooks] [--no-file-ops]\n               \
                         [--headless] [--json] [--fork[=PANE]]\n  \
           iskra wt list [--json]                   List git worktrees with live iskra tab/agent status\n  \
           iskra wt open <handle> [--layout L] [--agent A] [--session S] [-b | --focus]\n  \
           iskra wt close <handle>                  Close iskra tab, keep git worktree\n  \
           iskra wt remove <handle> [-f|--force] [--keep-branch]\n  \
           iskra wt merge [handle] [--rebase|--squash|--merge] [--into BASE] [--keep] [--dry-run]\n  \
           iskra wt finish [handle] [--pane P] [--keep]   Ask the worktree's agent to /iskra:merge\n  \
           iskra wt path <handle>                   Print worktree filesystem path";

pub fn run_wt(socket: &Path, args: &[String]) -> Result<(), crate::agent::CliError> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read cwd: {e}"))?;
    let verb = args.first().map(String::as_str);
    if !matches!(verb, None | Some("-h" | "--help" | "help")) {
        crate::remote::refuse_in_a_remote_shell("`iskra wt`")?;
    }
    match verb {
        Some("add") => cmd_wt_add(socket, &cwd, &args[1..]),
        Some("list") | Some("ls") => Ok(cmd_wt_list(socket, &cwd, &args[1..])?),
        Some("open") => Ok(cmd_wt_open(socket, &cwd, &args[1..])?),
        Some("close") => Ok(cmd_wt_close(socket, &cwd, &args[1..])?),
        Some("remove") | Some("rm") => Ok(cmd_wt_remove(socket, &cwd, &args[1..])?),
        Some("merge") => Ok(cmd_wt_merge(socket, &cwd, &args[1..])?),
        Some("finish") => cmd_wt_finish(socket, &cwd, &args[1..]),
        Some("path") => Ok(cmd_wt_path(&cwd, &args[1..])?),
        None | Some("-h" | "--help" | "help") => {
            wt_usage();
            Ok(())
        }
        Some(other) => Err(format!("unknown `iskra wt` subcommand `{other}`").into()),
    }
}

fn cmd_wt_add(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), crate::agent::CliError> {
    let mut branch: Option<String> = None;
    let mut base: Option<String> = None;
    let mut handle_override: Option<String> = None;
    let mut layout_name: Option<String> = None;
    let mut agent_override: Option<String> = None;
    let mut session_override: Option<String> = None;
    let mut focus = TakeFocus::default();
    let mut prompt: Option<String> = None;
    let mut no_hooks = false;
    let mut no_file_ops = false;
    let mut headless = false;
    let mut as_json = false;
    // `--fork` / `--fork=PANE`: same as `iskra fork PANE --wt <branch>`.
    let mut fork: Option<Option<String>> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--base" => {
                i += 1;
                base = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after --base".to_string())?
                        .clone(),
                );
            }
            "--name" => {
                i += 1;
                handle_override = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after --name".to_string())?
                        .clone(),
                );
            }
            "--layout" | "-l" => {
                i += 1;
                layout_name = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after -l/--layout".to_string())?
                        .clone(),
                );
            }
            "--agent" | "-a" => {
                i += 1;
                agent_override = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after -a/--agent".to_string())?
                        .clone(),
                );
            }
            "--session" | "-s" => {
                i += 1;
                session_override = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after -s/--session".to_string())?
                        .clone(),
                );
            }
            flag if let Some(f) = TakeFocus::parse(flag) => focus = f,
            "-p" | "--prompt" => {
                i += 1;
                prompt = Some(
                    args.get(i)
                        .ok_or_else(|| "missing text after -p/--prompt".to_string())?
                        .clone(),
                );
            }
            "-P" | "--prompt-file" => {
                i += 1;
                let file = args
                    .get(i)
                    .ok_or_else(|| "missing file after -P/--prompt-file".to_string())?;
                prompt = Some(
                    std::fs::read_to_string(file)
                        .map_err(|e| format!("failed to read prompt file {file}: {e}"))?,
                );
            }
            "--no-hooks" => no_hooks = true,
            "--no-file-ops" => no_file_ops = true,
            "--headless" => headless = true,
            "--json" => as_json = true,
            "--fork" => fork = Some(None),
            other if other.starts_with("--fork=") => {
                fork = Some(Some(other["--fork=".len()..].to_string()));
            }
            other if !other.starts_with('-') && branch.is_none() => {
                branch = Some(other.to_string());
            }
            other => return Err(format!("unknown flag `{other}` for `iskra wt add`").into()),
        }
        i += 1;
    }

    let branch = branch.ok_or_else(|| "usage: iskra wt add <branch> [options]".to_string())?;
    if let Some(src_target) = fork {
        if base.is_some() || agent_override.is_some() || headless || handle_override.is_some() {
            return Err(
                "--base, --agent, --name and --headless can't be combined with --fork"
                    .to_string()
                    .into(),
            );
        }
        let mut fork_args = Vec::new();
        if let Some(target) = src_target {
            if target.starts_with('-') {
                return Err(format!("invalid --fork target `{target}`").into());
            }
            fork_args.push(target);
        }
        validate_git_ref(&branch, "branch")?;
        fork_args.extend(["--wt".to_string(), branch]);
        if let Some(l) = layout_name {
            fork_args.extend(["--layout".to_string(), l]);
        }
        if let Some(s) = session_override {
            fork_args.extend(["--session".to_string(), s]);
        }
        if let Some(p) = prompt {
            fork_args.extend(["-p".to_string(), p]);
        }
        match focus {
            TakeFocus::FromOwnPane => {}
            TakeFocus::Always => fork_args.push("--focus".to_string()),
            TakeFocus::Never => fork_args.push("-b".to_string()),
        }
        if as_json {
            fork_args.push("--json".to_string());
        }
        if no_hooks || no_file_ops {
            return Err("--no-hooks and --no-file-ops can't be combined with --fork"
                .to_string()
                .into());
        }
        return crate::agent::run_fork(socket, &fork_args);
    }
    let wt = create_worktree(
        cwd,
        &WtCreateOpts {
            branch: &branch,
            base: base.as_deref(),
            handle: handle_override.as_deref(),
            no_hooks,
            no_file_ops,
            require_new: false,
            merge_into: None,
            layout: layout_name.as_deref(),
            headless,
        },
        None,
    )?;

    let mut created_tab: Option<TabId> = None;
    let mut created_pane: Option<PaneId> = None;
    if !headless {
        let agent = agent_override.unwrap_or_else(|| wt.cfg.worktree.default_agent.clone());
        let LayoutTab { tab, pane, .. } = open_worktree_tab(
            socket,
            &wt,
            layout_name.as_deref(),
            session_override.as_deref(),
            &AgentLaunch::Fresh {
                agent: &agent,
                prompt: prompt.as_deref(),
            },
            focus,
        )?;
        created_tab = Some(tab);
        created_pane = Some(pane);
    }

    let handle = &wt.handle;
    let wt_path = &wt.path;
    if as_json {
        println!(
            "{}",
            json!({
                "handle": handle,
                "branch": branch,
                "path": wt_path.to_string_lossy(),
                "tab": created_tab.map(|t| t.0),
                "pane": created_pane.map(|p| p.0),
            })
        );
    } else if let (Some(tab), Some(pane)) = (created_tab, created_pane) {
        println!(
            "worktree `{handle}` ({branch}) at {}  tab={} pane={}",
            wt_path.display(),
            tab.0,
            pane.0
        );
    } else {
        println!("worktree `{handle}` ({branch}) at {}", wt_path.display());
    }
    Ok(())
}

/// Options for [`create_worktree`].
pub(crate) struct WtCreateOpts<'a> {
    pub branch: &'a str,
    /// Start point for a new branch (default: `[worktree] base_branch`, then the current branch).
    pub base: Option<&'a str>,
    pub handle: Option<&'a str>,
    pub no_hooks: bool,
    pub no_file_ops: bool,
    /// Fail instead of reusing an existing worktree directory or branch (`iskra fork --wt`).
    pub require_new: bool,
    /// Where a new branch merges back to. `None`: the local branch `base` names, if it does.
    pub merge_into: Option<&'a str>,
    /// The layout [`open_worktree_tab`] will be asked for, so that a wrong name is found before
    /// anything is made.
    pub layout: Option<&'a str>,
    /// No tab is opened, so the layout does not matter.
    pub headless: bool,
}

/// A worktree created (or reused) by [`create_worktree`].
pub(crate) struct CreatedWorktree {
    pub handle: String,
    pub path: PathBuf,
    pub cfg: Config,
}

/// Runs inside a freshly created worktree before `copy_files`/`symlink_files`/`post_create`.
pub(crate) type BeforeHooks<'a> = &'a dyn Fn(&Path) -> Result<(), String>;

/// In the git directory of a worktree whose setup has not finished: `iskra wt add` left it there
/// when a file operation or a hook failed, and finishes the setup the next time.
const SETUP_PENDING: &str = "iskra-setup-pending";

/// `git worktree add` (unless the directory exists) plus file ops and `post_create`, all in this
/// CLI process. `before_hooks` runs only for a newly created worktree.
pub(crate) fn create_worktree(
    cwd: &Path,
    opts: &WtCreateOpts,
    before_hooks: Option<BeforeHooks>,
) -> Result<CreatedWorktree, String> {
    let main_root = main_worktree_root(cwd)?;
    let cfg = load_effective_config(&main_root)?;
    create_worktree_with(cwd, &main_root, cfg, opts, before_hooks)
}

fn create_worktree_with(
    cwd: &Path,
    main_root: &Path,
    cfg: Config,
    opts: &WtCreateOpts,
    before_hooks: Option<BeforeHooks>,
) -> Result<CreatedWorktree, String> {
    let handle = opts
        .handle
        .map(str::to_string)
        .unwrap_or_else(|| slugify_branch(opts.branch));
    validate_dir_component(&handle, "worktree handle")?;
    let (anchor, project) = worktree_anchor(main_root);
    let wt_parent = worktree_parent((&anchor, &project), &cfg.worktree, &env_var)?;
    let wt_path = wt_parent.join(&handle);
    let branch = opts.branch;
    validate_git_ref(branch, "branch")?;
    if !opts.headless {
        worktree_layout(&cfg, opts.layout)?;
    }
    if let Some(base) = opts.base {
        validate_git_ref(base, "base ref")?;
    }

    if opts.require_new {
        if wt_path.exists() {
            return Err(format!("{} already exists", wt_path.display()));
        }
        if branch_exists(main_root, branch) {
            return Err(format!("branch `{branch}` already exists"));
        }
    }

    if wt_path.exists() {
        // `worktree.dir` without `{project}` is shared between repositories.
        if !is_worktree_of(main_root, &wt_path)? {
            return Err(format!(
                "{} already exists and is not a worktree of {}; pass --name to choose a different worktree handle",
                wt_path.display(),
                main_root.display(),
            ));
        }
        let existing_branch = current_branch(&wt_path);
        if existing_branch.as_deref() != Some(branch) {
            return Err(format!(
                "{} already exists on {} (expected branch `{branch}`); pass --name to choose a different worktree handle",
                wt_path.display(),
                existing_branch
                    .as_deref()
                    .map(|b| format!("branch `{b}`"))
                    .unwrap_or_else(|| "a non-matching checkout".to_string()),
            ));
        }
        if SetupPending::is_left_in(&wt_path)? {
            eprintln!(
                "iskra: finishing the setup of {}, which failed before",
                wt_path.display()
            );
            set_up_worktree(cwd, main_root, &wt_path, &cfg, opts, None)?;
        }
    } else {
        std::fs::create_dir_all(&wt_parent)
            .map_err(|e| format!("failed to create {}: {e}", wt_parent.display()))?;
        let wt_path_str = wt_path.to_string_lossy().into_owned();
        if branch_exists(main_root, branch) {
            git_output(main_root, &["worktree", "add", &wt_path_str, branch])?;
        } else {
            let base_ref = opts
                .base
                .map(str::to_string)
                .or_else(|| cfg.worktree.base_branch.clone())
                .or_else(|| current_branch(cwd))
                .unwrap_or_else(|| "HEAD".to_string());
            validate_git_ref(&base_ref, "base ref")?;
            let merge_into = opts
                .merge_into
                .map(str::to_string)
                .or_else(|| local_branch(cwd, &base_ref));
            // In `cwd`, not the main checkout: `HEAD` and `@{u}` differ between worktrees.
            git_output(
                cwd,
                &["worktree", "add", "-b", branch, &wt_path_str, &base_ref],
            )?;
            // At once: whatever fails later, the branch must not be merged somewhere else.
            if let Some(target) = merge_into
                && let Err(e) = record_merge_target(main_root, branch, &target)
            {
                eprintln!("iskra: {e}; use `iskra wt merge --into {target}` for this branch");
            }
        }
        set_up_worktree(cwd, main_root, &wt_path, &cfg, opts, before_hooks)?;
    }

    Ok(CreatedWorktree {
        handle,
        path: wt_path,
        cfg,
    })
}

/// Everything a new worktree needs after `git worktree add`. A failure leaves the worktree, and a
/// note in it that this has to be done again.
fn set_up_worktree(
    cwd: &Path,
    main_root: &Path,
    wt_path: &Path,
    cfg: &Config,
    opts: &WtCreateOpts,
    before_hooks: Option<BeforeHooks>,
) -> Result<(), String> {
    let pending = SetupPending::start(wt_path)?;
    let steps = || -> Result<(), String> {
        if let Some(hook) = before_hooks {
            hook(wt_path)?;
        }
        if !opts.no_file_ops {
            apply_file_ops(main_root, wt_path, cfg)?;
        }
        // After the file ops, which may be what brings `.envrc` here, and before the hooks, which
        // may need its environment. Failing only means the user has to allow it by hand, as with
        // the trust of agy.
        if let Ok(src_root) = toplevel(cwd) {
            for carried in [
                crate::direnv::carry_permission(&src_root, wt_path),
                crate::agy::carry_trust(&src_root, wt_path),
            ] {
                if let Err(e) = carried {
                    eprintln!("iskra: {e}");
                }
            }
        }
        if !opts.no_hooks {
            run_post_create_hooks(wt_path, cfg)?;
        }
        Ok(())
    };
    steps().map_err(|e| {
        let name = opts
            .handle
            .map(|h| format!(" --name {h}"))
            .unwrap_or_default();
        format!(
            "{e}\nthe worktree {} was kept; `iskra wt add {}{name}` finishes its setup \
             (--no-hooks: without post_create)",
            wt_path.display(),
            opts.branch
        )
    })?;
    pending.finish()
}

/// [`SETUP_PENDING`] while this process sets the worktree up. It is locked, so a second
/// `iskra wt add` can tell a setup that failed from one that is still running.
struct SetupPending {
    path: PathBuf,
    _lock: std::fs::File,
}

impl SetupPending {
    fn start(wt_path: &Path) -> Result<Self, String> {
        let path = git_dir(wt_path)?.join(SETUP_PENDING);
        let failed = |e: std::io::Error| format!("failed to write {}: {e}", path.display());
        let file = std::fs::File::create(&path).map_err(failed)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { path, _lock: file }),
            Err(std::fs::TryLockError::WouldBlock) => Err(format!(
                "another iskra is still setting up {}",
                wt_path.display()
            )),
            Err(std::fs::TryLockError::Error(e)) => Err(failed(e)),
        }
    }

    fn is_left_in(wt_path: &Path) -> Result<bool, String> {
        Ok(git_dir(wt_path)?.join(SETUP_PENDING).exists())
    }

    fn finish(self) -> Result<(), String> {
        std::fs::remove_file(&self.path)
            .map_err(|e| format!("failed to remove {}: {e}", self.path.display()))
    }
}

/// The layout for a worktree's tab: `name`, else `[worktree] default_layout`, else built-in.
fn worktree_layout(cfg: &Config, name: Option<&str>) -> Result<LayoutSpec, String> {
    match name.or(cfg.worktree.default_layout.as_deref()) {
        Some(name) => cfg
            .layouts
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unknown layout `{name}` in config")),
        None => Ok(default_worktree_layout()),
    }
}

/// Fail unless the layout for a new worktree of the repository at `cwd` has a pane for the agent: no
/// other one would run a forked session or read a brief.
pub(crate) fn require_agent_pane(cwd: &Path, layout: Option<&str>) -> Result<(), String> {
    let cfg = load_effective_config(&main_worktree_root(cwd)?)?;
    let panes = worktree_layout(&cfg, layout)?.panes;
    if panes
        .iter()
        .filter_map(|p| p.command.as_deref())
        .any(is_agent_command)
    {
        return Ok(());
    }
    let name = layout.or(cfg.worktree.default_layout.as_deref());
    Err(format!(
        "layout `{}` has no pane with the command `<agent>`, so nothing would run the agent",
        name.unwrap_or("default")
    ))
}

/// Open the worktree's layout tab (`--layout`, else `[worktree] default_layout`, else built-in).
pub(crate) fn open_worktree_tab(
    socket: &Path,
    wt: &CreatedWorktree,
    layout_name: Option<&str>,
    session: Option<&str>,
    launch: &AgentLaunch,
    focus: TakeFocus,
) -> Result<LayoutTab, String> {
    let layout = worktree_layout(&wt.cfg, layout_name)?;
    let session_target = session.map(str::to_string).or_else(env_session);
    spawn_layout_tab(
        socket,
        session_target.as_deref(),
        &wt.handle,
        &wt.path.to_string_lossy(),
        &layout,
        launch,
        focus,
    )
    .map_err(|e| {
        format!(
            "{e}\nthe worktree {} was kept; `iskra wt open {}` opens it",
            wt.path.display(),
            wt.handle
        )
    })
}

fn cmd_wt_list(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let as_json = args.iter().any(|a| a == "--json");
    let wts = list_git_worktrees(cwd)?;
    let overview = fetch_overview_best_effort(socket);

    if as_json {
        let items: Vec<Value> = wts
            .iter()
            .map(|w| {
                let handle = w.handle();
                let tab_match = find_tab_for_handle(&overview, &handle, Some(&w.path));
                let (sess, tab_id, agent_st) = match tab_match {
                    Some(t) => (Some(t.session), Some(t.id.0), t.agent),
                    None => (None, None, None),
                };
                let forked_from = crate::agent::read_lineage(&w.path).map(|(b, sha)| {
                    json!({
                        "branch": b,
                        "sha": sha,
                    })
                });
                json!({
                    "handle": handle,
                    "branch": w.branch,
                    "path": w.path.to_string_lossy(),
                    "session": sess,
                    "tab": tab_id,
                    "agent": agent_st,
                    "forked_from": forked_from,
                })
            })
            .collect();
        println!("{}", Value::Array(items));
    } else {
        for w in &wts {
            let handle = w.handle();
            let branch = w.branch.as_deref().unwrap_or("(detached)");
            let tab_info = match find_tab_for_handle(&overview, &handle, Some(&w.path)) {
                Some(t) => {
                    let state = t.agent.map(|st| format!("  [{st}]")).unwrap_or_default();
                    format!("{}:tab={}{state}", t.session, t.id.0)
                }
                None => "-".to_string(),
            };
            let lineage = crate::agent::read_lineage(&w.path)
                .map(|(b, sha)| {
                    let b = if b.is_empty() { "detached" } else { &b };
                    format!("  ⑂ {b}@{}", &sha[..sha.len().min(7)])
                })
                .unwrap_or_default();
            println!(
                "{:<22} {:<24} {:<22} {}{lineage}",
                handle,
                branch,
                tab_info,
                w.path.display()
            );
        }
    }
    Ok(())
}

fn cmd_wt_open(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut layout_name: Option<String> = None;
    let mut agent_override: Option<String> = None;
    let mut session_override: Option<String> = None;
    let mut focus = TakeFocus::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--layout" | "-l" => {
                i += 1;
                layout_name = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after -l/--layout".to_string())?
                        .clone(),
                );
            }
            "--agent" | "-a" => {
                i += 1;
                agent_override = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after -a/--agent".to_string())?
                        .clone(),
                );
            }
            "--session" | "-s" => {
                i += 1;
                session_override = Some(
                    args.get(i)
                        .ok_or_else(|| "missing value after -s/--session".to_string())?
                        .clone(),
                );
            }
            flag if let Some(f) = TakeFocus::parse(flag) => focus = f,
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string())
            }
            other => return Err(format!("unknown argument `{other}` for `iskra wt open`")),
        }
        i += 1;
    }
    let target = target.ok_or_else(|| "usage: iskra wt open <handle>".to_string())?;
    let wts = list_git_worktrees(cwd)?;
    let wt =
        find_worktree(&wts, &target).ok_or_else(|| format!("worktree `{target}` not found"))?;
    let handle = wt.handle();

    let overview = fetch_overview_best_effort(socket);
    if let Some(found) = find_tab_for_handle(&overview, &handle, Some(&wt.path)) {
        if !focus.now(socket) {
            println!(
                "already open in {}:tab={} ({handle})",
                found.session, found.id.0
            );
            return Ok(());
        }
        match rpc(
            socket,
            ClientMsg::SelectTabById {
                session: Some(found.session.clone()),
                tab: found.id,
            },
        )? {
            ServerMsg::Ok => {
                println!(
                    "switched to {}:tab={} ({handle})",
                    found.session, found.id.0
                );
                return Ok(());
            }
            ServerMsg::Error { message } => return Err(message),
            other => return Err(format!("unexpected reply: {other:?}")),
        }
    }

    let main_root = main_worktree_root(cwd)?;
    let cfg = load_effective_config(&main_root)?;
    let layout = worktree_layout(&cfg, layout_name.as_deref())?;
    let agent = agent_override.unwrap_or_else(|| cfg.worktree.default_agent.clone());
    let session_target = session_override.or_else(env_session);
    let opened = spawn_layout_tab(
        socket,
        session_target.as_deref(),
        &handle,
        &wt.path.to_string_lossy(),
        &layout,
        &AgentLaunch::Fresh {
            agent: &agent,
            prompt: None,
        },
        focus,
    )?;
    println!(
        "opened `{handle}` tab={} pane={}",
        opened.tab.0, opened.pane.0
    );
    Ok(())
}

fn cmd_wt_close(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let target = args
        .first()
        .ok_or_else(|| "usage: iskra wt close <handle>".to_string())?;
    let wts = list_git_worktrees(cwd).unwrap_or_default();
    let wt_path = find_worktree(&wts, target).map(|w| w.path.as_path());
    let overview = fetch_overview_best_effort(socket);
    let Some(found) = find_tab_for_handle(&overview, target, wt_path) else {
        return Err(format!("no open iskra tab found for `{target}`"));
    };
    if found.shared {
        return Err(found.why_left_open());
    }
    match rpc(
        socket,
        ClientMsg::CloseTab {
            session: Some(found.session),
            tab: Some(found.id),
        },
    )? {
        ServerMsg::Ok => Ok(()),
        ServerMsg::Error { message } => Err(message),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

fn cmd_wt_remove(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut force = false;
    let mut keep_branch = false;
    for arg in args {
        match arg.as_str() {
            "-f" | "--force" => force = true,
            "--keep-branch" => keep_branch = true,
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string())
            }
            other => return Err(format!("unknown flag `{other}` for `iskra wt remove`")),
        }
    }
    let main_root = main_worktree_root(cwd)?;
    let wts = list_git_worktrees(&main_root)?;
    let wt = match target {
        Some(ref t) => find_worktree(&wts, t)
            .ok_or_else(|| format!("worktree `{t}` not found"))?
            .clone(),
        None => {
            let cur_top = toplevel(cwd)?;
            if cur_top == main_root {
                return Err("refusing to remove the main worktree; pass a <handle>".to_string());
            }
            wts.into_iter()
                .find(|w| w.path == cur_top)
                .ok_or_else(|| "current directory is not a secondary worktree".to_string())?
        }
    };
    if wt.path == main_root {
        return Err("refusing to remove the main worktree".to_string());
    }

    let handle = wt.handle();
    let wt_str = wt.path.to_string_lossy().into_owned();
    // Before the directory goes, and with it what the panes in it say about where they are.
    let overview = fetch_overview_best_effort(socket);
    if force {
        git_output(
            &main_root,
            &["worktree", "remove", "--force", "--", &wt_str],
        )?;
    } else {
        git_output(&main_root, &["worktree", "remove", "--", &wt_str])?;
    }

    if !keep_branch && let Some(ref br) = wt.branch {
        validate_git_ref(br, "branch")?;
        // `git branch -d` asks about the upstream, or the branch of the main checkout.
        let merged_into =
            merge_target(&main_root, br).filter(|base| is_ancestor(&main_root, br, base));
        delete_branch(&main_root, br, merged_into.as_deref(), force);
    }

    println!("removed worktree `{handle}`");
    if let Some(tab) = find_tab_for_handle(&overview, &handle, Some(&wt.path)) {
        tab.close_after_worktree(socket);
    }
    Ok(())
}

/// Delete `branch`, whose worktree is gone, with what iskra recorded about it. The branches made
/// from it then merge into `merged_into`, which has its work. Without that or `force`, a branch with
/// commits that are not where git looks is kept, which is said.
fn delete_branch(main_root: &Path, branch: &str, merged_into: Option<&str>, force: bool) {
    let flag = if force || merged_into.is_some() {
        "-D"
    } else {
        "-d"
    };
    match git_output(main_root, &["branch", flag, "--", branch]) {
        Ok(_) => {
            if let Some(target) = merged_into {
                retarget_merges(main_root, branch, target);
            }
            let _ = git_output(
                main_root,
                &["update-ref", "-d", &crate::agent::carried_ref(branch)],
            );
        }
        Err(e) => println!(
            "kept the branch `{branch}`: {}",
            e.lines().next().unwrap_or_default()
        ),
    }
}

/// The shortest name git reads as `branch` and nothing else: `heads/x` when there is a tag `x`,
/// which it takes for plain `x`.
fn ref_of_branch(main_root: &Path, branch: &str) -> Result<String, String> {
    let full = format!("refs/heads/{branch}");
    git_output(main_root, &["rev-parse", "--abbrev-ref=strict", &full])
}

/// What `iskra wt merge` did to a checkout before merging there, to take back if that fails.
struct MergeUndo<'a> {
    dir: &'a Path,
    /// The branch or the commit it was on before it was switched to the target.
    was_on: Option<String>,
    /// The commit of the stash with what was uncommitted.
    stash: Option<String>,
}

impl MergeUndo<'_> {
    /// Put the checkout back; what cannot be is added to `error`.
    fn undo(self, error: String) -> String {
        let mut said = vec![error];
        let mut run = |args: &[&str]| match git_output(self.dir, args) {
            Ok(_) => true,
            Err(e) => {
                said.push(e);
                false
            }
        };
        // The checkout had no changes when the merge began, so these are the merge's.
        run(&["reset", "-q", "--merge"]);
        if let Some(was_on) = &self.was_on {
            run(&["checkout", "-q", was_on]);
        }
        if let Some(stash) = &self.stash {
            if run(&["stash", "apply", "-q", "--index", stash]) {
                self.drop_stash(stash);
            } else {
                said.push(format!(
                    "the uncommitted changes of {} are in the stash {stash}",
                    self.dir.display()
                ));
            }
        }
        said.join("\n")
    }

    /// Other worktrees and programs use the same list, so it is found by its commit.
    fn drop_stash(&self, stash: &str) {
        let list = git_output(self.dir, &["stash", "list", "--format=%H"]).unwrap_or_default();
        if let Some(at) = list.lines().position(|commit| commit == stash) {
            let _ = git_output(
                self.dir,
                &["stash", "drop", "-q", &format!("stash@{{{at}}}")],
            );
        }
    }
}

/// Where `iskra wt merge` merges `branch` without `--into`: the branch it was made from, when
/// `wt add` or a fork recorded one. When that one is merged itself, or gone, only the user knows
/// whether `branch` still belongs there, so the error asks for `--into`.
fn default_merge_target(
    main_root: &Path,
    cfg: &WorktreeConfig,
    handle: &str,
    branch: &str,
) -> Result<String, String> {
    let Some(base) = merge_target(main_root, branch) else {
        return Ok(cfg
            .base_branch
            .clone()
            .or_else(|| current_branch(main_root))
            .unwrap_or_else(|| "main".to_string()));
    };
    let default = default_branch(main_root);
    let configured = cfg.base_branch.clone();
    let trunk = configured
        .filter(|b| branch_exists(main_root, b))
        .or_else(|| default.clone());
    if !branch_exists(main_root, &base) {
        let into = trunk.as_deref().unwrap_or("<branch>");
        return Err(format!(
            "`{base}`, which `{branch}` was made from, no longer exists. Say where to merge \
             `{branch}`: `iskra wt merge {handle} --into {into}`, or another branch"
        ));
    }

    // It may have gone into a branch that is merged by now as well.
    let mut passed = vec![base.clone()];
    let mut holder = base.clone();
    while Some(&holder) != trunk.as_ref() && Some(&holder) != default.as_ref() {
        let next = merge_target(main_root, &holder)
            .filter(|b| branch_exists(main_root, b))
            .or_else(|| trunk.clone());
        match next {
            Some(next) if !passed.contains(&next) && is_merged(main_root, &holder, &next) => {
                passed.push(next.clone());
                holder = next;
            }
            _ => break,
        }
    }
    if holder == base || holder == branch {
        return Ok(base);
    }
    Err(format!(
        "`{base}`, which `{branch}` was made from, is already merged into `{holder}`. Say where to \
         merge `{branch}`: `iskra wt merge {handle} --into {holder}`, or `--into {base}`"
    ))
}

fn cmd_wt_merge(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut strategy_override: Option<MergeStrategy> = None;
    let mut into: Option<String> = None;
    let mut keep = false;
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--rebase" => strategy_override = Some(MergeStrategy::Rebase),
            "--squash" => strategy_override = Some(MergeStrategy::Squash),
            "--merge" => strategy_override = Some(MergeStrategy::Merge),
            "--into" => {
                i += 1;
                into = Some(
                    args.get(i)
                        .ok_or_else(|| "missing branch after --into".to_string())?
                        .clone(),
                );
            }
            "--keep" => keep = true,
            "--dry-run" => dry_run = true,
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string())
            }
            other => return Err(format!("unknown flag `{other}` for `iskra wt merge`")),
        }
        i += 1;
    }

    let main_root = main_worktree_root(cwd)?;
    let cfg = load_effective_config(&main_root)?;
    let strategy = strategy_override.unwrap_or(cfg.worktree.merge_strategy);
    let wts = list_git_worktrees(&main_root)?;

    let wt = match target {
        Some(ref t) => find_worktree(&wts, t)
            .ok_or_else(|| format!("worktree `{t}` not found"))?
            .clone(),
        None => {
            let cur_top = toplevel(cwd)?;
            if cur_top == main_root {
                return Err("specify a worktree <handle> when merging from main".to_string());
            }
            wts.iter()
                .find(|w| w.path == cur_top)
                .cloned()
                .ok_or_else(|| "current directory is not a secondary worktree".to_string())?
        }
    };
    if wt.path == main_root {
        return Err("refusing to merge the main worktree; pass another <handle>".to_string());
    }
    let branch = wt
        .branch
        .clone()
        .ok_or_else(|| "worktree has a detached HEAD; cannot merge".to_string())?;
    let target_branch = match into {
        Some(into) => into,
        None => default_merge_target(&main_root, &cfg.worktree, &wt.handle(), &branch)?,
    };
    validate_git_ref(&branch, "branch")?;
    validate_git_ref(&target_branch, "target branch")?;

    if branch == target_branch {
        return Err(format!("cannot merge `{branch}` into itself"));
    }
    if !branch_exists(&main_root, &target_branch) {
        return Err(format!("target branch `{target_branch}` does not exist"));
    }

    // Merge where the target is checked out (it may be another worktree, e.g. the checkout a
    // fork came from); only if it is checked out nowhere, switch the main checkout to it.
    let checked_out_at = wts
        .iter()
        .find(|w| w.branch.as_deref() == Some(target_branch.as_str()) && w.path != wt.path)
        .map(|w| w.path.clone());
    let merge_dir = checked_out_at.clone().unwrap_or_else(|| main_root.clone());

    // Preflight: nothing below may leave a half-merged state behind.
    if !git_output(&wt.path, &["status", "--porcelain"])?.is_empty() {
        return Err(format!(
            "`{}` has uncommitted changes; commit them first (the /iskra:merge skill does)",
            wt.handle()
        ));
    }
    let branch_ref = ref_of_branch(&main_root, &branch)?;
    let target_ref = ref_of_branch(&main_root, &target_branch)?;
    let ahead = git_output(
        &main_root,
        &[
            "rev-list",
            "--count",
            &format!("{target_ref}..{branch_ref}"),
        ],
    )?;
    if ahead == "0" {
        return Err(format!(
            "`{branch}` has no commits that `{target_branch}` lacks; nothing to merge \
             (`iskra wt remove {}` discards it)",
            wt.handle()
        ));
    }
    if checked_out_at.is_none() && !git_output(&main_root, &["status", "--porcelain"])?.is_empty() {
        return Err(format!(
            "{} has uncommitted changes, so it can't be switched to `{target_branch}`",
            main_root.display()
        ));
    }

    // A rebase meets them in the worktree of the branch, where they are resolved.
    if strategy != MergeStrategy::Rebase {
        let conflicts = merge_conflicts(&main_root, &target_ref, &branch_ref);
        if !conflicts.is_empty() {
            return Err(format!(
                "merging `{branch}` into `{target_branch}` conflicts in {}. Merge \
                 `{target_branch}` into `{branch}` in {} and resolve it there first.",
                conflicts.join(", "),
                wt.path.display()
            ));
        }
    }

    let lost = ignored_files_lost_by_merge(&merge_dir, &target_ref, &branch_ref)?;
    if !lost.is_empty() {
        let shown: Vec<&str> = lost.iter().take(10).map(String::as_str).collect();
        return Err(format!(
            "merging would replace files that git ignores in {}: {}{}. Remove them from `{branch}` \
             (`git rm --cached <path>`, then commit), or move them out of the way there first.",
            merge_dir.display(),
            shown.join(", "),
            if lost.len() > 10 { ", …" } else { "" }
        ));
    }

    // Uncommitted changes in the target checkout are usually the copies a fork carried over.
    // A change is superseded when it is still exactly what was carried (the fork took it over)
    // or exactly what the branch now has. Check this BEFORE rebasing so a refused merge never
    // mutates the source worktree branch, then re-verify right before stashing.
    let carried = git_output(
        &main_root,
        &[
            "rev-parse",
            "--verify",
            "-q",
            &crate::agent::carried_ref(&branch),
        ],
    )
    .ok()
    .filter(|c| !c.is_empty());
    let check_superseded = |dirty: &[String]| -> Result<(), String> {
        let tip = git_output(&main_root, &["rev-parse", &branch_ref])?;
        let tip_blobs = read_commit_blobs(&merge_dir, &tip, dirty);
        let carried_blobs = carried
            .as_deref()
            .map(|c| read_commit_blobs(&merge_dir, c, dirty));
        let differing: Vec<&String> = dirty
            .iter()
            .filter(|p| {
                if p.contains('\n') || p.contains('\r') {
                    return !same_as_commit(&merge_dir, &tip, p)
                        && !carried
                            .as_deref()
                            .is_some_and(|c| same_as_commit(&merge_dir, c, p));
                }
                let Some(wt_state) = read_worktree_entry(&merge_dir, p) else {
                    return true;
                };
                let matches_tip = tip_blobs.get(p.as_str()).is_some_and(|b| *b == wt_state);
                let matches_carried = carried_blobs
                    .as_ref()
                    .and_then(|m| m.get(p.as_str()))
                    .is_some_and(|b| *b == wt_state);
                !matches_tip && !matches_carried
            })
            .collect();
        if !differing.is_empty() {
            let shown: Vec<&str> = differing.iter().take(10).map(|s| s.as_str()).collect();
            return Err(format!(
                "{} has uncommitted changes that `{branch}` doesn't contain: {}{}. \
                 Commit or stash them there first.",
                merge_dir.display(),
                shown.join(", "),
                if differing.len() > 10 { ", …" } else { "" }
            ));
        }
        Ok(())
    };
    if checked_out_at.is_some() {
        let dirty = dirty_paths(&merge_dir)?;
        if !dirty.is_empty() {
            check_superseded(&dirty)?;
        }
    }

    // Everything above only reads. The `/iskra:merge` skill asks here how the branch is merged,
    // which `[worktree] merge_strategy` decides, before it brings the branch up to date.
    if dry_run {
        println!(
            "would merge `{branch}` into `{target_branch}` ({}) in {}",
            strategy.as_str(),
            merge_dir.display()
        );
        return Ok(());
    }

    if strategy == MergeStrategy::Rebase {
        git_output(&wt.path, &["rebase", &target_ref])?;
    }

    let mut undo = MergeUndo {
        dir: &merge_dir,
        was_on: None,
        stash: None,
    };
    let mut stashed = 0;
    if checked_out_at.is_some() {
        let dirty = dirty_paths(&merge_dir)?;
        if !dirty.is_empty() {
            check_superseded(&dirty)?;
            git_output(
                &merge_dir,
                &[
                    "stash",
                    "push",
                    "--include-untracked",
                    "-m",
                    &format!("iskra: superseded by {branch}"),
                ],
            )?;
            undo.stash = git_output(&merge_dir, &["rev-parse", "refs/stash"]).ok();
            stashed = dirty.len();
        }
    } else {
        let was_on = current_branch(&merge_dir)
            .map_or_else(|| git_output(&merge_dir, &["rev-parse", "HEAD"]), Ok)?;
        git_output(&merge_dir, &["checkout", &target_branch])?;
        undo.was_on = Some(was_on);
    }
    // The options go against a `merge.ff` in the user's git config.
    let message = format!("Merge branch '{branch}'");
    let steps: &[&[&str]] = match strategy {
        MergeStrategy::Rebase => &[&["merge", "--ff-only", &branch_ref]],
        MergeStrategy::Squash => &[
            &["merge", "--squash", "--ff", &branch_ref],
            &["commit", "-m", &message],
        ],
        MergeStrategy::Merge => &[&["merge", "--no-ff", "--no-edit", &branch_ref]],
    };
    for args in steps {
        if let Err(e) = git_output(&merge_dir, args) {
            return Err(undo.undo(e));
        }
    }

    println!(
        "merged `{branch}` into `{target_branch}` ({}) in {}",
        strategy.as_str(),
        merge_dir.display()
    );
    if stashed > 0 {
        println!(
            "stashed {stashed} superseded uncommitted file(s) in {} (`git stash list` there)",
            merge_dir.display()
        );
    }

    if !keep {
        let handle = wt.handle();
        let overview = fetch_overview_best_effort(socket);
        let wt_str = wt.path.to_string_lossy().into_owned();
        // Remove the worktree before closing its tab: the merge often runs from inside it.
        git_output(&main_root, &["worktree", "remove", "--", &wt_str])?;
        delete_branch(&main_root, &branch, Some(&target_branch), false);
        if let Some(tab) = find_tab_for_handle(&overview, &handle, Some(&wt.path)) {
            tab.close_after_worktree(socket);
        }
    }
    Ok(())
}

/// Paths with uncommitted changes (`git status`, untracked files listed individually).
/// For renames both the new and the old path are returned.
pub(crate) fn dirty_paths(dir: &Path) -> Result<Vec<String>, String> {
    let out = git_bytes(
        dir,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    )?;
    let mut paths = Vec::new();
    let mut entries = out.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(e) = entries.next() {
        let e = String::from_utf8_lossy(e);
        let (xy, path) = (e.get(..2).unwrap_or(""), e.get(3..).unwrap_or(""));
        paths.push(path.to_string());
        if (xy.starts_with('R') || xy.starts_with('C'))
            && let Some(old) = entries.next()
        {
            paths.push(String::from_utf8_lossy(old).into_owned());
        }
    }
    Ok(paths)
}

/// Read a worktree entry for comparison against a git blob: `Some(Some(bytes))` for a regular
/// file or symlink target, `Some(None)` if absent (`NotFound`), or `None` on any read/type error.
fn read_worktree_entry(dir: &Path, path: &str) -> Option<Option<Vec<u8>>> {
    let full = dir.join(path);
    match std::fs::symlink_metadata(&full) {
        Ok(m) if m.file_type().is_symlink() => std::fs::read_link(&full)
            .ok()
            .map(|t| Some(t.to_string_lossy().into_owned().into_bytes())),
        Ok(m) if m.is_file() => std::fs::read(&full).ok().map(Some),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

/// Batch-read `commit:<path>` blobs using one `git cat-file --batch` subprocess instead of
/// spawning `git cat-file blob` per dirty path.
fn read_commit_blobs(
    dir: &Path,
    commit: &str,
    paths: &[String],
) -> HashMap<String, Option<Vec<u8>>> {
    let mut out = HashMap::with_capacity(paths.len());
    let clean: Vec<&String> = paths
        .iter()
        .filter(|p| !p.contains('\n') && !p.contains('\r'))
        .collect();
    if clean.is_empty() {
        return out;
    }
    let Ok(mut child) = Command::new("git")
        .args(["cat-file", "--batch"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return out;
    };
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.wait();
        return out;
    };
    let Some(stdout) = child.stdout.take() else {
        drop(stdin);
        let _ = child.wait();
        return out;
    };
    let specs: Vec<String> = clean.iter().map(|p| format!("{commit}:{p}\n")).collect();
    let writer = std::thread::spawn(move || {
        for spec in specs {
            if stdin.write_all(spec.as_bytes()).is_err() {
                break;
            }
        }
    });
    let mut reader = BufReader::new(stdout);
    let mut header = String::new();
    for path in clean {
        header.clear();
        let Ok(n) = reader.read_line(&mut header) else {
            break;
        };
        if n == 0 {
            break;
        }
        let line = header.trim_end_matches(['\r', '\n']);
        if line.ends_with(" missing") {
            out.insert(path.clone(), None);
            continue;
        }
        let mut parts = line.split_whitespace();
        let (_oid, kind, size) = match (parts.next(), parts.next(), parts.next()) {
            (Some(o), Some(k), Some(s)) => match s.parse::<usize>() {
                Ok(sz) => (o, k, sz),
                Err(_) => break,
            },
            _ => break,
        };
        let mut buf = vec![0u8; size];
        if reader.read_exact(&mut buf).is_err() {
            break;
        }
        let mut lf = [0u8; 1];
        if reader.read_exact(&mut lf).is_err() {
            break;
        }
        out.insert(path.clone(), (kind == "blob").then_some(buf));
    }
    let _ = writer.join();
    let _ = child.wait();
    out
}

/// Whether the working-tree state of `path` in `dir` equals its state in `commit`
/// (same bytes, or absent in both). Symlinks compare by target, as git stores them.
/// Any read/permission error returns `false` rather than being mistaken for absence.
pub(crate) fn same_as_commit(dir: &Path, commit: &str, path: &str) -> bool {
    let Some(worktree) = read_worktree_entry(dir, path) else {
        return false;
    };
    let in_commit = git_bytes(dir, &["cat-file", "blob", &format!("{commit}:{path}")]).ok();
    worktree == in_commit
}

/// The agents that know `/iskra:merge`: iskra's Claude Code plugin has it as a skill, its Pi
/// extension as a command.
const MERGING_AGENTS: [&str; 2] = ["claude-code", "pi"];

/// `iskra wt finish`: ask the worktree's agent to commit and merge its own work
/// (`/iskra:merge`), as workmux's `/merge` does. The agent writes the commit message and
/// resolves conflicts; `iskra wt merge` does the rest, by `[worktree] merge_strategy`.
fn cmd_wt_finish(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), crate::agent::CliError> {
    let mut target: Option<String> = None;
    let mut pane: Option<PaneId> = None;
    let mut keep = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" | "-p" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| "missing value after --pane".to_string())?;
                pane = Some(pane_option(socket, raw)?);
            }
            "--keep" | "-k" => keep = true,
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string())
            }
            other => return Err(format!("unknown flag `{other}` for `iskra wt finish`").into()),
        }
        i += 1;
    }

    let overview = fetch_overview_best_effort(socket);
    let all_panes: Vec<&PaneOverview> = overview
        .iter()
        .flat_map(|s| {
            s.tabs
                .iter()
                .flat_map(|t| t.panes.iter())
                .chain(s.floating.iter())
        })
        .collect();
    let pane_cwd = |id: PaneId| -> Option<String> {
        all_panes.iter().find(|p| p.id == id).and_then(|p| {
            p.agent_session
                .as_ref()
                .and_then(|a| a.cwd.clone())
                .or_else(|| p.cwd.clone())
        })
    };
    let start = match pane {
        Some(p) => PathBuf::from(pane_cwd(p).ok_or_else(|| format!("pane %{} not found", p.0))?),
        None => cwd.to_path_buf(),
    };
    let main_root = main_worktree_root(&start)?;
    let wts = list_git_worktrees(&main_root)?;
    let wt = match target {
        Some(ref t) => find_worktree(&wts, t)
            .ok_or_else(|| format!("worktree `{t}` not found"))?
            .clone(),
        None => {
            let top = toplevel(&start)?;
            if top == main_root {
                return Err("not in a secondary worktree; pass a <handle>"
                    .to_string()
                    .into());
            }
            wts.iter()
                .find(|w| w.path == top)
                .cloned()
                .ok_or_else(|| "not in a secondary worktree".to_string())?
        }
    };

    // The agent's pane working in that worktree (the given pane if it is one).
    let in_wt = |p: &&&PaneOverview| {
        pane_cwd(p.id).is_some_and(|c| Path::new(&c).starts_with(&wt.path))
            && p.agent_session.as_ref().is_some_and(|a| {
                MERGING_AGENTS.contains(&iskra_config::agent_adapters::canonical_app(&a.app))
            })
    };
    let agent = all_panes
        .iter()
        .filter(in_wt)
        .find(|p| pane.is_none_or(|want| p.id == want))
        .or_else(|| all_panes.iter().find(in_wt))
        .ok_or_else(|| {
            format!(
                "no Claude Code or Pi pane is working in `{}`; run `iskra wt merge {}` instead",
                wt.handle(),
                wt.handle()
            )
        })?;

    let command = if keep {
        "/iskra:merge --keep"
    } else {
        "/iskra:merge"
    };
    for (text, step) in [(command, "command"), ("\r", "Enter")] {
        match rpc(
            socket,
            ClientMsg::SendText {
                pane: agent.id,
                text: text.to_string(),
                refuse_if_waiting: true,
                bracketed: false,
                require_bracketed: false,
                require_agent: true,
            },
        )? {
            ServerMsg::Ok => {}
            ServerMsg::SendRefused { reason, .. } if reason == "no_agent" => {
                return Err(format!(
                    "no agent runs in pane %{} any more ({step} not sent); run `iskra wt merge {}` instead",
                    agent.id.0,
                    wt.handle()
                )
                .into());
            }
            ServerMsg::SendRefused { .. } => {
                return Err(format!(
                    "pane %{} is waiting for input; answer it first ({step} not sent)",
                    agent.id.0
                )
                .into());
            }
            ServerMsg::Error { message } => return Err(message.into()),
            other => return Err(format!("unexpected reply: {other:?}").into()),
        }
    }
    println!(
        "asked pane %{} to merge `{}` ({command})",
        agent.id.0,
        wt.handle()
    );
    Ok(())
}

fn cmd_wt_path(cwd: &Path, args: &[String]) -> Result<(), String> {
    let target = args
        .first()
        .ok_or_else(|| "usage: iskra wt path <handle>".to_string())?;
    let wts = list_git_worktrees(cwd)?;
    let wt = find_worktree(&wts, target).ok_or_else(|| format!("worktree `{target}` not found"))?;
    println!("{}", wt.path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_branch_names_cleanly() {
        assert_eq!(slugify_branch("feat/auth-flow"), "feat-auth-flow");
        assert_eq!(slugify_branch("Fix/Bug #42!"), "fix-bug-42");
        assert_eq!(slugify_branch("///"), "wt");
    }

    #[test]
    fn parses_git_worktree_porcelain_output() {
        let sample = "\
worktree /home/user/repo
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /home/user/repo__worktrees/feat-auth
HEAD 2222222222222222222222222222222222222222
branch refs/heads/feat/auth
";
        let wts = parse_worktree_porcelain(sample);
        assert_eq!(wts.len(), 2);
        assert_eq!(wts[0].handle(), "repo");
        assert_eq!(wts[0].branch.as_deref(), Some("main"));
        assert_eq!(wts[1].handle(), "feat-auth");
        assert_eq!(wts[1].branch.as_deref(), Some("feat/auth"));
    }

    #[test]
    fn superseded_detection_compares_worktree_with_commit() {
        let tmp = std::env::temp_dir().join(format!("iskra-superseded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let run = |script: &str| {
            let out = Command::new("sh")
                .args(["-c", script])
                .current_dir(&tmp)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{script}\nstderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        // `fork` holds the edits the working tree has (plus `same.txt` untouched).
        run(
            "git init -q -b main && printf 'a\\n' > f && printf 's\\n' > same.txt && \
             printf 'gone\\n' > del && git add -A && git commit -qm init && \
             git checkout -q -b fork && printf 'a\\nb\\n' > f && printf 'u\\n' > new.txt && \
             git rm -q del && git add -A && git commit -qm fork && git checkout -q main && \
             printf 'a\\nb\\n' > f && printf 'u\\n' > new.txt && rm del && mkdir d && \
             printf 'x\\n' > d/extra.txt && git mv same.txt moved.txt",
        );
        let mut dirty = dirty_paths(&tmp).unwrap();
        dirty.sort();
        assert_eq!(
            dirty,
            vec![
                "d/extra.txt",
                "del",
                "f",
                "moved.txt",
                "new.txt",
                "same.txt"
            ]
        );
        let tip = git_output(&tmp, &["rev-parse", "fork"]).unwrap();
        for p in ["f", "new.txt", "del"] {
            assert!(same_as_commit(&tmp, &tip, p), "{p} is superseded");
        }
        // Not in the fork: an extra file, and a rename the fork didn't make.
        for p in ["d/extra.txt", "moved.txt", "same.txt"] {
            assert!(!same_as_commit(&tmp, &tip, p), "{p} differs");
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn rejects_escaping_worktree_paths_and_handles() {
        assert!(validate_relative_subpath(".env", "copy_files").is_ok());
        assert!(validate_relative_subpath("sub/dir/file", "copy_files").is_ok());
        for bad in ["", "/etc/passwd", "../secret", "a/../../b", "a\0b"] {
            assert!(
                validate_relative_subpath(bad, "copy_files").is_err(),
                "{bad:?}"
            );
        }

        assert!(validate_dir_component("feat-1", "handle").is_ok());
        for bad in ["", "-rf", "..", ".", "../evil", "a/b", "a\\b", "a\0b"] {
            assert!(validate_dir_component(bad, "handle").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn worktree_parent_resolves_dir() {
        let env = |name: &str| (name == "HOME").then(|| "/home/u".to_string());
        let parent = |dir: &str| {
            let cfg = WorktreeConfig {
                dir: dir.to_string(),
                ..Default::default()
            };
            worktree_parent((Path::new("/w/repo"), "repo"), &cfg, &env)
        };
        for (dir, want) in [
            (WorktreeConfig::default().dir.as_str(), "/w/repo__worktrees"),
            ("../{project}.wt", "/w/repo.wt"),
            (
                "~/.worktrees/{project}__worktrees",
                "/home/u/.worktrees/repo__worktrees",
            ),
            ("/srv/wt", "/srv/wt"),
            (".worktrees", "/w/repo/.worktrees"),
        ] {
            assert_eq!(parent(dir).as_deref(), Ok(Path::new(want)), "{dir:?}");
        }
        for bad in [
            "/",
            ".",
            "~/../..",
            "~/{branch}",
            "$NOPE/wt",
            "~other/wt",
            "a\0b",
        ] {
            assert!(parent(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn create_worktree_uses_dir_and_never_adopts_another_repos_worktree() {
        let root = std::env::temp_dir().join(format!("iskra-wt-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shared = root.join("hidden/shared");
        let make_repo = |name: &str| {
            let repo = root.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            git_output(&repo, &["init", "-q", "-b", "main"]).unwrap();
            // The Nix build sandbox has no git identity; local hosts may have commit signing on.
            git_output(&repo, &["config", "user.name", "t"]).unwrap();
            git_output(&repo, &["config", "user.email", "t@t"]).unwrap();
            git_output(&repo, &["config", "commit.gpgsign", "false"]).unwrap();
            git_output(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]).unwrap();
            repo
        };
        let mut cfg = Config::default();
        cfg.worktree.dir = shared.to_string_lossy().into_owned();
        let opts = WtCreateOpts {
            branch: "feat/x",
            handle: None,
            base: None,
            no_hooks: true,
            no_file_ops: true,
            require_new: false,
            merge_into: None,
            layout: None,
            headless: false,
        };

        let (a, b) = (make_repo("a"), make_repo("b"));
        let created = create_worktree_with(&a, &a, cfg.clone(), &opts, None).unwrap();
        assert_eq!(created.path, shared.join("feat-x"));
        assert_eq!(current_branch(&created.path).as_deref(), Some("feat/x"));
        // The same repository opens it again; another one with the same branch name must not.
        assert!(create_worktree_with(&a, &a, cfg.clone(), &opts, None).is_ok());
        let err = create_worktree_with(&b, &b, cfg, &opts, None)
            .err()
            .expect("another repository's worktree must be refused");
        assert!(err.contains("not a worktree of"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repository on `main`, with a worktree on `dev` one commit ahead of it.
    fn repo_with_dev(name: &str) -> (PathBuf, PathBuf, Config) {
        let root = std::env::temp_dir().join(format!("iskra-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let dev = root.join("dev");
        let dev_str = dev.to_string_lossy().into_owned();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@t"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "-q", "--allow-empty", "-m", "a"],
            &["worktree", "add", "-q", "-b", "dev", &dev_str],
        ] {
            git_output(&repo, args).unwrap();
        }
        git_output(&dev, &["commit", "-q", "--allow-empty", "-m", "b"]).unwrap();
        let mut cfg = Config::default();
        cfg.worktree.dir = root.join("wts").to_string_lossy().into_owned();
        (repo, dev, cfg)
    }

    fn new_branch(branch: &str) -> WtCreateOpts<'_> {
        WtCreateOpts {
            branch,
            handle: None,
            base: None,
            no_hooks: false,
            no_file_ops: false,
            require_new: false,
            merge_into: None,
            layout: None,
            headless: false,
        }
    }

    #[test]
    fn a_new_branch_starts_at_the_callers_head_and_remembers_its_base() {
        let (repo, dev, cfg) = repo_with_dev("wt-base");
        let tip = |dir: &Path| git_output(dir, &["rev-parse", "HEAD"]).unwrap();
        let add = |cwd: &Path, opts: WtCreateOpts| {
            create_worktree_with(cwd, &repo, cfg.clone(), &opts, None)
                .unwrap()
                .path
        };

        // From the `dev` checkout, by default and by a name that means something else in `repo`.
        let by_default = add(&dev, new_branch("one"));
        let by_head = add(
            &dev,
            WtCreateOpts {
                base: Some("HEAD"),
                ..new_branch("two")
            },
        );
        for (path, branch) in [(by_default, "one"), (by_head, "two")] {
            assert_eq!(tip(&path), tip(&dev), "{branch}");
            assert_eq!(merge_target(&repo, branch).as_deref(), Some("dev"));
        }
        // Named, from the main checkout.
        let named = add(
            &repo,
            WtCreateOpts {
                base: Some("dev"),
                ..new_branch("three")
            },
        );
        assert_eq!(tip(&named), tip(&dev));
        assert_eq!(merge_target(&repo, "three").as_deref(), Some("dev"));

        // A detached checkout: its commit, and no branch to merge into.
        git_output(&dev, &["checkout", "-q", "--detach"]).unwrap();
        let detached = add(&dev, new_branch("four"));
        assert_eq!(tip(&detached), tip(&dev));
        assert_eq!(merge_target(&repo, "four"), None);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn a_setup_that_failed_is_done_again_and_one_that_worked_is_not() {
        let (repo, dev, mut cfg) = repo_with_dev("wt-setup");
        let online = repo.with_file_name("online");
        cfg.worktree.post_create = vec![
            "echo ran >> hooks.log".to_string(),
            format!("test -e '{}'", online.display()),
        ];
        std::fs::write(repo.join("local.env"), "x").unwrap();
        cfg.worktree.copy_files = vec!["local.env".to_string()];
        let add = || create_worktree_with(&dev, &repo, cfg.clone(), &new_branch("feat"), None);

        let err = add().err().expect("the hook fails");
        assert!(err.contains("post_create"), "{err}");
        assert!(err.contains("`iskra wt add feat`"), "{err}");
        // What decides where it is merged is there already.
        assert_eq!(merge_target(&repo, "feat").as_deref(), Some("dev"));

        // A process that another test forks can hold a copy of a lock for a moment longer.
        fn unlocked<T>(try_it: impl Fn() -> Result<T, String>) -> T {
            iskra_server::testing::wait_until("the lock on the setup", || match try_it() {
                Err(e) if e.contains("still setting up") => None,
                other => Some(other.unwrap()),
            })
        }

        // Another iskra that is still at it is left alone.
        let wt = repo.with_file_name("wts").join("feat");
        let running = unlocked(|| SetupPending::start(&wt));
        let err = add().err().expect("the setup is running");
        assert!(err.contains("still setting up"), "{err}");
        drop(running);

        std::fs::write(&online, "").unwrap();
        let hooks_ran = || {
            let log = std::fs::read_to_string(wt.join("hooks.log")).unwrap();
            log.lines().count()
        };
        assert_eq!(hooks_ran(), 1);
        assert_eq!(unlocked(add).path, wt);
        assert_eq!(hooks_ran(), 2);
        assert!(wt.join("local.env").exists());
        unlocked(add);
        assert_eq!(hooks_ran(), 2);
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn an_unknown_layout_is_refused_before_anything_is_made() {
        let (repo, _, cfg) = repo_with_dev("wt-layout");
        let opts = WtCreateOpts {
            layout: Some("nope"),
            ..new_branch("feat")
        };
        let err = create_worktree_with(&repo, &repo, cfg, &opts, None)
            .err()
            .expect("the layout does not exist");
        assert!(err.contains("unknown layout"), "{err}");
        assert!(!branch_exists(&repo, "feat"));
        assert!(!repo.with_file_name("wts").exists());
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    #[test]
    fn find_tab_for_handle_uses_path_components_not_string_prefix() {
        let mk_tab = |id: u64, name: &str, cwd: &str| iskra_proto::TabOverview {
            id: TabId(id),
            index: id as usize,
            name: name.to_string(),
            active: false,
            zoomed: false,
            active_pane: iskra_proto::PaneId(id),
            agent: None,
            panes: vec![iskra_proto::PaneOverview {
                id: iskra_proto::PaneId(id),
                title: String::new(),
                cwd: Some(cwd.to_string()),
                process: None,
                focused: true,
                floating: false,
                agent: None,
                statuses: Vec::new(),
                agent_session: None,
                state_keys: Vec::new(),
                rpc_methods: Vec::new(),
            }],
        };
        let overview = vec![SessionOverview {
            id: iskra_proto::SessionId(1),
            name: "main".to_string(),
            cwd: None,
            active_tab: TabId(1),
            focused_pane: iskra_proto::PaneId(1),
            cols: 80,
            rows: 24,
            attached_clients: 1,
            hidden: false,
            last_used: false,
            tabs: vec![
                mk_tab(1, "other", "/w/repo__worktrees/feat-2"),
                mk_tab(2, "inside", "/w/repo__worktrees/feat/src"),
            ],
            floating: None,
        }];

        // `/w/repo__worktrees/feat-2` must not match `/w/repo__worktrees/feat`.
        let found = find_tab_for_handle(
            &overview,
            "feat",
            Some(Path::new("/w/repo__worktrees/feat")),
        );
        assert_eq!(found.map(|t| t.id), Some(TabId(2)));

        // A tab of the same name in another repository is not this worktree's, and callers would
        // close it.
        let find = |handle, path| {
            find_tab_for_handle(&overview, handle, Some(Path::new(path))).map(|t| t.id)
        };
        assert_eq!(find("other", "/w/elsewhere__worktrees/other"), None);
        assert_eq!(find("inside", "/w/elsewhere__worktrees/inside"), None);
    }

    #[test]
    fn apply_file_ops_refuses_dangling_symlinks() {
        let root = std::env::temp_dir().join(format!("iskra-wt-ops-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let main_root = root.join("main");
        let wt_root = root.join("wt");
        std::fs::create_dir_all(&main_root).unwrap();
        std::fs::create_dir_all(&wt_root).unwrap();
        std::os::unix::fs::symlink("/nonexistent/outside/target", main_root.join("dangling"))
            .unwrap();

        let mut cfg = Config::default();
        cfg.worktree.copy_files = vec!["dangling".to_string()];
        assert!(apply_file_ops(&main_root, &wt_root, &cfg).is_err());

        cfg.worktree.copy_files.clear();
        cfg.worktree.symlink_files = vec!["dangling".to_string()];
        assert!(apply_file_ops(&main_root, &wt_root, &cfg).is_err());

        // Destination symlink component inside worktree must be refused before writing outside.
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(main_root.join("sub")).unwrap();
        std::fs::write(main_root.join("sub/secret.txt"), "topsecret").unwrap();
        std::os::unix::fs::symlink(&outside, wt_root.join("sub")).unwrap();

        cfg.worktree.symlink_files.clear();
        cfg.worktree.copy_files = vec!["sub/secret.txt".to_string()];
        assert!(apply_file_ops(&main_root, &wt_root, &cfg).is_err());
        assert!(!outside.join("secret.txt").exists());

        cfg.worktree.copy_files.clear();
        cfg.worktree.symlink_files = vec!["sub/secret.txt".to_string()];
        assert!(apply_file_ops(&main_root, &wt_root, &cfg).is_err());
        assert!(!outside.join("secret.txt").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repository with one commit whose `.gitignore` holds `node_modules/`, an ignored
    /// `node_modules/data`, and a worktree of branch `feat` made with `symlink_files`.
    fn repo_with_symlinked_dir(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("iskra-wt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let main_root = root.join("main");
        std::fs::create_dir_all(main_root.join("node_modules")).unwrap();
        std::fs::write(main_root.join("node_modules/data"), "precious").unwrap();
        std::fs::write(main_root.join(".gitignore"), "node_modules/\n").unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@t"],
            &["config", "user.name", "t"],
            &["config", "commit.gpgsign", "false"],
            &["add", "-A"],
            &["commit", "-qm", "init"],
        ] {
            git_output(&main_root, args).unwrap();
        }
        let wt = root.join("feat");
        git_output(
            &main_root,
            &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.worktree.symlink_files = vec!["node_modules".to_string()];
        apply_file_ops(&main_root, &wt, &cfg).unwrap();
        assert!(wt.join("node_modules").is_symlink());
        (root, main_root, wt)
    }

    #[test]
    fn a_symlinked_directory_is_not_committed_by_add_all() {
        let (root, main_root, wt) = repo_with_symlinked_dir("symlink-exclude");
        assert_eq!(git_output(&wt, &["status", "--porcelain"]).unwrap(), "");
        std::fs::write(wt.join("new.txt"), "x").unwrap();
        git_output(&wt, &["add", "-A"]).unwrap();
        git_output(&wt, &["commit", "-qm", "feat"]).unwrap();
        let no_socket = root.join("no-socket");
        cmd_wt_merge(&no_socket, &main_root, &["feat".to_string()]).unwrap();
        assert!(main_root.join("new.txt").is_file());
        assert_eq!(
            std::fs::read_to_string(main_root.join("node_modules/data")).unwrap(),
            "precious"
        );
        assert!(!wt.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_refuses_to_replace_ignored_files_in_the_target() {
        let (root, main_root, wt) = repo_with_symlinked_dir("merge-ignored");
        // As committed by hand, or in a worktree made before the link was excluded.
        git_output(&wt, &["add", "-f", "node_modules"]).unwrap();
        git_output(&wt, &["commit", "-qm", "feat"]).unwrap();
        let no_socket = root.join("no-socket");
        let err = cmd_wt_merge(&no_socket, &main_root, &["feat".to_string()]).unwrap_err();
        assert!(err.contains("node_modules"), "{err}");
        assert_eq!(
            std::fs::read_to_string(main_root.join("node_modules/data")).unwrap(),
            "precious"
        );
        assert!(wt.is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn same_as_commit_does_not_treat_unreadable_file_as_absent() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("iskra-wt-same-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git_ok = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git_ok(&["init", "-q"]);
        git_ok(&["config", "user.email", "t@t"]);
        git_ok(&["config", "user.name", "t"]);
        git_ok(&["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("a.txt"), "hi").unwrap();
        git_ok(&["add", "a.txt"]);
        git_ok(&["commit", "--no-gpg-sign", "-q", "-m", "init"]);

        let secret = dir.join("unreadable.txt");
        std::fs::write(&secret, "secret").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Absent from HEAD and unreadable on disk: must be `false`, never `None == None`.
        // (Skip assertion only if running as root where mode 0000 is still readable.)
        if std::fs::read(&secret).is_err() {
            assert!(!same_as_commit(&dir, "HEAD", "unreadable.txt"));
        }
        let _ = std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
