//! Native GPU Inbox modal (`Ctrl+b i`): unified triage queue over attention agents,
//! queued `ask-human` questions, and server-side agent mailbox messages, of every server the
//! window talks to (ADR-0029). Each item keeps its server, and what is done with it goes there.
//!
//! Pure state machine with zero I/O or Wayland dependencies.

use std::ops::Range;
use std::time::{Duration, Instant};

use iskra_config::{ApprovalKey, ApprovalKeys, Config};
use iskra_proto::{
    AttentionItem, MailId, PaneId, QuestionId, WireAgentState, WireAgentStatus, WireBlockedKind,
    WireHumanQuestion, WireInboxSnapshot, WireMailDelivery, WireMailKind, WireMailMessage,
};
use iskra_vt::Key;

use crate::input::InputMods;
use crate::palette::TextField;
use crate::servers::ServerId;
use crate::sidebar::preview_lines;

/// Most preview lines rendered for a highlighted `Waiting` agent inside the Inbox card.
pub const INBOX_PREVIEW_LINES: usize = 8;

const MAX_REPLY_CHARS: usize = 4096;

/// No key for this long means the user has stopped typing.
const INPUT_SETTLE: Duration = Duration::from_millis(1000);

/// Stable identity of one row in the Inbox, used to keep selection anchored across refreshes,
/// within its server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxKey {
    Attention(PaneId),
    Question(QuestionId),
    Mail(MailId),
}

/// One item of the Inbox, and the server it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxEntry {
    pub server: ServerId,
    /// Its host, shown with the item; `None` for the window's own server.
    pub host: Option<String>,
    pub item: InboxItem,
}

impl InboxEntry {
    fn key(&self) -> (ServerId, InboxKey) {
        (self.server, self.item.key())
    }

    /// The waiting pane to preview, with its server, as [`InboxItem::waiting_pane`].
    pub fn waiting_pane(&self) -> Option<(ServerId, PaneId, u64)> {
        self.item
            .waiting_pane()
            .map(|(pane, since)| (self.server, pane, since))
    }
}

/// One unified item displayed in the Inbox list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxItem {
    Attention(AttentionItem),
    Question(WireHumanQuestion),
    Mail(WireMailMessage),
}

impl InboxItem {
    pub fn key(&self) -> InboxKey {
        match self {
            Self::Attention(it) => InboxKey::Attention(it.pane),
            Self::Question(q) => InboxKey::Question(q.id),
            Self::Mail(m) => InboxKey::Mail(m.id),
        }
    }

    /// Sort key: `waiting (0) > question (1) > error (2) > mail (3) > stalled (4) > done (5)`,
    /// oldest first within each bucket.
    fn sort_key(&self) -> (u8, u64, u64) {
        match self {
            Self::Attention(it) => {
                let rank = match it.status.state {
                    WireAgentState::Waiting => 0,
                    WireAgentState::Error => 2,
                    WireAgentState::Working if it.status.is_stalled() => 4,
                    WireAgentState::Done => 5,
                    WireAgentState::Working | WireAgentState::Idle => 6,
                };
                (rank, it.status.age_since_ms(), it.pane.0)
            }
            Self::Question(q) => (1, q.created_at_ms, q.id.0),
            Self::Mail(m) => {
                // Unread/pending mail sorts ahead of already-read mail within the mail bucket.
                let read_bias = if m.read && !matches!(m.delivery, WireMailDelivery::Pending) {
                    1u64 << 62
                } else {
                    0
                };
                (3, read_bias.saturating_add(m.created_at_ms), m.id.0)
            }
        }
    }

    /// The `(session_name, pane)` to jump to if this item belongs to a pane.
    pub fn jump_target(&self) -> Option<(String, PaneId)> {
        match self {
            Self::Attention(it) => Some((it.session_name.clone(), it.pane)),
            Self::Question(q) => Some((q.session_name.clone()?, q.pane?)),
            Self::Mail(m) => {
                if let (Some(sess), Some(pane)) = (m.to_session_name.clone(), m.to_pane) {
                    Some((sess, pane))
                } else {
                    None
                }
            }
        }
    }

    /// Pane whose live screen should be previewed when highlighted (`Waiting` agents only).
    pub fn waiting_pane(&self) -> Option<(PaneId, u64)> {
        match self {
            Self::Attention(it) if it.status.state == WireAgentState::Waiting => {
                Some((it.pane, it.status.state_since_ms))
            }
            _ => None,
        }
    }
}

/// Active input mode inside the Inbox modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxInputMode {
    Browse,
    /// Forwarding every keystroke directly to a waiting agent pane until `Esc`.
    ReplyWaiting {
        server: ServerId,
        pane: PaneId,
        state_since_ms: u64,
    },
    /// Typing a free-text / custom answer for a queued `ask-human` question.
    AnswerText {
        server: ServerId,
        question_id: QuestionId,
        field: TextField,
    },
    /// Typing a human-verified reply to a mailbox message.
    ReplyMail {
        server: ServerId,
        mail_id: MailId,
        to_pane: Option<PaneId>,
        field: TextField,
    },
}

