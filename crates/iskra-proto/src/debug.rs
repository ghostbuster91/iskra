//! `ISKRA_DEBUG_IPC`: message-level logging of the client/server protocol.
//!
//! Logs carry only message names, sizes and a few server-generated details, never payloads, so
//! typed keys, pasted text and screen contents stay out of them. Read once at startup; when unset,
//! every log site is a single branch on a `Copy` enum.

use crate::{ClientMsg, ServerMsg, WireReply, WireRequest};

/// How much protocol traffic `ISKRA_DEBUG_IPC` logs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IpcDebug {
    /// Unset, empty or `0`.
    #[default]
    Off,
    /// Any other value: connections, disconnects with their reason, and every message except the
    /// high-frequency ones (frames, frame acks, key/mouse/scroll input, image data).
    Control,
    /// `all`: every message.
    All,
}

impl IpcDebug {
    /// Read `ISKRA_DEBUG_IPC`.
    pub fn from_env() -> Self {
        Self::parse(std::env::var("ISKRA_DEBUG_IPC").ok().as_deref())
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            None | Some("") | Some("0") => Self::Off,
            Some("all") => Self::All,
            Some(_) => Self::Control,
        }
    }

    /// Whether connection-level events (connect, disconnect, decode errors) are logged.
    #[inline]
    pub fn enabled(self) -> bool {
        self != Self::Off
    }

    /// Whether a message with this frequency class is logged.
    #[inline]
    pub fn logs(self, high_frequency: bool) -> bool {
        match self {
            Self::Off => false,
            Self::Control => !high_frequency,
            Self::All => true,
        }
    }
}

impl ClientMsg {
    /// The variant name, for logs.
    #[inline]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "Hello",
            Self::Inventory => "Inventory",
            Self::Attach { .. } => "Attach",
            Self::Detach { .. } => "Detach",
            Self::ResizeViewport { .. } => "ResizeViewport",
            Self::KeyInput { .. } => "KeyInput",
            Self::MouseInput { .. } => "MouseInput",
            Self::WindowFocus { .. } => "WindowFocus",
            Self::Paste { .. } => "Paste",
            Self::Scroll { .. } => "Scroll",
            Self::ScrollTop { .. } => "ScrollTop",
            Self::ScrollBottom { .. } => "ScrollBottom",
            Self::ScrollToRow { .. } => "ScrollToRow",
            Self::ScrollToRun { .. } => "ScrollToRun",
            Self::SearchScrollback { .. } => "SearchScrollback",
            Self::ExtractRange { .. } => "ExtractRange",
            Self::JumpTo { .. } => "JumpTo",
            Self::QueryCommandOutput { .. } => "QueryCommandOutput",
            Self::QueryHyperlink { .. } => "QueryHyperlink",
            Self::FrameAck { .. } => "FrameAck",
            Self::RequestResync => "RequestResync",
            Self::ListSessions { .. } => "ListSessions",
            Self::KillSession { .. } => "KillSession",
            Self::GetLayout { .. } => "GetLayout",
            Self::NewSession { .. } => "NewSession",
            Self::NewTab { .. } => "NewTab",
            Self::SelectTab { .. } => "SelectTab",
            Self::RenameTab { .. } => "RenameTab",
            Self::SplitPane { .. } => "SplitPane",
            Self::ClosePane { .. } => "ClosePane",
            Self::ToggleZoom { .. } => "ToggleZoom",
            Self::FocusDirection { .. } => "FocusDirection",
            Self::FocusPane { .. } => "FocusPane",
            Self::ResizePane { .. } => "ResizePane",
            Self::OpenPopup { .. } => "OpenPopup",
            Self::ClosePopup { .. } => "ClosePopup",
            Self::SwitchSession { .. } => "SwitchSession",
            Self::GetOverview { .. } => "GetOverview",
            Self::SubscribeOverview { .. } => "SubscribeOverview",
            Self::SubscribeEvents { .. } => "SubscribeEvents",
            Self::SetAgentStatus { .. } => "SetAgentStatus",
            Self::WaitForStatus { .. } => "WaitForStatus",
            Self::CloseTab { .. } => "CloseTab",
            Self::SelectTabById { .. } => "SelectTabById",
            Self::MoveTab { .. } => "MoveTab",
            Self::SwapPane { .. } => "SwapPane",
            Self::SwapPanes { .. } => "SwapPanes",
            Self::EqualizePanes { .. } => "EqualizePanes",
            Self::QueryAttention { .. } => "QueryAttention",
            Self::FindEditor { .. } => "FindEditor",
            Self::ReplyToWaiting { .. } => "ReplyToWaiting",
            Self::SendText { .. } => "SendText",
            Self::CapturePane { .. } => "CapturePane",
            Self::SetTheme { .. } => "SetTheme",
            Self::ReloadConfig { .. } => "ReloadConfig",
            Self::RequestUiPrompt { .. } => "RequestUiPrompt",
            Self::RespondUiPrompt { .. } => "RespondUiPrompt",
            Self::DisplayRefresh { .. } => "DisplayRefresh",
            Self::SetAgentSession { .. } => "SetAgentSession",
            Self::SetTurn { .. } => "SetTurn",
            Self::WatchPane { .. } => "WatchPane",
            Self::ResizeSession { .. } => "ResizeSession",
            Self::Request { .. } => "Request",
            Self::ApplyServerConfig { .. } => "ApplyServerConfig",
            Self::SetSessionCwd { .. } => "SetSessionCwd",
            Self::AskHuman { .. } => "AskHuman",
            Self::WaitMailReply { .. } => "WaitMailReply",
            Self::SetImageEncoding { .. } => "SetImageEncoding",
            Self::HoldView { .. } => "HoldView",
            Self::IdentifyWindow => "IdentifyWindow",
            Self::Leave => "Leave",
            Self::TakeHostRequests => "TakeHostRequests",
            Self::RequestHost { .. } => "RequestHost",
            Self::HostRequestDone { .. } => "HostRequestDone",
            Self::ResendImages => "ResendImages",
            Self::RespondPaneRpc { .. } => "RespondPaneRpc",
            Self::SendKeys { .. } => "SendKeys",
            Self::Wheel { .. } => "Wheel",
            Self::AnswerOpenAsk { .. } => "AnswerOpenAsk",
            Self::MovePane { .. } => "MovePane",
        }
    }

    /// Messages sent many times per second during normal use.
    #[inline]
    pub fn is_high_frequency(&self) -> bool {
        matches!(
            self,
            Self::KeyInput { .. }
                | Self::MouseInput { .. }
                | Self::Scroll { .. }
                | Self::Wheel { .. }
                | Self::FrameAck { .. }
        )
    }

    /// A short, payload-free detail worth logging next to the name, if any.
    pub fn debug_detail(&self) -> Option<String> {
        match self {
            Self::Request { id, request } => Some(format!("id={} {}", id.0, request.name())),
            _ => None,
        }
    }
}

