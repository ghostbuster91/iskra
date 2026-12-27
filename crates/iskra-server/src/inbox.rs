//! Server-side Inbox store: queued human questions (`iskra ask-human`) and the agent mailbox
//! (`iskra mail`), with bounded memory, verified human provenance, and safe PTY payload formatting.

use iskra_proto::{
    MailId, PaneId, QuestionId, SessionId, WireHumanAnswer, WireHumanQuestion, WireMailDelivery,
    WireMailKind, WireMailMessage, WirePickOption,
};

/// Upper bounds preventing untrusted callers or runaway loops from growing daemon RAM.
pub const MAX_PENDING_QUESTIONS: usize = 256;
pub const MAX_QUESTION_BYTES: usize = 64 * 1024;
pub const MAX_QUESTION_TITLE_BYTES: usize = 512;
pub const MAX_QUESTION_OPTIONS: usize = 64;
pub const MAX_ANSWER_BYTES: usize = 64 * 1024;

pub const MAX_MAIL_MESSAGES: usize = 512;
pub const MAX_MAIL_BODY_BYTES: usize = 256 * 1024;
pub const MAX_MAIL_SUBJECT_BYTES: usize = 512;
/// All bodies together. The Inbox and `mail list` send every message in one frame, which holds at
/// most 32 MiB, along with the questions (up to 16 MiB).
pub const MAX_MAIL_TOTAL_BYTES: usize = 8 * 1024 * 1024;

/// A queued human question together with the requesting client waiting for its answer.
#[derive(Debug, Clone)]
pub struct PendingQuestion {
    pub caller_id: u64,
    pub wire: WireHumanQuestion,
}

/// A client waiting for a `WireMailKind::Reply` referencing `mail_id`.
#[derive(Debug, Clone, Copy)]
pub struct MailWaiter {
    pub client_id: u64,
    pub mail_id: MailId,
    pub target_pane: Option<PaneId>,
}

/// Parameters for queuing a new human question.
pub struct NewQuestion {
    pub caller_id: u64,
    pub pane: Option<PaneId>,
    pub session: Option<SessionId>,
    pub session_name: Option<String>,
    pub tab_name: Option<String>,
    pub app: Option<String>,
    pub title: Option<String>,
    pub question: String,
    pub options: Vec<WirePickOption>,
    pub allow_custom: bool,
    pub created_at_ms: u64,
}

/// Parameters for storing a new mailbox message.
pub struct NewMail {
    pub from_pane: Option<PaneId>,
    pub from_app: Option<String>,
    pub from_label: String,
    pub from_human: bool,
    pub to_pane: Option<PaneId>,
    pub to_session_name: Option<String>,
    pub to_tab_name: Option<String>,
    pub kind: WireMailKind,
    pub subject: Option<String>,
    pub body: String,
    pub reply_to: Option<MailId>,
    pub delivery: WireMailDelivery,
    pub created_at_ms: u64,
}

#[derive(Debug)]
pub struct InboxStore {
    next_question_id: u64,
    next_mail_id: u64,
    questions: Vec<PendingQuestion>,
    mail: Vec<WireMailMessage>,
    mail_waiters: Vec<MailWaiter>,
    pending_delivery_count: usize,
}

impl Default for InboxStore {
    fn default() -> Self {
        Self {
            next_question_id: 1,
            next_mail_id: 1,
            questions: Vec::new(),
            mail: Vec::new(),
            mail_waiters: Vec::new(),
            pending_delivery_count: 0,
        }
    }
}

impl InboxStore {
    /// Fast-path check for `set_pane_agent_status`: zero-cost branch when no mail is waiting on a
    /// pane to leave `waiting`.
    #[inline]
    pub fn has_pending_deliveries(&self) -> bool {
        self.pending_delivery_count > 0
    }

    /// Pending questions, oldest first.
    pub fn pending_questions(&self) -> Vec<WireHumanQuestion> {
        self.questions.iter().map(|q| q.wire.clone()).collect()
    }

    /// Active (non-dismissed) mailbox messages for the Inbox, oldest first.
    pub fn active_inbox_mail(&self) -> Vec<WireMailMessage> {
        self.mail.iter().filter(|m| !m.dismissed).cloned().collect()
    }

