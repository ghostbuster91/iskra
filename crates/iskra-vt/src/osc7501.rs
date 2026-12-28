//! Streaming parser and validator for the **Program Status Protocol (`OSC 7501`)**.
//!
//! Wire format:
//! ```text
//! ESC ] 7501 ; <key>=<value>[:<key>=<value>...] ST
//! ```
//! (with `ST` = `ESC \` or 8-bit `0x9C`, or `BEL` = `0x07`; initiator `ESC ]` or 8-bit `0x9D`).
//!
//! Feature-detection probe:
//! ```text
//! ESC ] 7501 ; ? ST   -->   terminal replies with   ESC ] 7501 ; ? ST
//! ```
//!
//! Enforces the full Program Status Protocol bounds and validation rules:
//! - Total sequence length <= 4,096 bytes (discarded whole on overflow)
//! - Key length <= 16 bytes; duplicate keys use last-value-wins (all values validated)
//! - A `kind`, `progress` or `app` that is not valid counts as absent; anything else that is not,
//!   and an `app` that is too long, discards the report
//! - Unknown keys are ignored for forward compatibility
//! - `state` required: `idle | working | blocked | done | error | clear`
//! - `id`: optional hierarchical path, 1..=8 `/`-separated segments, 1..=32 bytes each,
//!   128 bytes max total, charset `[A-Za-z0-9_.+-]`
//! - `kind`: optional `permission | question | auth` (kept only when `state=blocked`)
//! - `progress`: optional integer `0..=100` (kept only when `state=working` or `state=blocked`)
//! - `app`: optional `[A-Za-z0-9_.+-]{1,32}`
//! - `title`: optional standard Base64 (padding optional), <= 256 encoded / <= 192 decoded UTF-8 bytes,
//!   no control characters
//! - `msg`: optional standard Base64 (padding optional), <= 2,732 encoded / <= 2,048 decoded UTF-8 bytes,
//!   no control characters

use crate::TerminalEvent;

pub const MAX_SEQUENCE_BYTES: usize = 4096;
pub const MAX_KEY_BYTES: usize = 16;
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_ID_SEGMENTS: usize = 8;
pub const MAX_ID_SEGMENT_BYTES: usize = 32;
pub const MAX_APP_BYTES: usize = 32;
pub const MAX_TITLE_B64_BYTES: usize = 256;
pub const MAX_TITLE_DECODED_BYTES: usize = 192;
pub const MAX_MSG_B64_BYTES: usize = 2732;
pub const MAX_MSG_DECODED_BYTES: usize = 2048;

/// Standard `OSC 7501 ; ? ST` capability probe response written back to the PTY.
pub const PROBE_RESPONSE: &[u8] = b"\x1b]7501;?\x1b\\";

/// Program status state defined by the `OSC 7501` Program Status Protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgramStatusState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
    Clear,
}

impl ProgramStatusState {
    pub fn parse_strict(s: &str) -> Option<Self> {
        match s {
            "idle" => Some(Self::Idle),
            "working" => Some(Self::Working),
            "blocked" => Some(Self::Blocked),
            "done" => Some(Self::Done),
            "error" => Some(Self::Error),
            "clear" => Some(Self::Clear),
            _ => None,
        }
    }
}

/// Reason a program is in the `blocked` state (`kind=` parameter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl BlockedKind {
    pub fn parse_strict(s: &str) -> Option<Self> {
        match s {
            "permission" => Some(Self::Permission),
            "question" => Some(Self::Question),
            "auth" => Some(Self::Auth),
            _ => None,
        }
    }
}

/// Validated `OSC 7501` Program Status Protocol report emitted by a terminal program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramStatusReport {
    /// `None` targets the root record; `Some("build/test")` targets a hierarchical child record.
    pub id: Option<String>,
    pub state: ProgramStatusState,
    /// Present only when `state == ProgramStatusState::Blocked`.
    pub kind: Option<BlockedKind>,
    /// Present only when `state` is `Working` or `Blocked` (`0..=100`).
    pub progress: Option<u8>,
    /// Stable application identifier (`[A-Za-z0-9_.+-]{1,32}`).
    pub app: Option<String>,
    /// Decoded single-line UTF-8 title (<= 192 bytes, no control chars).
    pub title: Option<String>,
    /// Decoded single-line UTF-8 message (<= 2,048 bytes, no control chars).
    pub message: Option<String>,
}

#[inline]
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-')
}

#[inline]
pub(crate) fn is_key_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
}

#[inline]
fn is_value_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
}

/// Validate a hierarchical `OSC 7501` record `id` (e.g. `"build/test"`).
pub fn is_valid_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_ID_BYTES {
        return false;
    }
    let mut segments = 0usize;
    for seg in id.split('/') {
        segments += 1;
        if segments > MAX_ID_SEGMENTS
            || seg.is_empty()
            || seg.len() > MAX_ID_SEGMENT_BYTES
            || !seg.bytes().all(is_ident_byte)
        {
            return false;
        }
    }
    true
}

/// Validate an `OSC 7501` `app` identifier (e.g. `"claude-code"`, `"cargo"`).
pub fn is_valid_app(app: &str) -> bool {
    !app.is_empty() && app.len() <= MAX_APP_BYTES && app.bytes().all(is_ident_byte)
}

