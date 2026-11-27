//! Lightweight native git worktree manager (`iskra wt`).
//!
//! Runs strictly inside `iskra-cli` — git subprocesses, file copies/symlinks, and `post_create`
//! hooks never touch `iskra-server`'s single-threaded event loop.

use std::path::{Path, PathBuf};
use std::process::Command;

use iskra_config::{Config, LayoutPaneSpec, LayoutSpec, MergeStrategy, default_config_path};
use iskra_proto::{ClientMsg, PaneId, ServerMsg, SessionOverview, SplitAxis, TabId};

use crate::{json, rpc, spawn_layout_tab};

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

fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let msg = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!("git {} failed: {msg}", args.join(" ")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn list_git_worktrees(cwd: &Path) -> Result<Vec<GitWorktree>, String> {
    let raw = git_output(cwd, &["worktree", "list", "--porcelain"])?;
    Ok(parse_worktree_porcelain(&raw))
}

fn main_worktree_root(cwd: &Path) -> Result<PathBuf, String> {
    let wts = list_git_worktrees(cwd)?;
    wts.into_iter()
        .find(|w| !w.bare)
        .map(|w| w.path)
        .ok_or_else(|| "not inside a git repository".to_string())
}

fn current_branch(cwd: &Path) -> Option<String> {
    git_output(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|b| !b.is_empty() && b != "HEAD")
}

fn git_branch_exists(repo: &Path, branch: &str) -> bool {
    Command::new("git")
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .current_dir(repo)
        .status()
        .is_ok_and(|s| s.success())
}

fn load_effective_config(repo_root: &Path) -> Result<Config, String> {
    let (mut cfg, warnings) = Config::load_from_path(&default_config_path())?;
    for w in warnings {
        eprintln!("iskra config warning: {w}");
    }
    let project_cfg = repo_root.join(".iskra.toml");
    let proj_warnings = cfg.apply_project_override(&project_cfg)?;
    for w in proj_warnings {
        eprintln!("iskra project config warning: {w}");
    }
    Ok(cfg)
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
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_path_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

fn apply_file_ops(main_root: &Path, wt_root: &Path, cfg: &Config) -> Result<(), String> {
    for rel in &cfg.worktree.copy_files {
        let src = main_root.join(rel);
        let dst = wt_root.join(rel);
        if src.exists() && !dst.exists() {
            copy_path_recursive(&src, &dst)
                .map_err(|e| format!("failed to copy `{rel}` into worktree: {e}"))?;
        }
    }
    for rel in &cfg.worktree.symlink_files {
        let src = main_root.join(rel);
        let dst = wt_root.join(rel);
        if src.exists() && !dst.exists() {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create parent for symlink `{rel}`: {e}"))?;
            }
            std::os::unix::fs::symlink(&src, &dst)
                .map_err(|e| format!("failed to symlink `{rel}` into worktree: {e}"))?;
        }
    }
    Ok(())
}

fn run_post_create_hooks(wt_root: &Path, cfg: &Config) -> Result<(), String> {
    for cmd_str in &cfg.worktree.post_create {
        let status = Command::new("/bin/sh")
            .args(["-c", cmd_str])
            .current_dir(wt_root)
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

fn find_tab_for_handle(
    overview: &[SessionOverview],
    handle: &str,
    wt_path: Option<&Path>,
) -> Option<(String, TabId, Option<String>)> {
    for s in overview {
        for t in &s.tabs {
            let path_matches = wt_path.is_some_and(|p| {
                let p_str = p.to_string_lossy();
                t.panes.iter().any(|pane| {
                    pane.cwd
                        .as_deref()
                        .is_some_and(|c| c.starts_with(p_str.as_ref()))
                })
            });
            if t.name == handle || path_matches {
                let st = t.agent.as_ref().map(|a| a.state.as_str().to_string());
                return Some((s.name.clone(), t.id, st));
            }
        }
    }
    None
}

fn find_worktree<'a>(wts: &'a [GitWorktree], handle_or_branch: &str) -> Option<&'a GitWorktree> {
    wts.iter().find(|w| {
        w.handle() == handle_or_branch
            || w.branch.as_deref() == Some(handle_or_branch)
            || w.handle() == slugify_branch(handle_or_branch)
    })
}

pub fn wt_usage() {
    eprintln!(
        "Usage: iskra wt <subcommand> [options]\n\n\
         Subcommands:\n  \
           iskra wt add <branch> [--base B] [--name HANDLE] [--layout L] [--agent A]\n               \
                         [--session S] [-b] [-p TEXT | -P FILE] [--no-hooks] [--no-file-ops]\n               \
                         [--headless] [--json]\n  \
           iskra wt list [--json]                   List git worktrees with live iskra tab/agent status\n  \
           iskra wt open <handle> [--layout L] [--agent A] [--session S] [-b]\n  \
           iskra wt close <handle>                  Close iskra tab, keep git worktree\n  \
           iskra wt remove <handle> [-f|--force] [--keep-branch]\n  \
           iskra wt merge [handle] [--rebase|--squash|--merge] [--into BASE] [--keep]\n  \
           iskra wt path <handle>                   Print worktree filesystem path"
    );
}

pub fn run_wt(socket: &Path, args: &[String]) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot read cwd: {e}"))?;
    match args.first().map(String::as_str) {
        Some("add") => cmd_wt_add(socket, &cwd, &args[1..]),
        Some("list") | Some("ls") => cmd_wt_list(socket, &cwd, &args[1..]),
        Some("open") => cmd_wt_open(socket, &cwd, &args[1..]),
        Some("close") => cmd_wt_close(socket, &cwd, &args[1..]),
        Some("remove") | Some("rm") => cmd_wt_remove(socket, &cwd, &args[1..]),
        Some("merge") => cmd_wt_merge(socket, &cwd, &args[1..]),
        Some("path") => cmd_wt_path(&cwd, &args[1..]),
        _ => {
            wt_usage();
            Ok(())
        }
    }
}

