//! `iskra set-turn`: report an agent turn over IPC, the side channel of the Agent Turn Protocol
//! (`OSC 7502`) for agents that don't emit it themselves. The server records the same per-pane
//! turn either way: a start mark (a jump stop like a shell prompt) and the reply text, which copy
//! mode, `capture --last-turn` and `send --from-last-turn` read.
//!
//! It never writes to the tty: a hook's bytes could land inside the agent TUI's own escape
//! sequences.

use std::io::Read;
use std::path::Path;

use iskra_proto::{ClientMsg, PaneId, ServerMsg, WireTurnOp};

use crate::agent::{CliError, take_value};
use crate::handoff::claude_turns;
use crate::json_parse;
use crate::{env_pane, rpc};

/// Largest reply read from stdin or a transcript; the server keeps at most 1 MiB anyway.
const MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;

pub fn set_turn_usage() -> &'static str {
    "usage: iskra set-turn [--pane ID] (--begin [--app A] [--prompt TEXT] | --end [--app A] (--text T | --stdin) | --abort | --from-claude-hook [--app A])"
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
    let v = json_parse::parse(input)?;
    match v.str_field("hook_event_name") {
        Some("UserPromptSubmit") => Ok(TurnHook::Begin {
            prompt: v
                .str_field("prompt")
                .filter(|p| !p.trim().is_empty())
                .map(str::to_string),
        }),
        Some("Stop") => {
            let direct = v
                .str_field("last_assistant_message")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            let text = direct.or_else(|| {
                let path = v.str_field("transcript_path").filter(|p| !p.is_empty())?;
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
                pane = Some(PaneId(
                    raw.strip_prefix('%')
                        .unwrap_or(&raw)
                        .parse()
                        .map_err(|_| format!("invalid pane `{raw}`"))?,
                ));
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
