//! The process boundary between AIO Core and a platform connector.
//!
//! A connector runs as its own executable and speaks newline-delimited JSON: commands on
//! its stdin, events on its stdout, diagnostics on stderr. This keeps each platform's
//! protocol code, its runtime and its license in a separate program, and lets the core
//! be tested against a fake connector.
//!
//! Wire rules: one JSON object per line, field `v` is the protocol version. Secrets never
//! cross this boundary: the connector loads its own session, and AIO passes no cookies,
//! tokens or passwords in arguments, environment or commands.
#![allow(dead_code)]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::aio_core::{
    AccountId, Capabilities, Command, ConnectionStatus, ConnectorEvent, Conversation,
    ConversationId, Delivery, LocalId, Media, Message, MessageContent, MessageId, Participant,
};
use crate::platform::Platform;

pub const PROTOCOL_VERSION: u32 = 1;
/// A longer line is a broken or hostile connector, not a message.
const MAX_LINE: u64 = 8 * 1024 * 1024;

// ---- wire types ----------------------------------------------------------------------

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireContent {
    Text { text: String },
    Image(WireMedia),
    File(WireMedia),
    Video(WireMedia),
    Audio(WireMedia),
    Unsupported { kind: String },
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct WireMedia {
    pub name: String,
    pub mime: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub remote_ref: Option<String>,
    /// Only on outgoing sends: the file the connector should upload.
    #[serde(default)]
    pub path: Option<PathBuf>,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct WireParticipant {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
}

/// A person tagged in a sent text, written there as `@` and `name`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct WireMention {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct WireConversation {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub participants: Vec<WireParticipant>,
    #[serde(default)]
    pub last_activity_ms: i64,
    /// Absent when the connector does not know; the core then keeps its own count.
    #[serde(default)]
    pub unread: Option<usize>,
    #[serde(default)]
    pub is_group: bool,
    #[serde(default)]
    pub e2ee: bool,
    #[serde(default)]
    pub muted_until_ms: i64,
    pub capabilities: WireCapabilities,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct WireCapabilities {
    pub send_text: bool,
    pub send_attachment: bool,
    pub react: bool,
    pub full_history: bool,
    pub open_marks_read: bool,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct WireMessage {
    pub id: String,
    pub conversation: String,
    pub sender: WireParticipant,
    #[serde(default)]
    pub from_me: bool,
    pub ts_ms: i64,
    pub content: WireContent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edited: bool,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WireStatus {
    Connecting,
    Connected,
    Reconnecting,
    AuthExpired,
    Disconnected,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum WireEvent {
    Hello {
        platform: String,
        account: String,
        #[serde(default)]
        display_name: Option<String>,
        /// Commands the connector understands; empty from connectors older than the list.
        #[serde(default)]
        commands: Vec<String>,
    },
    Status {
        status: WireStatus,
        #[serde(default)]
        attempt: u32,
        #[serde(default)]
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
    Reaction {
        conversation: String,
        message: String,
        actor: String,
        emoji: String,
    },
    Removed {
        conversation: String,
        message: String,
    },
    ReadBy {
        conversation: String,
        reader: String,
        up_to_ms: i64,
    },
    Typing {
        conversation: String,
        sender: String,
        typing: bool,
    },
    ActionFailed {
        conversation: String,
        message: String,
        action: String,
        error: String,
    },
}

/// Event names this host understands. A newer connector may send others; those are
/// skipped instead of being treated as a broken connector.
const KNOWN_EVENTS: &[&str] = &[
    "hello",
    "status",
    "conversations",
    "conversation_updated",
    "history",
    "received",
    "send_confirmed",
    "send_failed",
    "reaction",
    "removed",
    "read_by",
    "typing",
    "action_failed",
];

#[derive(Serialize, Deserialize, Debug, PartialEq)]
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        mentions: Vec<WireMention>,
    },
    LoadMoreConversations,
    React {
        conversation: String,
        message: String,
        emoji: String,
    },
    Edit {
        conversation: String,
        message: String,
        text: String,
    },
    Unsend {
        conversation: String,
        message: String,
    },
    DeleteForMe {
        conversation: String,
        message: String,
    },
    MarkRead {
        conversation: String,
        up_to_ms: i64,
    },
    Mute {
        conversation: String,
        until_ms: i64,
    },
    Shutdown,
}

#[derive(Serialize)]
struct Envelope<'a, T> {
    v: u32,
    #[serde(flatten)]
    body: &'a T,
}

// ---- mapping -------------------------------------------------------------------------

pub fn platform_from_wire(name: &str) -> Platform {
    match name {
        "messenger" => Platform::Messenger,
        "imessage" => Platform::IMessage,
        "zalo" => Platform::Zalo,
        _ => Platform::Other,
    }
}

fn participant(p: WireParticipant) -> Participant {
    let display_name = p
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| p.id.clone());
    Participant {
        id: p.id,
        display_name,
    }
}

fn media(m: WireMedia) -> Media {
    Media {
        name: m.name,
        mime: m.mime,
        size: m.size,
        remote_ref: m.remote_ref,
    }
}

pub fn content_from_wire(c: WireContent) -> MessageContent {
    match c {
        WireContent::Text { text } => MessageContent::Text(text),
        WireContent::Image(m) => MessageContent::Image(media(m)),
        WireContent::File(m) => MessageContent::File(media(m)),
        WireContent::Video(m) => MessageContent::Video(media(m)),
        WireContent::Audio(m) => MessageContent::Audio(media(m)),
        WireContent::Unsupported { kind } => MessageContent::Unsupported(kind),
    }
}

fn media_to_wire(m: Media) -> WireMedia {
    WireMedia {
        // An outgoing attachment carries its local path in `remote_ref` until uploaded.
        path: m.remote_ref.as_ref().map(PathBuf::from),
        name: m.name,
        mime: m.mime,
        size: m.size,
        remote_ref: None,
    }
}

pub fn content_to_wire(c: MessageContent) -> WireContent {
    match c {
        MessageContent::Text(text) => WireContent::Text { text },
        MessageContent::Image(m) => WireContent::Image(media_to_wire(m)),
        MessageContent::File(m) => WireContent::File(media_to_wire(m)),
        MessageContent::Video(m) => WireContent::Video(media_to_wire(m)),
        MessageContent::Audio(m) => WireContent::Audio(media_to_wire(m)),
        MessageContent::Unsupported(kind) => WireContent::Unsupported { kind },
    }
}

/// A name for a chat that has neither a title nor known members: a raw thread id means
/// nothing to a reader, its tail is enough to tell two such chats apart.
fn untitled(id: &str) -> String {
    let tail: String = id
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("Chat …{tail}")
}

pub fn conversation_from_wire(
    c: WireConversation,
    account: &AccountId,
    platform: Platform,
) -> Conversation {
    let participants: Vec<Participant> = c.participants.into_iter().map(participant).collect();
    // A one-to-one chat often has no title of its own; the other person names it.
    let title = c
        .title
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            let names: Vec<&str> = participants
                .iter()
                .map(|p| p.display_name.as_str())
                .collect();
            (!names.is_empty()).then(|| names.join(", "))
        })
        .unwrap_or_else(|| untitled(&c.id));
    Conversation {
        id: ConversationId(c.id),
        account_id: account.clone(),
        platform,
        title,
        participants,
        last_activity_ms: c.last_activity_ms,
        unread_count: c.unread.unwrap_or(0),
        unread_known: c.unread.is_some(),
        end_to_end_encrypted: c.e2ee,
        muted_until_ms: c.muted_until_ms,
        capabilities: Capabilities {
            send_text: c.capabilities.send_text,
            send_attachment: c.capabilities.send_attachment,
            react: c.capabilities.react,
            full_history: c.capabilities.full_history,
            open_marks_read: c.capabilities.open_marks_read,
        },
    }
}

