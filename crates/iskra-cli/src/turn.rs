//! `iskra set-turn`: report an agent turn over IPC, the side channel of the Agent Turn Protocol
//! (`OSC 7502`) for agents that don't emit it themselves. The server records the same per-pane
//! turn either way: a start mark (a jump stop like a shell prompt) and the reply text, which copy
//! mode, `capture --last-turn` and `send --from-last-turn` read. `iskra turns` lists the
//! replies a pane still keeps.
//!
//! It never writes to the tty: a hook's bytes could land inside the agent TUI's own escape
//! sequences.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::{
    ClientMsg, PaneId, RequestId, ServerMsg, WirePastOutput, WireReply, WireRequest, WireTurnOp,
};

use crate::agent::{CliError, take_value};
use crate::handoff::claude_turns;
use crate::{connect_handshake, env_pane, rpc};
use crate::{pane_option, resolve_single_pane};

/// Largest reply read from stdin or a transcript; the server keeps at most 1 MiB anyway.
const MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;

pub fn set_turn_usage() -> &'static str {
    "usage: iskra set-turn [--pane ID] (--begin [--app A] [--prompt TEXT] | --end [--app A] (--text T | --stdin) | --abort | --from-claude-hook [--app A])"
}

pub fn turns_usage() -> &'static str {
    "usage: iskra turns <target> [--json]"
}

/// One kept agent reply, as `iskra turns` lists it.
pub(crate) struct KeptTurn {
    pub(crate) app: Option<String>,
    pub(crate) prompt: Option<String>,
    first_line: String,
    lines: u32,
    /// The whole reply, when it was asked for.
    pub(crate) text: Option<String>,
}

/// `iskra turns <target> [--json]`: the agent replies the pane still keeps, newest first and
/// numbered from 1. One per line as `N<TAB>app<TAB>lines<TAB>prompt<TAB>first line`; `--json`
/// adds each reply's whole text, as the agent reported it.
pub fn run_turns(socket: &Path, args: &[String]) -> Result<(), CliError> {
    let mut target: Option<&str> = None;
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            other if !other.starts_with('-') && target.is_none() => target = Some(other),
            other => {
                return Err(format!("unknown argument `{other}`\n{}", turns_usage()).into());
            }
        }
    }
    let target = target.ok_or_else(|| turns_usage().to_string())?;
    print!("{}", turns_output(socket, target, as_json)?);
    Ok(())
}

/// What `iskra turns <target> [--json]` prints.
fn turns_output(socket: &Path, target: &str, as_json: bool) -> Result<String, CliError> {
    let overview = match rpc(socket, ClientMsg::GetOverview)? {
        ServerMsg::OverviewUpdate(overview) => overview,
        ServerMsg::Error { message } => return Err(message.into()),
        other => return Err(format!("unexpected reply: {other:?}").into()),
    };
    let pane = resolve_single_pane(&overview, target)
        .map_err(|(code, message)| CliError { code, message })?;
    let turns = kept_turns(socket, pane, as_json)?;
    if as_json {
        return Ok(format!("{}\n", turns_json(pane, &turns)));
    }
    Ok(turns
        .iter()
        .enumerate()
        .map(|(i, t)| {
            format!(
                "{}\t{}\t{}\t{}\t{}\n",
                i + 1,
                one_line(t.app.as_deref().unwrap_or("-")),
                t.lines,
                one_line(t.prompt.as_deref().unwrap_or("")),
                one_line(&t.first_line)
            )
        })
        .collect())
}

/// The pane's kept replies, newest first, each with its whole text when `with_text`. One
/// connection lists them and reads each, so the listing they come from stays the same.
pub(crate) fn kept_turns(
    socket: &Path,
    pane: PaneId,
    with_text: bool,
) -> Result<Vec<KeptTurn>, CliError> {
    let mut stream = connect_handshake(socket)?;
    let (list, outputs) = match request(&mut stream, 1, WireRequest::ListCommandOutputs { pane })? {
        WireReply::CommandOutputs { list, outputs, .. } => (list, outputs),
        WireReply::Error { message } => return Err(message.into()),
        other => return Err(format!("unexpected reply: {other:?}").into()),
    };
    let mut turns = Vec::new();
    for (index, output) in outputs.into_iter().enumerate() {
        let WirePastOutput::AgentReply {
            app,
            prompt,
            first_line,
            lines,
        } = output
        else {
            continue;
        };
        let text = if with_text {
            let index = u32::try_from(index).map_err(|_| "too many outputs".to_string())?;
            let id = 2 + u64::from(index);
            match request(
                &mut stream,
                id,
                WireRequest::ExtractCommandOutput { pane, list, index },
            )? {
                WireReply::ExtractedText { text, .. } => Some(text),
                // A turn at the tail of the kept ring can be evicted while we read newer ones;
                // skip it rather than aborting the whole listing.
                WireReply::Error { message }
                    if message.contains("no longer where it was listed") =>
                {
                    continue;
                }
                WireReply::Error { message } => return Err(message.into()),
                other => return Err(format!("unexpected reply: {other:?}").into()),
            }
        } else {
            None
        };
        turns.push(KeptTurn {
            app,
            prompt,
            first_line,
            lines,
            text,
        });
    }
    Ok(turns)
}