/// Action requested by `InboxState::handle_key` for `AppCore` to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxCommand {
    None,
    Redraw,
    Close,
    JumpToPane {
        server: ServerId,
        session_name: String,
        pane: PaneId,
    },
    ApproveWaiting {
        server: ServerId,
        pane: PaneId,
        state_since_ms: u64,
        expected_kind: Option<WireBlockedKind>,
        key: ApprovalKey,
    },
    DenyWaiting {
        server: ServerId,
        pane: PaneId,
        state_since_ms: u64,
        expected_kind: Option<WireBlockedKind>,
        key: ApprovalKey,
    },
    ReplyWaitingKey {
        server: ServerId,
        pane: PaneId,
        state_since_ms: u64,
    },
    AnswerQuestion {
        server: ServerId,
        id: QuestionId,
        value: String,
        option_index: Option<usize>,
    },
    DismissQuestion {
        server: ServerId,
        id: QuestionId,
    },
    SendMailReply {
        server: ServerId,
        reply_to: MailId,
        to_pane: Option<PaneId>,
        body: String,
    },
    MarkMailRead {
        server: ServerId,
        id: MailId,
    },
    DismissMail {
        server: ServerId,
        id: MailId,
    },
}

/// Clickable row hitbox inside the Inbox modal.
#[derive(Debug, Clone, Copy)]
pub struct InboxHitbox {
    pub index: usize,
    pub x0: f32,
    pub x1: f32,
    pub y0: f32,
    pub y1: f32,
}

/// How much of the selected item's text the modal has room for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetailRoom {
    /// Lines of text on screen.
    pub lines: usize,
    /// The furthest the text scrolls, in lines.
    pub max_scroll: usize,
}

/// Which lines of an item's text and which rows of its options fit in the modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailLayout {
    pub text: Range<usize>,
    pub options: Range<usize>,
    pub max_scroll: usize,
}

/// Share `rows` between `lines` of text, scrolled by `scroll`, and `option_rows` below them, of
/// which the one with the selected option is always there.
pub fn lay_out_detail(
    rows: usize,
    lines: usize,
    option_rows: usize,
    selected_row: usize,
    scroll: usize,
) -> DetailLayout {
    // Options get what the text leaves, and half of the rows at least.
    let for_options = option_rows.min(rows.saturating_sub(lines).max(rows.div_ceil(2)));
    let for_text = lines.min(rows - for_options);
    let max_scroll = lines - for_text;
    let first = scroll.min(max_scroll);
    let first_option = (selected_row + 1).saturating_sub(for_options);
    DetailLayout {
        text: first..first + for_text,
        options: first_option..first_option + for_options,
        max_scroll,
    }
}