pub fn message_from_wire(m: WireMessage) -> Message {
    Message {
        id: MessageId(m.id),
        conversation_id: ConversationId(m.conversation),
        sender: participant(m.sender),
        from_me: m.from_me,
        timestamp_ms: m.ts_ms,
        content: content_from_wire(m.content),
        delivery: Delivery::Sent,
        reply_to: m.reply_to.map(MessageId),
        edited: m.edited,
        reactions: Vec::new(),
    }
}

pub fn status_from_wire(
    status: WireStatus,
    attempt: u32,
    detail: Option<String>,
) -> ConnectionStatus {
    match status {
        WireStatus::Connecting => ConnectionStatus::Connecting,
        WireStatus::Connected => ConnectionStatus::Connected,
        WireStatus::Reconnecting => ConnectionStatus::Reconnecting {
            attempt: attempt.max(1),
            detail: detail.filter(|d| !d.trim().is_empty()),
        },
        WireStatus::AuthExpired => ConnectionStatus::AuthExpired,
        WireStatus::Disconnected => ConnectionStatus::Disconnected,
        WireStatus::Failed => ConnectionStatus::Failed(detail.unwrap_or_else(|| "failed".into())),
    }
}

/// The wire `cmd` name of `cmd`, as a connector's `hello` lists it.
pub fn command_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::LoadConversations { .. } => "load_conversations",
        Command::LoadHistory { .. } => "load_history",
        Command::Send { .. } => "send",
        Command::LoadMoreConversations { .. } => "load_more_conversations",
        Command::React { .. } => "react",
        Command::Edit { .. } => "edit",
        Command::Unsend { .. } => "unsend",
        Command::DeleteForMe { .. } => "delete_for_me",
        Command::MarkRead { .. } => "mark_read",
        Command::Mute { .. } => "mute",
    }
}

