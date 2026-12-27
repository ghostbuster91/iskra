//! `iskra editor reveal`: notify a Neovim running in the same tab about a file edit or location
//! (Slice 7E.1 — Neovim follow mode).
//!
//! `iskra-server` only returns the same-tab pane PIDs (`ClientMsg::FindEditor`); all `/proc`
//! checks, `$XDG_RUNTIME_DIR` socket discovery, `SO_PEERCRED` verification, file scanning, and
//! non-blocking msgpack-rpc writes happen here in the short-lived CLI process so high-frequency
//! edits never touch the daemon's event loop.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::{
    ClientMsg, PaneId, RequestId, ServerMsg, WireEditorCandidate, WirePaneRpcResult, WireReply,
    WireRequest,
};

use crate::agent::{CliError, take_value};
use crate::{connect_handshake, env_pane, pane_option, rpc};
use serde_json::{Value, json};

/// Timeout for calling a pane's registered `reveal` RPC method before falling back.
const REVEAL_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Cap on hook JSON read from stdin.
const MAX_HOOK_BYTES: u64 = 16 * 1024 * 1024;

/// Cap on edited file bytes scanned to locate `new_string`.
const MAX_SCAN_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum number of leading lines flashed when an entire file is written (`Write` tool).
const MAX_WRITE_FLASH_LINES: u32 = 25;

/// Exit code matching `iskra`'s "target not found" convention when no Neovim is in the tab.
const EXIT_NOT_FOUND: i32 = 5;

pub fn editor_usage() -> &'static str {
    "usage: iskra editor reveal (<path>[:line] [--line N] [--end-line M] [--flash] [--no-flash] [--force] [--pane ID] [--json] | --from-claude-hook [--pane ID] [--no-flash])"
}

/// Parsed target for a Neovim follow/reveal notification.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RevealTarget {
    path: String,
    cwd: Option<String>,
    start_line: u32,
    end_line: u32,
    flash: bool,
}

fn read_capped(r: impl Read, limit: u64) -> std::io::Result<String> {
    let mut buf = Vec::new();
    r.take(limit).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn read_regular_file_for_scan(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    read_capped(file, MAX_SCAN_FILE_BYTES).ok()
}

/// Find the 1-based `(start_line, end_line)` span of `needle` inside `content`.
/// Returns `(0, 0)` when `needle` is empty or cannot be found.
fn locate_snippet_lines(content: &str, needle: &str) -> (u32, u32) {
    if needle.is_empty() {
        return (0, 0);
    }
    if let Some(pos) = content.find(needle) {
        return span_at(content, pos, needle);
    }
    // Fall back to LF-normalized matching if the file uses CRLF on disk.
    if content.contains("\r\n") {
        let norm_content = content.replace("\r\n", "\n");
        let norm_needle = needle.replace("\r\n", "\n");
        if let Some(pos) = norm_content.find(&norm_needle) {
            return span_at(&norm_content, pos, &norm_needle);
        }
    }
    (0, 0)
}

fn span_at(content: &str, pos: usize, needle: &str) -> (u32, u32) {
    let start_line = (content[..pos].bytes().filter(|&b| b == b'\n').count() + 1) as u32;
    let trimmed = needle
        .strip_suffix("\r\n")
        .or_else(|| needle.strip_suffix('\n'))
        .unwrap_or(needle);
    let extra = trimmed.bytes().filter(|&b| b == b'\n').count() as u32;
    (start_line, start_line.saturating_add(extra))
}

fn parse_u32_field(obj: &Value, key: &str) -> Option<u32> {
    match obj.get(key) {
        Some(Value::Number(n)) => n.as_u64().and_then(|v| u32::try_from(v).ok()),
        Some(Value::String(s)) => s.parse::<u32>().ok(),
        _ => None,
    }
}

fn str_in<'a>(obj: &'a Value, k: &str) -> Option<&'a str> {
    obj.get(k).and_then(Value::as_str)
}