/// Put labels of these widths next to each other, one cell apart, in rows of `cells`: the row and
/// the first cell of each.
pub fn flow_in_rows(widths: impl IntoIterator<Item = usize>, cells: usize) -> Vec<(usize, usize)> {
    let mut row = 0;
    let mut next = 0;
    widths
        .into_iter()
        .map(|width| {
            if next > 0 && next + width > cells {
                row += 1;
                next = 0;
            }
            let at = next;
            next += width + 1;
            (row, at)
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct InboxState {
    pub items: Vec<InboxEntry>,
    pub selected: usize,
    /// Highlighted choice index when the selected item is a fixed-option `Question`.
    pub selected_option: usize,
    pub mode: InboxInputMode,
    /// Trailing lines of the highlighted waiting pane's screen.
    pub preview: Option<((ServerId, PaneId), Vec<String>)>,
    /// True before the first `WireInboxSnapshot` arrives from a server.
    pub loading: bool,
    /// The first line shown of the selected item's text.
    pub scroll: usize,
    /// What the last frame had room for.
    pub detail_room: DetailRoom,
    /// Text input ended by itself: keys that act on an item are ignored until this time, and
    /// each one typed moves it.
    settle_until: Option<Instant>,
}

impl Default for InboxState {
    fn default() -> Self {
        Self::new()
    }
}

impl InboxState {
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            selected: 0,
            selected_option: 0,
            mode: InboxInputMode::Browse,
            preview: None,
            scroll: 0,
            detail_room: DetailRoom::default(),
            settle_until: None,
            loading: true,
        }
    }

    pub fn selected_item(&self) -> Option<&InboxItem> {
        self.selected_entry().map(|e| &e.item)
    }

    pub fn selected_entry(&self) -> Option<&InboxEntry> {
        self.items.get(self.selected)
    }

    /// The waiting pane of the highlighted item, with its server.
    fn selected_waiting(&self) -> Option<(ServerId, PaneId)> {
        self.selected_entry()
            .and_then(InboxEntry::waiting_pane)
            .map(|(srv, p, _)| (srv, p))
    }

    /// Summary counts `(waiting, questions, mail, other)` for the modal header.
    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let mut waiting = 0;
        let mut questions = 0;
        let mut mail = 0;
        let mut other = 0;
        for entry in &self.items {
            match &entry.item {
                InboxItem::Attention(it) if it.status.state == WireAgentState::Waiting => {
                    waiting += 1;
                }
                InboxItem::Attention(_) => other += 1,
                InboxItem::Question(_) => questions += 1,
                InboxItem::Mail(_) => mail += 1,
            }
        }
        (waiting, questions, mail, other)
    }

    /// Replace the items with the merge of each server's latest snapshot (its id, its host when
    /// it is not the window's own, and what it answered), keeping the selection and cancelling
    /// any input mode whose target vanished or changed state. Returns `false` if it did that.
    pub fn apply_snapshots<'a>(
        &mut self,
        parts: impl IntoIterator<Item = (ServerId, Option<&'a str>, &'a WireInboxSnapshot)>,
    ) -> bool {
        let prev_key = self.selected_entry().map(InboxEntry::key);
        let mut items = Vec::new();
        for (server, host, snap) in parts {
            let entry = |item| InboxEntry {
                server,
                host: host.map(str::to_string),
                item,
            };
            items.extend(
                snap.attention
                    .iter()
                    .cloned()
                    .map(InboxItem::Attention)
                    .map(entry),
            );
            items.extend(
                snap.questions
                    .iter()
                    .cloned()
                    .map(InboxItem::Question)
                    .map(entry),
            );
            items.extend(snap.mail.iter().cloned().map(InboxItem::Mail).map(entry));
        }
        items.sort_by_key(|e: &InboxEntry| e.item.sort_key());
        self.items = items;
        self.loading = false;

        if let Some(key) = prev_key
            && let Some(pos) = self.items.iter().position(|e| e.key() == key)
        {
            self.selected = pos;
        } else if self.items.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.items.len() - 1);
        }
        if self.selected_entry().map(InboxEntry::key) != prev_key {
            self.scroll = 0;
        }
        self.clamp_selected_option();

        // Drop stale preview if highlighted waiting pane changed.
        let want_preview = self.selected_waiting();
        if self.preview.as_ref().map(|(p, _)| *p) != want_preview {
            self.preview = None;
        }

        // Exit inline input modes if their target disappeared or moved on.
        let still_there = match &self.mode {
            InboxInputMode::Browse => true,
            InboxInputMode::ReplyWaiting {
                server,
                pane,
                state_since_ms,
            } => self.items.iter().any(|e| {
                e.server == *server
                    && matches!(
                        &e.item,
                        InboxItem::Attention(a)
                            if a.pane == *pane
                                && a.status.state == WireAgentState::Waiting
                                && a.status.state_since_ms == *state_since_ms
                    )
            }),
            InboxInputMode::AnswerText {
                server,
                question_id,
                ..
            } => self.items.iter().any(|e| {
                e.server == *server
                    && matches!(&e.item, InboxItem::Question(q) if q.id == *question_id)
            }),
            InboxInputMode::ReplyMail {
                server, mail_id, ..
            } => self.items.iter().any(|e| {
                e.server == *server && matches!(&e.item, InboxItem::Mail(m) if m.id == *mail_id)
            }),
        };
        if !still_there {
            self.input_ended();
        }
        still_there
    }

    /// What was being answered is gone, maybe in the middle of a word. The rest of it must not
    /// approve or dismiss whatever is selected now.
    pub fn input_ended(&mut self) {
        self.mode = InboxInputMode::Browse;
        self.settle_until = Some(Instant::now() + INPUT_SETTLE);
    }

    /// Whether holding this key down goes on doing what it does: moving and typing, but not
    /// approving or dismissing one item after another.
    pub fn repeats(&self, key: Key, utf8: Option<&str>, mods: &InputMods) -> bool {
        !matches!(self.mode, InboxInputMode::Browse)
            || matches!(
                key,
                Key::ArrowDown
                    | Key::ArrowUp
                    | Key::ArrowLeft
                    | Key::ArrowRight
                    | Key::Tab
                    | Key::PageDown
                    | Key::PageUp
            )
            || (mods.ctrl && matches!(key, Key::KeyN | Key::KeyP))
            || (!mods.ctrl && !mods.alt && !mods.logo && matches!(utf8, Some("j" | "k")))
    }

    /// `raw_text` was captured from `pane` of `server`: show it if that pane is highlighted.
    pub fn set_preview(&mut self, server: ServerId, pane: PaneId, raw_text: &str) {
        if self.selected_waiting() == Some((server, pane)) {
            let mut lines = preview_lines(raw_text);
            if lines.len() > INBOX_PREVIEW_LINES {
                lines.drain(..lines.len() - INBOX_PREVIEW_LINES);
            }
            self.preview = Some(((server, pane), lines));
        }
    }

    /// Select `key` of `server`, if it is there.
    pub fn select(&mut self, server: ServerId, key: InboxKey) {
        let at = |e: &InboxEntry| e.server == server && e.item.key() == key;
        if let Some(idx) = self.items.iter().position(at) {
            self.select_index(idx);
        }
    }

    pub fn select_index(&mut self, idx: usize) {
        if self.items.is_empty() {
            self.selected = 0;
            return;
        }
        let next = idx.min(self.items.len() - 1);
        if next != self.selected {
            self.selected = next;
            self.selected_option = 0;
            self.scroll = 0;
            self.mode = InboxInputMode::Browse;
            let want_preview = self.selected_waiting();
            if self.preview.as_ref().map(|(p, _)| *p) != want_preview {
                self.preview = None;
            }
        }
    }

    fn clamp_selected_option(&mut self) {
        let len = match self.selected_item() {
            Some(InboxItem::Question(q)) => q.options.len(),
            _ => 0,
        };
        if len == 0 {
            self.selected_option = 0;
        } else {
            self.selected_option = self.selected_option.min(len - 1);
        }
    }

    /// Process a key press while the Inbox modal is open.
    pub fn handle_key(
        &mut self,
        key: Key,
        utf8: Option<&str>,
        mods: &InputMods,
        config: &Config,
    ) -> InboxCommand {
        // 1. Live pass-through reply mode to a waiting agent pane.
        if let InboxInputMode::ReplyWaiting {
            server,
            pane,
            state_since_ms,
        } = self.mode
        {
            if key == Key::Escape {
                self.mode = InboxInputMode::Browse;
                return InboxCommand::Redraw;
            }
            return InboxCommand::ReplyWaitingKey {
                server,
                pane,
                state_since_ms,
            };
        }

        // The rest of a long text, also while answering it.
        if matches!(key, Key::PageDown | Key::PageUp) {
            let DetailRoom { lines, max_scroll } = self.detail_room;
            let page = lines.saturating_sub(1).max(1);
            let from = self.scroll.min(max_scroll);
            self.scroll = if key == Key::PageDown {
                (from + page).min(max_scroll)
            } else {
                from.saturating_sub(page)
            };
            return InboxCommand::Redraw;
        }

        // 2. Inline text input modes (`AnswerText` or `ReplyMail`).
        if matches!(
            self.mode,
            InboxInputMode::AnswerText { .. } | InboxInputMode::ReplyMail { .. }
        ) {
            return self.handle_text_input_key(key, utf8, mods);
        }

        // 3. Browse mode.
        if let Some(until) = self.settle_until {
            let now = Instant::now();
            if now < until && !matches!(key, Key::Escape | Key::ArrowDown | Key::ArrowUp) {
                self.settle_until = Some(now + INPUT_SETTLE);
                return InboxCommand::None;
            }
            self.settle_until = None;
            if now < until && key == Key::Escape {
                return InboxCommand::Redraw;
            }
        }
        if key == Key::Escape {
            return InboxCommand::Close;
        }
        if !mods.ctrl && !mods.alt && !mods.logo && utf8 == Some("q") {
            return InboxCommand::Close;
        }

        // List navigation.
        let move_down = key == Key::ArrowDown
            || (mods.ctrl && key == Key::KeyN)
            || (!mods.ctrl && !mods.alt && !mods.logo && utf8 == Some("j"));
        if move_down {
            if !self.items.is_empty() {
                let next = (self.selected + 1) % self.items.len();
                self.select_index(next);
            }
            return InboxCommand::Redraw;
        }
        let move_up = key == Key::ArrowUp
            || (mods.ctrl && key == Key::KeyP)
            || (!mods.ctrl && !mods.alt && !mods.logo && utf8 == Some("k"));
        if move_up {
            if !self.items.is_empty() {
                let next = if self.selected == 0 {
                    self.items.len() - 1
                } else {
                    self.selected - 1
                };
                self.select_index(next);
            }
            return InboxCommand::Redraw;
        }

        let Some(InboxEntry { server, item, .. }) = self.selected_entry().cloned() else {
            return InboxCommand::None;
        };

        let plain = !mods.ctrl && !mods.alt && !mods.logo;

        // `g` jumps to the item's pane from any item type that has one.
        if plain && utf8 == Some("g") {
            if let Some((session_name, pane)) = item.jump_target() {
                return InboxCommand::JumpToPane {
                    server,
                    session_name,
                    pane,
                };
            }
            return InboxCommand::None;
        }

        match item {
            InboxItem::Attention(it) => {
                if key == Key::Enter || key == Key::NumpadEnter {
                    return InboxCommand::JumpToPane {
                        server,
                        session_name: it.session_name,
                        pane: it.pane,
                    };
                }
                if it.status.state == WireAgentState::Waiting && plain {
                    let approvals = approval_keys(&it.status, config);
                    if utf8 == Some("a")
                        && let Some(app_key) = approvals.approve
                    {
                        return InboxCommand::ApproveWaiting {
                            server,
                            pane: it.pane,
                            state_since_ms: it.status.state_since_ms,
                            expected_kind: it.status.kind,
                            key: app_key,
                        };
                    }
                    if utf8 == Some("n")
                        && let Some(deny_key) = approvals.deny
                    {
                        return InboxCommand::DenyWaiting {
                            server,
                            pane: it.pane,
                            state_since_ms: it.status.state_since_ms,
                            expected_kind: it.status.kind,
                            key: deny_key,
                        };
                    }
                    if utf8 == Some("r") {
                        self.mode = InboxInputMode::ReplyWaiting {
                            server,
                            pane: it.pane,
                            state_since_ms: it.status.state_since_ms,
                        };
                        return InboxCommand::Redraw;
                    }
                    // Direct single-key answers (`1`–`9`, `y`) just like the sidebar preview.
                    if let Some(ch) = utf8.and_then(|t| {
                        let mut cs = t.chars();
                        cs.next().filter(|_| cs.next().is_none())
                    }) && (matches!(ch, '1'..='9') || ch == 'y')
                    {
                        return InboxCommand::ReplyWaitingKey {
                            server,
                            pane: it.pane,
                            state_since_ms: it.status.state_since_ms,
                        };
                    }
                }
                InboxCommand::None
            }
            InboxItem::Question(q) => {
                if plain && matches!(utf8, Some("d") | Some("x")) {
                    return InboxCommand::DismissQuestion { server, id: q.id };
                }
                // Cycle fixed options with Tab / Left / Right / h / l.
                if !q.options.is_empty() {
                    if key == Key::Tab || key == Key::ArrowRight || (plain && utf8 == Some("l")) {
                        self.selected_option = (self.selected_option + 1) % q.options.len();
                        return InboxCommand::Redraw;
                    }
                    if key == Key::ArrowLeft || (plain && utf8 == Some("h")) {
                        self.selected_option = if self.selected_option == 0 {
                            q.options.len() - 1
                        } else {
                            self.selected_option - 1
                        };
                        return InboxCommand::Redraw;
                    }
                    // Direct 1-9 option pick.
                    if plain
                        && let Some(digit) = utf8.and_then(|t| {
                            let mut cs = t.chars();
                            let c = cs.next()?;
                            cs.next().is_none().then_some(c)
                        })
                        && let Some(n) = digit.to_digit(10)
                        && n >= 1
                    {
                        let idx = (n - 1) as usize;
                        if let Some(opt) = q.options.get(idx) {
                            return InboxCommand::AnswerQuestion {
                                server,
                                id: q.id,
                                value: opt.value.clone(),
                                option_index: Some(idx),
                            };
                        }
                    }
                }
                if key == Key::Enter || key == Key::NumpadEnter {
                    if let Some(opt) = q.options.get(self.selected_option) {
                        return InboxCommand::AnswerQuestion {
                            server,
                            id: q.id,
                            value: opt.value.clone(),
                            option_index: Some(self.selected_option),
                        };
                    }
                    self.mode = InboxInputMode::AnswerText {
                        server,
                        question_id: q.id,
                        field: TextField::default(),
                    };
                    return InboxCommand::Redraw;
                }
                if plain && utf8 == Some("r") && (q.options.is_empty() || q.allow_custom) {
                    self.mode = InboxInputMode::AnswerText {
                        server,
                        question_id: q.id,
                        field: TextField::default(),
                    };
                    return InboxCommand::Redraw;
                }
                InboxCommand::None
            }
            InboxItem::Mail(m) => {
                if plain && matches!(utf8, Some("d") | Some("x")) {
                    return InboxCommand::DismissMail { server, id: m.id };
                }
                if plain && utf8 == Some("r") {
                    self.mode = InboxInputMode::ReplyMail {
                        server,
                        mail_id: m.id,
                        to_pane: m.from_pane,
                        field: TextField::default(),
                    };
                    return InboxCommand::Redraw;
                }
                if key == Key::Enter || key == Key::NumpadEnter {
                    if let Some((session_name, pane)) = InboxItem::Mail(m.clone()).jump_target() {
                        return InboxCommand::JumpToPane {
                            server,
                            session_name,
                            pane,
                        };
                    }
                    if !m.read {
                        return InboxCommand::MarkMailRead { server, id: m.id };
                    }
                }
                InboxCommand::None
            }
        }
    }

    fn handle_text_input_key(
        &mut self,
        key: Key,
        utf8: Option<&str>,
        mods: &InputMods,
    ) -> InboxCommand {
        if key == Key::Escape {
            self.mode = InboxInputMode::Browse;
            return InboxCommand::Redraw;
        }
        if key == Key::Enter || key == Key::NumpadEnter {
            match std::mem::replace(&mut self.mode, InboxInputMode::Browse) {
                InboxInputMode::AnswerText {
                    server,
                    question_id,
                    field,
                } => {
                    let trimmed = field.value.trim().to_string();
                    if trimmed.is_empty() {
                        self.mode = InboxInputMode::AnswerText {
                            server,
                            question_id,
                            field,
                        };
                        return InboxCommand::Redraw;
                    }
                    return InboxCommand::AnswerQuestion {
                        server,
                        id: question_id,
                        value: trimmed,
                        option_index: None,
                    };
                }
                InboxInputMode::ReplyMail {
                    server,
                    mail_id,
                    to_pane,
                    field,
                } => {
                    let trimmed = field.value.trim().to_string();
                    if trimmed.is_empty() {
                        self.mode = InboxInputMode::ReplyMail {
                            server,
                            mail_id,
                            to_pane,
                            field,
                        };
                        return InboxCommand::Redraw;
                    }
                    return InboxCommand::SendMailReply {
                        server,
                        reply_to: mail_id,
                        to_pane,
                        body: trimmed,
                    };
                }
                other => {
                    self.mode = other;
                    return InboxCommand::None;
                }
            }
        }

        let field = match &mut self.mode {
            InboxInputMode::AnswerText { field, .. } | InboxInputMode::ReplyMail { field, .. } => {
                field
            }
            _ => return InboxCommand::None,
        };

        let changed = if mods.ctrl {
            match key {
                Key::KeyU => field.clear(),
                Key::KeyK => field.kill_to_end(),
                Key::KeyW => field.delete_word_back(),
                Key::KeyA => field.home(),
                Key::KeyE => field.end(),
                _ => false,
            }
        } else {
            match key {
                Key::Backspace => field.backspace(),
                Key::Delete => field.delete(),
                Key::ArrowLeft => field.move_left(),
                Key::ArrowRight => field.move_right(),
                Key::Home => field.home(),
                Key::End => field.end(),
                _ => utf8.is_some_and(|t| field.insert_str(t, MAX_REPLY_CHARS)),
            }
        };

        if changed {
            InboxCommand::Redraw
        } else {
            InboxCommand::None
        }
    }

    /// Footer legend tailored to the current item and input mode.
    pub fn footer_hint(&self, config: &Config) -> String {
        match &self.mode {
            InboxInputMode::ReplyWaiting { .. } => {
                "REPLY MODE: keys go to waiting agent · Esc back".to_string()
            }
            InboxInputMode::AnswerText { .. } => {
                "Type answer · Enter submit (verified) · Esc cancel".to_string()
            }
            InboxInputMode::ReplyMail { .. } => {
                "Type reply · Enter send (verified) · Esc cancel".to_string()
            }
            InboxInputMode::Browse => match self.selected_item() {
                None => "Inbox is empty · Esc close".to_string(),
                Some(InboxItem::Attention(it)) if it.status.state == WireAgentState::Waiting => {
                    let approvals = approval_keys(&it.status, config);
                    let mut parts = Vec::new();
                    if let Some(k) = approvals.approve {
                        parts.push(format!("a:approve({})", k.display_label()));
                    }
                    if let Some(k) = approvals.deny {
                        parts.push(format!("n:deny({})", k.display_label()));
                    }
                    parts.push("1-9/y:key".to_string());
                    parts.push("r:type".to_string());
                    parts.push("Enter:jump".to_string());
                    parts.push("Esc:close".to_string());
                    parts.join(" · ")
                }
                Some(InboxItem::Attention(_)) => {
                    "j/k:select · Enter:jump to pane · Esc:close".to_string()
                }
                Some(InboxItem::Question(q)) if !q.options.is_empty() => {
                    let mut parts = vec!["1-9/Enter:pick".to_string(), "←/→:option".to_string()];
                    if q.allow_custom {
                        parts.push("r:custom".to_string());
                    }
                    if q.pane.is_some() {
                        parts.push("g:jump".to_string());
                    }
                    parts.push("d:dismiss".to_string());
                    parts.push("Esc:close".to_string());
                    parts.join(" · ")
                }
                Some(InboxItem::Question(q)) => {
                    let mut parts = vec!["Enter/r:answer".to_string()];
                    if q.pane.is_some() {
                        parts.push("g:jump".to_string());
                    }
                    parts.push("d:dismiss".to_string());
                    parts.push("Esc:close".to_string());
                    parts.join(" · ")
                }
                Some(InboxItem::Mail(_)) => {
                    "r:reply · d:dismiss · Enter:jump · Esc:close".to_string()
                }
            },
        }
    }
}