pub fn command_to_wire(cmd: Command) -> WireCommand {
    match cmd {
        Command::LoadConversations { .. } => WireCommand::LoadConversations,
        Command::LoadHistory {
            conversation,
            before_ms,
            limit,
        } => WireCommand::LoadHistory {
            conversation: conversation.0,
            before_ms,
            limit,
        },
        Command::Send {
            conversation,
            local,
            content,
            reply_to,
            mentions,
        } => WireCommand::Send {
            conversation: conversation.0,
            local: local.0,
            content: content_to_wire(content),
            reply_to: reply_to.map(|m| m.0),
            mentions: mentions
                .into_iter()
                .map(|p| WireMention {
                    id: p.id,
                    name: p.display_name,
                })
                .collect(),
        },
        Command::LoadMoreConversations { .. } => WireCommand::LoadMoreConversations,
        Command::React {
            conversation,
            message,
            emoji,
        } => WireCommand::React {
            conversation: conversation.0,
            message: message.0,
            emoji,
        },
        Command::Edit {
            conversation,
            message,
            text,
        } => WireCommand::Edit {
            conversation: conversation.0,
            message: message.0,
            text,
        },
        Command::Unsend {
            conversation,
            message,
        } => WireCommand::Unsend {
            conversation: conversation.0,
            message: message.0,
        },
        Command::DeleteForMe {
            conversation,
            message,
        } => WireCommand::DeleteForMe {
            conversation: conversation.0,
            message: message.0,
        },
        Command::MarkRead {
            conversation,
            up_to_ms,
        } => WireCommand::MarkRead {
            conversation: conversation.0,
            up_to_ms,
        },
        Command::Mute {
            conversation,
            until_ms,
        } => WireCommand::Mute {
            conversation: conversation.0,
            until_ms,
        },
    }
}

// ---- host ----------------------------------------------------------------------------

/// What the host reports besides connector events.
// One event at a time crosses a channel; boxing the common case buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum HostEvent {
    Hello {
        account: AccountId,
        platform: Platform,
        display_name: String,
        /// Empty when the connector did not say (built before it listed them).
        commands: Vec<String>,
    },
    Event(ConnectorEvent),
    /// A line that was not valid protocol. Its content is not kept: it may hold messages.
    ProtocolError {
        line_len: usize,
        error: String,
    },
    /// An event from a newer protocol revision that this host does not know.
    Ignored {
        event: String,
    },
    Exited {
        code: Option<i32>,
    },
}

/// Maps wire events to core events once the connector has said who it is.
#[derive(Default)]
pub struct Decoder {
    account: Option<(AccountId, Platform)>,
}