/// Map a Claude Code `PostToolUse` hook JSON payload to a Neovim reveal target.
/// Supports `Edit`, `MultiEdit`, `Write`, and (if explicitly matched by the user) `Read`.
fn claude_follow_hook(
    input: &str,
    read_file: impl Fn(&Path) -> Option<String>,
) -> Result<Option<RevealTarget>, String> {
    let v: Value = serde_json::from_str(input).map_err(|e| e.to_string())?;
    if let Some(ev) = str_in(&v, "hook_event_name")
        && ev != "PostToolUse"
    {
        return Ok(None);
    }
    let Some(tool) = str_in(&v, "tool_name") else {
        return Ok(None);
    };
    let Some(tool_input) = v.get("tool_input") else {
        return Ok(None);
    };
    let Some(file_path) = str_in(tool_input, "file_path").filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    let cwd = str_in(&v, "cwd")
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let disk_path = if Path::new(file_path).is_absolute() {
        PathBuf::from(file_path)
    } else if let Some(ref c) = cwd {
        Path::new(c).join(file_path)
    } else {
        PathBuf::from(file_path)
    };

    match tool {
        "Edit" => {
            let new_string = str_in(tool_input, "new_string").unwrap_or("");
            let (start_line, end_line) = if !new_string.is_empty() {
                read_file(&disk_path)
                    .map(|body| locate_snippet_lines(&body, new_string))
                    .unwrap_or((0, 0))
            } else {
                (0, 0)
            };
            Ok(Some(RevealTarget {
                path: file_path.to_string(),
                cwd,
                start_line,
                end_line,
                flash: true,
            }))
        }
        "MultiEdit" => {
            let mut span = (0, 0);
            if let Some(edits) = tool_input.get("edits").and_then(Value::as_array) {
                let needles: Vec<&str> = edits
                    .iter()
                    .filter_map(|e| str_in(e, "new_string"))
                    .filter(|s| !s.is_empty())
                    .collect();
                if !needles.is_empty()
                    && let Some(body) = read_file(&disk_path)
                {
                    for needle in needles {
                        let found = locate_snippet_lines(&body, needle);
                        if found.0 > 0 {
                            span = found;
                            break;
                        }
                    }
                }
            }
            Ok(Some(RevealTarget {
                path: file_path.to_string(),
                cwd,
                start_line: span.0,
                end_line: span.1,
                flash: true,
            }))
        }
        "Write" => {
            let lines = str_in(tool_input, "content")
                .map(|c| c.lines().count() as u32)
                .or_else(|| read_file(&disk_path).map(|c| c.lines().count() as u32))
                .unwrap_or(1);
            let end_line = lines.clamp(1, MAX_WRITE_FLASH_LINES);
            Ok(Some(RevealTarget {
                path: file_path.to_string(),
                cwd,
                start_line: 1,
                end_line,
                flash: true,
            }))
        }
        "Read" => {
            let start = parse_u32_field(tool_input, "offset").unwrap_or(1).max(1);
            Ok(Some(RevealTarget {
                path: file_path.to_string(),
                cwd,
                start_line: start,
                end_line: start,
                flash: false,
            }))
        }
        _ => Ok(None),
    }
}