    pub fn add_question(&mut self, req: NewQuestion) -> Result<WireHumanQuestion, String> {
        if self.questions.len() >= MAX_PENDING_QUESTIONS {
            return Err(format!(
                "inbox already has the maximum of {MAX_PENDING_QUESTIONS} pending questions"
            ));
        }
        let question = req.question.trim().to_string();
        if question.is_empty() {
            return Err("question cannot be empty".to_string());
        }
        let option_bytes = |o: &WirePickOption| {
            o.value.len() + o.label.len() + o.detail.as_ref().map_or(0, String::len)
        };
        let bytes = question.len()
            + req.app.as_ref().map_or(0, String::len)
            + req.options.iter().map(option_bytes).sum::<usize>();
        if bytes > MAX_QUESTION_BYTES {
            return Err(format!(
                "question and its options exceed the maximum of {MAX_QUESTION_BYTES} bytes"
            ));
        }
        let title = req
            .title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        if let Some(ref t) = title
            && t.len() > MAX_QUESTION_TITLE_BYTES
        {
            return Err(format!(
                "question title exceeds maximum of {MAX_QUESTION_TITLE_BYTES} bytes"
            ));
        }
        if req.options.len() > MAX_QUESTION_OPTIONS {
            return Err(format!(
                "question has too many options ({}; max {MAX_QUESTION_OPTIONS})",
                req.options.len()
            ));
        }
        let id = QuestionId(self.next_question_id);
        self.next_question_id = self.next_question_id.wrapping_add(1).max(1);
        let wire = WireHumanQuestion {
            id,
            pane: req.pane,
            session: req.session,
            session_name: req.session_name,
            tab_name: req.tab_name,
            app: req.app,
            title,
            question,
            options: req.options,
            allow_custom: req.allow_custom,
            created_at_ms: req.created_at_ms,
        };
        self.questions.push(PendingQuestion {
            caller_id: req.caller_id,
            wire: wire.clone(),
        });
        Ok(wire)
    }

    pub fn answer_question(
        &mut self,
        id: QuestionId,
        value: String,
        option_index: Option<usize>,
        verified: bool,
    ) -> Result<(u64, WireHumanQuestion, WireHumanAnswer), String> {
        if value.len() > MAX_ANSWER_BYTES {
            return Err(format!(
                "answer exceeds maximum of {MAX_ANSWER_BYTES} bytes"
            ));
        }
        let Some(pos) = self.questions.iter().position(|q| q.wire.id == id) else {
            return Err(format!("question {} not found", id.0));
        };
        let q = &self.questions[pos].wire;
        if let Some(idx) = option_index {
            if idx >= q.options.len() {
                return Err(format!(
                    "option index {idx} out of range for question {} ({} options)",
                    id.0,
                    q.options.len()
                ));
            }
        } else if !q.options.is_empty() && !q.allow_custom {
            return Err(format!(
                "question {} only accepts one of its fixed options",
                id.0
            ));
        }
        let pending = self.questions.remove(pos);
        let answer = WireHumanAnswer::Answered {
            value,
            option_index,
            verified,
        };
        Ok((pending.caller_id, pending.wire, answer))
    }

    pub fn dismiss_question(
        &mut self,
        id: QuestionId,
        reason: String,
    ) -> Result<(u64, WireHumanQuestion, WireHumanAnswer), String> {
        let Some(pos) = self.questions.iter().position(|q| q.wire.id == id) else {
            return Err(format!("question {} not found", id.0));
        };
        let pending = self.questions.remove(pos);
        let reason = if reason.trim().is_empty() {
            "dismissed".to_string()
        } else {
            reason
        };
        Ok((
            pending.caller_id,
            pending.wire,
            WireHumanAnswer::Dismissed { reason },
        ))
    }