impl Decoder {
    pub fn decode(&mut self, line: &str) -> Result<HostEvent, String> {
        let mut raw: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
        // Everything a connector relays (texts, names, titles, errors) came from the network.
        crate::aio_core::make_terminal_safe(&mut raw);
        let v = raw.get("v").and_then(|v| v.as_u64()).unwrap_or(0);
        if v != u64::from(PROTOCOL_VERSION) {
            return Err(format!("protocol version {v}, expected {PROTOCOL_VERSION}"));
        }
        if let Some(name) = raw.get("event").and_then(|e| e.as_str()) {
            if !KNOWN_EVENTS.contains(&name) {
                return Ok(HostEvent::Ignored {
                    event: name.chars().take(40).collect(),
                });
            }
        }
        let ev: WireEvent = serde_json::from_value(raw).map_err(|e| e.to_string())?;
        if let WireEvent::Hello {
            platform,
            account,
            display_name,
            commands,
        } = ev
        {
            let account = AccountId(account);
            let platform = platform_from_wire(&platform);
            self.account = Some((account.clone(), platform));
            return Ok(HostEvent::Hello {
                display_name: display_name.unwrap_or_else(|| account.0.clone()),
                account,
                platform,
                commands,
            });
        }
        let (account, platform) = self
            .account
            .clone()
            .ok_or_else(|| "event before hello".to_string())?;
        let ev = match ev {
            WireEvent::Hello { .. } => unreachable!("handled above"),
            WireEvent::Status {
                status,
                attempt,
                detail,
            } => ConnectorEvent::Status {
                account,
                status: status_from_wire(status, attempt, detail),
            },
            WireEvent::Conversations { conversations } => ConnectorEvent::Conversations {
                conversations: conversations
                    .into_iter()
                    .map(|c| conversation_from_wire(c, &account, platform))
                    .collect(),
                account,
            },
            WireEvent::ConversationUpdated { conversation } => ConnectorEvent::ConversationUpdated(
                conversation_from_wire(conversation, &account, platform),
            ),
            WireEvent::History {
                conversation,
                messages,
                reached_start,
            } => ConnectorEvent::History {
                conversation: ConversationId(conversation),
                messages: messages.into_iter().map(message_from_wire).collect(),
                reached_start,
            },
            WireEvent::Received { message } => ConnectorEvent::Received(message_from_wire(message)),
            WireEvent::SendConfirmed {
                conversation,
                local,
                id,
                ts_ms,
            } => ConnectorEvent::SendConfirmed {
                conversation: ConversationId(conversation),
                local: LocalId(local),
                remote: MessageId(id),
                timestamp_ms: ts_ms,
            },
            WireEvent::SendFailed {
                conversation,
                local,
                error,
            } => ConnectorEvent::SendFailed {
                conversation: ConversationId(conversation),
                local: LocalId(local),
                error,
            },
            WireEvent::Reaction {
                conversation,
                message,
                actor,
                emoji,
            } => ConnectorEvent::Reaction {
                conversation: ConversationId(conversation),
                message: MessageId(message),
                actor,
                emoji,
            },
            WireEvent::Removed {
                conversation,
                message,
            } => ConnectorEvent::Removed {
                conversation: ConversationId(conversation),
                message: MessageId(message),
            },
            WireEvent::ReadBy {
                conversation,
                reader,
                up_to_ms,
            } => ConnectorEvent::ReadBy {
                conversation: ConversationId(conversation),
                reader,
                up_to_ms,
            },
            WireEvent::Typing {
                conversation,
                sender,
                typing,
            } => ConnectorEvent::Typing {
                conversation: ConversationId(conversation),
                sender,
                typing,
            },
            WireEvent::ActionFailed {
                conversation,
                message,
                action,
                error,
            } => ConnectorEvent::ActionFailed {
                conversation: ConversationId(conversation),
                message: MessageId(message),
                action,
                error,
            },
        };
        Ok(HostEvent::Event(ev))
    }
}

/// Reads lines up to `MAX_LINE` and forwards decoded events until EOF.
/// What the reader thread hands over: the event and when its line was read, so the time
/// from the connector to the screen can be measured.
pub type Timed = (Instant, HostEvent);

pub fn pump<R: Read>(reader: R, tx: &Sender<Timed>) {
    let mut reader = BufReader::new(reader);
    let mut decoder = Decoder::default();
    let mut buf = String::new();
    loop {
        buf.clear();
        let n = match (&mut reader).take(MAX_LINE).read_line(&mut buf) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) => {
                let _ = tx.send((
                    Instant::now(),
                    HostEvent::ProtocolError {
                        line_len: 0,
                        error: e.to_string(),
                    },
                ));
                return;
            }
        };
        if !buf.ends_with('\n') && n as u64 == MAX_LINE {
            let _ = tx.send((
                Instant::now(),
                HostEvent::ProtocolError {
                    line_len: n,
                    error: "line too long".into(),
                },
            ));
            return;
        }
        let line = buf.trim();
        if line.is_empty() {
            continue;
        }
        let out = decoder
            .decode(line)
            .unwrap_or_else(|error| HostEvent::ProtocolError {
                line_len: line.len(),
                error,
            });
        if tx.send((Instant::now(), out)).is_err() {
            return;
        }
    }
}