fn request(stream: &mut UnixStream, id: u64, request: WireRequest) -> Result<WireReply, String> {
    let id = RequestId(id);
    write_frame_blocking(stream, &ClientMsg::Request { id, request }).map_err(|e| e.to_string())?;
    loop {
        match read_frame_blocking::<_, ServerMsg>(stream).map_err(|e| e.to_string())? {
            Some(ServerMsg::Reply { id: rid, reply }) if rid == id => return Ok(reply),
            Some(ServerMsg::Error { message }) => return Err(message),
            Some(_) => {}
            None => return Err("server closed connection".to_string()),
        }
    }
}

fn turns_json(pane: PaneId, turns: &[KeptTurn]) -> String {
    let items: Vec<serde_json::Value> = turns
        .iter()
        .enumerate()
        .map(|(i, t)| {
            serde_json::json!({
                "n": i + 1,
                "app": t.app,
                "prompt": t.prompt,
                "first_line": t.first_line,
                "lines": t.lines,
                "text": t.text,
            })
        })
        .collect();
    serde_json::json!({
        "pane": pane.0,
        "turns": items,
    })
    .to_string()
}

/// `s` for a cell of a tab-separated table on a terminal: on one line, and nothing in it that the
/// terminal acts on.
fn one_line(s: &str) -> String {
    s.replace(char::is_control, " ")
}

/// What a Claude Code hook payload asks for.
#[derive(Debug, PartialEq, Eq)]
enum TurnHook {
    Begin { prompt: Option<String> },
    End { text: String },
    Ignore,
}

/// Map a Claude Code `UserPromptSubmit` / `Stop` hook payload to a turn step. The reply is
/// `last_assistant_message` when the hook provides it, otherwise the text blocks of the
/// assistant entries after the last real prompt in the transcript (`read_transcript(path)`).
fn claude_turn_hook(
    input: &str,
    read_transcript: impl Fn(&str) -> Option<String>,
) -> Result<TurnHook, String> {
    let v: serde_json::Value = serde_json::from_str(input).map_err(|e| e.to_string())?;
    let str_field = |k: &str| v.get(k).and_then(serde_json::Value::as_str);
    match str_field("hook_event_name") {
        Some("UserPromptSubmit") => Ok(TurnHook::Begin {
            prompt: str_field("prompt")
                .filter(|p| !p.trim().is_empty())
                .map(str::to_string),
        }),
        Some("Stop") => {
            let direct = str_field("last_assistant_message")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            let text = direct.or_else(|| {
                let path = str_field("transcript_path").filter(|p| !p.is_empty())?;
                let jsonl = read_transcript(path)?;
                let turn = claude_turns(&jsonl).pop()?;
                Some(turn.texts.join("\n\n")).filter(|t| !t.is_empty())
            });
            Ok(text.map_or(TurnHook::Ignore, |text| TurnHook::End { text }))
        }
        _ => Ok(TurnHook::Ignore),
    }
}

