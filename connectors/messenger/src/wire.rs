//! The AIO connector protocol, connector side: commands in on stdin, events out on stdout,
//! one JSON object per line, `v` = 1. The host side is `tui/src/connector.rs`; both are
//! checked against `docs/connector-protocol/sample.jsonl`.
//!
//! Nothing secret crosses this boundary: no cookies, tokens or page config. Message text
//! does cross it (it is the product), so it is never written anywhere else.

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireContent {
    Text { text: String },
    Image(WireMedia),
    File(WireMedia),
    Video(WireMedia),
    Audio(WireMedia),
    Unsupported { kind: String },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireMedia {
    pub name: String,
    pub mime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// A person tagged in a sent text, written there as `@` and `name`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireMention {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireParticipant {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireCapabilities {
    pub send_text: bool,
    pub send_attachment: bool,
    pub react: bool,
    pub full_history: bool,
    pub open_marks_read: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireConversation {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub participants: Vec<WireParticipant>,
    #[serde(default)]
    pub last_activity_ms: i64,
    /// Absent when this connector does not know the count; the host keeps its own then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<usize>,
    #[serde(default)]
    pub is_group: bool,
    #[serde(default)]
    pub e2ee: bool,
    /// 0 or absent: notifications on. Negative: muted until turned off. Otherwise muted
    /// until that time in milliseconds.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub muted_until_ms: i64,
    pub capabilities: WireCapabilities,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireMessage {
    pub id: String,
    pub conversation: String,
    pub sender: WireParticipant,
    #[serde(default)]
    pub from_me: bool,
    pub ts_ms: i64,
    pub content: WireContent,
    /// The message this one answers, when it is a reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The text was edited after sending; `content` holds the current text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edited: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WireStatus {
    Connecting,
    Connected,
    Reconnecting,
    AuthExpired,
    Disconnected,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WireEvent {
    Hello {
        platform: String,
        account: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        /// Every `cmd` this connector understands, so an older one is told apart from a
        /// newer host. Absent from connectors built before it was added.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        commands: Vec<String>,
    },
    Status {
        status: WireStatus,
        #[serde(default)]
        attempt: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Conversations {
        conversations: Vec<WireConversation>,
    },
    ConversationUpdated {
        conversation: WireConversation,
    },
    History {
        conversation: String,
        messages: Vec<WireMessage>,
        #[serde(default)]
        reached_start: bool,
    },
    Received {
        message: WireMessage,
    },
    SendConfirmed {
        conversation: String,
        local: u64,
        id: String,
        ts_ms: i64,
    },
    SendFailed {
        conversation: String,
        local: u64,
        error: String,
    },
    /// Someone reacted to a message. One reaction per person per message: a new one
    /// replaces theirs, and an empty `emoji` means they took it away.
    Reaction {
        conversation: String,
        message: String,
        actor: String,
        emoji: String,
    },
    /// A message is gone from this account's view (deleted for you, here or elsewhere).
    Removed {
        conversation: String,
        message: String,
    },
    /// `reader` has read the chat up to `up_to_ms` (a message time). Not sent for you.
    ReadBy {
        conversation: String,
        reader: String,
        up_to_ms: i64,
    },
    /// `sender` started or stopped typing. Messenger repeats `typing: true` about every
    /// 3 s while it lasts, so a client should drop it after a few seconds without one.
    Typing {
        conversation: String,
        sender: String,
        typing: bool,
    },
    /// A `react`, `edit` or `unsend` was refused here or not confirmed by Messenger.
    ActionFailed {
        conversation: String,
        message: String,
        action: String,
        error: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum WireCommand {
    LoadConversations,
    LoadHistory {
        conversation: String,
        #[serde(default)]
        before_ms: Option<i64>,
        limit: usize,
    },
    Send {
        conversation: String,
        local: u64,
        content: WireContent,
        /// Sends the text as a reply to this message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        /// People the text tags: each one's `@name` appears in the text, in this order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mentions: Vec<WireMention>,
    },
    /// Older conversations than the ones listed; they arrive as `conversation_updated`.
    LoadMoreConversations,
    /// Sets this account's reaction on a message; an empty `emoji` removes it. The result
    /// arrives as a `reaction` event, or `action_failed`.
    React {
        conversation: String,
        message: String,
        emoji: String,
    },
    /// Replaces the text of one of this account's messages; arrives as `received` with
    /// `edited`, or `action_failed`.
    Edit {
        conversation: String,
        message: String,
        text: String,
    },
    /// Removes one of this account's messages for everyone; arrives as `received` with
    /// unsupported kind `unsent`, or `action_failed`.
    Unsend {
        conversation: String,
        message: String,
    },
    /// Removes any message from this account's view only; arrives as `removed`, or
    /// `action_failed` with action `delete_for_me`.
    DeleteForMe {
        conversation: String,
        message: String,
    },
    /// Marks the conversation read on Messenger up to this time. Best effort: nothing comes
    /// back, and it is ignored where `open_marks_read` is false or the time is not newer.
    MarkRead {
        conversation: String,
        up_to_ms: i64,
    },
    /// Turns notifications for the conversation off until `until_ms` (negative: until turned
    /// on again; 0: on now). Settles as `conversation_updated` with that `muted_until_ms`, or
    /// `action_failed` with action `mute` and an empty `message`.
    Mute {
        conversation: String,
        until_ms: i64,
    },
    Shutdown,
}

#[derive(Serialize)]
struct EnvelopeOut<'a> {
    v: u32,
    #[serde(flatten)]
    body: &'a WireEvent,
}

#[derive(Deserialize)]
struct EnvelopeIn {
    v: u32,
    #[serde(flatten)]
    body: WireCommand,
}

/// One event as its output line, without the newline.
pub fn encode(event: &WireEvent) -> String {
    serde_json::to_string(&EnvelopeOut {
        v: PROTOCOL_VERSION,
        body: event,
    })
    .expect("wire events serialize")
}

/// One command line. The error never quotes the line, which may hold message text.
/// The `cmd` names of [`WireCommand`], as `hello` lists them.
pub const COMMANDS: [&str; 11] = [
    "load_conversations",
    "load_history",
    "send",
    "load_more_conversations",
    "react",
    "edit",
    "unsend",
    "delete_for_me",
    "mark_read",
    "mute",
    "shutdown",
];

#[cfg(test)]
impl WireCommand {
    /// Its `cmd` name; a new command does not compile (in tests) until it is named here,
    /// and the test holds it against [`COMMANDS`].
    pub fn name(&self) -> &'static str {
        match self {
            Self::LoadConversations => "load_conversations",
            Self::LoadHistory { .. } => "load_history",
            Self::Send { .. } => "send",
            Self::LoadMoreConversations => "load_more_conversations",
            Self::React { .. } => "react",
            Self::Edit { .. } => "edit",
            Self::Unsend { .. } => "unsend",
            Self::DeleteForMe { .. } => "delete_for_me",
            Self::MarkRead { .. } => "mark_read",
            Self::Mute { .. } => "mute",
            Self::Shutdown => "shutdown",
        }
    }
}

/// `hello`'s list of commands.
pub fn command_list() -> Vec<String> {
    COMMANDS.iter().map(|c| (*c).to_owned()).collect()
}

pub fn decode(line: &str) -> Result<WireCommand, String> {
    let env: EnvelopeIn =
        serde_json::from_str(line).map_err(|e| format!("bad command at column {}", e.column()))?;
    if env.v != PROTOCOL_VERSION {
        return Err(format!("unsupported protocol version {}", env.v));
    }
    Ok(env.body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_other_versions_without_echoing_the_line() {
        let err = decode(r#"{"v":2,"cmd":"shutdown"}"#).unwrap_err();
        assert!(err.contains("version 2"));
        let err = decode(r#"{"v":1,"cmd":"send","secret text"#).unwrap_err();
        assert!(!err.contains("secret"));
    }

    #[test]
    fn hello_lists_every_command_by_its_wire_name() {
        let c = || "7".to_string();
        let m = || "mid.1".to_string();
        let all = [
            WireCommand::LoadConversations,
            WireCommand::LoadHistory {
                conversation: c(),
                before_ms: None,
                limit: 1,
            },
            WireCommand::Send {
                conversation: c(),
                local: 1,
                content: WireContent::Text { text: "a".into() },
                reply_to: None,
                mentions: vec![],
            },
            WireCommand::LoadMoreConversations,
            WireCommand::React {
                conversation: c(),
                message: m(),
                emoji: String::new(),
            },
            WireCommand::Edit {
                conversation: c(),
                message: m(),
                text: "b".into(),
            },
            WireCommand::Unsend {
                conversation: c(),
                message: m(),
            },
            WireCommand::DeleteForMe {
                conversation: c(),
                message: m(),
            },
            WireCommand::MarkRead {
                conversation: c(),
                up_to_ms: 1,
            },
            WireCommand::Mute {
                conversation: c(),
                until_ms: 0,
            },
            WireCommand::Shutdown,
        ];
        let names: Vec<&str> = all.iter().map(WireCommand::name).collect();
        assert_eq!(names, COMMANDS);
        for cmd in &all {
            let v = serde_json::to_value(cmd).unwrap();
            assert_eq!(v["cmd"], cmd.name());
        }
    }

    #[test]
    fn decodes_commands() {
        assert_eq!(
            decode(r#"{"v":1,"cmd":"load_history","conversation":"7","limit":40}"#).unwrap(),
            WireCommand::LoadHistory {
                conversation: "7".into(),
                before_ms: None,
                limit: 40
            }
        );
        assert_eq!(
            decode(r#"{"v":1,"cmd":"shutdown"}"#).unwrap(),
            WireCommand::Shutdown
        );
        assert_eq!(
            decode(r#"{"v":1,"cmd":"send","conversation":"7","local":1,"content":{"type":"text","text":"a"}}"#)
                .unwrap(),
            WireCommand::Send {
                conversation: "7".into(),
                local: 1,
                content: WireContent::Text { text: "a".into() },
                reply_to: None,
                mentions: vec![],
            }
        );
        assert_eq!(
            decode(r#"{"v":1,"cmd":"react","conversation":"7","message":"mid.1","emoji":""}"#)
                .unwrap(),
            WireCommand::React {
                conversation: "7".into(),
                message: "mid.1".into(),
                emoji: String::new(),
            }
        );
        assert_eq!(
            decode(r#"{"v":1,"cmd":"unsend","conversation":"7","message":"mid.1"}"#).unwrap(),
            WireCommand::Unsend {
                conversation: "7".into(),
                message: "mid.1".into(),
            }
        );
        assert_eq!(
            decode(r#"{"v":1,"cmd":"send","conversation":"7","local":2,"content":{"type":"text","text":"@Lan hi"},"mentions":[{"id":"200","name":"Lan"}]}"#)
                .unwrap(),
            WireCommand::Send {
                conversation: "7".into(),
                local: 2,
                content: WireContent::Text {
                    text: "@Lan hi".into()
                },
                reply_to: None,
                mentions: vec![WireMention {
                    id: "200".into(),
                    name: "Lan".into()
                }],
            }
        );
        assert_eq!(
            decode(r#"{"v":1,"cmd":"delete_for_me","conversation":"7","message":"mid.1"}"#)
                .unwrap(),
            WireCommand::DeleteForMe {
                conversation: "7".into(),
                message: "mid.1".into(),
            }
        );
        assert_eq!(
            decode(r#"{"v":1,"cmd":"mark_read","conversation":"7","up_to_ms":12}"#).unwrap(),
            WireCommand::MarkRead {
                conversation: "7".into(),
                up_to_ms: 12,
            }
        );
        assert_eq!(
            decode(r#"{"v":1,"cmd":"mute","conversation":"7","until_ms":-1}"#).unwrap(),
            WireCommand::Mute {
                conversation: "7".into(),
                until_ms: -1,
            }
        );
    }
}

#[cfg(test)]
pub mod sample {
    //! The session in `docs/connector-protocol/sample.jsonl`. The host's tests decode the
    //! same file, so the two sides cannot drift apart unnoticed.
    use super::*;
    use crate::map::capabilities;

    pub fn events() -> Vec<WireEvent> {
        let me = |id: &str| WireParticipant {
            id: id.into(),
            name: Some("Me".into()),
        };
        let lan = WireParticipant {
            id: "200".into(),
            name: Some("Lan".into()),
        };
        vec![
            WireEvent::Hello {
                platform: "messenger".into(),
                account: "100".into(),
                display_name: None,
                commands: command_list(),
            },
            WireEvent::Status {
                status: WireStatus::Connecting,
                attempt: 0,
                detail: None,
            },
            WireEvent::Conversations {
                conversations: vec![
                    WireConversation {
                        id: "222".into(),
                        title: Some("Team".into()),
                        participants: vec![],
                        last_activity_ms: 1_765_000_000_005,
                        unread: None,
                        is_group: true,
                        e2ee: false,
                        muted_until_ms: -1,
                        capabilities: capabilities(false),
                    },
                    WireConversation {
                        id: "111".into(),
                        title: Some("Lan".into()),
                        participants: vec![lan.clone()],
                        last_activity_ms: 1_765_000_000_000,
                        unread: None,
                        is_group: false,
                        e2ee: true,
                        muted_until_ms: 0,
                        capabilities: capabilities(true),
                    },
                ],
            },
            WireEvent::Status {
                status: WireStatus::Connected,
                attempt: 0,
                detail: None,
            },
            WireEvent::History {
                conversation: "222".into(),
                messages: vec![
                    WireMessage {
                        id: "mid.1".into(),
                        conversation: "222".into(),
                        sender: lan.clone(),
                        from_me: false,
                        ts_ms: 1_765_000_000_001,
                        content: WireContent::Text {
                            text: "chào cả nhóm".into(),
                        },
                        reply_to: None,
                        edited: false,
                    },
                    WireMessage {
                        id: "mid.2".into(),
                        conversation: "222".into(),
                        sender: me("100"),
                        from_me: true,
                        ts_ms: 1_765_000_000_002,
                        content: WireContent::Image(WireMedia {
                            name: "att1".into(),
                            mime: "image/jpeg".into(),
                            size: None,
                            remote_ref: Some("https://cdn.example/att1".into()),
                            path: None,
                        }),
                        reply_to: None,
                        edited: false,
                    },
                ],
                reached_start: false,
            },
            WireEvent::Received {
                message: WireMessage {
                    id: "mid.3".into(),
                    conversation: "222".into(),
                    sender: lan,
                    from_me: false,
                    ts_ms: 1_765_000_000_010,
                    content: WireContent::Unsupported {
                        kind: "share".into(),
                    },
                    reply_to: None,
                    edited: false,
                },
            },
            WireEvent::SendConfirmed {
                conversation: "222".into(),
                local: 7,
                id: "mid.4".into(),
                ts_ms: 1_765_000_000_020,
            },
            WireEvent::SendFailed {
                conversation: "111".into(),
                local: 8,
                error: "end-to-end encrypted chat: this connector cannot send there yet".into(),
            },
            WireEvent::Status {
                status: WireStatus::Reconnecting,
                attempt: 2,
                detail: Some("gateway: the gateway connection ended: end of stream".into()),
            },
            WireEvent::Status {
                status: WireStatus::AuthExpired,
                attempt: 0,
                detail: Some("Messenger signed this session out.".into()),
            },
            WireEvent::Received {
                message: WireMessage {
                    id: "mid.1".into(),
                    conversation: "222".into(),
                    sender: WireParticipant {
                        id: "200".into(),
                        name: Some("Lan".into()),
                    },
                    from_me: false,
                    ts_ms: 1_765_000_000_001,
                    content: WireContent::Text {
                        text: "chào cả nhóm!".into(),
                    },
                    reply_to: Some("mid.0".into()),
                    edited: true,
                },
            },
            WireEvent::Reaction {
                conversation: "222".into(),
                message: "mid.1".into(),
                actor: "100".into(),
                emoji: "❤".into(),
            },
            WireEvent::Reaction {
                conversation: "222".into(),
                message: "mid.1".into(),
                actor: "100".into(),
                emoji: String::new(),
            },
            WireEvent::Removed {
                conversation: "222".into(),
                message: "mid.3".into(),
            },
            WireEvent::ReadBy {
                conversation: "222".into(),
                reader: "200".into(),
                up_to_ms: 1_765_000_000_001,
            },
            WireEvent::Typing {
                conversation: "222".into(),
                sender: "200".into(),
                typing: true,
            },
            WireEvent::ActionFailed {
                conversation: "222".into(),
                message: "mid.4".into(),
                action: "edit".into(),
                error: "Messenger did not confirm it in time; it may still apply".into(),
            },
        ]
    }

    const FILE: &str = include_str!("../../../docs/connector-protocol/sample.jsonl");

    #[test]
    fn encodes_the_shared_sample() {
        let ours: Vec<String> = events().iter().map(encode).collect();
        if std::env::var_os("AIO_WRITE_SAMPLE").is_some() {
            let path = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../docs/connector-protocol/sample.jsonl"
            );
            std::fs::write(path, ours.join("\n") + "\n").unwrap();
        }
        let theirs: Vec<&str> = FILE.lines().collect();
        assert_eq!(ours, theirs);
    }
}