/// A running connector process. Dropping it asks the connector to shut down.
pub struct ConnectorHost {
    child: Child,
    stdin: ChildStdin,
}

impl ConnectorHost {
    /// Starts `program` with `args`. Arguments must never carry secrets. `stderr` is where
    /// the connector's diagnostics go: a log file, never the terminal the TUI draws on.
    pub fn spawn(
        program: &str,
        args: &[String],
        stderr: Stdio,
        tx: Sender<Timed>,
    ) -> io::Result<Self> {
        let mut child = Process::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        thread::spawn(move || {
            pump(stdout, &tx);
            let _ = tx.send((Instant::now(), HostEvent::Exited { code: None }));
        });
        Ok(Self { child, stdin })
    }

    pub fn send(&mut self, cmd: Command) -> io::Result<()> {
        self.write(&command_to_wire(cmd))
    }

    fn write(&mut self, cmd: &WireCommand) -> io::Result<()> {
        let line = serde_json::to_string(&Envelope {
            v: PROTOCOL_VERSION,
            body: cmd,
        })
        .map_err(io::Error::other)?;
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()
    }
}

impl Drop for ConnectorHost {
    fn drop(&mut self) {
        let _ = self.write(&WireCommand::Shutdown);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The connector's own tests encode this same file (connectors/messenger, `wire::sample`).
    #[test]
    fn decodes_the_shared_sample() {
        const FILE: &str = include_str!("../../docs/connector-protocol/sample.jsonl");
        let mut d = Decoder::default();
        let events: Vec<HostEvent> = FILE.lines().map(|l| d.decode(l).unwrap()).collect();
        assert!(
            matches!(&events[0], HostEvent::Hello { account, platform: Platform::Messenger, .. } if account.0 == "100")
        );
        // Everything this host can ask for is in the connector's list, by the same name
        // the command goes out under.
        let HostEvent::Hello { commands, .. } = &events[0] else {
            panic!()
        };
        let c = || ConversationId("2".into());
        let m = || MessageId("mid.1".into());
        let a = || AccountId("100".into());
        let all = [
            Command::LoadConversations { account: a() },
            Command::LoadHistory {
                conversation: c(),
                before_ms: None,
                limit: 1,
            },
            Command::Send {
                conversation: c(),
                local: LocalId(1),
                content: MessageContent::Text("a".into()),
                reply_to: None,
                mentions: vec![],
            },
            Command::LoadMoreConversations { account: a() },
            Command::React {
                conversation: c(),
                message: m(),
                emoji: String::new(),
            },
            Command::Edit {
                conversation: c(),
                message: m(),
                text: "b".into(),
            },
            Command::Unsend {
                conversation: c(),
                message: m(),
            },
            Command::DeleteForMe {
                conversation: c(),
                message: m(),
            },
            Command::MarkRead {
                conversation: c(),
                up_to_ms: 1,
            },
            Command::Mute {
                conversation: c(),
                until_ms: 0,
            },
        ];
        for cmd in all {
            let name = command_name(&cmd);
            assert!(commands.iter().any(|c| c == name), "{name} not listed");
            let wire = serde_json::to_value(command_to_wire(cmd)).unwrap();
            assert_eq!(wire["cmd"], name);
        }
        let HostEvent::Event(ConnectorEvent::Conversations { conversations, .. }) = &events[2]
        else {
            panic!("{:?}", events[2]);
        };
        assert_eq!(conversations[1].title, "Lan");
        assert!(conversations[1].end_to_end_encrypted && !conversations[1].capabilities.send_text);
        assert!(!conversations[0].unread_known);
        let HostEvent::Event(ConnectorEvent::History { messages, .. }) = &events[4] else {
            panic!("{:?}", events[4]);
        };
        assert!(matches!(&messages[0].content, MessageContent::Text(t) if t == "chào cả nhóm"));
        assert!(matches!(&messages[1].content, MessageContent::Image(m) if m.mime == "image/jpeg"));
        assert!(messages[1].from_me);
        assert!(matches!(
            &events[6],
            HostEvent::Event(ConnectorEvent::SendConfirmed {
                local: LocalId(7),
                ..
            })
        ));
        assert!(
            matches!(&events[8], HostEvent::Event(ConnectorEvent::Status { status: ConnectionStatus::Reconnecting { attempt: 2, detail: Some(d) }, .. }) if d.contains("end of stream"))
        );
        assert!(matches!(
            &events[9],
            HostEvent::Event(ConnectorEvent::Status {
                status: ConnectionStatus::AuthExpired,
                ..
            })
        ));
        let n = events.len();
        let HostEvent::Event(ConnectorEvent::Received(edited)) = &events[n - 7] else {
            panic!("{:?}", events[n - 7]);
        };
        assert!(edited.edited && edited.reply_to.as_ref().is_some_and(|r| r.0 == "mid.0"));
        assert!(
            matches!(&events[n - 6], HostEvent::Event(ConnectorEvent::Reaction { emoji, .. }) if emoji == "❤")
        );
        assert!(
            matches!(&events[n - 5], HostEvent::Event(ConnectorEvent::Reaction { emoji, .. }) if emoji.is_empty())
        );
        assert!(
            matches!(&events[n - 4], HostEvent::Event(ConnectorEvent::Removed { message, .. }) if message.0 == "mid.3")
        );
        assert!(
            matches!(&events[n - 3], HostEvent::Event(ConnectorEvent::ReadBy { reader, up_to_ms: 1_765_000_000_001, .. }) if reader == "200")
        );
        assert!(
            matches!(&events[n - 2], HostEvent::Event(ConnectorEvent::Typing { sender, typing: true, .. }) if sender == "200")
        );
        assert!(
            matches!(events.last(), Some(HostEvent::Event(ConnectorEvent::ActionFailed { action, message, .. }))
            if action == "edit" && message.0 == "mid.4")
        );
    }

    #[test]
    fn a_chat_with_no_title_and_no_members_is_named_by_its_id_tail() {
        let raw = format!(
            r#"{{"id":"7712345678","last_activity_ms":1,"is_group":true,"e2ee":false,"participants":[],"capabilities":{CAPS}}}"#
        );
        let c: WireConversation = serde_json::from_str(&raw).unwrap();
        let conv = conversation_from_wire(c, &AccountId("100".into()), Platform::Messenger);
        assert_eq!(conv.title, "Chat …5678");
    }

    #[test]
    fn events_from_a_newer_connector_are_skipped_not_fatal() {
        let ev = decoded(&[HELLO, r#"{"v":1,"event":"poll_vote","conversation":"c"}"#]);
        assert!(
            matches!(&ev[1], HostEvent::Ignored { event } if event == "poll_vote"),
            "{:?}",
            ev[1]
        );
        let bad = decoded(&[HELLO, r#"{"v":1,"event":"received"}"#]);
        assert!(matches!(&bad[1], HostEvent::ProtocolError { .. }));
    }
    use crate::aio_core::{metric, Store};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const HELLO: &str =
        r#"{"v":1,"event":"hello","platform":"messenger","account":"fb:100","display_name":"Me"}"#;
    const CAPS: &str = r#"{"send_text":true,"send_attachment":true,"react":true,"full_history":true,"open_marks_read":false}"#;

    fn decoded(lines: &[&str]) -> Vec<HostEvent> {
        let mut d = Decoder::default();
        lines
            .iter()
            .map(|l| {
                d.decode(l).unwrap_or_else(|e| HostEvent::ProtocolError {
                    line_len: l.len(),
                    error: e,
                })
            })
            .collect()
    }

    #[test]
    fn maps_conversations_and_participants() {
        let conv = format!(
            r#"{{"v":1,"event":"conversations","conversations":[
                {{"id":"1","participants":[{{"id":"7","name":"Lan"}}],"last_activity_ms":5,"e2ee":true,"capabilities":{CAPS}}},
                {{"id":"2","title":"Nhóm","participants":[{{"id":"8"}}],"is_group":true,"unread":3,"capabilities":{CAPS}}}
            ]}}"#
        );
        let evs = decoded(&[HELLO, &conv.replace('\n', "")]);
        let HostEvent::Event(ConnectorEvent::Conversations {
            account,
            conversations,
        }) = &evs[1]
        else {
            panic!("{:?}", evs[1])
        };
        assert_eq!(account.0, "fb:100");
        assert_eq!(
            conversations[0].title, "Lan",
            "untitled DM is named by its peer"
        );
        assert!(conversations[0].end_to_end_encrypted);
        assert_eq!(conversations[0].platform, Platform::Messenger);
        assert_eq!(conversations[1].title, "Nhóm");
        assert_eq!(conversations[1].unread_count, 3);
        assert_eq!(
            conversations[1].participants[0].display_name, "8",
            "falls back to id"
        );
    }

    #[test]
    fn maps_messages_and_content_kinds() {
        let line = r#"{"v":1,"event":"history","conversation":"2","reached_start":true,"messages":[
            {"id":"m1","conversation":"2","sender":{"id":"8","name":"Bình"},"ts_ms":10,"content":{"type":"text","text":"chào"}},
            {"id":"m2","conversation":"2","sender":{"id":"100"},"from_me":true,"ts_ms":11,"content":{"type":"image","name":"a.jpg","mime":"image/jpeg","remote_ref":"att:1"}},
            {"id":"m3","conversation":"2","sender":{"id":"8"},"ts_ms":12,"content":{"type":"unsupported","kind":"poll"}}
        ]}"#
        .replace('\n', "");
        let evs = decoded(&[HELLO, &line]);
        let HostEvent::Event(ConnectorEvent::History {
            messages,
            reached_start,
            ..
        }) = &evs[1]
        else {
            panic!("{:?}", evs[1])
        };
        assert!(reached_start);
        assert_eq!(messages[0].content, MessageContent::Text("chào".into()));
        assert_eq!(messages[0].sender.display_name, "Bình");
        assert!(messages[1].from_me);
        assert!(
            matches!(&messages[1].content, MessageContent::Image(m) if m.remote_ref.as_deref() == Some("att:1"))
        );
        assert_eq!(
            messages[2].content,
            MessageContent::Unsupported("poll".into())
        );
    }