fn read_capped(r: impl Read) -> std::io::Result<String> {
    let mut buf = Vec::new();
    r.take(MAX_INPUT_BYTES).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// `iskra set-turn`. With `--from-claude-hook` it is a hook: it reads the hook JSON from stdin,
/// prints nothing, and always exits 0 so it can never disturb the agent.
pub fn run_set_turn(socket: &Path, args: &[String]) -> Result<(), CliError> {
    let mut pane: Option<PaneId> = None;
    let mut app: Option<String> = None;
    let mut prompt: Option<String> = None;
    let mut text: Option<String> = None;
    let mut stdin = false;
    let mut step: Option<&str> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" | "-p" => {
                let raw = take_value(args, &mut i)?;
                pane = Some(pane_option(socket, &raw)?);
            }
            "--app" | "-a" => app = Some(take_value(args, &mut i)?),
            "--prompt" => prompt = Some(take_value(args, &mut i)?),
            "--text" => text = Some(take_value(args, &mut i)?),
            "--stdin" => stdin = true,
            flag @ ("--begin" | "--end" | "--abort" | "--from-claude-hook") => {
                if step.is_some() {
                    return Err(set_turn_usage().to_string().into());
                }
                step = Some(match flag {
                    "--begin" => "begin",
                    "--end" => "end",
                    "--abort" => "abort",
                    _ => "hook",
                });
            }
            other => {
                return Err(format!("unknown argument `{other}`\n{}", set_turn_usage()).into());
            }
        }
        i += 1;
    }

    if step == Some("hook") {
        // Hook mode: silent, never fails the agent's hook.
        let Some(pane) = pane.or_else(env_pane) else {
            return Ok(());
        };
        let Ok(input) = read_capped(std::io::stdin()) else {
            return Ok(());
        };
        let app = Some(app.unwrap_or_else(|| "claude-code".to_string()));
        let op = match claude_turn_hook(&input, |path| {
            crate::handoff::read_regular_file_capped(
                Path::new(path),
                crate::handoff::MAX_TRANSCRIPT_BYTES,
            )
        }) {
            Ok(TurnHook::Begin { prompt }) => WireTurnOp::Begin { app, prompt },
            Ok(TurnHook::End { text }) => WireTurnOp::End { app, text },
            Ok(TurnHook::Ignore) | Err(_) => return Ok(()),
        };
        let _ = rpc(socket, ClientMsg::SetTurn { pane, op });
        return Ok(());
    }

    let pane = pane.or_else(env_pane).ok_or_else(|| {
        "no pane specified (pass --pane ID or run inside an iskra pane with $ISKRA_PANE)"
            .to_string()
    })?;
    let op = match step {
        Some("begin") => WireTurnOp::Begin { app, prompt },
        Some("end") => {
            let text = match (text, stdin) {
                (Some(t), false) => t,
                (None, true) => {
                    read_capped(std::io::stdin()).map_err(|e| format!("cannot read stdin: {e}"))?
                }
                _ => return Err(set_turn_usage().to_string().into()),
            };
            WireTurnOp::End { app, text }
        }
        Some("abort") => WireTurnOp::Abort,
        _ => return Err(set_turn_usage().to_string().into()),
    };
    match rpc(socket, ClientMsg::SetTurn { pane, op })? {
        ServerMsg::Ok => Ok(()),
        ServerMsg::Error { message } => Err(message.into()),
        other => Err(format!("unexpected reply: {other:?}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shell pane in a new session on `server`, with `turns` reported as `iskra set-turn`
    /// reports them: (app, prompt, reply), oldest first.
    fn pane_with_turns(
        server: &iskra_server::testing::TestServer,
        turns: &[(&str, &str, &str)],
    ) -> PaneId {
        // Waits for the socket.
        drop(server.connect());
        let reply = rpc(
            server.socket(),
            ClientMsg::NewSession {
                name: "s".into(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        );
        let Ok(ServerMsg::PaneCreated { pane, .. }) = reply else {
            panic!("expected PaneCreated, got {reply:?}");
        };
        for (app, prompt, text) in turns {
            for op in [
                WireTurnOp::Begin {
                    app: Some(app.to_string()),
                    prompt: Some(prompt.to_string()),
                },
                WireTurnOp::End {
                    app: Some(app.to_string()),
                    text: text.to_string(),
                },
            ] {
                let reply = rpc(server.socket(), ClientMsg::SetTurn { pane, op });
                assert_eq!(reply, Ok(ServerMsg::Ok));
            }
        }
        pane
    }

    #[test]
    fn turns_lists_kept_replies_newest_first_with_their_text_in_json() {
        let server = iskra_server::testing::TestServer::start();
        let pane = pane_with_turns(
            &server,
            &[
                (
                    "claude-code",
                    "plan the migration",
                    "# Plan\n\nDrop the old table.",
                ),
                (
                    "claude-code",
                    "and the backfill?",
                    "Backfill first.\nThen verify.",
                ),
            ],
        );
        let target = format!("%{}", pane.0);

        let rows = turns_output(server.socket(), &target, false)
            .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(
            rows,
            "1\tclaude-code\t2\tand the backfill?\tBackfill first.\n\
             2\tclaude-code\t3\tplan the migration\t# Plan\n"
        );

        let out = turns_output(server.socket(), &target, true)
            .unwrap_or_else(|e| panic!("{}", e.message));
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let turns = v.get("turns").and_then(|t| t.as_array()).unwrap();
        let texts: Vec<_> = turns
            .iter()
            .map(|t| t.get("text").and_then(|v| v.as_str()).unwrap())
            .collect();
        assert_eq!(
            texts,
            [
                "Backfill first.\nThen verify.",
                "# Plan\n\nDrop the old table."
            ]
        );
        assert_eq!(
            turns[1].get("prompt").and_then(|v| v.as_str()),
            Some("plan the migration")
        );
    }

    #[test]
    fn turns_prints_nothing_a_terminal_would_act_on() {
        let server = iskra_server::testing::TestServer::start();
        let reply = "\u{1b}]0;title\u{7}a\u{1b}[31mb\u{9b}2Jc\nmore";
        let pane = pane_with_turns(&server, &[("claude-code", "p", reply)]);
        let rows = turns_output(server.socket(), &format!("%{}", pane.0), false)
            .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(rows, "1\tclaude-code\t2\tp\t ]0;title a [31mb 2Jc\n");
    }

    #[test]
    fn turns_of_a_pane_without_an_agent_is_empty() {
        let server = iskra_server::testing::TestServer::start();
        let pane = pane_with_turns(&server, &[]);
        let target = format!("%{}", pane.0);
        assert_eq!(
            turns_output(server.socket(), &target, false).map_err(|e| e.message),
            Ok(String::new())
        );
        assert_eq!(
            turns_output(server.socket(), &target, true).map_err(|e| e.message),
            Ok(format!("{{\"pane\":{},\"turns\":[]}}\n", pane.0))
        );
    }

    const TRANSCRIPT: &str = concat!(
        r#"{"type":"user","message":{"role":"user","content":"first"}}"#,
        "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"old reply"}]}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":"fix the test"}}"#,
        "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Looking."},{"type":"tool_use","name":"Bash","input":{}}]}}"#,
        "\n",
        r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Fixed the off-by-one."}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"te"#,
    );

    fn no_file(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn prompt_submit_begins_a_turn() {
        let hook =
            r#"{"hook_event_name":"UserPromptSubmit","prompt":"fix the test","session_id":"s"}"#;
        assert_eq!(
            claude_turn_hook(hook, no_file),
            Ok(TurnHook::Begin {
                prompt: Some("fix the test".into())
            })
        );
    }

    #[test]
    fn stop_prefers_last_assistant_message() {
        let hook = r#"{"hook_event_name":"Stop","last_assistant_message":"  Done.\n","transcript_path":"/t.jsonl"}"#;
        assert_eq!(
            claude_turn_hook(hook, |_| Some(TRANSCRIPT.into())),
            Ok(TurnHook::End {
                text: "Done.".into()
            })
        );
    }

    #[test]
    fn stop_falls_back_to_the_transcripts_last_turn() {
        let hook =
            r#"{"hook_event_name":"Stop","transcript_path":"/t.jsonl","stop_hook_active":false}"#;
        assert_eq!(
            claude_turn_hook(hook, |p| (p == "/t.jsonl").then(|| TRANSCRIPT.into())),
            Ok(TurnHook::End {
                text: "Looking.\n\nFixed the off-by-one.".into()
            })
        );
        // Unreadable transcript, or one without a reply: nothing to report.
        assert_eq!(claude_turn_hook(hook, no_file), Ok(TurnHook::Ignore));
        assert_eq!(
            claude_turn_hook(hook, |_| Some(String::new())),
            Ok(TurnHook::Ignore)
        );
    }

    #[test]
    fn other_hooks_are_ignored() {
        assert_eq!(
            claude_turn_hook(r#"{"hook_event_name":"PostToolUse"}"#, no_file),
            Ok(TurnHook::Ignore)
        );
        assert!(claude_turn_hook("not json", no_file).is_err());
    }

    #[test]
    fn oversized_transcript_reads_tail_not_head() {
        let dir = std::env::temp_dir().join(format!("iskra-turn-tail-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("transcript.jsonl");
        let filler = format!(
            "{{\"type\":\"user\",\"message\":{{\"content\":\"old {}\"}}}}\n{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"stale\"}}]}}}}\n",
            "x".repeat(200)
        );
        let latest = "{\"type\":\"user\",\"message\":{\"content\":\"latest\"}}\n{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"fresh reply\"}]}}\n";
        let content = format!("{}{}{}", filler, filler, latest);
        std::fs::write(&path, &content).unwrap();

        // Cap smaller than the whole file, larger than the last turn.
        let tail = crate::handoff::read_regular_file_capped(&path, (latest.len() + 32) as u64)
            .expect("tail read");
        let turns = claude_turns(&tail);
        assert_eq!(
            turns.last().map(|t| t.texts.join("\n\n")).as_deref(),
            Some("fresh reply")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