/// Try calling a registered `reveal` RPC method on same-tab candidate panes (preferring panes
/// other than `source_pane`, then `source_pane` itself). Works locally and over `iskra remote`,
/// and supports any cooperating editor (Neovim with `iskra-follow.lua`, Helix, Kakoune, etc.).
fn reveal_via_pane_rpc(
    socket: &Path,
    source_pane: PaneId,
    candidates: &[WireEditorCandidate],
    abs_path: &str,
    target: &RevealTarget,
    force: bool,
) -> Option<PaneId> {
    let Ok(ServerMsg::OverviewUpdate(sessions)) = rpc(socket, ClientMsg::GetOverview) else {
        return None;
    };
    let reveal_panes: HashSet<PaneId> = sessions
        .iter()
        .flat_map(|s| {
            s.tabs
                .iter()
                .flat_map(|t| t.panes.iter())
                .chain(s.floating.iter())
        })
        .filter(|p| p.rpc_methods.iter().any(|m| m == "reveal"))
        .map(|p| p.id)
        .collect();
    if reveal_panes.is_empty() {
        return None;
    }

    let params_json = json!({
        "path": abs_path,
        "start_line": target.start_line,
        "end_line": target.end_line,
        "flash": target.flash,
        "force": force,
    })
    .to_string();

    let ordered = candidates
        .iter()
        .filter(|c| c.pane != source_pane)
        .chain(candidates.iter().filter(|c| c.pane == source_pane));
    for cand in ordered {
        if !reveal_panes.contains(&cand.pane) {
            continue;
        }
        let Ok(mut stream) = connect_handshake(socket) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(REVEAL_RPC_TIMEOUT));
        let req = ClientMsg::Request {
            id: RequestId(1),
            request: WireRequest::CallPaneMethod {
                pane: cand.pane,
                method: "reveal".to_string(),
                params_json: params_json.clone(),
                timeout_ms: None,
            },
        };
        if write_frame_blocking(&mut stream, &req).is_err() {
            continue;
        }
        if let Ok(Some(ServerMsg::Reply {
            reply: WireReply::PaneRpcResult(WirePaneRpcResult::Ok { .. }),
            ..
        })) = read_frame_blocking::<_, ServerMsg>(&mut stream)
        {
            return Some(cand.pane);
        }
    }
    None
}

/// Dispatch a `reveal_file` notification to the first Neovim in `candidates` (trying panes other
/// than `source_pane` before `source_pane` itself).
fn reveal_in_candidates(
    source_pane: PaneId,
    candidates: &[WireEditorCandidate],
    runtime_dir: &Path,
    abs_path: &str,
    target: &RevealTarget,
    force: bool,
) -> Option<PaneId> {
    let ordered = candidates
        .iter()
        .filter(|c| c.pane != source_pane)
        .chain(candidates.iter().filter(|c| c.pane == source_pane));
    for cand in ordered {
        if !iskra_nvim::is_nvim_process(cand.fg_pgid, cand.child_pid) {
            continue;
        }
        let found = iskra_nvim::find_sockets(cand.fg_pgid, runtime_dir);
        for sock in found.sockets {
            if iskra_nvim::reveal_file(
                &sock,
                &found.allowed_pids,
                abs_path,
                target.start_line,
                target.end_line,
                target.flash,
                force,
            )
            .is_ok()
            {
                return Some(cand.pane);
            }
        }
    }
    None
}

/// `iskra editor <subcommand> ...`.
pub fn run_editor(socket: &Path, args: &[String]) -> Result<(), CliError> {
    match args.first().map(String::as_str) {
        Some("reveal") => run_reveal(socket, &args[1..]),
        _ => Err(editor_usage().to_string().into()),
    }
}