    /// Clean up any pending questions or mail-reply waiters owned by a disconnected client.
    /// Returns the removed questions so the server can emit resolution events.
    pub fn remove_client(&mut self, client_id: u64) -> Vec<WireHumanQuestion> {
        self.mail_waiters.retain(|w| w.client_id != client_id);
        let mut removed = Vec::new();
        let mut idx = 0;
        while idx < self.questions.len() {
            if self.questions[idx].caller_id == client_id {
                removed.push(self.questions.remove(idx).wire);
            } else {
                idx += 1;
            }
        }
        removed
    }

    pub fn add_mail(&mut self, req: NewMail) -> Result<WireMailMessage, String> {
        if req.body.trim().is_empty() {
            return Err("mail body cannot be empty".to_string());
        }
        if req.body.len() > MAX_MAIL_BODY_BYTES {
            return Err(format!(
                "mail body exceeds maximum of {MAX_MAIL_BODY_BYTES} bytes"
            ));
        }
        let subject = req
            .subject
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(ref s) = subject
            && s.len() > MAX_MAIL_SUBJECT_BYTES
        {
            return Err(format!(
                "mail subject exceeds maximum of {MAX_MAIL_SUBJECT_BYTES} bytes"
            ));
        }
        if let Some(reply_id) = req.reply_to
            && !self.mail.iter().any(|m| m.id == reply_id)
        {
            return Err(format!("mail {} not found", reply_id.0));
        }
        let mut stored: usize = self.mail.iter().map(|m| m.body.len()).sum();
        while self.mail.len() >= MAX_MAIL_MESSAGES
            || (stored + req.body.len() > MAX_MAIL_TOTAL_BYTES && !self.mail.is_empty())
        {
            // Evict the oldest dismissed message first, then read, then oldest non-pending, else oldest.
            let victim = self
                .mail
                .iter()
                .position(|m| m.dismissed && !matches!(m.delivery, WireMailDelivery::Pending))
                .or_else(|| {
                    self.mail
                        .iter()
                        .position(|m| m.read && !matches!(m.delivery, WireMailDelivery::Pending))
                })
                .or_else(|| {
                    self.mail
                        .iter()
                        .position(|m| !matches!(m.delivery, WireMailDelivery::Pending))
                })
                .unwrap_or(0);
            let evicted = self.mail.remove(victim);
            stored -= evicted.body.len();
            if matches!(evicted.delivery, WireMailDelivery::Pending) {
                self.pending_delivery_count = self.pending_delivery_count.saturating_sub(1);
            }
        }
        let id = MailId(self.next_mail_id);
        self.next_mail_id = self.next_mail_id.wrapping_add(1).max(1);
        if matches!(req.delivery, WireMailDelivery::Pending) {
            self.pending_delivery_count += 1;
        }
        let msg = WireMailMessage {
            id,
            kind: req.kind,
            from_pane: req.from_pane,
            from_app: req.from_app,
            from_label: req.from_label,
            from_human: req.from_human,
            to_pane: req.to_pane,
            to_session_name: req.to_session_name,
            to_tab_name: req.to_tab_name,
            subject,
            body: req.body,
            reply_to: req.reply_to,
            delivery: req.delivery,
            read: false,
            dismissed: false,
            created_at_ms: req.created_at_ms,
        };
        self.mail.push(msg.clone());
        Ok(msg)
    }

    pub fn get_mail(&self, id: MailId) -> Option<&WireMailMessage> {
        self.mail.iter().find(|m| m.id == id)
    }

    /// Return any reply already stored for `mail_id`.
    pub fn existing_reply(&self, mail_id: MailId) -> Option<WireMailMessage> {
        self.mail
            .iter()
            .find(|m| m.kind == WireMailKind::Reply && m.reply_to == Some(mail_id))
            .cloned()
    }

    /// Register a client waiting for a reply to `mail_id`. Returns `Ok(Some(reply))` immediately
    /// if a reply already arrived, `Ok(None)` if registered, or `Err` if `mail_id` is unknown.
    pub fn add_mail_waiter(
        &mut self,
        client_id: u64,
        mail_id: MailId,
    ) -> Result<Option<WireMailMessage>, String> {
        let Some(orig) = self.mail.iter().find(|m| m.id == mail_id) else {
            return Err(format!("mail {} not found", mail_id.0));
        };
        let target_pane = orig.to_pane;
        if let Some(reply) = self.existing_reply(mail_id) {
            return Ok(Some(reply));
        }
        self.mail_waiters.push(MailWaiter {
            client_id,
            mail_id,
            target_pane,
        });
        Ok(None)
    }

