//! `OSC 133;A` (prompt starts), `OSC 133;C` (command started) and `OSC 133;D` (command finished).
//!
//! Wire formats per the FinalTerm / Ghostty / Kitty / WezTerm shell integration spec:
//! ```text
//! ESC ] 133 ; A ST
//! ESC ] 133 ; A ; <key>=<value>... ST
//! ESC ] 133 ; C ST
//! ESC ] 133 ; C ; <key>=<value>... ST
//! ESC ] 133 ; D ST
//! ESC ] 133 ; D ; <exit_code> ST
//! ESC ] 133 ; D ; <exit_code> ; <key>=<value>... ST
//! ```
//! (with `ST` = `ESC \` or 8-bit `0x9C`, or `BEL` = `0x07`; initiator `ESC ]` or 8-bit `0x9D`).

/// Upper bound on an `OSC 133;D...` payload we buffer (extra key/value params rarely exceed ~64 B).
pub const MAX_OSC133_PAYLOAD_BYTES: usize = 256;

/// Whether an `OSC 133;A` with this payload starts a new prompt. `k=` names other kinds: a
/// continuation line (`c`, `s`) or a right prompt (`r`) belongs to the prompt before it.
pub(crate) fn starts_prompt(payload: &[u8]) -> bool {
    payload
        .split(|&b| b == b';')
        .filter_map(|param| param.strip_prefix(b"k="))
        .all(|kind| kind == b"i")
}

/// The longest id of a run that is taken.
const MAX_RUN_ID: usize = 64;

/// The id in the payload of an `OSC 133;C` (`iskra=<id>`), by which the history finds the output of
/// a run (ADR-0038). Anything can print one, so it is only ever compared.
pub(crate) fn run_of(payload: &[u8]) -> Option<String> {
    // The end of a longer payload is not here.
    if payload.len() >= MAX_OSC133_PAYLOAD_BYTES {
        return None;
    }
    let id = payload
        .split(|&b| b == b';')
        .find_map(|param| param.strip_prefix(b"iskra="))?;
    let valid = (1..=MAX_RUN_ID).contains(&id.len())
        && id.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'.');
    valid.then(|| String::from_utf8_lossy(id).into_owned())
}

/// Parse the optional payload following `OSC 133;D` (`""`, `";0"`, `";127;aid=42"`, `";err=1"`).
pub fn parse_command_finished_payload(payload: &str) -> Option<i32> {
    let rest = payload.strip_prefix(';').unwrap_or(payload);
    if rest.is_empty() {
        return None;
    }
    let mut parts = rest.split(';');
    if let Some(first) = parts.next()
        && !first.is_empty()
    {
        if let Ok(code) = first.parse::<i32>() {
            return Some(code);
        }
        if let Some(val) = first.strip_prefix("err=")
            && let Ok(code) = val.parse::<i32>()
        {
            return Some(code);
        }
    }
    for part in parts {
        if let Some(val) = part.strip_prefix("err=")
            && let Ok(code) = val.parse::<i32>()
        {
            return Some(code);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use crate::TerminalEvent;
    use crate::osc7501::Osc7501Scanner;

    #[test]
    fn parses_osc133_c_and_d_variants_across_chunks_and_terminators() {
        let mut scanner = Osc7501Scanner::default();
        let mut events = Vec::new();
        let mut pty_writes = Vec::new();
        let mut turn_marks = Vec::new();
        let mut in_band = false;
        let mut feed = |chunk: &[u8]| {
            scanner.feed(
                chunk,
                &mut events,
                &mut pty_writes,
                &mut turn_marks,
                &mut in_band,
                Vec::new,
            )
        };

        // Bare `133;D` with BEL.
        feed(b"\x1b]133;D\x07");
        // Split across chunks with exit code 0 and ST.
        feed(b"\x1b]13");
        feed(b"3;D;0\x1b\\");
        // Non-zero exit code with extra key=value metadata.
        feed(b"\x1b]133;D;127;aid=99\x07");
        // 8-bit OSC/ST framing with err= parameter.
        feed(b"\x9d133;D;;err=2\x9c");
        // Input marks and malformed `133;DX` / `133;CX` must be ignored, as well as prompts that
        // continue another one.
        feed(b"\x1b]133;B\x07\x1b]133;CX\x07\x1b]133;DX;0\x07\x1b]133;A;k=s\x07");
        // A prompt start, bare and with metadata.
        feed(b"\x1b]133;A\x07\x1b]133;A;aid=7;k=i\x07");
        // A command start: bare, and split across chunks with metadata longer than is kept.
        feed(b"\x1b]133;C\x07");
        feed(b"\x1b]133");
        feed(b";C;cmdline_url=");
        feed(&[b'x'; 600]);
        feed(b"\x1b\\");
        // One of iskra's own shell integration, and one that is not an id.
        feed(b"\x1b]133;C;aid=7;iskra=12.34\x07\x1b]133;C;iskra=a b\x07");
        // Aborted via CAN (0x18) followed by a valid sequence.
        feed(b"\x1b]133;D;9\x18\x1b]133;D;42\x07");
        // DEC 2026 end split across chunks.
        assert!(!feed(b"\x1b[?20"));
        assert!(feed(b"26l"));

        let started = |run: Option<&str>| TerminalEvent::CommandStarted {
            mark: None,
            run: run.map(str::to_string),
        };
        assert_eq!(
            events,
            vec![
                TerminalEvent::CommandFinished { exit_code: None },
                TerminalEvent::CommandFinished { exit_code: Some(0) },
                TerminalEvent::CommandFinished {
                    exit_code: Some(127),
                },
                TerminalEvent::CommandFinished { exit_code: Some(2) },
                TerminalEvent::PromptStarted { mark: None },
                TerminalEvent::PromptStarted { mark: None },
                started(None),
                started(None),
                started(Some("12.34")),
                started(None),
                TerminalEvent::CommandFinished {
                    exit_code: Some(42),
                },
            ]
        );
    }
}