/// The keys that approve and deny what a waiting agent asks. They answer a request for permission:
/// in a question of its own the same keys pick one of the answers.
fn approval_keys(status: &WireAgentStatus, config: &Config) -> ApprovalKeys {
    match status.kind {
        None | Some(WireBlockedKind::Permission) => config.approval_keys(status.app.as_deref()),
        Some(WireBlockedKind::Question | WireBlockedKind::Auth) => ApprovalKeys::default(),
    }
}

/// Compact one-line summary for a mail item's kind/delivery tags.
pub fn mail_badge(m: &WireMailMessage) -> &'static str {
    match m.kind {
        WireMailKind::Question => "? MAIL",
        WireMailKind::Reply => "↩ MAIL",
        WireMailKind::Message => "✉ MAIL",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{SessionId, TabId, WirePickOption};

    fn sample_waiting(pane: u64, app: &str, since: u64) -> AttentionItem {
        AttentionItem {
            session: SessionId(1),
            session_name: "work".to_string(),
            tab: TabId(1),
            tab_slot: 1,
            tab_name: "agent".to_string(),
            pane: PaneId(pane),
            status: WireAgentStatus {
                state: WireAgentState::Waiting,
                kind: Some(WireBlockedKind::Permission),
                progress: None,
                app: Some(app.to_string()),
                title: Some("Bash".to_string()),
                message: "approve?".to_string(),
                id: None,
                updated_at_ms: since,
                state_since_ms: since,
                quiet_since_ms: None,
            },
        }
    }

    #[test]
    fn sorts_waiting_questions_error_mail_done_and_handles_one_key_approval() {
        let mut inbox = InboxState::new();
        let mut done = sample_waiting(9, "codex", 10);
        done.status.state = WireAgentState::Done;
        done.status.kind = None;

        let q = WireHumanQuestion {
            id: QuestionId(3),
            pane: Some(PaneId(4)),
            session: Some(SessionId(1)),
            session_name: Some("work".to_string()),
            tab_name: Some("feat".to_string()),
            app: Some("claude-code".to_string()),
            title: Some("Schema".to_string()),
            question: "Use SQLite or Postgres?".to_string(),
            options: vec![
                WirePickOption {
                    value: "sqlite".to_string(),
                    label: "SQLite".to_string(),
                    detail: None,
                },
                WirePickOption {
                    value: "postgres".to_string(),
                    label: "Postgres".to_string(),
                    detail: None,
                },
            ],
            allow_custom: false,
            created_at_ms: 50,
        };

        let snap = WireInboxSnapshot {
            attention: vec![done, sample_waiting(2, "claude-code", 100)],
            questions: vec![q],
            mail: vec![],
        };
        inbox.apply_snapshots([(ServerId::HOME, None, &snap)]);

        assert_eq!(inbox.items.len(), 3);
        assert_eq!(inbox.items[0].item.key(), InboxKey::Attention(PaneId(2)));
        assert_eq!(inbox.items[1].item.key(), InboxKey::Question(QuestionId(3)));
        assert_eq!(inbox.items[2].item.key(), InboxKey::Attention(PaneId(9)));

        let cfg = Config::default();
        let mods = InputMods::default();
        // Press `a` on highlighted claude-code permission prompt -> one-key approve `'1'`.
        assert_eq!(
            inbox.handle_key(Key::KeyA, Some("a"), &mods, &cfg),
            InboxCommand::ApproveWaiting {
                server: ServerId::HOME,
                pane: PaneId(2),
                state_since_ms: 100,
                expected_kind: Some(WireBlockedKind::Permission),
                key: ApprovalKey::Char('1'),
            }
        );

        // Move down to the queued question and press `2` -> picks option index 1 (`postgres`).
        assert_eq!(
            inbox.handle_key(Key::KeyJ, Some("j"), &mods, &cfg),
            InboxCommand::Redraw
        );
        assert_eq!(
            inbox.handle_key(Key::Digit2, Some("2"), &mods, &cfg),
            InboxCommand::AnswerQuestion {
                server: ServerId::HOME,
                id: QuestionId(3),
                value: "postgres".to_string(),
                option_index: Some(1),
            }
        );
    }

    #[test]
    fn only_a_request_for_permission_can_be_approved_or_denied() {
        let cfg = Config::default();
        let mods = InputMods::default();
        for (kind, can) in [
            (Some(WireBlockedKind::Permission), true),
            // An agent that does not say what it waits for.
            (None, true),
            (Some(WireBlockedKind::Question), false),
            (Some(WireBlockedKind::Auth), false),
        ] {
            let mut waiting = sample_waiting(2, "claude-code", 100);
            waiting.status.kind = kind;
            let snap = WireInboxSnapshot {
                attention: vec![waiting],
                questions: vec![],
                mail: vec![],
            };
            let mut inbox = InboxState::new();
            inbox.apply_snapshots([(ServerId::HOME, None, &snap)]);
            for (key, text) in [(Key::KeyA, "a"), (Key::KeyN, "n")] {
                let got = inbox.handle_key(key, Some(text), &mods, &cfg);
                assert_eq!(got != InboxCommand::None, can, "{kind:?} {text}: {got:?}");
            }
            let hint = inbox.footer_hint(&cfg);
            assert_eq!(hint.contains("approve"), can, "{kind:?}: {hint}");
            assert_eq!(hint.contains("deny"), can, "{kind:?}: {hint}");
            assert!(hint.contains("1-9/y:key"), "{kind:?}: {hint}");
        }
    }

    #[test]
    fn a_long_question_scrolls_and_the_selected_option_stays_in_sight() {
        // Everything fits.
        let all = lay_out_detail(8, 3, 2, 0, 5);
        assert_eq!((all.text, all.options, all.max_scroll), (0..3, 0..2, 0));
        // 20 lines and 6 rows of options in 8 rows.
        let some = lay_out_detail(8, 20, 6, 5, 99);
        assert_eq!(
            (some.text, some.options, some.max_scroll),
            (16..20, 2..6, 16)
        );
        // One row in all goes to the options.
        let one = lay_out_detail(1, 20, 6, 3, 0);
        assert_eq!((one.text, one.options), (0..0, 3..4));
        let no_options = lay_out_detail(8, 20, 0, 0, 2);
        assert_eq!((no_options.text, no_options.max_scroll), (2..10, 12));
        assert_eq!(
            flow_in_rows([4, 5, 3, 12, 2], 10),
            [(0, 0), (0, 5), (1, 0), (2, 0), (3, 0)]
        );

        let mut inbox = InboxState::new();
        inbox.detail_room = DetailRoom {
            lines: 4,
            max_scroll: 5,
        };
        let press = |inbox: &mut InboxState, key| {
            let mods = InputMods::default();
            assert!(inbox.repeats(key, None, &mods));
            inbox.handle_key(key, None, &mods, &Config::default());
            inbox.scroll
        };
        assert_eq!(press(&mut inbox, Key::PageDown), 3);
        assert_eq!(press(&mut inbox, Key::PageDown), 5);
        assert_eq!(press(&mut inbox, Key::PageUp), 2);
        // Also while the answer is typed, which stays as it is.
        inbox.mode = InboxInputMode::AnswerText {
            server: ServerId::HOME,
            question_id: QuestionId(1),
            field: TextField::default(),
        };
        assert_eq!(press(&mut inbox, Key::PageUp), 0);
        assert!(matches!(inbox.mode, InboxInputMode::AnswerText { .. }));
    }

    /// Pane 2 waits on two machines: each item keeps its server, the selection stays on the one
    /// it was on when the other's snapshot changes, and what is done with it goes to its server.
    #[test]
    fn items_of_two_servers_with_the_same_pane_keep_their_server() {
        let remote = ServerId(1);
        let home_snap = WireInboxSnapshot {
            attention: vec![sample_waiting(2, "claude-code", 100)],
            questions: vec![],
            mail: vec![],
        };
        let remote_snap = WireInboxSnapshot {
            attention: vec![sample_waiting(2, "codex", 50)],
            questions: vec![],
            mail: vec![],
        };
        let mut inbox = InboxState::new();
        inbox.apply_snapshots([
            (ServerId::HOME, None, &home_snap),
            (remote, Some("box"), &remote_snap),
        ]);
        // Oldest first: the remote one waited longer.
        assert_eq!(inbox.items[0].server, remote);
        assert_eq!(inbox.items[0].host.as_deref(), Some("box"));
        assert_eq!(inbox.items[1].server, ServerId::HOME);

        let cfg = Config::default();
        let mods = InputMods::default();
        inbox.handle_key(Key::KeyJ, Some("j"), &mods, &cfg);
        assert_eq!(
            inbox.selected_entry().map(|e| e.server),
            Some(ServerId::HOME)
        );
        // The remote agent's prompt moves on; the home one stays selected.
        let mut moved = remote_snap.clone();
        moved.attention[0].status.state_since_ms = 500;
        inbox.apply_snapshots([
            (ServerId::HOME, None, &home_snap),
            (remote, Some("box"), &moved),
        ]);
        assert_eq!(
            inbox.selected_entry().map(|e| e.server),
            Some(ServerId::HOME)
        );

        // A preview captured from the other server's pane 2 is not this one's.
        inbox.set_preview(remote, PaneId(2), "elsewhere");
        assert_eq!(inbox.preview, None);
        inbox.set_preview(ServerId::HOME, PaneId(2), "here");
        assert_eq!(
            inbox.preview,
            Some(((ServerId::HOME, PaneId(2)), vec!["here".to_string()]))
        );

        // Reply mode ends when its own server's prompt goes, not the other's.
        inbox.handle_key(Key::KeyR, Some("r"), &mods, &cfg);
        assert!(
            matches!(inbox.mode, InboxInputMode::ReplyWaiting { server, .. } if server == ServerId::HOME)
        );
        inbox.apply_snapshots([(ServerId::HOME, None, &home_snap)]);
        assert!(matches!(inbox.mode, InboxInputMode::ReplyWaiting { .. }));
        assert_eq!(
            inbox.handle_key(Key::KeyY, Some("y"), &mods, &cfg),
            InboxCommand::ReplyWaitingKey {
                server: ServerId::HOME,
                pane: PaneId(2),
                state_since_ms: 100,
            }
        );
        inbox.apply_snapshots([(remote, Some("box"), &remote_snap)]);
        assert_eq!(inbox.mode, InboxInputMode::Browse);
    }

    /// The question goes away in the middle of the answer: the rest of the typing must not
    /// approve the agent that is selected instead.
    #[test]
    fn typing_goes_nowhere_when_what_it_answered_is_gone() {
        let question = WireHumanQuestion {
            id: QuestionId(3),
            pane: Some(PaneId(4)),
            session: None,
            session_name: None,
            tab_name: None,
            app: None,
            title: None,
            question: "Name?".to_string(),
            options: vec![],
            allow_custom: true,
            created_at_ms: 500,
        };
        let mut snap = WireInboxSnapshot {
            attention: vec![sample_waiting(2, "claude-code", 100)],
            questions: vec![question],
            mail: vec![],
        };
        let mut inbox = InboxState::new();
        assert!(inbox.apply_snapshots([(ServerId::HOME, None, &snap)]));
        let (cfg, mods) = (Config::default(), InputMods::default());
        inbox.select_index(1);
        inbox.handle_key(Key::Enter, None, &mods, &cfg);
        assert!(matches!(inbox.mode, InboxInputMode::AnswerText { .. }));
        inbox.handle_key(Key::KeyB, Some("b"), &mods, &cfg);

        snap.questions.clear();
        assert!(!inbox.apply_snapshots([(ServerId::HOME, None, &snap)]));
        for (key, text) in [(Key::KeyA, "a"), (Key::KeyN, "n"), (Key::KeyQ, "q")] {
            assert_eq!(
                inbox.handle_key(key, Some(text), &mods, &cfg),
                InboxCommand::None
            );
        }
        // After a pause the keys act on the selected item again.
        inbox.settle_until = Some(Instant::now());
        assert!(matches!(
            inbox.handle_key(Key::KeyA, Some("a"), &mods, &cfg),
            InboxCommand::ApproveWaiting { .. }
        ));

        // Holding a key moves through the list, and does not approve all of it.
        assert!(inbox.repeats(Key::KeyJ, Some("j"), &mods));
        for (key, text) in [(Key::KeyA, "a"), (Key::KeyD, "d"), (Key::Enter, "\r")] {
            assert!(!inbox.repeats(key, Some(text), &mods));
        }
    }
}