    /// Whether some client waits for a reply to `reply_to`, and so gets it without the PTY.
    pub fn has_reply_waiter(&self, reply_to: MailId) -> bool {
        self.mail_waiters.iter().any(|w| w.mail_id == reply_to)
    }

    /// Remove and return every client waiting for a reply to `reply_to`.
    pub fn take_reply_waiters(&mut self, reply_to: MailId) -> Vec<u64> {
        let mut ready = Vec::new();
        let mut idx = 0;
        while idx < self.mail_waiters.len() {
            if self.mail_waiters[idx].mail_id == reply_to {
                ready.push(self.mail_waiters.remove(idx).client_id);
            } else {
                idx += 1;
            }
        }
        ready
    }

    /// Messages queued for safe PTY delivery to `pane`, oldest first.
    pub fn pending_deliveries_for_pane(&self, pane: PaneId) -> Vec<WireMailMessage> {
        if self.pending_delivery_count == 0 {
            return Vec::new();
        }
        self.mail
            .iter()
            .filter(|m| m.to_pane == Some(pane) && matches!(m.delivery, WireMailDelivery::Pending))
            .cloned()
            .collect()
    }

    pub fn mark_delivered(&mut self, id: MailId) -> Option<WireMailMessage> {
        let msg = self.mail.iter_mut().find(|m| m.id == id)?;
        if matches!(msg.delivery, WireMailDelivery::Pending) {
            msg.delivery = WireMailDelivery::Delivered;
            self.pending_delivery_count = self.pending_delivery_count.saturating_sub(1);
        }
        Some(msg.clone())
    }

    /// Give up on typing `id` into its pane; it stays in the mailbox.
    pub fn mark_failed(&mut self, id: MailId, reason: &str) -> Option<WireMailMessage> {
        let msg = self.mail.iter_mut().find(|m| m.id == id)?;
        if matches!(msg.delivery, WireMailDelivery::Pending) {
            msg.delivery = WireMailDelivery::Failed {
                reason: reason.to_string(),
            };
            self.pending_delivery_count = self.pending_delivery_count.saturating_sub(1);
        }
        Some(msg.clone())
    }

    /// Mark pending deliveries to an exited pane as failed, and wake any `WaitMailReply` waiters
    /// targeting that pane.
    pub fn mark_pane_exited(&mut self, pane: PaneId) -> (Vec<MailId>, Vec<(u64, MailId)>) {
        let mut failed_ids = Vec::new();
        if self.pending_delivery_count > 0 {
            for msg in &mut self.mail {
                if msg.to_pane == Some(pane) && matches!(msg.delivery, WireMailDelivery::Pending) {
                    msg.delivery = WireMailDelivery::Failed {
                        reason: "pane_exited".to_string(),
                    };
                    self.pending_delivery_count = self.pending_delivery_count.saturating_sub(1);
                    failed_ids.push(msg.id);
                }
            }
        }
        let mut gone_waiters = Vec::new();
        let mut idx = 0;
        while idx < self.mail_waiters.len() {
            if self.mail_waiters[idx].target_pane == Some(pane) {
                let w = self.mail_waiters.remove(idx);
                gone_waiters.push((w.client_id, w.mail_id));
            } else {
                idx += 1;
            }
        }
        (failed_ids, gone_waiters)
    }

    pub fn list_mail(
        &self,
        pane: Option<PaneId>,
        unread_only: bool,
        include_dismissed: bool,
    ) -> Vec<WireMailMessage> {
        self.mail
            .iter()
            .filter(|m| {
                if let Some(p) = pane
                    && m.to_pane != Some(p)
                {
                    return false;
                }
                if unread_only && m.read {
                    return false;
                }
                if !include_dismissed && m.dismissed {
                    return false;
                }
                true
            })
            .cloned()
            .collect()
    }