#[inline]
pub(crate) fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decode standard RFC 4648 Base64 (padding optional) into a single-line control-free UTF-8 string.
pub fn decode_b64_text(encoded: &str, max_encoded: usize, max_decoded: usize) -> Option<String> {
    let bytes = encoded.as_bytes();
    if bytes.len() > max_encoded {
        return None;
    }
    if bytes.is_empty() {
        return Some(String::new());
    }

    // Validate optional standard '=' padding.
    let data = if let Some(first_pad) = bytes.iter().position(|&b| b == b'=') {
        if !bytes.len().is_multiple_of(4) {
            return None;
        }
        let pad_len = bytes.len() - first_pad;
        if !(1..=2).contains(&pad_len) || !bytes[first_pad..].iter().all(|&b| b == b'=') {
            return None;
        }
        &bytes[..first_pad]
    } else {
        bytes
    };

    let rem = data.len() % 4;
    if rem == 1 {
        return None;
    }

    let decoded_len = (data.len() / 4) * 3
        + match rem {
            0 => 0,
            2 => 1,
            3 => 2,
            // `rem == 1` was rejected above.
            _ => return None,
        };
    if decoded_len > max_decoded {
        return None;
    }

    let mut out = Vec::with_capacity(decoded_len);
    let (chunks, tail) = data.as_chunks::<4>();
    for chunk in chunks {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        let c = b64_val(chunk[2])?;
        let d = b64_val(chunk[3])?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }
    match tail {
        [] => {}
        [x, y] => {
            let a = b64_val(*x)?;
            let b = b64_val(*y)?;
            out.push((a << 2) | (b >> 4));
        }
        [x, y, z] => {
            let a = b64_val(*x)?;
            let b = b64_val(*y)?;
            let c = b64_val(*z)?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        }
        _ => return None,
    }

    let text = String::from_utf8(out).ok()?;
    if text.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(text)
}

/// Encode UTF-8 text using standard RFC 4648 Base64 (useful for tests & helpers).
pub fn encode_b64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
    }
    match rem {
        [] => {}
        [a] => {
            let n = (*a as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push('=');
            out.push('=');
        }
        // `as_chunks::<3>` leaves at most two; `..` only makes the match exhaustive.
        [a, b, ..] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            out.push('=');
        }
    }
    out
}

/// Parse an `OSC 7501` payload (`<key>=<value>[:<key>=<value>...]`).
///
/// Returns `None` if the report violates any structural, size, encoding, or text-safety rule
/// (discarded whole per spec).
pub fn parse_payload(payload: &str) -> Option<ProgramStatusReport> {
    if payload.is_empty() {
        return None;
    }

    let mut state: Option<ProgramStatusState> = None;
    let mut id: Option<String> = None;
    let mut kind: Option<BlockedKind> = None;
    let mut progress: Option<u8> = None;
    let mut app: Option<String> = None;
    let mut title: Option<String> = None;
    let mut message: Option<String> = None;

    for pair in payload.split(':') {
        let Some((key, val)) = pair.split_once('=') else {
            // Malformed individual pair (no '='): skip without invalidating the whole report.
            continue;
        };
        if key.is_empty() {
            continue;
        }
        if key.len() > MAX_KEY_BYTES {
            return None;
        }

        match key {
            "state" => {
                state = Some(ProgramStatusState::parse_strict(val)?);
            }
            "id" => {
                if !is_valid_id(val) {
                    return None;
                }
                id = Some(val.to_string());
            }
            "kind" => {
                if !val.bytes().all(is_value_byte) {
                    continue;
                }
                kind = BlockedKind::parse_strict(val);
            }
            "progress" => {
                let digits = val.bytes().all(|b| b.is_ascii_digit());
                let pct = val.parse().ok().filter(|pct| digits && *pct <= 100);
                progress = pct;
            }
            "app" => {
                if val.len() > MAX_APP_BYTES {
                    return None;
                }
                app = is_valid_app(val).then(|| val.to_string());
            }
            "title" => {
                let decoded = decode_b64_text(val, MAX_TITLE_B64_BYTES, MAX_TITLE_DECODED_BYTES)?;
                title = if decoded.is_empty() {
                    None
                } else {
                    Some(decoded)
                };
            }
            "msg" => {
                let decoded = decode_b64_text(val, MAX_MSG_B64_BYTES, MAX_MSG_DECODED_BYTES)?;
                message = if decoded.is_empty() {
                    None
                } else {
                    Some(decoded)
                };
            }
            _ => {
                // Unknown keys are skipped for forward compatibility.
                if !key.bytes().all(is_key_byte) || !val.bytes().all(is_value_byte) {
                    continue;
                }
            }
        }
    }

    let state = state?;
    if state == ProgramStatusState::Clear {
        return Some(ProgramStatusReport {
            id,
            state,
            kind: None,
            progress: None,
            app: None,
            title: None,
            message: None,
        });
    }

    let kind = if state == ProgramStatusState::Blocked {
        kind
    } else {
        None
    };
    let progress = if matches!(
        state,
        ProgramStatusState::Working | ProgramStatusState::Blocked
    ) {
        progress
    } else {
        None
    };

    Some(ProgramStatusReport {
        id,
        state,
        kind,
        progress,
        app,
        title,
        message,
    })
}

