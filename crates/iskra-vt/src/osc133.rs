//! Zero-overhead streaming scanner for `OSC 133;D` (command finished) sequences.
//!
//! Wire formats per the FinalTerm / Ghostty / Kitty / WezTerm shell integration spec:
//! ```text
//! ESC ] 133 ; D ST
//! ESC ] 133 ; D ; <exit_code> ST
//! ESC ] 133 ; D ; <exit_code> ; <key>=<value>... ST
//! ```
//! (with `ST` = `ESC \` or 8-bit `0x9C`, or `BEL` = `0x07`; initiator `ESC ]` or 8-bit `0x9D`).

/// Upper bound on an `OSC 133;D...` payload we buffer (extra key/value params rarely exceed ~64 B).
pub const MAX_OSC133_PAYLOAD_BYTES: usize = 256;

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
    fn parses_osc133_d_variants_across_chunks_and_terminators() {
        let mut scanner = Osc7501Scanner::default();
        let mut events = Vec::new();
        let mut pty_writes = Vec::new();
        let mut turn_marks = Vec::new();

        // Bare `133;D` with BEL.
        scanner.feed(
            b"\x1b]133;D\x07",
            &mut events,
            &mut pty_writes,
            &mut turn_marks,
        );
        // Split across chunks with exit code 0 and ST.
        scanner.feed(b"\x1b]13", &mut events, &mut pty_writes, &mut turn_marks);
        scanner.feed(
            b"3;D;0\x1b\\",
            &mut events,
            &mut pty_writes,
            &mut turn_marks,
        );
        // Non-zero exit code with extra key=value metadata.
        scanner.feed(
            b"\x1b]133;D;127;aid=99\x07",
            &mut events,
            &mut pty_writes,
            &mut turn_marks,
        );
        // 8-bit OSC/ST framing with err= parameter.
        scanner.feed(
            b"\x9d133;D;;err=2\x9c",
            &mut events,
            &mut pty_writes,
            &mut turn_marks,
        );
        // Non-D OSC 133 marks and malformed `133;DX` must be ignored.
        scanner.feed(
            b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;DX;0\x07",
            &mut events,
            &mut pty_writes,
            &mut turn_marks,
        );
        // Aborted via CAN (0x18) followed by a valid sequence.
        scanner.feed(
            b"\x1b]133;D;9\x18\x1b]133;D;42\x07",
            &mut events,
            &mut pty_writes,
            &mut turn_marks,
        );
        // DEC 2026 end split across chunks.
        assert!(!scanner.feed(b"\x1b[?20", &mut events, &mut pty_writes, &mut turn_marks));
        assert!(scanner.feed(b"26l", &mut events, &mut pty_writes, &mut turn_marks));

        assert_eq!(
            events,
            vec![
                TerminalEvent::CommandFinished { exit_code: None },
                TerminalEvent::CommandFinished { exit_code: Some(0) },
                TerminalEvent::CommandFinished {
                    exit_code: Some(127),
                },
                TerminalEvent::CommandFinished { exit_code: Some(2) },
                TerminalEvent::CommandFinished {
                    exit_code: Some(42),
                },
            ]
        );
    }
}
