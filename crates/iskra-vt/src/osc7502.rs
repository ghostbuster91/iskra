//! Payload parser for the **Agent Turn Protocol (`OSC 7502`)**.
//!
//! Wire format (same framing and key/value rules as `OSC 7501`; see
//! `docs/protocols/agent-turn-protocol.md`):
//! ```text
//! ESC ] 7502 ; t=begin:id=<id>[:app=<app>][:fmt=markdown|text][:prompt=<b64>] ST
//! ESC ] 7502 ; t=data:id=<id>:seq=<n>:d=<b64> ST
//! ESC ] 7502 ; t=end:id=<id>[:n=<bytes>] ST
//! ESC ] 7502 ; t=abort:id=<id> ST
//! ESC ] 7502 ; ? ST   -->   terminal replies with   ESC ] 7502 ; ?:v=1 ST
//! ```
//!
//! This module only validates single sequences. The byte scanner is shared with `OSC 7501`
//! (`osc7501::Osc7501Scanner`) so PTY output is walked once, and the reassembly buffer for a turn
//! belongs to the consumer (the server's pane), which exists only while a turn is open.

use crate::osc7501::{MAX_KEY_BYTES, b64_val, is_key_byte, is_valid_app};

/// `OSC 7502 ; ? ST` capability probe response written back to the PTY.
pub const PROBE_RESPONSE: &[u8] = b"\x1b]7502;?:v=1\x1b\\";

/// Maximum turn `id` length (`[A-Za-z0-9_.+-]{1,64}`).
pub const MAX_ID_BYTES: usize = 64;
/// Maximum decoded `prompt` preview length.
pub const MAX_PROMPT_DECODED_BYTES: usize = 256;
/// Maximum decoded reply size per turn; the consumer keeps this much and marks the rest truncated.
pub const MAX_TURN_BYTES: usize = 1024 * 1024;

/// Reply format announced at `begin` (`fmt=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TurnFormat {
    #[default]
    Markdown,
    Text,
}

/// Opaque handle of a tracked row created by [`crate::Terminal::mark_cursor_row`]. It follows its
/// row through scrolling, scrollback pruning and reflow until released.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MarkId(pub(crate) u64);

impl MarkId {
    /// The numeric id (stable for the terminal's lifetime, never reused).
    pub fn raw(self) -> u64 {
        self.0
    }

    /// Build an id that refers to no tracked row, for consumers' unit tests.
    #[doc(hidden)]
    pub fn for_tests(n: u64) -> Self {
        Self(n)
    }
}

/// One validated `OSC 7502` message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnMessage {
    Begin {
        id: String,
        app: Option<String>,
        fmt: TurnFormat,
        /// Decoded single-line preview of the user prompt (display only).
        prompt: Option<String>,
        /// Row the cursor was on right after the `begin` sequence (filled in by `Terminal`).
        mark: Option<MarkId>,
    },
    Data {
        id: String,
        seq: u64,
        /// Decoded bytes of this chunk. UTF-8 is checked on the whole reply at `end`, because a
        /// chunk may split a multi-byte character.
        data: Vec<u8>,
    },
    End {
        id: String,
        /// Total decoded byte count announced by the agent, for verification.
        n: Option<u64>,
        /// Row the cursor was on right after the `end` sequence (filled in by `Terminal`).
        mark: Option<MarkId>,
    },
    Abort {
        id: String,
    },
}

impl TurnMessage {
    pub fn id(&self) -> &str {
        match self {
            Self::Begin { id, .. }
            | Self::Data { id, .. }
            | Self::End { id, .. }
            | Self::Abort { id } => id,
        }
    }
}

/// Validate a turn `id`.
pub fn is_valid_turn_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
}

/// Decode standard Base64 (padding optional) into raw bytes. `None` on any malformed input.
pub fn decode_b64(encoded: &[u8]) -> Option<Vec<u8>> {
    let data = match encoded.iter().position(|&b| b == b'=') {
        Some(first_pad) => {
            let pad = &encoded[first_pad..];
            if !encoded.len().is_multiple_of(4)
                || !(1..=2).contains(&pad.len())
                || !pad.iter().all(|&b| b == b'=')
            {
                return None;
            }
            &encoded[..first_pad]
        }
        None => encoded,
    };
    if data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3 + 2);
    let (chunks, tail) = data.as_chunks::<4>();
    for c in chunks {
        let n = (u32::from(b64_val(c[0])?) << 18)
            | (u32::from(b64_val(c[1])?) << 12)
            | (u32::from(b64_val(c[2])?) << 6)
            | u32::from(b64_val(c[3])?);
        out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
    }
    match tail {
        [] => {}
        [a, b] => {
            let n = (u32::from(b64_val(*a)?) << 18) | (u32::from(b64_val(*b)?) << 12);
            out.push((n >> 16) as u8);
        }
        [a, b, c] => {
            let n = (u32::from(b64_val(*a)?) << 18)
                | (u32::from(b64_val(*b)?) << 12)
                | (u32::from(b64_val(*c)?) << 6);
            out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8]);
        }
        _ => return None,
    }
    Some(out)
}