    #[test]
    fn maps_status_including_expired_session_and_failure() {
        let evs = decoded(&[
            HELLO,
            r#"{"v":1,"event":"status","status":"auth_expired"}"#,
            r#"{"v":1,"event":"status","status":"reconnecting","attempt":2}"#,
            r#"{"v":1,"event":"status","status":"reconnecting","attempt":3,"detail":"gateway: end of stream"}"#,
            r#"{"v":1,"event":"status","status":"failed","detail":"gateway closed"}"#,
        ]);
        let st: Vec<ConnectionStatus> = evs[1..]
            .iter()
            .map(|e| match e {
                HostEvent::Event(ConnectorEvent::Status { status, .. }) => status.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            st,
            [
                ConnectionStatus::AuthExpired,
                ConnectionStatus::Reconnecting {
                    attempt: 2,
                    detail: None
                },
                ConnectionStatus::Reconnecting {
                    attempt: 3,
                    detail: Some("gateway: end of stream".into())
                },
                ConnectionStatus::Failed("gateway closed".into()),
            ]
        );
    }

    #[test]
    fn rejects_bad_lines_without_keeping_their_content() {
        let evs = decoded(&[
            r#"{"v":1,"event":"status","status":"connected"}"#,
            HELLO,
            r#"{"v":2,"event":"status","status":"connected"}"#,
            "not json secret-ish text",
            r#"{"v":1,"event":"warp"}"#,
        ]);
        for (i, e) in evs.iter().enumerate() {
            if i == 1 {
                assert!(matches!(e, HostEvent::Hello { .. }));
            } else if i == 4 {
                // An event this host does not know is skipped, not fatal.
                assert!(
                    matches!(e, HostEvent::Ignored { event } if event == "warp"),
                    "{e:?}"
                );
            } else {
                let HostEvent::ProtocolError { error, .. } = e else {
                    panic!("{e:?}")
                };
                assert!(!error.contains("secret-ish"));
            }
        }
    }

    #[test]
    fn commands_serialize_with_version_and_no_extra_fields() {
        let cmd = command_to_wire(Command::Send {
            conversation: ConversationId("2".into()),
            local: LocalId(4),
            content: MessageContent::Text("hi".into()),
            reply_to: None,
            mentions: vec![],
        });
        let line = serde_json::to_string(&Envelope { v: 1, body: &cmd }).unwrap();
        assert_eq!(
            line,
            r#"{"v":1,"cmd":"send","conversation":"2","local":4,"content":{"type":"text","text":"hi"}}"#
        );
        let line = |c: Command| {
            serde_json::to_string(&Envelope {
                v: 1,
                body: &command_to_wire(c),
            })
            .unwrap()
        };
        let conv = || ConversationId("2".into());
        let mid = || MessageId("mid.9".into());
        assert_eq!(
            line(Command::Send {
                conversation: conv(),
                local: LocalId(5),
                content: MessageContent::Text("ok".into()),
                reply_to: Some(mid()),
                mentions: vec![],
            }),
            r#"{"v":1,"cmd":"send","conversation":"2","local":5,"content":{"type":"text","text":"ok"},"reply_to":"mid.9"}"#
        );
        assert_eq!(
            line(Command::Send {
                conversation: conv(),
                local: LocalId(6),
                content: MessageContent::Text("@Lan ok".into()),
                reply_to: None,
                mentions: vec![Participant {
                    id: "200".into(),
                    display_name: "Lan".into(),
                }],
            }),
            r#"{"v":1,"cmd":"send","conversation":"2","local":6,"content":{"type":"text","text":"@Lan ok"},"mentions":[{"id":"200","name":"Lan"}]}"#
        );
        assert_eq!(
            line(Command::React {
                conversation: conv(),
                message: mid(),
                emoji: "👍".into()
            }),
            r#"{"v":1,"cmd":"react","conversation":"2","message":"mid.9","emoji":"👍"}"#
        );
        assert_eq!(
            line(Command::Edit {
                conversation: conv(),
                message: mid(),
                text: "x".into()
            }),
            r#"{"v":1,"cmd":"edit","conversation":"2","message":"mid.9","text":"x"}"#
        );
        assert_eq!(
            line(Command::Unsend {
                conversation: conv(),
                message: mid()
            }),
            r#"{"v":1,"cmd":"unsend","conversation":"2","message":"mid.9"}"#
        );
        assert_eq!(
            line(Command::DeleteForMe {
                conversation: conv(),
                message: mid()
            }),
            r#"{"v":1,"cmd":"delete_for_me","conversation":"2","message":"mid.9"}"#
        );
    }

    /// A connector process end to end: spawn, receive events, send a command, see the
    /// optimistic message reconciled, and shut down.
    #[cfg(unix)]
    #[test]
    fn host_drives_a_fake_connector_process() {
        let script = format!(
            r#"echo '{HELLO}'
echo '{{"v":1,"event":"status","status":"connected"}}'
echo '{{"v":1,"event":"conversations","conversations":[{{"id":"2","title":"Nhóm","capabilities":{CAPS}}}]}}'
while IFS= read -r line; do
  case "$line" in
    *'"cmd":"send"'*) echo '{{"v":1,"event":"send_confirmed","conversation":"2","local":1,"id":"srv1","ts_ms":99}}' ;;
    *'"cmd":"shutdown"'*) exit 0 ;;
  esac
done
"#
        );
        let (tx, rx) = mpsc::channel();
        let mut host =
            ConnectorHost::spawn("sh", &["-c".into(), script], Stdio::null(), tx).unwrap();
        let t0 = Instant::now();
        let mut store = Store::new(4, 50);
        let next = || rx.recv_timeout(Duration::from_secs(5)).expect("event").1;