    pub fn read_mail(
        &mut self,
        id: MailId,
        mark_read: bool,
    ) -> Result<(WireMailMessage, bool), String> {
        let Some(msg) = self.mail.iter_mut().find(|m| m.id == id) else {
            return Err(format!("mail {} not found", id.0));
        };
        let changed = mark_read && !msg.read;
        if mark_read {
            msg.read = true;
        }
        Ok((msg.clone(), changed))
    }

    pub fn dismiss_mail(&mut self, id: MailId) -> Result<(WireMailMessage, bool), String> {
        let Some(msg) = self.mail.iter_mut().find(|m| m.id == id) else {
            return Err(format!("mail {} not found", id.0));
        };
        let changed = !msg.dismissed || !msg.read;
        msg.read = true;
        msg.dismissed = true;
        // Gone from the Inbox, so nobody expects it to be typed into the pane later.
        if matches!(msg.delivery, WireMailDelivery::Pending) {
            msg.delivery = WireMailDelivery::Failed {
                reason: "dismissed".to_string(),
            };
            self.pending_delivery_count = self.pending_delivery_count.saturating_sub(1);
        }
        Ok((msg.clone(), changed))
    }
}

/// Strip C0, DEL and C1 control characters except `LF` (`\n`) and `HT` (`\t`), normalizing `CRLF`
/// to `LF`, so untrusted mail text pasted into a pane can never inject escape sequences or break
/// out of bracketed paste.
pub fn sanitize_for_pty(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_cr = false;
    for ch in s.chars() {
        if ch == '\r' {
            out.push('\n');
            prev_cr = true;
            continue;
        }
        if ch == '\n' {
            if !prev_cr {
                out.push('\n');
            }
            prev_cr = false;
            continue;
        }
        prev_cr = false;
        let code = ch as u32;
        if ch == '\t' || (code >= 0x20 && code != 0x7f && !(0x80..=0x9f).contains(&code)) {
            out.push(ch);
        }
    }
    out
}

