//! Zero-overhead streaming scanner for `OSC 133;D` (command finished) sequences.
//!
//! Wire formats per the FinalTerm / Ghostty / Kitty / WezTerm shell integration spec:
//! ```text
//! ESC ] 133 ; D ST
//! ESC ] 133 ; D ; <exit_code> ST
//! ESC ] 133 ; D ; <exit_code> ; <key>=<value>... ST
//! ```
//! (with `ST` = `ESC \` or 8-bit `0x9C`, or `BEL` = `0x07`; initiator `ESC ]` or 8-bit `0x9D`).

use crate::TerminalEvent;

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

/// Zero-overhead streaming scanner for `OSC 133;D` command-finished reports.
///
/// When idle and a chunk contains neither `ESC` (`0x1b`) nor 8-bit OSC (`0x9d`), scanning exits
/// in a single slice scan with zero allocations.
#[derive(Debug, Default)]
pub(crate) struct Osc133Scanner {
    phase: Osc133Phase,
    payload: Vec<u8>,
    overflowed: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Osc133Phase {
    #[default]
    Ground,
    SawEsc,
    /// Matched `ESC ]` or `0x9d`, matching prefix bytes `"133;D"` at index `0..5`.
    Prefix(u8),
    /// Immediately after `"133;D"`: expects terminator (`BEL`/`ST`/`0x9c`) or `;`.
    AfterD,
    /// Collecting `;...` arguments until `BEL` (`0x07`), `ST` (`ESC \`), or 8-bit `ST` (`0x9c`).
    Payload,
    /// Saw `ESC` inside `AfterD` or `Payload`; waiting for `\` to finalize ST.
    PayloadEsc,
}

impl Osc133Scanner {
    const PREFIX: &'static [u8] = b"133;D";

    fn reset(&mut self) {
        self.phase = Osc133Phase::Ground;
        self.payload.clear();
        self.overflowed = false;
    }

    pub(crate) fn feed(&mut self, bytes: &[u8], out: &mut Vec<TerminalEvent>) {
        if self.phase == Osc133Phase::Ground && !bytes.iter().any(|&b| b == 0x1b || b == 0x9d) {
            return;
        }
        for &b in bytes {
            match self.phase {
                Osc133Phase::Ground => {
                    if b == 0x1b {
                        self.phase = Osc133Phase::SawEsc;
                    } else if b == 0x9d {
                        self.phase = Osc133Phase::Prefix(0);
                    }
                }
                Osc133Phase::SawEsc => {
                    if b == b']' {
                        self.phase = Osc133Phase::Prefix(0);
                    } else if b == 0x1b {
                        self.phase = Osc133Phase::SawEsc;
                    } else {
                        self.phase = Osc133Phase::Ground;
                    }
                }
                Osc133Phase::Prefix(idx) => {
                    if b == Self::PREFIX[idx as usize] {
                        let next = idx + 1;
                        if next as usize == Self::PREFIX.len() {
                            self.payload.clear();
                            self.overflowed = false;
                            self.phase = Osc133Phase::AfterD;
                        } else {
                            self.phase = Osc133Phase::Prefix(next);
                        }
                    } else if b == 0x1b {
                        self.phase = Osc133Phase::SawEsc;
                    } else if b == 0x9d {
                        self.phase = Osc133Phase::Prefix(0);
                    } else {
                        self.reset();
                    }
                }
                Osc133Phase::AfterD => {
                    if b == 0x07 || b == 0x9c {
                        self.finish(out);
                        self.reset();
                    } else if b == 0x1b {
                        self.phase = Osc133Phase::PayloadEsc;
                    } else if b == b';' {
                        self.payload.push(b);
                        self.phase = Osc133Phase::Payload;
                    } else {
                        // Not a valid `133;D` command (e.g. `133;DX`).
                        self.reset();
                    }
                }
                Osc133Phase::Payload => {
                    if b == 0x07 || b == 0x9c {
                        self.finish(out);
                        self.reset();
                    } else if b == 0x1b {
                        self.phase = Osc133Phase::PayloadEsc;
                    } else if b == 0x18 || b == 0x1a {
                        // ECMA-48 CAN / SUB aborts an in-progress OSC sequence.
                        self.reset();
                    } else if self.payload.len() >= MAX_OSC133_PAYLOAD_BYTES {
                        self.overflowed = true;
                        self.payload.clear();
                    } else if !self.overflowed {
                        self.payload.push(b);
                    }
                }
                Osc133Phase::PayloadEsc => {
                    if b == b'\\' {
                        self.finish(out);
                        self.reset();
                    } else if b == b']' {
                        self.payload.clear();
                        self.overflowed = false;
                        self.phase = Osc133Phase::Prefix(0);
                    } else if b == 0x1b {
                        self.payload.clear();
                        self.overflowed = false;
                        self.phase = Osc133Phase::SawEsc;
                    } else {
                        self.reset();
                    }
                }
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<TerminalEvent>) {
        if self.overflowed {
            return;
        }
        let exit_code = std::str::from_utf8(&self.payload)
            .ok()
            .and_then(parse_command_finished_payload);
        out.push(TerminalEvent::CommandFinished { exit_code });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_osc133_d_variants_across_chunks_and_terminators() {
        let mut scanner = Osc133Scanner::default();
        let mut events = Vec::new();

        // Bare `133;D` with BEL.
        scanner.feed(b"\x1b]133;D\x07", &mut events);
        // Split across chunks with exit code 0 and ST.
        scanner.feed(b"\x1b]13", &mut events);
        scanner.feed(b"3;D;0\x1b\\", &mut events);
        // Non-zero exit code with extra key=value metadata.
        scanner.feed(b"\x1b]133;D;127;aid=99\x07", &mut events);
        // 8-bit OSC/ST framing with err= parameter.
        scanner.feed(b"\x9d133;D;;err=2\x9c", &mut events);
        // Non-D OSC 133 marks and malformed `133;DX` must be ignored.
        scanner.feed(
            b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;DX;0\x07",
            &mut events,
        );
        // Aborted via CAN (0x18) followed by a valid sequence.
        scanner.feed(b"\x1b]133;D;9\x18\x1b]133;D;42\x07", &mut events);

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
