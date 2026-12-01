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

use crate::osc7501::{MAX_KEY_BYTES, b64_val, is_valid_app};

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
    let mut t: Option<&[u8]> = None;
    let mut id: Option<&[u8]> = None;
    let mut app: Option<&[u8]> = None;
    let mut fmt: Option<&[u8]> = None;
    let mut prompt: Option<&[u8]> = None;
    let mut seq: Option<&[u8]> = None;
    let mut d: Option<&[u8]> = None;
    let mut n: Option<&[u8]> = None;

    for pair in payload.split(|&b| b == b':') {
        let Some(eq) = pair.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (key, val) = (&pair[..eq], &pair[eq + 1..]);
        if key.is_empty() {
            continue;
        }
        if key.len() > MAX_KEY_BYTES
            || val
                .iter()
                .any(|&b| b == b';' || b.is_ascii_control() || b >= 0x80)
        {
            return None;
        }
        let slot = match key {
            b"t" => &mut t,
            b"id" => &mut id,
            b"app" => &mut app,
            b"fmt" => &mut fmt,
            b"prompt" => &mut prompt,
            b"seq" => &mut seq,
            b"d" => &mut d,
            b"n" => &mut n,
            _ => continue,
        };
        *slot = Some(val);
    }

    let id = std::str::from_utf8(id?).ok()?;
    if !is_valid_turn_id(id) {
        return None;
    }
    let id = id.to_string();
    let decimal = |v: &[u8]| -> Option<u64> {
        if v.is_empty() || v.len() > 20 || !v.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(v).ok()?.parse().ok()
    };

    match t? {
        b"begin" => {
            let app = match app {
                Some(a) => {
                    let a = std::str::from_utf8(a).ok()?;
                    if !is_valid_app(a) {
                        return None;
                    }
                    Some(a.to_string())
                }
                None => None,
            };
            let fmt = match fmt {
                None | Some(b"markdown") => TurnFormat::Markdown,
                Some(b"text") => TurnFormat::Text,
                // Unknown formats are shown as plain text rather than dropping the turn.
                Some(_) => TurnFormat::Text,
            };
            let prompt = match prompt {
                Some(p) => {
                    let raw = decode_b64(p)?;
                    if raw.len() > MAX_PROMPT_DECODED_BYTES {
                        return None;
                    }
                    let text = String::from_utf8(raw).ok()?;
                    sanitize_preview(&text, MAX_PROMPT_DECODED_BYTES)
                }
                None => None,
            };
            Some(TurnMessage::Begin {
                id,
                app,
                fmt,
                prompt,
                mark: None,
            })
        }
        b"data" => Some(TurnMessage::Data {
            id,
            seq: decimal(seq?)?,
            data: decode_b64(d?)?,
        }),
        b"end" => Some(TurnMessage::End {
            id,
            n: match n {
                Some(v) => Some(decimal(v)?),
                None => None,
            },
            mark: None,
        }),
        b"abort" => Some(TurnMessage::Abort { id }),
        _ => None,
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
        let big = encode_b64(&[b'a'; 257]);
        assert_eq!(
            parse_payload(format!("t=begin:id=1:prompt={big}").as_bytes()),
            None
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