impl WireRequest {
    /// The variant name, for logs.
    #[inline]
    pub fn name(&self) -> &'static str {
        match self {
            Self::ExtractRange { .. } => "ExtractRange",
            Self::SendText { .. } => "SendText",
            Self::ListCommandOutputs { .. } => "ListCommandOutputs",
            Self::ExtractCommandOutput { .. } => "ExtractCommandOutput",
            Self::FindStop { .. } => "FindStop",
            Self::AddNote { .. } => "AddNote",
            Self::DropNotes { .. } => "DropNotes",
            Self::NewSession { .. } => "NewSession",
            Self::NewTab { .. } => "NewTab",
            Self::RenameTab { .. } => "RenameTab",
            Self::CloseTab { .. } => "CloseTab",
            Self::SplitPane { .. } => "SplitPane",
            Self::ClosePane { .. } => "ClosePane",
            Self::FocusPane { .. } => "FocusPane",
            Self::OpenPopup { .. } => "OpenPopup",
            Self::ClosePopup { .. } => "ClosePopup",
            Self::CapturePane { .. } => "CapturePane",
            Self::GetOverview => "GetOverview",
            Self::SetTheme { .. } => "SetTheme",
            Self::SetSessionCwd { .. } => "SetSessionCwd",
            Self::QueryInbox => "QueryInbox",
            Self::AnswerHumanQuestion { .. } => "AnswerHumanQuestion",
            Self::DismissHumanQuestion { .. } => "DismissHumanQuestion",
            Self::SendMail { .. } => "SendMail",
            Self::ListMail { .. } => "ListMail",
            Self::ReadMail { .. } => "ReadMail",
            Self::DismissMail { .. } => "DismissMail",
            Self::LocatePath { .. } => "LocatePath",
            Self::OpenInEditor { .. } => "OpenInEditor",
            Self::SwitchSession { .. } => "SwitchSession",
            Self::SetPaneState { .. } => "SetPaneState",
            Self::GetPaneCaps { .. } => "GetPaneCaps",
            Self::RegisterPaneMethods { .. } => "RegisterPaneMethods",
            Self::UnregisterPaneMethods { .. } => "UnregisterPaneMethods",
            Self::CallPaneMethod { .. } => "CallPaneMethod",
            Self::TakeRestoredAgentSession { .. } => "TakeRestoredAgentSession",
            Self::SearchHistory(_) => "SearchHistory",
            Self::ImportHistory { .. } => "ImportHistory",
            Self::DeleteFromHistory { .. } => "DeleteFromHistory",
            Self::OpenInWindow(_) => "OpenInWindow",
            Self::TakeOpenAsk { .. } => "TakeOpenAsk",
        }
    }
}