fn run_reveal(socket: &Path, args: &[String]) -> Result<(), CliError> {
    let mut pane: Option<PaneId> = None;
    let mut path_arg: Option<String> = None;
    let mut line_override: Option<u32> = None;
    let mut end_line_override: Option<u32> = None;
    let mut flash_override: Option<bool> = None;
    let mut force = false;
    let mut from_claude_hook = false;
    let mut json_out = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" | "-p" => {
                let raw = take_value(args, &mut i)?;
                pane = Some(pane_option(socket, &raw)?);
            }
            "--line" | "-l" => {
                let raw = take_value(args, &mut i)?;
                line_override = Some(raw.parse().map_err(|_| format!("invalid line `{raw}`"))?);
            }
            "--end-line" => {
                let raw = take_value(args, &mut i)?;
                end_line_override = Some(
                    raw.parse()
                        .map_err(|_| format!("invalid end-line `{raw}`"))?,
                );
            }
            "--flash" => flash_override = Some(true),
            "--no-flash" => flash_override = Some(false),
            "--force" => force = true,
            "--from-claude-hook" => from_claude_hook = true,
            "--json" => json_out = true,
            "--help" | "-h" => {
                eprintln!("{}", editor_usage());
                return Ok(());
            }
            other if !other.starts_with('-') && path_arg.is_none() => {
                path_arg = Some(other.to_string());
            }
            other => {
                return Err(format!("unknown argument `{other}`\n{}", editor_usage()).into());
            }
        }
        i += 1;
    }

    if from_claude_hook {
        // Hook mode: silent and always exits 0 so it never disturbs the agent.
        let Some(pane) = pane.or_else(env_pane) else {
            return Ok(());
        };
        let Ok(input) = read_capped(std::io::stdin(), MAX_HOOK_BYTES) else {
            return Ok(());
        };
        let Ok(Some(mut target)) = claude_follow_hook(&input, read_regular_file_for_scan) else {
            return Ok(());
        };
        if let Some(flash) = flash_override {
            target.flash = flash;
        }
        let _ = perform_reveal(socket, pane, &target, force);
        return Ok(());
    }

    let raw_path = path_arg.ok_or_else(|| editor_usage().to_string())?;
    let pane = pane.or_else(env_pane).ok_or_else(|| {
        "no pane specified (pass --pane ID or run inside an iskra pane with $ISKRA_PANE)"
            .to_string()
    })?;
    let (split_path, split_line, _) = iskra_nvim::split_location(&raw_path);
    let start_line = line_override.unwrap_or(split_line);
    let end_line = end_line_override.unwrap_or(start_line);
    let target = RevealTarget {
        path: split_path.to_string(),
        cwd: None,
        start_line,
        end_line,
        flash: flash_override.unwrap_or(false),
    };

    let (editor_pane, resolved) = perform_reveal(socket, pane, &target, force)?;
    if json_out {
        println!(
            "{}",
            json!({
                "revealed": editor_pane.is_some(),
                "pane": editor_pane.map(|p| p.0),
                "path": resolved.to_string_lossy(),
                "line": target.start_line,
                "end_line": target.end_line,
            })
        );
        return Ok(());
    }

    match editor_pane {
        Some(p) => {
            println!("pane={}", p.0);
            Ok(())
        }
        None => Err(CliError {
            code: EXIT_NOT_FOUND,
            message: "no Neovim found in this tab".to_string(),
        }),
    }
}