/// Zero-overhead streaming byte scanner for `OSC 7501`, `OSC 7502`, `OSC 133;A`, `;C` and `;D`,
/// `ESC c` (RIS),
/// `CSI 3 J` (erased scrollback), `CSI ? 2026 l` (synchronized output end), and `CSI ? 2048 h/l`
/// (in-band resize reporting).
/// All protocols share one SIMD `memchr2` pass over PTY output so non-escape bytes and unrelated
/// escapes (`CSI`, `APC` / Kitty graphics) are skipped without per-byte state transitions.
///
/// Supports 7-bit (`ESC ]` .. `ESC \` / `BEL`) and 8-bit (`0x9D` .. `0x9C`) framing across
/// arbitrary `vt_write` chunk boundaries.
#[derive(Debug, Default)]
pub(crate) struct Osc7501Scanner {
    phase: Osc7501Phase,
    kind: OscKind,
    payload: Vec<u8>,
    /// Byte count of the sequence currently being scanned (from initiator through payload).
    seq_bytes: usize,
    overflowed: bool,
    /// State for `CSI ? <p1>;<p2>... h/l` DEC private mode parsing.
    dec_param: u16,
    dec_has_digit: bool,
    dec_param_overflow: bool,
    dec_has_2026: bool,
    dec_has_2048: bool,
    /// Last up to 3 bytes from the previous `feed` chunk so `0x9D`/`0x9C` UTF-8 continuation bytes
    /// (e.g. `”` = `E2 80 9D`, `“` = `E2 80 9C`) are never mistaken for 8-bit C1 controls across
    /// chunk boundaries.
    tail: [u8; 3],
    tail_len: u8,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum OscKind {
    #[default]
    Osc7501,
    Osc7502,
    Osc133A,
    Osc133C,
    Osc133D,
}

/// A point inside the chunk passed to [`Osc7501Scanner::feed`] at which the terminal has something
/// to do itself, with everything before it parsed and nothing after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cut {
    pub offset: usize,
    pub at: CutAt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CutAt {
    /// Just past an `OSC 7502` `begin` or `end`, or an `OSC 133;A`, `;C` or `;D`. The event with
    /// this index takes a mark of the cursor's row.
    Mark(usize),
    /// Just before the end of `CSI 3 J`, which erases the scrollback.
    EraseScrollback,
    /// Just past `ESC c`, which resets the terminal.
    Reset,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Osc7501Phase {
    #[default]
    Ground,
    SawEsc,
    /// Matched `ESC [`, waiting for `'?'` to enter DEC private mode parsing.
    CsiStart,
    /// Matched `ESC [ 3`, which `J` makes an erased scrollback.
    Csi3,
    /// Matched `ESC [ ?`, collecting `;`-separated numeric mode numbers until `h` or `l`.
    DecPrivate,
    /// Matched `ESC ]` or `0x9d`, waiting for first prefix byte (`'7'` or `'1'`).
    OscStart,
    /// Matched `'7'`, matching `"7501;"` / `"7502;"` at index `1..5`.
    Prefix750x(u8),
    /// Matched `'1'`, matching `"133;"` at index `1..4`, then `A`, `C` or `D`.
    Prefix133(u8),
    /// Immediately after `"133;A"`, `"133;C"` or `"133;D"`: expects terminator (`BEL`/`ST`/`0x9c`) or `';'`.
    Osc133AfterMark,
    /// Collecting payload until BEL (`0x07`), ST (`ESC \`), or 8-bit ST (`0x9c`).
    Payload,
    /// Saw `ESC` inside payload (or `Osc133AfterMark`); waiting for `\` to finalize ST.
    PayloadEsc,
}

/// The terminal was reset by an `ESC c` that ends at `offset`.
fn reset_at(offset: usize, out: &mut Vec<TerminalEvent>, cuts: &mut Vec<Cut>) {
    out.push(TerminalEvent::TerminalReset);
    cuts.push(Cut {
        offset,
        at: CutAt::Reset,
    });
}

impl Osc7501Scanner {
    const PREFIX_7501: &'static [u8] = b"7501;";
    const PREFIX_133: &'static [u8] = b"133;";

    #[inline]
    fn start_dec_private(&mut self) {
        self.phase = Osc7501Phase::DecPrivate;
        self.dec_param = 0;
        self.dec_has_digit = false;
        self.dec_param_overflow = false;
        self.dec_has_2026 = false;
        self.dec_has_2048 = false;
    }

    #[inline]
    fn finish_dec_param(&mut self) {
        if !self.dec_param_overflow && self.dec_has_digit {
            if self.dec_param == 2026 {
                self.dec_has_2026 = true;
            } else if self.dec_param == 2048 {
                self.dec_has_2048 = true;
            }
        }
        self.dec_param = 0;
        self.dec_has_digit = false;
        self.dec_param_overflow = false;
    }

    #[inline]
    fn reset(&mut self) {
        self.phase = Osc7501Phase::Ground;
        self.kind = OscKind::Osc7501;
        self.payload.clear();
        self.seq_bytes = 0;
        self.overflowed = false;
    }

    /// Return the byte `back` positions before `pos` (`back` in `1..=3`), consulting `self.tail`
    /// when `pos < back`.
    #[inline]
    fn prev_byte(&self, bytes: &[u8], pos: usize, back: usize) -> Option<u8> {
        if pos >= back {
            Some(bytes[pos - back])
        } else {
            let from_tail = back - pos;
            let tlen = usize::from(self.tail_len);
            if from_tail <= tlen {
                Some(self.tail[tlen - from_tail])
            } else {
                None
            }
        }
    }

    /// Returns `true` when `bytes[pos]` (`0x9D` or `0x9C`) is a continuation byte inside a valid
    /// multi-byte UTF-8 sequence (e.g. `”` = `E2 80 9D`, `“` = `E2 80 9C`) rather than a standalone
    /// 8-bit C1 control character.
    #[inline]
    fn is_utf8_continuation(&self, bytes: &[u8], pos: usize) -> bool {
        let Some(b1) = self.prev_byte(bytes, pos, 1) else {
            return false;
        };
        if matches!(b1, 0xC2..=0xDF) {
            return true;
        }
        if !matches!(b1, 0x80..=0xBF) {
            return false;
        }
        let Some(b2) = self.prev_byte(bytes, pos, 2) else {
            return false;
        };
        if matches!(b2, 0xE0..=0xEF) {
            return true;
        }
        if !matches!(b2, 0x80..=0xBF) {
            return false;
        }
        matches!(self.prev_byte(bytes, pos, 3), Some(0xF0..=0xF4))
    }

    #[inline]
    fn remember_tail(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        if len >= 3 {
            self.tail.copy_from_slice(&bytes[len - 3..]);
            self.tail_len = 3;
        } else if len > 0 {
            let existing = usize::from(self.tail_len);
            let keep = existing.min(3 - len);
            let mut next = [0u8; 3];
            next[..keep].copy_from_slice(&self.tail[existing - keep..existing]);
            next[keep..keep + len].copy_from_slice(bytes);
            self.tail = next;
            self.tail_len = (keep + len) as u8;
        }
    }

    /// Scan `bytes` in a single pass. Returns `true` if `CSI ? 2026 l` (synchronized output end)
    /// was observed in this chunk.
    ///
    /// Also tracks `CSI ? 2048 h/l` (and `ESC c` reset) in `in_band_resize`, invoking
    /// `make_size_report` on each off→on transition so a `\x1b[?2048h\x1b[c` startup probe
    /// emits its initial size report *before* the DA1 reply produced by `libghostty-vt`.
    pub(crate) fn feed(
        &mut self,
        bytes: &[u8],
        out: &mut Vec<TerminalEvent>,
        pty_writes: &mut Vec<Vec<u8>>,
        cuts: &mut Vec<Cut>,
        in_band_resize: &mut bool,
        mut make_size_report: impl FnMut() -> Vec<u8>,
    ) -> bool {
        let mut saw_dec2026_end = false;
        let len = bytes.len();
        let mut pos = 0;

        while pos < len {
            match self.phase {
                Osc7501Phase::Ground => {
                    let Some(rel) = memchr::memchr2(0x1b, 0x9d, &bytes[pos..]) else {
                        break;
                    };
                    pos += rel;
                    if bytes[pos] == 0x1b {
                        if pos + 1 < len {
                            match bytes[pos + 1] {
                                b'[' => {
                                    // Fast-path CSI: almost all CSIs are SGR/CUP (`ESC [ <digit>`),
                                    // not DEC private modes (`ESC [ ? ...`).
                                    if pos + 2 < len {
                                        match bytes[pos + 2] {
                                            b'?' => {
                                                self.start_dec_private();
                                                pos += 3;
                                            }
                                            // Mostly a color (`ESC [ 38 ; ...`).
                                            b'3' => {
                                                pos += 3;
                                                if pos == len || bytes[pos] == b'J' {
                                                    self.phase = Osc7501Phase::Csi3;
                                                }
                                            }
                                            _ => pos += 2,
                                        }
                                    } else {
                                        self.phase = Osc7501Phase::CsiStart;
                                        pos += 2;
                                    }
                                }
                                b']' => {
                                    self.phase = Osc7501Phase::OscStart;
                                    self.seq_bytes = 2;
                                    pos += 2;
                                }
                                b'c' => {
                                    // ECMA-48 RIS (Reset to Initial State): aborts any open OSC 7502
                                    // turn and clears DEC private modes including mode 2048.
                                    *in_band_resize = false;
                                    pos += 2;
                                    reset_at(pos, out, cuts);
                                }
                                0x1b => {
                                    pos += 1;
                                }
                                0x9d => {
                                    self.phase = Osc7501Phase::OscStart;
                                    self.seq_bytes = 1;
                                    pos += 2;
                                }
                                _ => {
                                    // Unrelated 2-byte escape (e.g. `ESC _` Kitty APC): jump straight
                                    // back to SIMD `memchr2` for the next escape.
                                    pos += 2;
                                }
                            }
                        } else {
                            self.phase = Osc7501Phase::SawEsc;
                            pos += 1;
                        }
                    } else if self.is_utf8_continuation(bytes, pos) {
                        // UTF-8 continuation byte (e.g. `”` = E2 80 9D), not an 8-bit OSC.
                        pos += 1;
                    } else {
                        // Standalone 8-bit OSC initiator `0x9d`.
                        self.phase = Osc7501Phase::OscStart;
                        self.seq_bytes = 1;
                        pos += 1;
                    }
                }
                Osc7501Phase::SawEsc => {
                    let b = bytes[pos];
                    pos += 1;
                    match b {
                        b'[' => self.phase = Osc7501Phase::CsiStart,
                        b']' => {
                            self.phase = Osc7501Phase::OscStart;
                            self.seq_bytes = 2;
                        }
                        b'c' => {
                            *in_band_resize = false;
                            reset_at(pos, out, cuts);
                            self.phase = Osc7501Phase::Ground;
                        }
                        0x1b => self.phase = Osc7501Phase::SawEsc,
                        0x9d => {
                            self.phase = Osc7501Phase::OscStart;
                            self.seq_bytes = 1;
                        }
                        _ => self.phase = Osc7501Phase::Ground,
                    }
                }
                Osc7501Phase::CsiStart => {
                    let b = bytes[pos];
                    pos += 1;
                    match b {
                        b'?' => self.start_dec_private(),
                        b'3' => self.phase = Osc7501Phase::Csi3,
                        0x1b => self.phase = Osc7501Phase::SawEsc,
                        0x9d => {
                            self.phase = Osc7501Phase::OscStart;
                            self.seq_bytes = 1;
                        }
                        _ => self.phase = Osc7501Phase::Ground,
                    }
                }
                Osc7501Phase::Csi3 => {
                    // Anything else is looked at again as if the sequence had not been matched.
                    self.phase = Osc7501Phase::Ground;
                    if bytes[pos] == b'J' {
                        cuts.push(Cut {
                            offset: pos,
                            at: CutAt::EraseScrollback,
                        });
                        pos += 1;
                    }
                }
                Osc7501Phase::DecPrivate => {
                    let b = bytes[pos];
                    pos += 1;
                    match b {
                        b'0'..=b'9' => {
                            self.dec_has_digit = true;
                            if !self.dec_param_overflow {
                                match self
                                    .dec_param
                                    .checked_mul(10)
                                    .and_then(|v| v.checked_add(u16::from(b - b'0')))
                                {
                                    Some(v) => self.dec_param = v,
                                    None => self.dec_param_overflow = true,
                                }
                            }
                        }
                        b';' => self.finish_dec_param(),
                        b'h' => {
                            self.finish_dec_param();
                            if self.dec_has_2048 && !*in_band_resize {
                                *in_band_resize = true;
                                pty_writes.push(make_size_report());
                            }
                            self.phase = Osc7501Phase::Ground;
                        }
                        b'l' => {
                            self.finish_dec_param();
                            if self.dec_has_2026 {
                                saw_dec2026_end = true;
                            }
                            if self.dec_has_2048 {
                                *in_band_resize = false;
                            }
                            self.phase = Osc7501Phase::Ground;
                        }
                        0x1b => self.phase = Osc7501Phase::SawEsc,
                        0x9d => {
                            self.phase = Osc7501Phase::OscStart;
                            self.seq_bytes = 1;
                        }
                        _ => self.phase = Osc7501Phase::Ground,
                    }
                }
                Osc7501Phase::OscStart => {
                    let b = bytes[pos];
                    pos += 1;
                    match b {
                        b'7' => {
                            self.kind = OscKind::Osc7501;
                            self.seq_bytes += 1;
                            self.phase = Osc7501Phase::Prefix750x(1);
                        }
                        b'1' => {
                            self.kind = OscKind::Osc133D;
                            self.seq_bytes += 1;
                            self.phase = Osc7501Phase::Prefix133(1);
                        }
                        0x1b => {
                            self.phase = Osc7501Phase::SawEsc;
                            self.seq_bytes = 0;
                        }
                        0x9d => {
                            self.phase = Osc7501Phase::OscStart;
                            self.seq_bytes = 1;
                        }
                        _ => self.reset(),
                    }
                }
                Osc7501Phase::Prefix750x(idx) => {
                    let b = bytes[pos];
                    pos += 1;
                    let matched = if idx == 3 && b == b'2' {
                        self.kind = OscKind::Osc7502;
                        true
                    } else {
                        if idx == 3 {
                            self.kind = OscKind::Osc7501;
                        }
                        b == Self::PREFIX_7501[idx as usize]
                    };
                    if matched {
                        self.seq_bytes += 1;
                        let next = idx + 1;
                        if next as usize == Self::PREFIX_7501.len() {
                            self.payload.clear();
                            self.overflowed = false;
                            self.phase = Osc7501Phase::Payload;
                        } else {
                            self.phase = Osc7501Phase::Prefix750x(next);
                        }
                    } else if b == 0x1b {
                        self.phase = Osc7501Phase::SawEsc;
                        self.seq_bytes = 0;
                    } else if b == 0x9d {
                        self.phase = Osc7501Phase::OscStart;
                        self.seq_bytes = 1;
                    } else {
                        self.reset();
                    }
                }
                Osc7501Phase::Prefix133(idx) => {
                    let b = bytes[pos];
                    pos += 1;
                    if idx as usize == Self::PREFIX_133.len() && matches!(b, b'A' | b'C' | b'D') {
                        self.kind = match b {
                            b'A' => OscKind::Osc133A,
                            b'C' => OscKind::Osc133C,
                            _ => OscKind::Osc133D,
                        };
                        self.payload.clear();
                        self.overflowed = false;
                        self.phase = Osc7501Phase::Osc133AfterMark;
                    } else if Self::PREFIX_133.get(idx as usize) == Some(&b) {
                        self.phase = Osc7501Phase::Prefix133(idx + 1);
                    } else if b == 0x1b {
                        self.phase = Osc7501Phase::SawEsc;
                        self.seq_bytes = 0;
                    } else if b == 0x9d {
                        self.phase = Osc7501Phase::OscStart;
                        self.seq_bytes = 1;
                    } else {
                        self.reset();
                    }
                }
                Osc7501Phase::Osc133AfterMark => {
                    let b = bytes[pos];
                    if b == 0x07 || (b == 0x9c && !self.is_utf8_continuation(bytes, pos)) {
                        pos += 1;
                        self.finish(1, pos, out, pty_writes, cuts);
                        self.reset();
                    } else if b == 0x1b {
                        pos += 1;
                        self.phase = Osc7501Phase::PayloadEsc;
                    } else if b == b';' {
                        pos += 1;
                        self.payload.push(b);
                        self.phase = Osc7501Phase::Payload;
                    } else if b == 0x9d && !self.is_utf8_continuation(bytes, pos) {
                        pos += 1;
                        self.reset();
                        self.phase = Osc7501Phase::OscStart;
                        self.seq_bytes = 1;
                    } else {
                        pos += 1;
                        // Not a valid `133;A` / `133;C` / `133;D` command (e.g. `133;DX`).
                        self.reset();
                    }
                }
                Osc7501Phase::Payload => {
                    let start = pos;
                    while pos < len {
                        let b = bytes[pos];
                        if matches!(b, 0x07 | 0x1b | 0x18 | 0x1a)
                            || (matches!(b, 0x9c | 0x9d) && !self.is_utf8_continuation(bytes, pos))
                        {
                            break;
                        }
                        pos += 1;
                    }
                    if pos > start {
                        let chunk = &bytes[start..pos];
                        if matches!(
                            self.kind,
                            OscKind::Osc133A | OscKind::Osc133C | OscKind::Osc133D
                        ) {
                            // Keep the leading prefix (which carries the exit code) even when
                            // extra OSC 133 key=value metadata exceeds `MAX_OSC133_PAYLOAD_BYTES`.
                            let remaining = crate::osc133::MAX_OSC133_PAYLOAD_BYTES
                                .saturating_sub(self.payload.len());
                            if remaining > 0 {
                                let take = chunk.len().min(remaining);
                                self.payload.extend_from_slice(&chunk[..take]);
                            }
                        } else {
                            self.seq_bytes = self.seq_bytes.saturating_add(chunk.len());
                            if self.seq_bytes >= MAX_SEQUENCE_BYTES {
                                // Even with a 1-byte terminator this exceeds 4096 bytes.
                                self.overflowed = true;
                                self.payload.clear();
                            } else if !self.overflowed {
                                self.payload.extend_from_slice(chunk);
                            }
                        }
                    }
                    if pos < len {
                        let b = bytes[pos];
                        pos += 1;
                        if b == 0x07 || b == 0x9c {
                            self.finish(1, pos, out, pty_writes, cuts);
                            self.reset();
                        } else if b == 0x1b {
                            self.phase = Osc7501Phase::PayloadEsc;
                        } else if b == 0x9d {
                            // New 8-bit OSC started without terminating the previous one.
                            self.reset();
                            self.phase = Osc7501Phase::OscStart;
                            self.seq_bytes = 1;
                        } else {
                            // ECMA-48 CAN (0x18) / SUB (0x1a) aborts an in-progress OSC sequence.
                            self.reset();
                        }
                    }
                }
                Osc7501Phase::PayloadEsc => {
                    let b = bytes[pos];
                    pos += 1;
                    if b == b'\\' {
                        self.finish(2, pos, out, pty_writes, cuts);
                        self.reset();
                    } else if b == b']' {
                        // New OSC started without terminating the previous one.
                        self.payload.clear();
                        self.overflowed = false;
                        self.seq_bytes = 2;
                        self.phase = Osc7501Phase::OscStart;
                    } else if b == b'[' {
                        self.reset();
                        self.phase = Osc7501Phase::CsiStart;
                    } else if b == b'c' {
                        *in_band_resize = false;
                        reset_at(pos, out, cuts);
                        self.reset();
                    } else if b == 0x1b {
                        self.payload.clear();
                        self.overflowed = false;
                        self.seq_bytes = 0;
                        self.phase = Osc7501Phase::SawEsc;
                    } else {
                        self.reset();
                    }
                }
            }
        }
        self.remember_tail(bytes);
        saw_dec2026_end
    }

    fn finish(
        &mut self,
        term_len: usize,
        end_offset: usize,
        out: &mut Vec<TerminalEvent>,
        pty_writes: &mut Vec<Vec<u8>>,
        cuts: &mut Vec<Cut>,
    ) {
        if self.kind == OscKind::Osc133C
            || (self.kind == OscKind::Osc133A && crate::osc133::starts_prompt(&self.payload))
        {
            cuts.push(Cut {
                offset: end_offset,
                at: CutAt::Mark(out.len()),
            });
            out.push(if self.kind == OscKind::Osc133C {
                TerminalEvent::CommandStarted {
                    mark: None,
                    run: crate::osc133::run_of(&self.payload),
                }
            } else {
                TerminalEvent::PromptStarted { mark: None }
            });
            return;
        }
        if self.kind == OscKind::Osc133A {
            return;
        }
        if self.kind == OscKind::Osc133D {
            // `self.payload` may have been truncated at `MAX_OSC133_PAYLOAD_BYTES`, potentially
            // mid-UTF-8 on trailing metadata; decode lossily or up to the valid UTF-8 prefix so
            // the leading exit code is still extracted.
            let valid_len = match std::str::from_utf8(&self.payload) {
                Ok(_) => self.payload.len(),
                Err(e) => e.valid_up_to(),
            };
            let prefix = std::str::from_utf8(&self.payload[..valid_len]).unwrap_or("");
            let exit_code = crate::osc133::parse_command_finished_payload(prefix);
            cuts.push(Cut {
                offset: end_offset,
                at: CutAt::Mark(out.len()),
            });
            out.push(TerminalEvent::CommandFinished { exit_code });
            return;
        }
        if self.overflowed || self.seq_bytes.saturating_add(term_len) > MAX_SEQUENCE_BYTES {
            return;
        }
        if self.kind == OscKind::Osc7502 {
            if self.payload == b"?" {
                pty_writes.push(crate::osc7502::PROBE_RESPONSE.to_vec());
            } else if let Some(msg) = crate::osc7502::parse_payload(&self.payload) {
                if matches!(
                    msg,
                    crate::osc7502::TurnMessage::Begin { .. }
                        | crate::osc7502::TurnMessage::End { .. }
                ) {
                    cuts.push(Cut {
                        offset: end_offset,
                        at: CutAt::Mark(out.len()),
                    });
                }
                out.push(TerminalEvent::AgentTurn(msg));
            }
            return;
        }
        if self.payload == b"?" {
            pty_writes.push(PROBE_RESPONSE.to_vec());
            return;
        }
        if let Ok(s) = std::str::from_utf8(&self.payload)
            && let Some(report) = parse_payload(s)
        {
            out.push(TerminalEvent::ProgramStatus(report));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_spec_payload_with_base64_and_all_fields() {
        let title_b64 = encode_b64("Approve Bash".as_bytes());
        let msg_b64 = encode_b64("Apply 3 to add, 0 to change — proceed?".as_bytes());
        let payload = format!(
            "state=blocked:kind=permission:progress=40:app=claude-code:id=build/step-1:title={title_b64}:msg={msg_b64}"
        );
        let rep = parse_payload(&payload).expect("valid report");
        assert_eq!(rep.state, ProgramStatusState::Blocked);
        assert_eq!(rep.kind, Some(BlockedKind::Permission));
        assert_eq!(rep.progress, Some(40));
        assert_eq!(rep.app.as_deref(), Some("claude-code"));
        assert_eq!(rep.id.as_deref(), Some("build/step-1"));
        assert_eq!(rep.title.as_deref(), Some("Approve Bash"));
        assert_eq!(
            rep.message.as_deref(),
            Some("Apply 3 to add, 0 to change — proceed?")
        );
    }

    #[test]
    fn base64_accepts_optional_padding_and_rejects_control_chars_or_malformed() {
        // "hi" -> "aGk=" (padded) or "aGk" (unpadded)
        assert_eq!(decode_b64_text("aGk=", 256, 192).as_deref(), Some("hi"));
        assert_eq!(decode_b64_text("aGk", 256, 192).as_deref(), Some("hi"));
        // "a" -> "YQ==" or "YQ"
        assert_eq!(decode_b64_text("YQ==", 256, 192).as_deref(), Some("a"));
        assert_eq!(decode_b64_text("YQ", 256, 192).as_deref(), Some("a"));
        // Newline / ESC control characters must be rejected
        let with_nl = encode_b64(b"line1\nline2");
        assert_eq!(decode_b64_text(&with_nl, 256, 192), None);
        let with_esc = encode_b64(b"hi\x1b[31mred");
        assert_eq!(decode_b64_text(&with_esc, 256, 192), None);
        let with_c1 = encode_b64("hi\u{0085}next".as_bytes());
        assert_eq!(decode_b64_text(&with_c1, 256, 192), None);
        // Invalid base64 lengths / padding / alphabet
        assert_eq!(decode_b64_text("a", 256, 192), None);
        assert_eq!(decode_b64_text("aG=", 256, 192), None);
        assert_eq!(decode_b64_text("a===", 256, 192), None);
        assert_eq!(decode_b64_text("aG!=", 256, 192), None);
    }

    #[test]
    fn enforces_duplicate_last_wins_unknown_keys_and_state_filtering() {
        let m1 = encode_b64(b"first");
        let m2 = encode_b64(b"second");
        let payload = format!(
            "state=working:progress=20:kind=auth:future_ext=foo,bar:msg={m1}:state=done:msg={m2}"
        );
        let rep = parse_payload(&payload).expect("valid report");
        assert_eq!(rep.state, ProgramStatusState::Done);
        // `kind` and `progress` are dropped when final state is `done`.
        assert_eq!(rep.kind, None);
        assert_eq!(rep.progress, None);
        assert_eq!(rep.message.as_deref(), Some("second"));

        // Invalid earlier duplicate still discards the entire report.
        let bad_early = format!("msg={}:state=working:msg={m2}", encode_b64(b"bad\nline"));
        assert_eq!(parse_payload(&bad_early), None);
    }

    #[test]
    fn enforces_id_app_progress_key_and_size_limits() {
        assert!(is_valid_id("a/b/c/d/e/f/g/h"));
        assert!(!is_valid_id("a/b/c/d/e/f/g/h/i")); // 9 segments > 8
        assert!(!is_valid_id("/leading"));
        assert!(!is_valid_id("trailing/"));
        assert!(!is_valid_id("a//b"));
        assert!(!is_valid_id("bad space"));
        assert!(!is_valid_id(&"x".repeat(33)));
        assert_eq!(parse_payload("state=working:id=bad/seg/with/space "), None);
        // A bad value of these is as good as none; the state still counts.
        let plain = parse_payload("state=working");
        assert!(plain.is_some());
        for bad in ["progress=101", "progress=-1", "progress=+1", "progress=300"] {
            assert_eq!(parse_payload(&format!("state=working:{bad}")), plain);
        }
        for bad in ["progress=", "app=", "app=bad app", "progress=5:progress=x"] {
            assert_eq!(parse_payload(&format!("state=working:{bad}")), plain);
        }
        let long_app = "a".repeat(MAX_APP_BYTES + 1);
        assert_eq!(
            parse_payload(&format!("state=working:app={long_app}")),
            None
        );
        assert_eq!(parse_payload("state=unknown"), None);
        assert_eq!(parse_payload("app=cargo"), None); // missing state
        assert_eq!(
            parse_payload(&format!("state=working:{}=1", "k".repeat(17))),
            None
        );

        // Title > 192 decoded bytes discarded whole.
        let big_title = encode_b64(&[b'a'; 193]);
        assert_eq!(
            parse_payload(&format!("state=working:title={big_title}")),
            None
        );
        let ok_title = encode_b64(&[b'a'; 192]);
        assert!(parse_payload(&format!("state=working:title={ok_title}")).is_some());

        // Msg > 2048 decoded bytes discarded whole.
        let big_msg = encode_b64(&[b'a'; 2049]);
        assert_eq!(parse_payload(&format!("state=working:msg={big_msg}")), None);
        let ok_msg = encode_b64(&[b'a'; 2048]);
        assert!(parse_payload(&format!("state=working:msg={ok_msg}")).is_some());
    }

    #[test]
    fn scanner_handles_probe_chunking_and_sequence_overflow() {
        let mut scanner = Osc7501Scanner::default();
        let mut events = Vec::new();
        let mut pty_writes = Vec::new();

        let mut in_band = false;

        // Probe split across chunks.
        scanner.feed(
            b"\x1b]75",
            &mut events,
            &mut pty_writes,
            &mut Vec::new(),
            &mut in_band,
            Vec::new,
        );
        scanner.feed(
            b"01;?\x1b\\",
            &mut events,
            &mut pty_writes,
            &mut Vec::new(),
            &mut in_band,
            Vec::new,
        );
        assert!(events.is_empty());
        assert_eq!(pty_writes, vec![PROBE_RESPONSE.to_vec()]);

        // Oversized sequence (> 4096 bytes) is discarded whole without corrupting subsequent reports.
        let mut huge = Vec::from(&b"\x1b]7501;state=working:ext="[..]);
        huge.extend(std::iter::repeat_n(b'a', 4100));
        huge.extend_from_slice(b"\x1b\\");
        scanner.feed(
            &huge,
            &mut events,
            &mut pty_writes,
            &mut Vec::new(),
            &mut in_band,
            Vec::new,
        );
        assert!(events.is_empty());

        // Subsequent valid sequence parses cleanly.
        scanner.feed(
            b"\x1b]7501;state=clear:id=build/test\x07",
            &mut events,
            &mut pty_writes,
            &mut Vec::new(),
            &mut in_band,
            Vec::new,
        );
        assert_eq!(
            events,
            vec![TerminalEvent::ProgramStatus(ProgramStatusReport {
                id: Some("build/test".to_string()),
                state: ProgramStatusState::Clear,
                kind: None,
                progress: None,
                app: None,
                title: None,
                message: None,
            })]
        );
    }
}