impl WireReply {
    /// The variant name, for logs.
    #[inline]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Ok => "Ok",
            Self::Error { .. } => "Error",
            Self::SendRefused { .. } => "SendRefused",
            Self::ExtractedText { .. } => "ExtractedText",
            Self::CommandOutputs { .. } => "CommandOutputs",
            Self::StopRow { .. } => "StopRow",
            Self::PaneCreated { .. } => "PaneCreated",
            Self::CapturedText { .. } => "CapturedText",
            Self::Overview(_) => "Overview",
            Self::Inbox(_) => "Inbox",
            Self::MailSent(_) => "MailSent",
            Self::MailList(_) => "MailList",
            Self::MailMessage(_) => "MailMessage",
            Self::CloseBlocked { .. } => "CloseBlocked",
            Self::Located { .. } => "Located",
            Self::OpenResult(_) => "OpenResult",
            Self::PaneCaps(_) => "PaneCaps",
            Self::PaneRpcResult(_) => "PaneRpcResult",
            Self::AgentSession(_) => "AgentSession",
            Self::History { .. } => "History",
            Self::HistoryImported(_) => "HistoryImported",
            Self::HistoryDeleted { .. } => "HistoryDeleted",
            Self::Opened(_) => "Opened",
        }
    }

    /// A short, payload-free detail worth logging next to the name, if any.
    pub fn debug_detail(&self) -> Option<String> {
        match self {
            Self::Error { message } => Some(format!("message={message:?}")),
            Self::SendRefused { reason, .. } => Some(format!("reason={reason:?}")),
            Self::PaneCreated { session, tab, pane } => Some(format!(
                "session={} tab={} pane={}",
                session.0, tab.0, pane.0
            )),
            Self::Ok
            | Self::ExtractedText { .. }
            | Self::CommandOutputs { .. }
            | Self::StopRow { .. }
            | Self::CapturedText { .. }
            | Self::Overview(_)
            | Self::Inbox(_)
            | Self::MailSent(_)
            | Self::MailList(_)
            | Self::MailMessage(_)
            | Self::CloseBlocked { .. }
            | Self::Located { .. }
            | Self::OpenResult(_)
            | Self::PaneCaps(_)
            | Self::PaneRpcResult(_)
            | Self::AgentSession(_)
            | Self::History { .. }
            | Self::HistoryImported(_)
            | Self::HistoryDeleted { .. }
            | Self::Opened(_) => None,
        }
    }
}