        let HostEvent::Hello {
            account,
            platform,
            display_name,
            ..
        } = next()
        else {
            panic!()
        };
        assert_eq!(
            (platform, display_name.as_str()),
            (Platform::Messenger, "Me")
        );
        store.add_account(
            crate::aio_core::Account {
                id: account.clone(),
                platform,
                display_name,
                status: ConnectionStatus::Connecting,
            },
            t0,
        );
        for _ in 0..2 {
            let HostEvent::Event(ev) = next() else {
                panic!()
            };
            store.apply(ev, Instant::now());
        }
        assert_eq!(
            store.account(&account).unwrap().status,
            ConnectionStatus::Connected
        );
        let conv = ConversationId("2".into());
        assert_eq!(store.conversation(&conv).unwrap().title, "Nhóm");

        let me = Participant {
            id: "100".into(),
            display_name: "Me".into(),
        };
        let (cmd, _) = store
            .send(
                &conv,
                MessageContent::Text("hi".into()),
                me,
                90,
                Instant::now(),
            )
            .unwrap();
        host.send(cmd).unwrap();
        let HostEvent::Event(ev) = next() else {
            panic!()
        };
        store.apply(ev, Instant::now());
        assert_eq!(store.messages(&conv)[0].id, MessageId("srv1".into()));
        assert_eq!(store.metrics.summary(metric::SEND_ACK).unwrap().count, 1);

        drop(host);
        assert!(matches!(next(), HostEvent::Exited { .. }));
    }
}