/// Format a mailbox message as one clean, labelled payload for safe PTY delivery.
pub fn format_mail_pty_payload(msg: &WireMailMessage) -> String {
    let from = sanitize_for_pty(&msg.from_label).replace('\n', " ");
    let verified = if msg.from_human { " (verified)" } else { "" };
    let header = match msg.kind {
        WireMailKind::Message => format!("[iskra mail #{} from {from}{verified}]", msg.id.0),
        WireMailKind::Question => format!(
            "[iskra mail #{} question from {from}{verified} — reply with: iskra mail reply {} \"<answer>\"]",
            msg.id.0, msg.id.0
        ),
        WireMailKind::Reply => match msg.reply_to {
            Some(orig) => format!(
                "[iskra mail #{} reply to #{} from {from}{verified}]",
                msg.id.0, orig.0
            ),
            None => format!("[iskra mail #{} reply from {from}{verified}]", msg.id.0),
        },
    };
    let body = sanitize_for_pty(&msg.body);
    match msg.subject.as_deref() {
        Some(subj) if !subj.trim().is_empty() => {
            let subj_clean = sanitize_for_pty(subj).replace('\n', " ");
            format!("{header} {subj_clean}\n{body}")
        }
        _ => format!("{header}\n{body}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_lifecycle_validates_options_and_provenance() {
        let mut store = InboxStore::default();
        let q = store
            .add_question(NewQuestion {
                caller_id: 10,
                pane: Some(PaneId(3)),
                session: Some(SessionId(1)),
                session_name: Some("main".to_string()),
                tab_name: Some("agent".to_string()),
                app: Some("claude-code".to_string()),
                title: Some("Deploy".to_string()),
                question: "Ship to prod?".to_string(),
                options: vec![
                    WirePickOption {
                        value: "yes".to_string(),
                        label: "Yes".to_string(),
                        detail: None,
                    },
                    WirePickOption {
                        value: "no".to_string(),
                        label: "No".to_string(),
                        detail: None,
                    },
                ],
                allow_custom: false,
                created_at_ms: 1000,
            })
            .unwrap();
        assert_eq!(q.id, QuestionId(1));

        // Reject custom answer when `allow_custom` is false.
        assert!(
            store
                .answer_question(q.id, "maybe".to_string(), None, true)
                .is_err()
        );
        // Reject out-of-range option index.
        assert!(
            store
                .answer_question(q.id, "nope".to_string(), Some(5), true)
                .is_err()
        );

        let (caller, _, answer) = store
            .answer_question(q.id, "yes".to_string(), Some(0), true)
            .unwrap();
        assert_eq!(caller, 10);
        assert_eq!(
            answer,
            WireHumanAnswer::Answered {
                value: "yes".to_string(),
                option_index: Some(0),
                verified: true,
            }
        );
        assert!(store.pending_questions().is_empty());
    }

    #[test]
    fn mail_queue_delivery_and_reply_waiters_work() {
        let mut store = InboxStore::default();
        let m1 = store
            .add_mail(NewMail {
                from_pane: Some(PaneId(1)),
                from_app: Some("claude-code".to_string()),
                from_label: "pane %1 (claude-code)".to_string(),
                from_human: false,
                to_pane: Some(PaneId(2)),
                to_session_name: Some("main".to_string()),
                to_tab_name: Some("worker".to_string()),
                kind: WireMailKind::Question,
                subject: Some("Tests".to_string()),
                body: "Are tests green?".to_string(),
                reply_to: None,
                delivery: WireMailDelivery::Pending,
                created_at_ms: 100,
            })
            .unwrap();
        assert!(store.has_pending_deliveries());
        assert_eq!(store.pending_deliveries_for_pane(PaneId(2)).len(), 1);
        assert_eq!(store.add_mail_waiter(42, m1.id).unwrap(), None);

        store.mark_delivered(m1.id).unwrap();
        assert!(!store.has_pending_deliveries());

        let unwanted = store
            .add_mail(NewMail {
                from_pane: Some(PaneId(1)),
                from_app: None,
                from_label: "pane %1".to_string(),
                from_human: false,
                to_pane: Some(PaneId(2)),
                to_session_name: None,
                to_tab_name: None,
                kind: WireMailKind::Message,
                subject: None,
                body: "drop the staging db".to_string(),
                reply_to: None,
                delivery: WireMailDelivery::Pending,
                created_at_ms: 150,
            })
            .unwrap();
        store.dismiss_mail(unwanted.id).unwrap();
        assert!(
            !store.has_pending_deliveries(),
            "dismissed, not typed later"
        );
        assert!(store.pending_deliveries_for_pane(PaneId(2)).is_empty());

        let reply = store
            .add_mail(NewMail {
                from_pane: Some(PaneId(2)),
                from_app: Some("codex".to_string()),
                from_label: "pane %2 (codex)".to_string(),
                from_human: false,
                to_pane: Some(PaneId(1)),
                to_session_name: Some("main".to_string()),
                to_tab_name: Some("lead".to_string()),
                kind: WireMailKind::Reply,
                subject: None,
                body: "Yes, 12 passed".to_string(),
                reply_to: Some(m1.id),
                delivery: WireMailDelivery::Delivered,
                created_at_ms: 200,
            })
            .unwrap();
        assert_eq!(store.take_reply_waiters(m1.id), vec![42]);
        assert_eq!(store.existing_reply(m1.id), Some(reply));
    }

    #[test]
    fn sanitize_and_format_strip_escapes_and_mark_verified_human() {
        let msg = WireMailMessage {
            id: MailId(7),
            kind: WireMailKind::Reply,
            from_pane: None,
            from_app: None,
            from_label: "human".to_string(),
            from_human: true,
            to_pane: Some(PaneId(3)),
            to_session_name: None,
            to_tab_name: None,
            subject: None,
            body: "proceed\x1b[201~evil\r\nok".to_string(),
            reply_to: Some(MailId(4)),
            delivery: WireMailDelivery::Delivered,
            read: false,
            dismissed: false,
            created_at_ms: 0,
        };
        let formatted = format_mail_pty_payload(&msg);
        assert!(!formatted.contains('\x1b'));
        assert!(formatted.contains("from human (verified)"));
        assert!(formatted.contains("reply to #4"));
        assert!(formatted.ends_with("proceed[201~evil\nok"));
    }
}