fn cmd_wt_add(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let mut branch: Option<String> = None;
    let mut base: Option<String> = None;
    let mut handle_override: Option<String> = None;
    let mut layout_name: Option<String> = None;
    let mut agent_override: Option<String> = None;
    let mut session_override: Option<String> = None;
    let mut background = false;
    let mut prompt: Option<String> = None;
    let mut no_hooks = false;
    let mut no_file_ops = false;
    let mut headless = false;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--base" => {
                i += 1;
                base = args.get(i).cloned();
            }
            "--name" => {
                i += 1;
                handle_override = args.get(i).cloned();
            }
            "--layout" | "-l" => {
                i += 1;
                layout_name = args.get(i).cloned();
            }
            "--agent" | "-a" => {
                i += 1;
                agent_override = args.get(i).cloned();
            }
            "--session" | "-s" => {
                i += 1;
                session_override = args.get(i).cloned();
            }
            "-b" | "--background" => background = true,
            "-p" | "--prompt" => {
                i += 1;
                prompt = args.get(i).cloned();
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
            other if !other.starts_with('-') && branch.is_none() => {
                branch = Some(other.to_string());
            }
            other => return Err(format!("unknown flag `{other}` for `iskra wt add`")),
        }
        i += 1;
    }

    let branch = branch.ok_or_else(|| "usage: iskra wt add <branch> [options]".to_string())?;
    let main_root = main_worktree_root(cwd)?;
    let cfg = load_effective_config(&main_root)?;

    let repo_name = main_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());
    let handle = handle_override.unwrap_or_else(|| slugify_branch(&branch));
    let wt_parent = main_root
        .parent()
        .unwrap_or(&main_root)
        .join(format!("{repo_name}{}", cfg.worktree.dir_suffix));
    let wt_path = wt_parent.join(&handle);

    if !wt_path.exists() {
        std::fs::create_dir_all(&wt_parent)
            .map_err(|e| format!("failed to create {}: {e}", wt_parent.display()))?;
        let wt_path_str = wt_path.to_string_lossy().into_owned();
        if git_branch_exists(&main_root, &branch) {
            git_output(&main_root, &["worktree", "add", &wt_path_str, &branch])?;
        } else {
            let base_ref = base
                .or_else(|| cfg.worktree.base_branch.clone())
                .or_else(|| current_branch(cwd))
                .unwrap_or_else(|| "HEAD".to_string());
            git_output(
                &main_root,
                &["worktree", "add", "-b", &branch, &wt_path_str, &base_ref],
            )?;
        }
        if !no_file_ops {
            apply_file_ops(&main_root, &wt_path, &cfg)?;
        }
        if !no_hooks {
            run_post_create_hooks(&wt_path, &cfg)?;
        }
    }

    let mut created_tab: Option<TabId> = None;
    let mut created_pane: Option<PaneId> = None;
    let session_target = session_override.or_else(|| {
        std::env::var("ISKRA_SESSION")
            .ok()
            .filter(|s| !s.is_empty())
    });

    if !headless {
        let layout = match layout_name
            .as_deref()
            .or(cfg.worktree.default_layout.as_deref())
        {
            Some(name) => cfg
                .layouts
                .get(name)
                .cloned()
                .ok_or_else(|| format!("unknown layout `{name}` in config"))?,
            None => default_worktree_layout(),
        };
        let agent = agent_override.unwrap_or_else(|| cfg.worktree.default_agent.clone());
        let wt_cwd = wt_path.to_string_lossy().into_owned();
        let (tab, pane) = spawn_layout_tab(
            socket,
            session_target.as_deref(),
            &handle,
            &wt_cwd,
            &layout,
            &agent,
            prompt.as_deref(),
            !background,
        )?;
        created_tab = Some(tab);
        created_pane = Some(pane);
    }

    if as_json {
        println!(
            "{{\"handle\":{},\"branch\":{},\"path\":{},\"tab\":{},\"pane\":{}}}",
            json::escape_str(&handle),
            json::escape_str(&branch),
            json::escape_str(&wt_path.to_string_lossy()),
            created_tab
                .map(|t| t.0.to_string())
                .unwrap_or_else(|| "null".to_string()),
            created_pane
                .map(|p| p.0.to_string())
                .unwrap_or_else(|| "null".to_string()),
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

fn cmd_wt_list(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let as_json = args.iter().any(|a| a == "--json");
    let wts = list_git_worktrees(cwd)?;
    let overview = fetch_overview_best_effort(socket);

    if as_json {
        let items: Vec<String> = wts
            .iter()
            .map(|w| {
                let handle = w.handle();
                let tab_match = find_tab_for_handle(&overview, &handle, Some(&w.path));
                let (sess, tab_id, agent_st) = match tab_match {
                    Some((s, tid, st)) => (Some(s), Some(tid.0), st),
                    None => (None, None, None),
                };
                format!(
                    "{{\"handle\":{},\"branch\":{},\"path\":{},\"session\":{},\"tab\":{},\"agent\":{}}}",
                    json::escape_str(&handle),
                    json::opt_str(w.branch.as_deref()),
                    json::escape_str(&w.path.to_string_lossy()),
                    json::opt_str(sess.as_deref()),
                    tab_id
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "null".to_string()),
                    json::opt_str(agent_st.as_deref()),
                )
            })
            .collect();
        println!("[{}]", items.join(","));
    } else {
        for w in &wts {
            let handle = w.handle();
            let branch = w.branch.as_deref().unwrap_or("(detached)");
            let tab_info = match find_tab_for_handle(&overview, &handle, Some(&w.path)) {
                Some((s, tid, Some(st))) => format!("{s}:tab={}  [{st}]", tid.0),
                Some((s, tid, None)) => format!("{s}:tab={}", tid.0),
                None => "-".to_string(),
            };
            println!(
                "{:<22} {:<24} {:<22} {}",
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
    let mut background = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--layout" | "-l" => {
                i += 1;
                layout_name = args.get(i).cloned();
            }
            "--agent" | "-a" => {
                i += 1;
                agent_override = args.get(i).cloned();
            }
            "--session" | "-s" => {
                i += 1;
                session_override = args.get(i).cloned();
            }
            "-b" | "--background" => background = true,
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
    if let Some((sess, tab_id, _)) = find_tab_for_handle(&overview, &handle, Some(&wt.path)) {
        match rpc(
            socket,
            ClientMsg::SelectTabById {
                session: Some(sess.clone()),
                tab: tab_id,
            },
        )? {
            ServerMsg::Ok => {
                println!("switched to {sess}:tab={} ({handle})", tab_id.0);
                return Ok(());
            }
            ServerMsg::Error { message } => return Err(message),
            other => return Err(format!("unexpected reply: {other:?}")),
        }
    }

    let main_root = main_worktree_root(cwd)?;
    let cfg = load_effective_config(&main_root)?;
    let layout = match layout_name
        .as_deref()
        .or(cfg.worktree.default_layout.as_deref())
    {
        Some(name) => cfg
            .layouts
            .get(name)
            .cloned()
            .ok_or_else(|| format!("unknown layout `{name}` in config"))?,
        None => default_worktree_layout(),
    };
    let agent = agent_override.unwrap_or_else(|| cfg.worktree.default_agent.clone());
    let session_target = session_override.or_else(|| {
        std::env::var("ISKRA_SESSION")
            .ok()
            .filter(|s| !s.is_empty())
    });
    let (tab, pane) = spawn_layout_tab(
        socket,
        session_target.as_deref(),
        &handle,
        &wt.path.to_string_lossy(),
        &layout,
        &agent,
        None,
        !background,
    )?;
    println!("opened `{handle}` tab={} pane={}", tab.0, pane.0);
    Ok(())
}

fn cmd_wt_close(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let target = args
        .first()
        .ok_or_else(|| "usage: iskra wt close <handle>".to_string())?;
    let wts = list_git_worktrees(cwd).unwrap_or_default();
    let wt_path = find_worktree(&wts, target).map(|w| w.path.as_path());
    let overview = fetch_overview_best_effort(socket);
    let Some((sess, tab_id, _)) = find_tab_for_handle(&overview, target, wt_path) else {
        return Err(format!("no open iskra tab found for `{target}`"));
    };
    match rpc(
        socket,
        ClientMsg::CloseTab {
            session: Some(sess),
            tab: Some(tab_id),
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
            let cur_top = PathBuf::from(git_output(cwd, &["rev-parse", "--show-toplevel"])?);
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
    let overview = fetch_overview_best_effort(socket);
    if let Some((sess, tab_id, _)) = find_tab_for_handle(&overview, &handle, Some(&wt.path)) {
        let _ = rpc(
            socket,
            ClientMsg::CloseTab {
                session: Some(sess),
                tab: Some(tab_id),
            },
        );
    }

    let wt_str = wt.path.to_string_lossy().into_owned();
    if force {
        git_output(&main_root, &["worktree", "remove", "--force", &wt_str])?;
    } else {
        git_output(&main_root, &["worktree", "remove", &wt_str])?;
    }

    if !keep_branch && let Some(ref br) = wt.branch {
        let del_flag = if force { "-D" } else { "-d" };
        let _ = git_output(&main_root, &["branch", del_flag, br]);
    }
    println!("removed worktree `{handle}`");
    Ok(())
}

fn cmd_wt_merge(socket: &Path, cwd: &Path, args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut strategy_override: Option<MergeStrategy> = None;
    let mut into: Option<String> = None;
    let mut keep = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--rebase" => strategy_override = Some(MergeStrategy::Rebase),
            "--squash" => strategy_override = Some(MergeStrategy::Squash),
            "--merge" => strategy_override = Some(MergeStrategy::Merge),
            "--into" => {
                i += 1;
                into = args.get(i).cloned();
            }
            "--keep" => keep = true,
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
            let cur_top = PathBuf::from(git_output(cwd, &["rev-parse", "--show-toplevel"])?);
            if cur_top == main_root {
                return Err("specify a worktree <handle> when merging from main".to_string());
            }
            wts.into_iter()
                .find(|w| w.path == cur_top)
                .ok_or_else(|| "current directory is not a secondary worktree".to_string())?
        }
    };
    let branch = wt
        .branch
        .clone()
        .ok_or_else(|| "worktree has a detached HEAD; cannot merge".to_string())?;
    let target_branch = into
        .or(cfg.worktree.base_branch.clone())
        .or_else(|| current_branch(&main_root))
        .unwrap_or_else(|| "main".to_string());

    if branch == target_branch {
        return Err(format!("cannot merge `{branch}` into itself"));
    }

    match strategy {
        MergeStrategy::Rebase => {
            git_output(&wt.path, &["rebase", &target_branch])?;
            git_output(&main_root, &["checkout", &target_branch])?;
            git_output(&main_root, &["merge", "--ff-only", &branch])?;
        }
        MergeStrategy::Squash => {
            git_output(&main_root, &["checkout", &target_branch])?;
            git_output(&main_root, &["merge", "--squash", &branch])?;
            git_output(
                &main_root,
                &["commit", "-m", &format!("Merge branch '{branch}'")],
            )?;
        }
        MergeStrategy::Merge => {
            git_output(&main_root, &["checkout", &target_branch])?;
            git_output(&main_root, &["merge", "--no-ff", &branch])?;
        }
    }

    if !keep {
        let handle = wt.handle();
        let overview = fetch_overview_best_effort(socket);
        if let Some((sess, tab_id, _)) = find_tab_for_handle(&overview, &handle, Some(&wt.path)) {
            let _ = rpc(
                socket,
                ClientMsg::CloseTab {
                    session: Some(sess),
                    tab: Some(tab_id),
                },
            );
        }
        let wt_str = wt.path.to_string_lossy().into_owned();
        git_output(&main_root, &["worktree", "remove", &wt_str])?;
        let del_flag = if strategy == MergeStrategy::Squash {
            "-D"
        } else {
            "-d"
        };
        let _ = git_output(&main_root, &["branch", del_flag, &branch]);
    }
    println!(
        "merged `{branch}` into `{target_branch}` ({})",
        strategy.as_str()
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
}