fn perform_reveal(
    socket: &Path,
    pane: PaneId,
    target: &RevealTarget,
    force: bool,
) -> Result<(Option<PaneId>, PathBuf), CliError> {
    let (source_osc7_cwd, source_fg_pgid, source_child_pid, candidates) =
        match rpc(socket, ClientMsg::FindEditor { pane })? {
            ServerMsg::EditorCandidates {
                source_osc7_cwd,
                source_fg_pgid,
                source_child_pid,
                candidates,
            } => (
                source_osc7_cwd,
                source_fg_pgid,
                source_child_pid,
                candidates,
            ),
            ServerMsg::Error { message } => return Err(message.into()),
            other => return Err(format!("unexpected reply: {other:?}").into()),
        };

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cwd = target
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| {
            iskra_nvim::resolve_source_cwd(
                source_osc7_cwd.as_deref(),
                source_fg_pgid,
                source_child_pid,
            )
        })
        .or_else(|| std::env::current_dir().ok());
    let abs = iskra_nvim::resolve_editor_path(&target.path, home.as_deref(), cwd.as_deref())
        .ok_or_else(|| format!("invalid editor path `{}`", target.path))?;

    let abs_str = abs.to_string_lossy();
    if let Some(editor_pane) =
        reveal_via_pane_rpc(socket, pane, &candidates, &abs_str, target, force)
    {
        return Ok((Some(editor_pane), abs));
    }

    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
        return Ok((None, abs));
    };

    let editor_pane =
        reveal_in_candidates(pane, &candidates, &runtime_dir, &abs_str, target, force);
    Ok((editor_pane, abs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locates_single_and_multiline_snippets_and_crlf() {
        let src = "line 1\nfn alpha() {\n    let x = 1;\n}\nline 5\n";
        assert_eq!(locate_snippet_lines(src, "let x = 1;"), (3, 3));
        assert_eq!(
            locate_snippet_lines(src, "fn alpha() {\n    let x = 1;\n}\n"),
            (2, 4)
        );
        assert_eq!(locate_snippet_lines(src, ""), (0, 0));
        assert_eq!(locate_snippet_lines(src, "missing"), (0, 0));

        let crlf = "a\r\nb\r\nc\r\nd\r\n";
        assert_eq!(locate_snippet_lines(crlf, "b\nc\n"), (2, 3));
    }

    #[test]
    fn parses_claude_edit_hook_and_finds_line_range() {
        let hook = r#"{
            "hook_event_name": "PostToolUse",
            "cwd": "/repo",
            "tool_name": "Edit",
            "tool_input": {
                "file_path": "/repo/src/lib.rs",
                "old_string": "old()",
                "new_string": "new_a()\nnew_b()"
            }
        }"#;
        let body = "fn main() {\n    start();\n    new_a()\nnew_b()\n}\n";
        let got = claude_follow_hook(hook, |p| {
            (p == Path::new("/repo/src/lib.rs")).then(|| body.to_string())
        })
        .unwrap();
        assert_eq!(
            got,
            Some(RevealTarget {
                path: "/repo/src/lib.rs".into(),
                cwd: Some("/repo".into()),
                start_line: 3,
                end_line: 4,
                flash: true,
            })
        );
    }

    #[test]
    fn parses_claude_multiedit_write_and_read_hooks() {
        let multi = r#"{
            "hook_event_name": "PostToolUse",
            "tool_name": "MultiEdit",
            "tool_input": {
                "file_path": "/repo/a.rs",
                "edits": [
                    { "old_string": "dead", "new_string": "" },
                    { "old_string": "x", "new_string": "updated_y" }
                ]
            }
        }"#;
        let got = claude_follow_hook(multi, |_| Some("one\ntwo\nupdated_y\n".into())).unwrap();
        assert_eq!(
            got,
            Some(RevealTarget {
                path: "/repo/a.rs".into(),
                cwd: None,
                start_line: 3,
                end_line: 3,
                flash: true,
            })
        );

        let write = r#"{
            "hook_event_name": "PostToolUse",
            "tool_name": "Write",
            "tool_input": {
                "file_path": "/repo/new.rs",
                "content": "a\nb\nc\n"
            }
        }"#;
        let got_write = claude_follow_hook(write, |_| None).unwrap();
        assert_eq!(
            got_write,
            Some(RevealTarget {
                path: "/repo/new.rs".into(),
                cwd: None,
                start_line: 1,
                end_line: 3,
                flash: true,
            })
        );

        let read = r#"{
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_input": {
                "file_path": "/repo/doc.rs",
                "offset": 42
            }
        }"#;
        let got_read = claude_follow_hook(read, |_| None).unwrap();
        assert_eq!(
            got_read,
            Some(RevealTarget {
                path: "/repo/doc.rs".into(),
                cwd: None,
                start_line: 42,
                end_line: 42,
                flash: false,
            })
        );
    }

    #[test]
    fn ignores_non_file_tools_and_other_events() {
        let bash =
            r#"{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}"#;
        assert_eq!(claude_follow_hook(bash, |_| None), Ok(None));

        let pre = r#"{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_input":{"file_path":"/a.rs","new_string":"x"}}"#;
        assert_eq!(claude_follow_hook(pre, |_| None), Ok(None));

        assert!(claude_follow_hook("not json", |_| None).is_err());
    }
}