/// Turn a prompt preview into one display line: newlines and tabs become spaces, other control
/// characters are dropped. `None` if nothing printable is left.
pub fn sanitize_preview(text: &str, max_bytes: usize) -> Option<String> {
    let mut out = String::with_capacity(text.len().min(max_bytes));
    for c in text.chars() {
        let c = if matches!(c, '\n' | '\r' | '\t') {
            ' '
        } else if c.is_control() {
            continue;
        } else {
            c
        };
        if out.len() + c.len_utf8() > max_bytes {
            break;
        }
        out.push(c);
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Parse an `OSC 7502` payload (`t=<type>:<key>=<value>...`). `None` if the message is invalid
/// (discarded whole per spec).
pub fn parse_payload(payload: &[u8]) -> Option<TurnMessage> {
    if payload.is_empty() {
        return None;
    }

    #[derive(Clone, Copy)]
    enum MsgKind {
        Begin,
        Data,
        End,
        Abort,
    }

    let decimal = |v: &[u8]| -> Option<u64> {
        if v.is_empty() || v.len() > 20 || !v.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(v).ok()?.parse().ok()
    };

    let mut kind: Option<MsgKind> = None;
    let mut id: Option<&str> = None;
    let mut app: Option<&str> = None;
    let mut fmt: Option<TurnFormat> = None;
    let mut prompt: Option<Option<String>> = None;
    let mut seq: Option<u64> = None;
    let mut d: Option<Vec<u8>> = None;
    let mut n: Option<u64> = None;

    for pair in payload.split(|&b| b == b':') {
        let eq = pair.iter().position(|&b| b == b'=')?;
        let (key, val) = (&pair[..eq], &pair[eq + 1..]);
        if key.is_empty() || key.len() > MAX_KEY_BYTES || !key.iter().copied().all(is_key_byte) {
            return None;
        }
        // Values are printable non-space ASCII without ':' or ';' (0x21..=0x7E).
        if val.iter().any(|&b| b <= 0x20 || b >= 0x7f || b == b';') {
            return None;
        }
        match key {
            b"t" => {
                kind = Some(match val {
                    b"begin" => MsgKind::Begin,
                    b"data" => MsgKind::Data,
                    b"end" => MsgKind::End,
                    b"abort" => MsgKind::Abort,
                    _ => return None,
                });
            }
            b"id" => {
                let s = std::str::from_utf8(val).ok()?;
                if !is_valid_turn_id(s) {
                    return None;
                }
                id = Some(s);
            }
            b"app" => {
                let s = std::str::from_utf8(val).ok()?;
                if !is_valid_app(s) {
                    return None;
                }
                app = Some(s);
            }
            b"fmt" => {
                if val.is_empty() {
                    return None;
                }
                fmt = Some(match val {
                    b"markdown" => TurnFormat::Markdown,
                    // Unknown formats are treated as plain text rather than dropping the turn.
                    _ => TurnFormat::Text,
                });
            }
            b"prompt" => {
                let raw = decode_b64(val)?;
                let text = String::from_utf8(raw).ok()?;
                prompt = Some(sanitize_preview(&text, MAX_PROMPT_DECODED_BYTES));
            }
            b"seq" => {
                seq = Some(decimal(val)?);
            }
            b"d" => {
                d = Some(decode_b64(val)?);
            }
            b"n" => {
                n = Some(decimal(val)?);
            }
            _ => {}
        }
    }

    let id = id?.to_string();
    match kind? {
        MsgKind::Begin => Some(TurnMessage::Begin {
            id,
            app: app.map(str::to_string),
            fmt: fmt.unwrap_or(TurnFormat::Markdown),
            prompt: prompt.flatten(),
            mark: None,
        }),
        MsgKind::Data => Some(TurnMessage::Data {
            id,
            seq: seq?,
            data: d?,
        }),
        MsgKind::End => Some(TurnMessage::End { id, n, mark: None }),
        MsgKind::Abort => Some(TurnMessage::Abort { id }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc7501::encode_b64;

    #[test]
    fn parses_all_message_types() {
        let prompt = encode_b64(b"fix the\ntest");
        let begin = format!("t=begin:id=42:app=claude-code:prompt={prompt}");
        assert_eq!(
            parse_payload(begin.as_bytes()),
            Some(TurnMessage::Begin {
                id: "42".into(),
                app: Some("claude-code".into()),
                fmt: TurnFormat::Markdown,
                prompt: Some("fix the test".into()),
                mark: None,
            })
        );
        assert_eq!(
            parse_payload(b"t=begin:id=a.b:fmt=text"),
            Some(TurnMessage::Begin {
                id: "a.b".into(),
                app: None,
                fmt: TurnFormat::Text,
                prompt: None,
                mark: None,
            })
        );
        let d = encode_b64("héllo\n".as_bytes());
        assert_eq!(
            parse_payload(format!("t=data:id=42:seq=3:d={d}").as_bytes()),
            Some(TurnMessage::Data {
                id: "42".into(),
                seq: 3,
                data: "héllo\n".as_bytes().to_vec(),
            })
        );
        assert_eq!(
            parse_payload(b"t=end:id=42:n=25"),
            Some(TurnMessage::End {
                id: "42".into(),
                n: Some(25),
                mark: None,
            })
        );
        assert_eq!(
            parse_payload(b"t=abort:id=42:future=x"),
            Some(TurnMessage::Abort { id: "42".into() })
        );
    }

    #[test]
    fn rejects_malformed_messages() {
        assert_eq!(parse_payload(b"t=begin"), None); // no id
        assert_eq!(parse_payload(b"t=nope:id=1"), None);
        assert_eq!(parse_payload(b"id=1"), None); // no t
        assert_eq!(parse_payload(b"t=begin:id=has space"), None);
        assert_eq!(
            parse_payload(format!("t=begin:id={}", "x".repeat(65)).as_bytes()),
            None
        );
        assert_eq!(parse_payload(b"t=begin:id=1:app=bad app"), None);
        assert_eq!(parse_payload(b"t=data:id=1:d=aGk="), None); // no seq
        assert_eq!(parse_payload(b"t=data:id=1:seq=-1:d=aGk="), None);
        assert_eq!(parse_payload(b"t=data:id=1:seq=0:d=a"), None); // bad base64
        assert_eq!(parse_payload(b"t=data:id=1:seq=0:d=a!=="), None);
        assert_eq!(parse_payload(b"t=end:id=1:n=x"), None);
        // Empty pairs, missing '=', invalid keys, spaces in values, and invalid earlier duplicates.
        assert_eq!(parse_payload(b""), None);
        assert_eq!(parse_payload(b"t=end:id=1:"), None);
        assert_eq!(parse_payload(b"t=end:garbage:id=1"), None);
        assert_eq!(parse_payload(b"T=end:id=1"), None);
        assert_eq!(parse_payload(b"t=end:id=1:ext=has space"), None);
        assert_eq!(parse_payload(b"t=end:id=1:n=bad:n=5"), None);
        assert_eq!(parse_payload(b"t=begin:id=1:fmt="), None);
        // Malformed Base64 or invalid UTF-8 prompt still discards `begin`.
        assert_eq!(parse_payload(b"t=begin:id=1:prompt=a"), None);
        let bad_utf8 = encode_b64(&[0xff, 0xfe]);
        assert_eq!(
            parse_payload(format!("t=begin:id=1:prompt={bad_utf8}").as_bytes()),
            None
        );
    }

    #[test]
    fn truncates_long_prompt_on_char_boundary_and_supports_duplicates() {
        let mut long = "a".repeat(MAX_PROMPT_DECODED_BYTES - 1);
        long.push('é'); // 2-byte char straddling the 256-byte cap
        long.push_str(" tail");
        let encoded = encode_b64(long.as_bytes());
        let parsed =
            parse_payload(format!("t=begin:id=1:prompt={encoded}").as_bytes()).expect("valid");
        let TurnMessage::Begin {
            prompt: Some(prompt),
            ..
        } = parsed
        else {
            panic!("expected Begin with truncated prompt, got {parsed:?}");
        };
        assert_eq!(prompt.len(), MAX_PROMPT_DECODED_BYTES - 1);

        // Last duplicate wins when all occurrences are valid.
        assert_eq!(
            parse_payload(b"t=end:id=1:n=10:n=25:future_ext=ok"),
            Some(TurnMessage::End {
                id: "1".into(),
                n: Some(25),
                mark: None,
            })
        );
    }

    #[test]
    fn base64_roundtrips_binary_and_accepts_missing_padding() {
        for len in 0..10 {
            let raw: Vec<u8> = (0..len).map(|i| (i * 37 + 200) as u8).collect();
            let enc = encode_b64(&raw);
            assert_eq!(decode_b64(enc.as_bytes()).as_deref(), Some(&raw[..]));
            let unpadded = enc.trim_end_matches('=');
            assert_eq!(decode_b64(unpadded.as_bytes()).as_deref(), Some(&raw[..]));
        }
        assert_eq!(decode_b64(b"aG=="), Some(b"h".to_vec()));
        assert_eq!(decode_b64(b"a==="), None);
    }
}