impl ServerMsg {
    /// The variant name, for logs.
    #[inline]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Welcome { .. } => "Welcome",
            Self::Inventory { .. } => "Inventory",
            Self::Attached { .. } => "Attached",
            Self::LayoutUpdate { .. } => "LayoutUpdate",
            Self::OverviewUpdate { .. } => "OverviewUpdate",
            Self::FrameUpdate { .. } => "FrameUpdate",
            Self::ImageData { .. } => "ImageData",
            Self::ImageDrop { .. } => "ImageDrop",
            Self::Sessions { .. } => "Sessions",
            Self::PaneCreated { .. } => "PaneCreated",
            Self::FocusMoved { .. } => "FocusMoved",
            Self::FocusEdge { .. } => "FocusEdge",
            Self::PaneNotes { .. } => "PaneNotes",
            Self::CapturedText { .. } => "CapturedText",
            Self::WaitResult { .. } => "WaitResult",
            Self::SendRefused { .. } => "SendRefused",
            Self::EditorCandidates { .. } => "EditorCandidates",
            Self::AttentionQueue { .. } => "AttentionQueue",
            Self::ClipboardSet { .. } => "ClipboardSet",
            Self::DesktopNotification { .. } => "DesktopNotification",
            Self::ProgressReport { .. } => "ProgressReport",
            Self::Bell { .. } => "Bell",
            Self::HyperlinkUri { .. } => "HyperlinkUri",
            Self::SearchResults { .. } => "SearchResults",
            Self::ExtractedText { .. } => "ExtractedText",
            Self::CommandOutputRange { .. } => "CommandOutputRange",
            Self::SessionClosed { .. } => "SessionClosed",
            Self::WatchEnded { .. } => "WatchEnded",
            Self::ConfigReloaded { .. } => "ConfigReloaded",
            Self::Event { .. } => "Event",
            Self::UiPromptRequest { .. } => "UiPromptRequest",
            Self::UiPromptCancel { .. } => "UiPromptCancel",
            Self::UiPromptResponse { .. } => "UiPromptResponse",
            Self::Ok { .. } => "Ok",
            Self::Error { .. } => "Error",
            Self::Reply { .. } => "Reply",
            Self::HumanQuestionAnswered { .. } => "HumanQuestionAnswered",
            Self::MailReply { .. } => "MailReply",
            Self::CommandFinished { .. } => "CommandFinished",
            Self::HostRequest { .. } => "HostRequest",
            Self::PaneRpcRequest { .. } => "PaneRpcRequest",
            Self::PaneRpcCancel { .. } => "PaneRpcCancel",
            Self::PaneRpcEnded { .. } => "PaneRpcEnded",
            Self::AgentNotices { .. } => "AgentNotices",
            Self::OpenAsk { .. } => "OpenAsk",
        }
    }

    /// Messages sent many times per second during normal use.
    #[inline]
    pub fn is_high_frequency(&self) -> bool {
        matches!(self, Self::FrameUpdate { .. } | Self::ImageData { .. })
    }

    /// A short, payload-free detail worth logging next to the name, if any.
    pub fn debug_detail(&self) -> Option<String> {
        match self {
            Self::Error { message } => Some(format!("message={message:?}")),
            Self::SendRefused { reason, .. } => Some(format!("reason={reason:?}")),
            Self::Event(ev) => Some(format!("event={}", ev.kind.event_name())),
            Self::Reply { id, reply } => Some(match reply.debug_detail() {
                Some(detail) => format!("id={} {} {detail}", id.0, reply.name()),
                None => format!("id={} {}", id.0, reply.name()),
            }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::IpcDebug;

    #[test]
    fn parses_levels() {
        assert_eq!(IpcDebug::parse(None), IpcDebug::Off);
        assert_eq!(IpcDebug::parse(Some("")), IpcDebug::Off);
        assert_eq!(IpcDebug::parse(Some("0")), IpcDebug::Off);
        assert_eq!(IpcDebug::parse(Some("1")), IpcDebug::Control);
        assert_eq!(IpcDebug::parse(Some("all")), IpcDebug::All);
    }

    #[test]
    fn control_level_skips_high_frequency_messages() {
        assert!(!IpcDebug::Off.logs(false));
        assert!(IpcDebug::Control.logs(false));
        assert!(!IpcDebug::Control.logs(true));
        assert!(IpcDebug::All.logs(true));
    }

    #[test]
    fn request_and_reply_debug_details_omit_payloads() {
        use crate::{ClientMsg, PaneId, RequestId, ServerMsg, WireReply, WireRequest};

        let req = ClientMsg::Request {
            id: RequestId(12),
            request: WireRequest::SendText {
                pane: PaneId(1),
                text: "secret-payload".to_string(),
                refuse_if_waiting: true,
                bracketed: true,
                require_bracketed: true,
                require_agent: false,
            },
        };
        assert_eq!(req.debug_detail().as_deref(), Some("id=12 SendText"));

        let reply = ServerMsg::Reply {
            id: RequestId(12),
            reply: WireReply::SendRefused {
                pane: PaneId(1),
                reason: "agent_waiting".to_string(),
            },
        };
        assert_eq!(
            reply.debug_detail().as_deref(),
            Some("id=12 SendRefused reason=\"agent_waiting\"")
        );

        let extracted = ServerMsg::Reply {
            id: RequestId(13),
            reply: WireReply::ExtractedText {
                pane: PaneId(1),
                text: "secret-screen-text".to_string(),
            },
        };
        assert_eq!(
            extracted.debug_detail().as_deref(),
            Some("id=13 ExtractedText")
        );
    }
}
