//! The connector's state machine, kept free of I/O so it can be tested offline: commands
//! from AIO and gateway events go in; gateway tasks to send and wire events come out.
//!
//! One gateway socket stays open per connection. History and sends are tasks on it; their
//! results come back as pushes on the sync stream, not as task replies (the gateway's task
//! answer carries nothing useful), so they are matched here:
//! - history: the messages pushed for the requested thread after the fetch task, until the
//!   task is done and something arrived, or a timeout. One history fetch at a time, so a
//!   push for that thread is attributed to it.
//! - send: the first message pushed in that thread from this account with the same text,
//!   no older than the send minus 5 s (the rule Beirun/messenger-cli uses).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use messenger_client::gateway::Event;
use messenger_client::{ls, ops};
use serde_json::Value;

use crate::map::{self, Directory};
use crate::wire::{WireCommand, WireContent, WireEvent, WireMention, WireMessage};

/// Messages remembered so a later edit, which names only the message, can be placed.
const KNOWN_MESSAGES: usize = 5_000;

pub const HISTORY_TIMEOUT: Duration = Duration::from_secs(10);
pub const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_LABEL: &str = "46";
/// Send pacing, so a stuck key, a paste loop or a script cannot flood a chat from the
/// account (Meta limits fast senders). People typing stay far below both.
const SEND_LIMITS: [(usize, Duration); 2] =
    [(5, Duration::from_secs(5)), (30, Duration::from_secs(60))];
pub const SENDING_TOO_FAST: &str = "sending too fast: wait a few seconds, then /retry";
pub const NOT_CONNECTED_SEND: &str =
    "not connected to Messenger right now: /retry once it reconnects";
pub const NOT_CONNECTED_ACTION: &str =
    "not connected to Messenger right now: try again once it reconnects";
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(15);
// Task labels and payloads for reactions, edits and unsends: the field sets mautrix-meta
// sends (pkg/messagix/socket, fc00d7b). Not yet checked against a real account here.
const REACT_LABEL: &str = "29";
const EDIT_LABEL: &str = "742";
const UNSEND_LABEL: &str = "33";
/// `DeleteMessageMeOnlyTask`: queue "155", payload thread_key + message_id (as listed in
/// mautrix-meta; not yet tried on a real account).
const DELETE_FOR_ME_LABEL: &str = "155";
/// `ThreadMarkReadTask` (mautrix-meta `socket/threads.go`): queue is the thread key.
const MARK_READ_LABEL: &str = "21";
/// `MuteThreadTask` (mautrix-meta `socket/threads.go`): queue is the thread key.
const MUTE_LABEL: &str = "144";
/// `ThreadSourceType` MESSENGER_INBOX_IN_THREAD.
const IN_THREAD: i64 = 65537;

#[derive(Debug, PartialEq)]
pub struct Task {
    pub label: &'static str,
    pub queue: String,
    pub payload: Value,
}

#[derive(Debug, Default, PartialEq)]
pub struct Output {
    pub tasks: Vec<Task>,
    pub events: Vec<WireEvent>,
}

#[derive(Debug, Clone)]
struct HistoryReq {
    conversation: String,
    before_ms: Option<i64>,
    limit: usize,
}

struct InFlight {
    req: HistoryReq,
    /// Wall clock when the fetch went out: anything newer is live traffic, not this page.
    started_ms: i64,
    deadline: Instant,
    task_done: bool,
    buffer: Vec<WireMessage>,
}

#[derive(Debug, Clone, PartialEq)]
enum ActionKind {
    React(String),
    Edit(String),
    Unsend,
    /// Gone from your own view only; the others still see it.
    DeleteForMe,
    /// Notifications off until then: negative for good, 0 back on.
    Mute(i64),
}

impl ActionKind {
    fn name(&self) -> &'static str {
        match self {
            ActionKind::React(_) => "react",
            ActionKind::Edit(_) => "edit",
            ActionKind::Unsend => "unsend",
            ActionKind::DeleteForMe => "delete_for_me",
            ActionKind::Mute(_) => "mute",
        }
    }
}

struct PendingAction {
    conversation: String,
    message: String,
    kind: ActionKind,
    deadline: Instant,
}

struct PendingSend {
    conversation: String,
    local: u64,
    text: String,
    sent_after_ms: i64,
    deadline: Instant,
}

pub struct Engine {
    me: String,
    pub dir: Directory,
    connected: bool,
    /// Signed out or stopped for good: requests are answered at once instead of queued.
    closed: bool,
    queue: VecDeque<HistoryReq>,
    inflight: Option<InFlight>,
    sends: Vec<PendingSend>,
    actions: Vec<PendingAction>,
    /// A request for older conversations waits for the history fetch in flight, so the
    /// gateway's task answers stay attributable.
    more_pending: bool,
    known: HashMap<String, WireMessage>,
    known_order: VecDeque<String>,
    /// Newest read mark sent per conversation, so repeats do not reach the gateway.
    read_marks: HashMap<String, i64>,
    /// How far each other person has read, per chat, as last passed on.
    read_by: HashMap<(String, String), i64>,
    /// When recent sends went out, for `SEND_LIMITS`.
    recent_sends: VecDeque<Instant>,
}

/// Text as compared for a send's echo: Messenger may trim it and normalise line ends.
fn normalized(text: &str) -> String {
    text.replace("\r\n", "\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `FetchThreadsTask` for the threads older than `reference` (mautrix-meta's field set; the
/// newest-first variant is `messenger_client::ls::fetch_threads`).
pub fn fetch_older_threads(sync_group: u8, reference_key: i64, reference_ms: i64) -> Value {
    serde_json::json!({
        "is_after": 0,
        "parent_thread_key": -1,
        "reference_thread_key": reference_key,
        "reference_activity_timestamp": reference_ms,
        "additional_pages_to_fetch": 0,
        "cursor": null,
        "messaging_tag": null,
        "sync_group": sync_group,
    })
}

/// `LSSendMessage`'s task payload as Beirun/messenger-cli builds it (text only); a reply
/// adds `reply_metadata` as mautrix-meta fills it (source type 1, reply type 0), and tags
/// add `mention_data` (see [`mention_data`]).
pub fn send_task(
    thread_key: i64,
    text: &str,
    sync_group: u8,
    otid_us: i64,
    reply_to: Option<&str>,
    mentions: &[WireMention],
) -> Value {
    let has_links = text.contains("http://") || text.contains("https://");
    let mut task = serde_json::json!({
        "thread_id": thread_key,
        "otid": otid_us.to_string(),
        "source": 65537,
        "send_type": 1,
        "sync_group": sync_group,
        "initiating_source": 1,
        "skip_url_preview_gen": 0,
        "text_has_links": i32::from(has_links),
        "multitab_env": 0,
        "text": text,
    });
    if let Some(mid) = reply_to {
        task["reply_metadata"] = serde_json::json!({
            "reply_source_id": mid,
            "reply_source_type": 1,
            "reply_type": 0,
        });
    }
    if let Some(data) = mention_data(text, mentions) {
        task["mention_data"] = data;
    }
    task
}

/// `SendMessageTask.mention_data` as mautrix-meta writes it (socket/threads.go
/// `MentionData`, textfmt/from-matrix.go): four comma-separated lists of ids, offsets and
/// lengths of each `@name` in the text, counted in UTF-16 units, and type `p` (a person).
/// Each tag is looked for after the previous one; one whose `@name` is not in the text, or
/// whose id is not a number, is left out. None when no tag is left.
pub fn mention_data(text: &str, mentions: &[WireMention]) -> Option<Value> {
    let mut ids = Vec::new();
    let mut offsets = Vec::new();
    let mut lengths = Vec::new();
    let mut from = 0;
    for m in mentions {
        if m.id.is_empty() || !m.id.bytes().all(|b| b.is_ascii_digit()) || m.name.is_empty() {
            continue;
        }
        let tag = format!("@{}", m.name);
        let Some(at) = text[from..].find(&tag).map(|i| i + from) else {
            continue;
        };
        ids.push(m.id.clone());
        offsets.push(text[..at].encode_utf16().count().to_string());
        lengths.push(tag.encode_utf16().count().to_string());
        from = at + tag.len();
    }
    if ids.is_empty() {
        return None;
    }
    let types = vec!["p"; ids.len()];
    Some(serde_json::json!({
        "mention_ids": ids.join(","),
        "mention_offsets": offsets.join(","),
        "mention_lengths": lengths.join(","),
        "mention_types": types.join(","),
    }))
}

/// `SendReactionTask`; an empty `emoji` removes this account's reaction.
pub fn react_task(thread_key: i64, message: &str, actor: i64, emoji: &str, now_ms: i64) -> Value {
    serde_json::json!({
        "thread_key": thread_key,
        "timestamp_ms": now_ms,
        "message_id": message,
        "actor_id": actor,
        "reaction": emoji,
        "reaction_style": null,
        "sync_group": 1,
        "send_attribution": IN_THREAD,
    })
}

impl Engine {
    pub fn new(me: String) -> Self {
        Self {
            dir: Directory {
                me: me.clone(),
                ..Directory::default()
            },
            me,
            connected: false,
            closed: false,
            queue: VecDeque::new(),
            inflight: None,
            sends: Vec::new(),
            actions: Vec::new(),
            more_pending: false,
            known: HashMap::new(),
            known_order: VecDeque::new(),
            read_marks: HashMap::new(),
            read_by: HashMap::new(),
            recent_sends: VecDeque::new(),
        }
    }

    fn sending_too_fast(&self, now: Instant) -> bool {
        SEND_LIMITS.iter().any(|&(most, window)| {
            self.recent_sends
                .iter()
                .filter(|&&at| now.saturating_duration_since(at) < window)
                .count()
                >= most
        })
    }

    /// No connection will come any more (signed out, checkpoint): answer from what is known.
    pub fn close(&mut self) -> Output {
        let mut out = self.on_disconnected();
        self.closed = true;
        for req in self.queue.drain(..) {
            out.events.push(WireEvent::History {
                conversation: req.conversation,
                messages: vec![],
                reached_start: false,
            });
        }
        out
    }

    fn remember(&mut self, msg: &WireMessage) {
        if self.known.insert(msg.id.clone(), msg.clone()).is_none() {
            self.known_order.push_back(msg.id.clone());
        }
        while self.known_order.len() > KNOWN_MESSAGES {
            if let Some(old) = self.known_order.pop_front() {
                self.known.remove(&old);
            }
        }
    }

    /// The earliest moment `tick` has something to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        let h = self.inflight.as_ref().map(|f| f.deadline);
        let s = self.sends.iter().map(|s| s.deadline);
        let a = self.actions.iter().map(|a| a.deadline);
        h.into_iter().chain(s).chain(a).min()
    }

    /// A fresh snapshot of `sync_group`: learn it and return the conversation list.
    pub fn snapshot(&mut self, steps: &Value, sync_group: u8) {
        self.dir.learn(&ls::calls(steps), sync_group);
    }

    pub fn conversations(&self) -> WireEvent {
        WireEvent::Conversations {
            conversations: self.dir.conversations(),
        }
    }

    pub fn on_connected(&mut self, now: Instant, wall_ms: i64) -> Output {
        self.connected = true;
        let mut out = Output::default();
        self.start_next_history(now, wall_ms, &mut out);
        out
    }

    /// The socket is gone: unconfirmed sends fail (they may still have been delivered),
    /// an unfinished history request goes back to the front of the queue.
    pub fn on_disconnected(&mut self) -> Output {
        self.connected = false;
        let mut out = Output::default();
        for s in self.sends.drain(..) {
            out.events.push(WireEvent::SendFailed {
                conversation: s.conversation,
                local: s.local,
                error: "connection lost before Messenger confirmed the message; it may still \
                        have been delivered"
                    .into(),
            });
        }
        for a in self.actions.drain(..) {
            out.events.push(WireEvent::ActionFailed {
                conversation: a.conversation,
                message: a.message,
                action: a.kind.name().into(),
                error: "connection lost before Messenger confirmed it; it may still apply".into(),
            });
        }
        if let Some(f) = self.inflight.take() {
            self.queue.push_front(f.req);
        }
        out
    }

    pub fn on_command(&mut self, cmd: WireCommand, now: Instant, wall_us: i64) -> Output {
        let mut out = Output::default();
        let wall_ms = wall_us / 1000;
        match cmd {
            WireCommand::LoadConversations => out.events.push(self.conversations()),
            WireCommand::LoadHistory {
                conversation,
                before_ms,
                limit,
            } => {
                let readable = self
                    .dir
                    .threads
                    .get(&conversation)
                    .is_some_and(|t| !t.encrypted(&self.dir));
                if readable && !self.closed {
                    self.queue.push_back(HistoryReq {
                        conversation,
                        before_ms,
                        limit: limit.clamp(1, 200),
                    });
                    self.start_next_history(now, wall_ms, &mut out);
                } else {
                    // Unknown, end-to-end encrypted, or no connection will come: nothing to give.
                    out.events.push(WireEvent::History {
                        conversation,
                        messages: vec![],
                        reached_start: false,
                    });
                }
            }
            WireCommand::React {
                conversation,
                message,
                emoji,
            } => self.act(
                conversation,
                message,
                ActionKind::React(emoji),
                now,
                wall_ms,
                &mut out,
            ),
            WireCommand::Edit {
                conversation,
                message,
                text,
            } => self.act(
                conversation,
                message,
                ActionKind::Edit(text),
                now,
                wall_ms,
                &mut out,
            ),
            WireCommand::Unsend {
                conversation,
                message,
            } => self.act(
                conversation,
                message,
                ActionKind::Unsend,
                now,
                wall_ms,
                &mut out,
            ),
            WireCommand::DeleteForMe {
                conversation,
                message,
            } => self.act(
                conversation,
                message,
                ActionKind::DeleteForMe,
                now,
                wall_ms,
                &mut out,
            ),
            WireCommand::Send {
                conversation,
                local,
                content,
                reply_to,
                mentions,
            } => {
                let fail = |error: &str| WireEvent::SendFailed {
                    conversation: conversation.clone(),
                    local,
                    error: error.into(),
                };
                let thread = self.dir.threads.get(&conversation);
                let key: Option<i64> = conversation.parse().ok();
                let event = match (thread, key, &content) {
                    (None, _, _) | (_, None, _) => Some(fail("unknown conversation")),
                    (Some(t), _, _) if t.encrypted(&self.dir) => Some(fail(
                        "end-to-end encrypted chat: this connector cannot send there yet",
                    )),
                    (_, _, c) if !matches!(c, WireContent::Text { .. }) => {
                        Some(fail("only text can be sent by this connector so far"))
                    }
                    (_, _, WireContent::Text { text }) if text.trim().is_empty() => {
                        Some(fail("empty message"))
                    }
                    _ if self.closed => Some(fail(
                        "signed out of Messenger: sign in again, then restart AIO",
                    )),
                    _ if !self.connected => Some(fail(NOT_CONNECTED_SEND)),
                    _ if self.sending_too_fast(now) => Some(fail(SENDING_TOO_FAST)),
                    (Some(t), Some(key), WireContent::Text { text }) => {
                        let longest = SEND_LIMITS.iter().map(|l| l.1).max().unwrap_or_default();
                        self.recent_sends
                            .retain(|&at| now.saturating_duration_since(at) < longest);
                        self.recent_sends.push_back(now);
                        out.tasks.push(Task {
                            label: SEND_LABEL,
                            queue: key.to_string(),
                            payload: send_task(
                                key,
                                text,
                                t.sync_group,
                                wall_us,
                                reply_to.as_deref(),
                                &mentions,
                            ),
                        });
                        self.sends.push(PendingSend {
                            conversation: conversation.clone(),
                            local,
                            text: text.clone(),
                            sent_after_ms: wall_ms - 5_000,
                            deadline: now + SEND_TIMEOUT,
                        });
                        None
                    }
                    _ => Some(fail("unsupported message")),
                };
                out.events.extend(event);
            }
            WireCommand::LoadMoreConversations => {
                if self.connected {
                    self.more_pending = true;
                    self.start_next_history(now, wall_ms, &mut out);
                }
            }
            WireCommand::MarkRead {
                conversation,
                up_to_ms,
            } => {
                let thread = self.dir.threads.get(&conversation);
                let key: Option<i64> = conversation.parse().ok();
                let newer = self
                    .read_marks
                    .get(&conversation)
                    .is_none_or(|&prev| up_to_ms > prev);
                if let (Some(t), Some(key)) = (thread, key)
                    && !t.encrypted(&self.dir)
                    && self.connected
                    && !self.closed
                    && up_to_ms > 0
                    && newer
                {
                    out.tasks.push(Task {
                        label: MARK_READ_LABEL,
                        queue: key.to_string(),
                        payload: serde_json::json!({
                            "thread_id": key,
                            "last_read_watermark_ts": up_to_ms,
                            "sync_group": t.sync_group,
                        }),
                    });
                    self.read_marks.insert(conversation, up_to_ms);
                }
            }
            WireCommand::Mute {
                conversation,
                until_ms,
            } => self.mute(conversation, until_ms, now, &mut out),
            WireCommand::Shutdown => {}
        }
        out
    }

    fn mute(&mut self, conversation: String, until_ms: i64, now: Instant, out: &mut Output) {
        let thread = self.dir.threads.get(&conversation);
        let key: Option<i64> = conversation.parse().ok();
        let why = match (thread, key) {
            (None, _) | (_, None) => Some("unknown conversation"),
            (Some(t), _) if t.encrypted(&self.dir) => {
                Some("end-to-end encrypted chat: this connector cannot change its settings")
            }
            _ if self.closed => Some("signed out of Messenger: sign in again, then restart AIO"),
            _ if !self.connected => Some(NOT_CONNECTED_ACTION),
            _ => None,
        };
        if let Some(why) = why {
            out.events.push(WireEvent::ActionFailed {
                conversation,
                message: String::new(),
                action: "mute".into(),
                error: why.into(),
            });
            return;
        }
        let (Some(t), Some(key)) = (thread, key) else {
            return;
        };
        out.tasks.push(Task {
            label: MUTE_LABEL,
            queue: key.to_string(),
            payload: serde_json::json!({
                "thread_key": key,
                "mailbox_type": 0,
                "mute_expire_time_ms": until_ms,
                "sync_group": t.sync_group,
            }),
        });
        self.actions
            .retain(|a| !(a.conversation == conversation && matches!(a.kind, ActionKind::Mute(_))));
        self.actions.push(PendingAction {
            conversation,
            message: String::new(),
            kind: ActionKind::Mute(until_ms),
            deadline: now + ACTION_TIMEOUT,
        });
    }

    pub fn on_event(&mut self, event: Event, now: Instant, wall_ms: i64) -> Output {
        let mut out = Output::default();
        match event {
            Event::TaskDone => {
                if let Some(f) = &mut self.inflight {
                    f.task_done = true;
                }
            }
            Event::Sync { database, steps } => {
                let sync_group = u8::try_from(database).unwrap_or(map::INBOX);
                let calls = ls::calls(&steps);
                for key in self.dir.learn(&calls, sync_group) {
                    if let Some(got) = self.dir.threads.get(&key).map(|t| t.muted_until_ms) {
                        self.actions.retain(|a| {
                            !(a.conversation == key
                                && matches!(a.kind, ActionKind::Mute(want)
                                    if want.signum() == got.signum()))
                        });
                    }
                    out.events.extend(
                        self.dir
                            .conversation(&key)
                            .map(|conversation| WireEvent::ConversationUpdated { conversation }),
                    );
                }
                for msg in map::messages(&calls, sync_group, &self.me, &self.dir) {
                    let unsent = matches!(&msg.content, WireContent::Unsupported { kind } if kind == "unsent");
                    if unsent {
                        self.confirm(&msg.id, |k| *k == ActionKind::Unsend);
                    }
                    // A new version of a message already passed on (removed, or changed) is
                    // news now, even when it is as old as the page being fetched.
                    let update = unsent
                        || self
                            .known
                            .get(&msg.id)
                            .is_some_and(|k| k.content != msg.content);
                    self.remember(&msg);
                    self.route(msg, sync_group, update, &mut out);
                }
                // An edit names only the message: place it through what was seen of it.
                for e in calls.iter().filter_map(|op| ops::edit(op)) {
                    self.confirm(&e.message_id, |k| matches!(k, ActionKind::Edit(_)));
                    if let Some(mut msg) = self.known.get(&e.message_id).cloned() {
                        msg.content = WireContent::Text { text: e.text };
                        msg.edited = true;
                        self.remember(&msg);
                        out.events.push(WireEvent::Received { message: msg });
                    }
                }
                // Gone from this account's view: deleted here or on another device.
                for (thread, message) in map::deleted_messages(&calls) {
                    self.confirm(message, |k| *k == ActionKind::DeleteForMe);
                    self.known.remove(message);
                    if self.dir.threads.contains_key(thread) {
                        out.events.push(WireEvent::Removed {
                            conversation: thread.into(),
                            message: message.into(),
                        });
                    }
                }
                for r in map::reactions(&calls) {
                    if let WireEvent::Reaction {
                        message,
                        actor,
                        emoji,
                        ..
                    } = &r
                        && *actor == self.me
                    {
                        self.confirm(message, |k| *k == ActionKind::React(emoji.clone()));
                    }
                    out.events.push(r);
                }
                for (thread, reader, at) in map::read_marks(&calls) {
                    if reader == self.me || !self.dir.threads.contains_key(thread) {
                        continue;
                    }
                    let seen = self
                        .read_by
                        .entry((thread.to_string(), reader.to_string()))
                        .or_insert(0);
                    if at > *seen {
                        *seen = at;
                        out.events.push(WireEvent::ReadBy {
                            conversation: thread.into(),
                            reader: reader.into(),
                            up_to_ms: at,
                        });
                    }
                }
                for (thread, sender, typing) in map::typing(&calls) {
                    if sender != self.me && self.dir.threads.contains_key(thread) {
                        out.events.push(WireEvent::Typing {
                            conversation: thread.into(),
                            sender: sender.into(),
                            typing,
                        });
                    }
                }
            }
        }
        self.finish_history_if_ready(now, wall_ms, false, &mut out);
        out
    }

    /// A reaction, edit or unsend: checked here, sent as a task, then confirmed by its echo
    /// or failed at `ACTION_TIMEOUT`.
    fn act(
        &mut self,
        conversation: String,
        message: String,
        kind: ActionKind,
        now: Instant,
        wall_ms: i64,
        out: &mut Output,
    ) {
        let refuse = |error: &str| WireEvent::ActionFailed {
            conversation: conversation.clone(),
            message: message.clone(),
            action: kind.name().into(),
            error: error.into(),
        };
        let key: Option<i64> = conversation.parse().ok();
        let thread = self.dir.threads.get(&conversation);
        let known = self.known.get(&message);
        let why = match (&kind, thread, key) {
            (_, None, _) | (_, _, None) => Some("unknown conversation"),
            (_, Some(t), _) if t.encrypted(&self.dir) => {
                Some("end-to-end encrypted chat: this connector cannot change messages there")
            }
            _ if !message.starts_with("mid.") => Some("not a Messenger message id"),
            (ActionKind::Edit(text), _, _) if text.trim().is_empty() => Some("empty text"),
            (ActionKind::Edit(_) | ActionKind::Unsend, _, _)
                if known.is_some_and(|m| !m.from_me) =>
            {
                Some("only your own messages can be changed")
            }
            _ if self.closed => Some("signed out of Messenger: sign in again, then restart AIO"),
            _ if !self.connected => Some(NOT_CONNECTED_ACTION),
            _ => None,
        };
        if let Some(why) = why {
            out.events.push(refuse(why));
            return;
        }
        let key = key.expect("checked above");
        let me: i64 = self.me.parse().unwrap_or_default();
        let task = match &kind {
            ActionKind::React(emoji) => Task {
                label: REACT_LABEL,
                queue: serde_json::json!(["reaction", message]).to_string(),
                payload: react_task(key, &message, me, emoji, wall_ms),
            },
            ActionKind::Edit(text) => Task {
                label: EDIT_LABEL,
                queue: "edit_message".into(),
                payload: serde_json::json!({ "message_id": message, "text": text }),
            },
            ActionKind::Unsend => Task {
                label: UNSEND_LABEL,
                queue: "unsend_message".into(),
                payload: serde_json::json!({ "message_id": message }),
            },
            ActionKind::DeleteForMe => Task {
                label: DELETE_FOR_ME_LABEL,
                queue: DELETE_FOR_ME_LABEL.into(),
                payload: serde_json::json!({ "thread_key": key, "message_id": message }),
            },
            // Settings of a whole chat go through `mute`, not a message action.
            ActionKind::Mute(_) => return,
        };
        out.tasks.push(task);
        self.actions
            .retain(|a| !(a.message == message && a.kind.name() == kind.name()));
        self.actions.push(PendingAction {
            conversation,
            message,
            kind,
            deadline: now + ACTION_TIMEOUT,
        });
    }

    /// An echo that settles a pending action.
    fn confirm(&mut self, message: &str, matches: impl Fn(&ActionKind) -> bool) {
        self.actions
            .retain(|a| !(a.message == message && matches(&a.kind)));
    }

    pub fn tick(&mut self, now: Instant, wall_ms: i64) -> Output {
        let mut out = Output::default();
        let (late, kept): (Vec<_>, Vec<_>) =
            self.actions.drain(..).partition(|a| now >= a.deadline);
        self.actions = kept;
        for a in late {
            out.events.push(WireEvent::ActionFailed {
                conversation: a.conversation,
                message: a.message,
                action: a.kind.name().into(),
                error: "Messenger did not confirm it in time; it may still apply".into(),
            });
        }
        let (expired, kept): (Vec<_>, Vec<_>) =
            self.sends.drain(..).partition(|s| now >= s.deadline);
        self.sends = kept;
        for s in expired {
            out.events.push(WireEvent::SendFailed {
                conversation: s.conversation,
                local: s.local,
                error: "Messenger did not confirm the message in time; it may still arrive".into(),
            });
        }
        let timed_out = self.inflight.as_ref().is_some_and(|f| now >= f.deadline);
        self.finish_history_if_ready(now, wall_ms, timed_out, &mut out);
        out
    }

    fn route(&mut self, msg: WireMessage, sync_group: u8, update: bool, out: &mut Output) {
        // A send's echo first: it may land while that thread's history is being fetched.
        if msg.from_me
            && let WireContent::Text { text } = &msg.content
            && let Some(i) = self.sends.iter().position(|s| {
                s.conversation == msg.conversation
                    && msg.ts_ms >= s.sent_after_ms
                    && normalized(&s.text) == normalized(text)
            })
        {
            let s = self.sends.remove(i);
            out.events.push(WireEvent::SendConfirmed {
                conversation: s.conversation,
                local: s.local,
                id: msg.id,
                ts_ms: msg.ts_ms,
            });
            return;
        }
        if let Some(f) = &mut self.inflight
            && f.req.conversation == msg.conversation
        {
            // Newer than the fetch, or than the page asked for: live traffic, shown now
            // rather than held for the page (or dropped by its filter).
            let live = update
                || msg.ts_ms > f.started_ms
                || f.req.before_ms.is_some_and(|b| msg.ts_ms >= b);
            if !live {
                f.buffer.push(msg);
                return;
            }
        }
        if self
            .dir
            .ensure_thread(&msg.conversation, sync_group, msg.ts_ms)
        {
            out.events.extend(
                self.dir
                    .conversation(&msg.conversation)
                    .map(|conversation| WireEvent::ConversationUpdated { conversation }),
            );
        }
        out.events.push(WireEvent::Received { message: msg });
    }

    fn start_next_history(&mut self, now: Instant, wall_ms: i64, out: &mut Output) {
        if !self.connected || self.inflight.is_some() {
            return;
        }
        if self.more_pending {
            self.more_pending = false;
            if let Some(task) = self.older_threads_task() {
                out.tasks.push(task);
            }
        }
        let Some(req) = self.queue.pop_front() else {
            return;
        };
        let (Some(t), Ok(key)) = (
            self.dir.threads.get(&req.conversation),
            req.conversation.parse::<i64>(),
        ) else {
            out.events.push(WireEvent::History {
                conversation: req.conversation,
                messages: vec![],
                reached_start: false,
            });
            return self.start_next_history(now, wall_ms, out);
        };
        out.tasks.push(Task {
            label: ls_fetch_label(),
            queue: format!("mrq.{key}"),
            payload: ls::fetch_messages(key, req.before_ms.unwrap_or(wall_ms), t.sync_group),
        });
        self.inflight = Some(InFlight {
            req,
            started_ms: wall_ms,
            deadline: now + HISTORY_TIMEOUT,
            task_done: false,
            buffer: Vec::new(),
        });
    }

    fn finish_history_if_ready(
        &mut self,
        now: Instant,
        wall_ms: i64,
        force: bool,
        out: &mut Output,
    ) {
        let ready = self
            .inflight
            .as_ref()
            .is_some_and(|f| force || (f.task_done && !f.buffer.is_empty()));
        if !ready {
            return;
        }
        let f = self.inflight.take().expect("checked above");
        let mut msgs = f.buffer;
        if let Some(before) = f.req.before_ms {
            msgs.retain(|m| m.ts_ms < before);
        }
        msgs.sort_by(|a, b| (a.ts_ms, &a.id).cmp(&(b.ts_ms, &b.id)));
        msgs.dedup_by(|a, b| a.id == b.id);
        // Never cut inside a run of same-time messages: the next page is asked for before
        // this one's oldest time (exclusive) and would skip the rest of the run.
        let mut skip = msgs.len().saturating_sub(f.req.limit);
        while skip > 0 && msgs[skip - 1].ts_ms == msgs[skip].ts_ms {
            skip -= 1;
        }
        let messages: Vec<_> = msgs.into_iter().skip(skip).collect();
        // An older page that came back empty is the start of the conversation. A guess, not
        // something the protocol states.
        let reached_start = messages.is_empty() && f.req.before_ms.is_some() && f.task_done;
        out.events.push(WireEvent::History {
            conversation: f.req.conversation,
            messages,
            reached_start,
        });
        self.start_next_history(now, wall_ms, out);
    }
}

impl Engine {
    /// The oldest listed inbox thread is where the next page of threads starts.
    fn older_threads_task(&self) -> Option<Task> {
        let oldest = self
            .dir
            .threads
            .values()
            .filter(|t| t.sync_group == map::INBOX && t.last_activity_ms > 0)
            .min_by_key(|t| (t.last_activity_ms, t.key.clone()))?;
        let key: i64 = oldest.key.parse().ok()?;
        Some(Task {
            label: ls::FETCH_THREADS.0,
            queue: ls::FETCH_THREADS.1.to_owned(),
            payload: fetch_older_threads(map::INBOX, key, oldest.last_activity_ms),
        })
    }
}

fn ls_fetch_label() -> &'static str {
    ls::FETCH_MESSAGES
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::INBOX;
    use crate::map::fixtures::*;

    const TS: i64 = 1_765_000_000_000;

    fn engine() -> (Engine, Instant) {
        let mut e = Engine::new("100".into());
        e.snapshot(
            &steps(vec![
                contact("200", "Lan"),
                peer("111", "200"),
                thread("111", None, TS),
                thread("222", Some("Team"), TS + 5),
            ]),
            INBOX,
        );
        let now = Instant::now();
        e.on_connected(now, TS);
        (e, now)
    }

    fn sync(calls: Vec<Value>) -> Event {
        Event::Sync {
            database: 1,
            steps: steps(calls),
        }
    }

    #[test]
    fn a_history_page_does_not_split_messages_that_share_a_millisecond() {
        // The next page is asked for before this page's oldest time (exclusive): cutting
        // inside a same-time run would lose the older part of it for good.
        let (mut e, now) = engine();
        e.on_command(
            WireCommand::LoadHistory {
                conversation: "222".into(),
                before_ms: None,
                limit: 2,
            },
            now,
            TS * 1000,
        );
        e.on_event(
            sync(vec![
                message("222", "mid.1", "200", TS - 20, Some("a")),
                message("222", "mid.2", "200", TS - 20, Some("b")),
                message("222", "mid.3", "200", TS - 1, Some("c")),
                message("222", "mid.0", "200", TS - 40, Some("older")),
            ]),
            now,
            TS,
        );
        let out = e.on_event(Event::TaskDone, now, TS);
        let WireEvent::History { messages, .. } = &out.events[0] else {
            panic!("{:?}", out.events)
        };
        let ids: Vec<_> = messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["mid.1", "mid.2", "mid.3"]);
    }

    #[test]
    fn history_is_one_task_and_collects_pushes_for_that_thread() {
        let (mut e, now) = engine();
        let out = e.on_command(
            WireCommand::LoadHistory {
                conversation: "222".into(),
                before_ms: None,
                limit: 2,
            },
            now,
            TS * 1000,
        );
        assert_eq!(out.tasks.len(), 1);
        assert_eq!(out.tasks[0].label, "228");
        assert_eq!(out.tasks[0].queue, "mrq.222");

        // A second request waits for the first.
        let out2 = e.on_command(
            WireCommand::LoadHistory {
                conversation: "222".into(),
                before_ms: Some(TS - 10),
                limit: 2,
            },
            now,
            TS * 1000,
        );
        assert!(out2.tasks.is_empty());

        let out = e.on_event(
            sync(vec![
                message("222", "mid.3", "200", TS - 1, Some("c")),
                message("222", "mid.1", "200", TS - 30, Some("a")),
                message("222", "mid.2", "100", TS - 20, Some("b")),
                message("333", "mid.x", "200", TS, Some("other thread")),
            ]),
            now,
            TS,
        );
        // The other thread's message is live traffic, listed first since 333 was unknown.
        assert!(
            matches!(&out.events[0], WireEvent::ConversationUpdated { conversation } if conversation.id == "333")
        );
        assert!(matches!(&out.events[1], WireEvent::Received { message } if message.id == "mid.x"));
        assert_eq!(out.events.len(), 2);

        let out = e.on_event(Event::TaskDone, now, TS);
        let WireEvent::History {
            conversation,
            messages,
            reached_start,
        } = &out.events[0]
        else {
            panic!("{:?}", out.events)
        };
        assert_eq!(conversation, "222");
        let ids: Vec<_> = messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["mid.2", "mid.3"], "newest `limit`, oldest first");
        assert!(!reached_start);
        // ...and the queued request starts.
        assert_eq!(out.tasks.len(), 1);

        // It times out empty, and an empty older page counts as the start only once the
        // task answered.
        let out = e.tick(now + HISTORY_TIMEOUT, TS);
        assert!(
            matches!(&out.events[0], WireEvent::History { messages, reached_start: false, .. } if messages.is_empty())
        );
    }

    #[test]
    fn encrypted_and_unknown_threads_get_no_task() {
        let (mut e, now) = engine();
        for conv in ["111", "nope"] {
            let out = e.on_command(
                WireCommand::LoadHistory {
                    conversation: conv.into(),
                    before_ms: None,
                    limit: 10,
                },
                now,
                TS * 1000,
            );
            assert!(out.tasks.is_empty());
            assert!(
                matches!(&out.events[0], WireEvent::History { messages, .. } if messages.is_empty())
            );
            let out = e.on_command(
                WireCommand::Send {
                    conversation: conv.into(),
                    local: 1,
                    reply_to: None,
                    mentions: vec![],
                    content: WireContent::Text { text: "hi".into() },
                },
                now,
                TS * 1000,
            );
            assert!(out.tasks.is_empty());
            assert!(matches!(&out.events[0], WireEvent::SendFailed { .. }));
        }
    }

    #[test]
    fn send_is_confirmed_by_its_echo_not_received_twice() {
        let (mut e, now) = engine();
        let out = e.on_command(
            WireCommand::Send {
                conversation: "222".into(),
                local: 7,
                reply_to: None,
                mentions: vec![],
                content: WireContent::Text {
                    text: "xin chào".into(),
                },
            },
            now,
            TS * 1000,
        );
        assert_eq!(out.tasks[0].label, "46");
        assert_eq!(out.tasks[0].queue, "222");
        assert_eq!(out.tasks[0].payload["text"], "xin chào");
        assert_eq!(out.tasks[0].payload["thread_id"], 222);
        assert_eq!(out.tasks[0].payload["otid"], (TS * 1000).to_string());

        // Someone else saying the same thing does not confirm it.
        let out = e.on_event(
            sync(vec![message(
                "222",
                "mid.o",
                "200",
                TS + 1,
                Some("xin chào"),
            )]),
            now,
            TS,
        );
        assert!(matches!(&out.events[0], WireEvent::Received { .. }));

        let out = e.on_event(
            sync(vec![message(
                "222",
                "mid.me",
                "100",
                TS + 2,
                Some("xin chào"),
            )]),
            now,
            TS,
        );
        assert_eq!(
            out.events,
            vec![WireEvent::SendConfirmed {
                conversation: "222".into(),
                local: 7,
                id: "mid.me".into(),
                ts_ms: TS + 2
            }]
        );
        assert!(e.next_deadline().is_none());
    }

    #[test]
    fn unconfirmed_sends_fail_on_timeout_and_on_disconnect() {
        let (mut e, now) = engine();
        let send = |local| WireCommand::Send {
            conversation: "222".into(),
            local,
            reply_to: None,
            mentions: vec![],
            content: WireContent::Text { text: "x".into() },
        };
        e.on_command(send(1), now, TS * 1000);
        assert!(
            e.tick(now + SEND_TIMEOUT - Duration::from_millis(1), TS)
                .events
                .is_empty()
        );
        let out = e.tick(now + SEND_TIMEOUT, TS);
        assert!(matches!(
            &out.events[0],
            WireEvent::SendFailed { local: 1, .. }
        ));

        e.on_command(send(2), now, TS * 1000);
        let out = e.on_disconnected();
        assert!(matches!(
            &out.events[0],
            WireEvent::SendFailed { local: 2, .. }
        ));
        // Offline sends fail at once instead of queueing silently.
        let out = e.on_command(send(3), now, TS * 1000);
        assert!(out.tasks.is_empty());
        assert!(matches!(
            &out.events[0],
            WireEvent::SendFailed { local: 3, .. }
        ));
    }

    #[test]
    fn while_reconnecting_a_send_fails_with_the_way_to_send_it_later() {
        let (mut e, now) = engine();
        e.on_disconnected();
        let out = e.on_command(
            WireCommand::Send {
                conversation: "222".into(),
                local: 1,
                reply_to: None,
                mentions: vec![],
                content: WireContent::Text { text: "x".into() },
            },
            now,
            TS * 1000,
        );
        assert!(out.tasks.is_empty());
        assert!(
            matches!(&out.events[..], [WireEvent::SendFailed { error, .. }] if error == NOT_CONNECTED_SEND && error.contains("/retry"))
        );
        let out = e.on_command(
            WireCommand::Mute {
                conversation: "222".into(),
                until_ms: -1,
            },
            now,
            TS * 1000,
        );
        assert!(
            matches!(&out.events[..], [WireEvent::ActionFailed { error, .. }] if error == NOT_CONNECTED_ACTION)
        );
    }

    #[test]
    fn sends_are_paced_per_few_seconds_and_per_minute() {
        let (mut e, now) = engine();
        let send = |local| WireCommand::Send {
            conversation: "222".into(),
            local,
            reply_to: None,
            mentions: vec![],
            content: WireContent::Text { text: "x".into() },
        };
        let refused = |out: &Output| matches!(&out.events[..], [WireEvent::SendFailed { error, .. }] if error == SENDING_TOO_FAST);
        for local in 0..5 {
            let out = e.on_command(send(local), now, TS * 1000);
            assert_eq!(out.tasks.len(), 1, "send {local}");
        }
        let out = e.on_command(send(5), now + Duration::from_secs(4), TS * 1000);
        assert!(out.tasks.is_empty() && refused(&out));
        // A refused send does not count, so the burst window frees up on time.
        let mut at = now + Duration::from_secs(5);
        let mut local = 6;
        let mut sent = 5;
        while sent < 30 {
            let out = e.on_command(send(local), at, TS * 1000);
            assert_eq!(out.tasks.len(), 1, "send {local}");
            sent += 1;
            local += 1;
            if sent % 5 == 0 {
                at += Duration::from_secs(5);
            }
        }
        // 30 in the last minute: the next waits until the first falls out of it.
        let out = e.on_command(send(local), at, TS * 1000);
        assert!(refused(&out));
        let out = e.on_command(send(local + 1), now + Duration::from_secs(60), TS * 1000);
        assert_eq!(out.tasks.len(), 1);
    }

    #[test]
    fn history_survives_a_reconnect() {
        let (mut e, now) = engine();
        e.on_command(
            WireCommand::LoadHistory {
                conversation: "222".into(),
                before_ms: None,
                limit: 5,
            },
            now,
            TS * 1000,
        );
        e.on_disconnected();
        let out = e.on_connected(now, TS);
        assert_eq!(out.tasks.len(), 1, "the request is sent again");
    }

    #[test]
    fn live_thread_changes_update_the_list() {
        let (mut e, now) = engine();
        let out = e.on_event(sync(vec![thread("222", Some("Team 2"), TS + 9)]), now, TS);
        assert!(
            matches!(&out.events[0], WireEvent::ConversationUpdated { conversation } if conversation.title.as_deref() == Some("Team 2"))
        );
    }

    fn history(e: &mut Engine, now: Instant, conv: &str, before: Option<i64>) -> Output {
        e.on_command(
            WireCommand::LoadHistory {
                conversation: conv.into(),
                before_ms: before,
                limit: 50,
            },
            now,
            TS * 1000,
        )
    }

    #[test]
    fn a_send_echo_during_that_threads_history_fetch_still_confirms() {
        let (mut e, now) = engine();
        history(&mut e, now, "222", None);
        e.on_command(
            WireCommand::Send {
                conversation: "222".into(),
                local: 9,
                reply_to: None,
                mentions: vec![],
                content: WireContent::Text { text: "ok".into() },
            },
            now,
            TS * 1000,
        );
        let out = e.on_event(
            sync(vec![message("222", "mid.e", "100", TS + 1, Some("ok"))]),
            now,
            TS,
        );
        assert!(
            matches!(&out.events[..], [WireEvent::SendConfirmed { local: 9, .. }]),
            "{:?}",
            out.events
        );
    }

    #[test]
    fn live_messages_during_a_history_fetch_are_not_held_or_dropped() {
        let (mut e, now) = engine();
        // Newest page: a message newer than the fetch shows at once.
        history(&mut e, now, "222", None);
        let out = e.on_event(
            sync(vec![
                message("222", "mid.old", "200", TS - 5, Some("page")),
                message("222", "mid.new", "200", TS + 5, Some("live")),
            ]),
            now,
            TS,
        );
        assert!(
            matches!(&out.events[..], [WireEvent::Received { message }] if message.id == "mid.new")
        );
        let out = e.on_event(Event::TaskDone, now, TS);
        assert!(
            matches!(&out.events[0], WireEvent::History { messages, .. } if messages.len() == 1)
        );

        // Older page: a message newer than the page is live, not filtered away.
        history(&mut e, now, "222", Some(TS - 100));
        let out = e.on_event(
            sync(vec![message(
                "222",
                "mid.mid",
                "200",
                TS - 50,
                Some("between"),
            )]),
            now,
            TS - 1000,
        );
        assert!(
            matches!(&out.events[..], [WireEvent::Received { message }] if message.id == "mid.mid")
        );
    }

    #[test]
    fn an_echo_with_other_whitespace_still_confirms() {
        let (mut e, now) = engine();
        e.on_command(
            WireCommand::Send {
                conversation: "222".into(),
                local: 3,
                reply_to: None,
                mentions: vec![],
                content: WireContent::Text {
                    text: "  hai\r\ndòng ".into(),
                },
            },
            now,
            TS * 1000,
        );
        let out = e.on_event(
            sync(vec![message(
                "222",
                "mid.w",
                "100",
                TS + 1,
                Some("hai\ndòng"),
            )]),
            now,
            TS,
        );
        assert!(matches!(
            &out.events[..],
            [WireEvent::SendConfirmed { local: 3, .. }]
        ));
    }

    #[test]
    fn edits_and_reactions_reach_the_host() {
        let (mut e, now) = engine();
        e.on_event(
            sync(vec![message("222", "mid.1", "200", TS, Some("helo"))]),
            now,
            TS,
        );
        let mut edit = vec![serde_json::Value::Null; 5];
        edit[0] = serde_json::json!(5);
        edit[1] = serde_json::json!("editMessage");
        edit[2] = serde_json::json!("mid.1");
        edit[4] = serde_json::json!("hello");
        let mut react = vec![serde_json::Value::Null; 9];
        react[0] = serde_json::json!(5);
        react[1] = serde_json::json!("upsertReaction");
        react[2] = b("222");
        react[4] = serde_json::json!("mid.1");
        react[5] = b("100");
        react[6] = serde_json::json!("👍");
        react[7] = b("80");
        react[8] = b(&(TS + 3).to_string());
        let out = e.on_event(
            sync(vec![
                serde_json::Value::Array(edit),
                serde_json::Value::Array(react),
            ]),
            now,
            TS,
        );
        let WireEvent::Received { message } = &out.events[0] else {
            panic!("{:?}", out.events)
        };
        assert!(message.edited);
        assert_eq!(
            message.content,
            WireContent::Text {
                text: "hello".into()
            }
        );
        assert_eq!(message.sender.id, "200");
        assert!(
            matches!(&out.events[1], WireEvent::Reaction { message, actor, emoji, .. }
            if message == "mid.1" && actor == "100" && emoji == "👍")
        );
        // An edit of a message never seen is not invented.
        let mut unknown = vec![serde_json::Value::Null; 5];
        unknown[0] = serde_json::json!(5);
        unknown[1] = serde_json::json!("editMessage");
        unknown[2] = serde_json::json!("mid.zzz");
        unknown[4] = serde_json::json!("x");
        assert!(
            e.on_event(sync(vec![serde_json::Value::Array(unknown)]), now, TS)
                .events
                .is_empty()
        );
    }

    fn act(e: &mut Engine, now: Instant, cmd: WireCommand) -> Output {
        e.on_command(cmd, now, TS * 1000)
    }

    fn reaction_op(thread: &str, mid: &str, actor: &str, emoji: &str) -> Value {
        let mut r = vec![Value::Null; 9];
        r[0] = serde_json::json!(5);
        r[1] = serde_json::json!("upsertReaction");
        r[2] = b(thread);
        r[4] = serde_json::json!(mid);
        r[5] = b(actor);
        r[6] = serde_json::json!(emoji);
        r[7] = b("80");
        r[8] = b(&(TS + 3).to_string());
        Value::Array(r)
    }

    #[test]
    fn a_reply_carries_the_message_it_answers() {
        let (mut e, now) = engine();
        let out = act(
            &mut e,
            now,
            WireCommand::Send {
                conversation: "222".into(),
                local: 1,
                reply_to: Some("mid.1".into()),
                mentions: vec![],
                content: WireContent::Text { text: "ừ".into() },
            },
        );
        let p = &out.tasks[0].payload;
        assert_eq!(p["reply_metadata"]["reply_source_id"], "mid.1");
        assert_eq!(p["reply_metadata"]["reply_source_type"], 1);
        assert_eq!(p["reply_metadata"]["reply_type"], 0);
        let plain = send_task(222, "x", 1, 1, None, &[]);
        assert!(plain.get("reply_metadata").is_none());
    }

    #[test]
    fn tags_are_counted_in_utf16_units_in_text_order_and_missing_ones_are_dropped() {
        let tag = |id: &str, name: &str| WireMention {
            id: id.into(),
            name: name.into(),
        };
        // "😀" is two UTF-16 units, "ầ" one: offsets count units, not bytes or chars.
        let text = "😀 chào @Trần Lan và @Minh, @Lan ơi";
        let d = mention_data(
            text,
            &[
                tag("200", "Trần Lan"),
                tag("300", "Minh"),
                tag("400", "Hoa"),
                tag("x9", "Lan"),
                tag("500", "Lan"),
            ],
        )
        .unwrap();
        assert_eq!(d["mention_ids"], "200,300,500");
        assert_eq!(d["mention_offsets"], "8,21,28");
        assert_eq!(d["mention_lengths"], "9,5,4");
        assert_eq!(d["mention_types"], "p,p,p");
        assert!(mention_data("no tags here", &[tag("200", "Lan")]).is_none());
        assert!(mention_data("hi", &[]).is_none());

        let (mut e, now) = engine();
        let out = e.on_command(
            WireCommand::Send {
                conversation: "222".into(),
                local: 3,
                content: WireContent::Text {
                    text: "@Lan xem nhé".into(),
                },
                reply_to: None,
                mentions: vec![tag("200", "Lan")],
            },
            now,
            TS * 1000,
        );
        let p = &out.tasks[0].payload;
        assert_eq!(p["mention_data"]["mention_ids"], "200");
        assert_eq!(p["mention_data"]["mention_offsets"], "0");
        assert_eq!(p["mention_data"]["mention_lengths"], "4");
        assert!(
            send_task(222, "x", 1, 1, None, &[])
                .get("mention_data")
                .is_none()
        );
    }

    #[test]
    fn a_reaction_goes_out_and_its_echo_settles_it() {
        let (mut e, now) = engine();
        let out = act(
            &mut e,
            now,
            WireCommand::React {
                conversation: "222".into(),
                message: "mid.1".into(),
                emoji: "👍".into(),
            },
        );
        let t = &out.tasks[0];
        assert_eq!(t.label, "29");
        assert_eq!(t.queue, r#"["reaction","mid.1"]"#);
        assert_eq!(t.payload["thread_key"], 222);
        assert_eq!(t.payload["actor_id"], 100);
        assert_eq!(t.payload["reaction"], "👍");
        assert_eq!(t.payload["send_attribution"], 65537);
        assert!(out.events.is_empty());
        // Someone else's reaction does not settle ours; our own does.
        e.on_event(
            sync(vec![reaction_op("222", "mid.1", "200", "👍")]),
            now,
            TS,
        );
        assert!(e.next_deadline().is_some());
        let out = e.on_event(
            sync(vec![reaction_op("222", "mid.1", "100", "👍")]),
            now,
            TS,
        );
        assert!(matches!(&out.events[..], [WireEvent::Reaction { .. }]));
        assert!(e.next_deadline().is_none());
        assert!(e.tick(now + ACTION_TIMEOUT, TS).events.is_empty());
    }

    #[test]
    fn a_removed_reaction_reaches_the_host_as_empty() {
        let (mut e, now) = engine();
        let del = serde_json::json!([5, "deleteReaction", b("222"), "mid.1", b("200")]);
        let out = e.on_event(sync(vec![del]), now, TS);
        assert!(
            matches!(&out.events[..], [WireEvent::Reaction { conversation, message, actor, emoji }]
            if conversation == "222" && message == "mid.1" && actor == "200" && emoji.is_empty())
        );
    }

    #[test]
    fn edits_and_unsends_only_touch_our_own_messages_and_time_out_loudly() {
        let (mut e, now) = engine();
        e.on_event(
            sync(vec![
                message("222", "mid.theirs", "200", TS, Some("a")),
                message("222", "mid.mine", "100", TS, Some("b")),
            ]),
            now,
            TS,
        );
        let edit = |m: &str, text: &str| WireCommand::Edit {
            conversation: "222".into(),
            message: m.into(),
            text: text.into(),
        };
        let out = act(&mut e, now, edit("mid.theirs", "x"));
        assert!(out.tasks.is_empty());
        assert!(
            matches!(&out.events[..], [WireEvent::ActionFailed { action, error, .. }]
            if action == "edit" && error.contains("own"))
        );
        let out = act(&mut e, now, edit("mid.mine", "  "));
        assert!(
            matches!(&out.events[..], [WireEvent::ActionFailed { error, .. }] if error == "empty text")
        );
        let out = act(&mut e, now, edit("not-a-mid", "x"));
        assert!(matches!(&out.events[..], [WireEvent::ActionFailed { .. }]));

        let out = act(&mut e, now, edit("mid.mine", "bb"));
        assert_eq!(out.tasks[0].label, "742");
        assert_eq!(out.tasks[0].queue, "edit_message");
        assert_eq!(
            out.tasks[0].payload,
            serde_json::json!({"message_id": "mid.mine", "text": "bb"})
        );
        let mut echo = vec![Value::Null; 5];
        echo[0] = serde_json::json!(5);
        echo[1] = serde_json::json!("editMessage");
        echo[2] = serde_json::json!("mid.mine");
        echo[4] = serde_json::json!("bb");
        e.on_event(sync(vec![Value::Array(echo)]), now, TS);
        assert!(e.next_deadline().is_none());

        let out = act(
            &mut e,
            now,
            WireCommand::Unsend {
                conversation: "222".into(),
                message: "mid.mine".into(),
            },
        );
        assert_eq!(out.tasks[0].label, "33");
        assert_eq!(out.tasks[0].queue, "unsend_message");
        assert!(
            e.tick(now + ACTION_TIMEOUT - Duration::from_millis(1), TS)
                .events
                .is_empty()
        );
        let out = e.tick(now + ACTION_TIMEOUT, TS);
        assert!(
            matches!(&out.events[..], [WireEvent::ActionFailed { action, message, .. }]
            if action == "unsend" && message == "mid.mine")
        );
    }

    #[test]
    fn an_unsend_echo_settles_it_and_a_lost_connection_fails_what_is_open() {
        let (mut e, now) = engine();
        let unsend = WireCommand::Unsend {
            conversation: "222".into(),
            message: "mid.u".into(),
        };
        act(&mut e, now, unsend);
        let mut gone = match message("222", "mid.u", "100", TS, None) {
            Value::Array(v) => v,
            _ => unreachable!(),
        };
        gone.resize(21, Value::Null);
        gone[19] = Value::Bool(true);
        let out = e.on_event(sync(vec![Value::Array(gone)]), now, TS);
        assert!(
            out.events
                .iter()
                .any(|ev| matches!(ev, WireEvent::Received { message }
            if matches!(&message.content, WireContent::Unsupported { kind } if kind == "unsent")))
        );
        assert!(e.next_deadline().is_none());

        act(
            &mut e,
            now,
            WireCommand::React {
                conversation: "222".into(),
                message: "mid.u".into(),
                emoji: String::new(),
            },
        );
        let out = e.on_disconnected();
        assert!(
            matches!(&out.events[..], [WireEvent::ActionFailed { action, .. }] if action == "react")
        );
        let out = act(
            &mut e,
            now,
            WireCommand::React {
                conversation: "111".into(),
                message: "mid.u".into(),
                emoji: "❤".into(),
            },
        );
        assert!(
            matches!(&out.events[..], [WireEvent::ActionFailed { error, .. }] if error.contains("encrypted"))
        );
        let out = act(
            &mut e,
            now,
            WireCommand::React {
                conversation: "222".into(),
                message: "mid.u".into(),
                emoji: "❤".into(),
            },
        );
        assert!(
            matches!(&out.events[..], [WireEvent::ActionFailed { error, .. }] if error.contains("not connected"))
        );
    }

    #[test]
    fn a_removal_during_that_chats_history_fetch_is_not_lost() {
        let (mut e, now) = engine();
        e.on_event(
            sync(vec![message(
                "222",
                "mid.old",
                "200",
                TS - 10_000,
                Some("x"),
            )]),
            now,
            TS,
        );
        // A page of older messages is being fetched; the removal names an old message.
        history(&mut e, now, "222", Some(TS - 5_000));
        let mut gone = match message("222", "mid.old", "200", TS - 10_000, None) {
            Value::Array(v) => v,
            _ => unreachable!(),
        };
        gone.resize(21, Value::Null);
        gone[19] = Value::Bool(true);
        let out = e.on_event(sync(vec![Value::Array(gone)]), now, TS);
        assert!(out.events.iter().any(|ev| matches!(ev, WireEvent::Received { message }
            if message.id == "mid.old"
                && matches!(&message.content, WireContent::Unsupported { kind } if kind == "unsent"))),
            "{:?}", out.events);
        // A message not seen before still belongs to the page.
        let out = e.on_event(
            sync(vec![message(
                "222",
                "mid.old2",
                "200",
                TS - 9_000,
                Some("y"),
            )]),
            now,
            TS,
        );
        assert!(out.events.is_empty(), "{:?}", out.events);
    }

    #[test]
    fn a_closed_engine_answers_at_once() {
        let (mut e, now) = engine();
        history(&mut e, now, "222", None);
        let out = e.close();
        assert!(
            matches!(&out.events[..], [WireEvent::History { messages, .. }] if messages.is_empty())
        );
        let out = history(&mut e, now, "222", None);
        assert!(out.tasks.is_empty());
        assert!(matches!(&out.events[..], [WireEvent::History { .. }]));
        let out = e.on_command(
            WireCommand::Send {
                conversation: "222".into(),
                local: 1,
                reply_to: None,
                mentions: vec![],
                content: WireContent::Text { text: "x".into() },
            },
            now,
            TS * 1000,
        );
        assert!(
            matches!(&out.events[..], [WireEvent::SendFailed { error, .. }] if error.contains("signed out"))
        );
    }

    #[test]
    fn older_conversations_start_from_the_oldest_listed_and_wait_for_history() {
        let (mut e, now) = engine();
        history(&mut e, now, "222", None);
        let out = e.on_command(WireCommand::LoadMoreConversations, now, TS * 1000);
        assert!(out.tasks.is_empty(), "waits for the history fetch");
        let out = e.tick(now + HISTORY_TIMEOUT, TS);
        let t = out
            .tasks
            .iter()
            .find(|t| t.label == "145")
            .expect("thread fetch");
        assert_eq!(t.queue, "trq");
        assert_eq!(t.payload["reference_thread_key"], 111);
        assert_eq!(t.payload["reference_activity_timestamp"], TS);
        assert_eq!(t.payload["sync_group"], 1);
    }

    #[test]
    fn a_read_mark_goes_out_once_per_newer_time_and_never_to_encrypted_chats() {
        let (mut e, now) = engine();
        let mark = |e: &mut Engine, conversation: &str, up_to_ms: i64| {
            act(
                e,
                now,
                WireCommand::MarkRead {
                    conversation: conversation.into(),
                    up_to_ms,
                },
            )
        };
        let out = mark(&mut e, "222", TS + 10);
        assert!(out.events.is_empty());
        assert_eq!(out.tasks.len(), 1);
        assert_eq!(out.tasks[0].label, MARK_READ_LABEL);
        assert_eq!(out.tasks[0].queue, "222");
        assert_eq!(
            out.tasks[0].payload,
            serde_json::json!({"thread_id": 222, "last_read_watermark_ts": TS + 10, "sync_group": 1})
        );
        assert!(
            mark(&mut e, "222", TS + 10).tasks.is_empty(),
            "same time again"
        );
        assert!(mark(&mut e, "222", TS + 5).tasks.is_empty(), "older");
        assert_eq!(mark(&mut e, "222", TS + 11).tasks.len(), 1);
        assert!(mark(&mut e, "111", TS + 10).tasks.is_empty(), "encrypted");
        assert!(mark(&mut e, "999", TS + 10).tasks.is_empty(), "unknown");
        e.on_disconnected();
        assert!(
            mark(&mut e, "222", TS + 20).tasks.is_empty(),
            "not connected"
        );
    }

    #[test]
    fn deleting_for_me_goes_to_its_own_queue_and_settles_on_the_removal() {
        let (mut e, now) = engine();
        let out = act(
            &mut e,
            now,
            WireCommand::DeleteForMe {
                conversation: "222".into(),
                message: "mid.9".into(),
            },
        );
        assert!(out.events.is_empty(), "{:?}", out.events);
        assert_eq!(out.tasks.len(), 1);
        assert_eq!(out.tasks[0].label, DELETE_FOR_ME_LABEL);
        assert_eq!(out.tasks[0].queue, "155");
        assert_eq!(
            out.tasks[0].payload,
            serde_json::json!({"thread_key": 222, "message_id": "mid.9"})
        );
        let out = e.on_event(sync(vec![deleted("222", "mid.9")]), now, TS);
        assert_eq!(
            out.events,
            [WireEvent::Removed {
                conversation: "222".into(),
                message: "mid.9".into()
            }]
        );
        assert!(
            e.tick(now + ACTION_TIMEOUT, TS).events.is_empty(),
            "settled by the removal"
        );
        let refused = act(
            &mut e,
            now,
            WireCommand::DeleteForMe {
                conversation: "111".into(),
                message: "mid.9".into(),
            },
        );
        assert!(refused.tasks.is_empty());
        assert!(
            matches!(&refused.events[..], [WireEvent::ActionFailed { action, .. }] if action == "delete_for_me")
        );
    }

    #[test]
    fn read_marks_and_typing_of_others_are_passed_on_once_and_never_your_own() {
        let (mut e, now) = engine();
        let out = e.on_event(
            sync(vec![
                read_receipt("222", "200", TS + 9),
                read_receipt("222", "100", TS + 9),
                read_receipt("999", "200", TS + 9),
                typing("222", "200", true),
                typing("222", "100", true),
            ]),
            now,
            TS,
        );
        assert_eq!(
            out.events,
            [
                WireEvent::ReadBy {
                    conversation: "222".into(),
                    reader: "200".into(),
                    up_to_ms: TS + 9
                },
                WireEvent::Typing {
                    conversation: "222".into(),
                    sender: "200".into(),
                    typing: true
                },
            ]
        );
        let again = e.on_event(
            sync(vec![
                read_receipt("222", "200", TS + 9),
                typing("222", "200", false),
            ]),
            now,
            TS,
        );
        assert_eq!(
            again.events,
            [WireEvent::Typing {
                conversation: "222".into(),
                sender: "200".into(),
                typing: false
            }],
            "the same read mark is not news twice"
        );
        let mut row = member("222", "200");
        if let Value::Array(v) = &mut row {
            v[4] = b(&(TS + 20).to_string());
        }
        let later = e.on_event(sync(vec![row]), now, TS);
        assert!(
            later.events.contains(&WireEvent::ReadBy {
                conversation: "222".into(),
                reader: "200".into(),
                up_to_ms: TS + 20
            }),
            "member rows carry read marks too: {:?}",
            later.events
        );
    }

    #[test]
    fn muting_a_chat_settles_when_messenger_reports_it_and_fails_loudly_otherwise() {
        let (mut e, now) = engine();
        let mute = |e: &mut Engine, conversation: &str, until_ms: i64| {
            act(
                e,
                now,
                WireCommand::Mute {
                    conversation: conversation.into(),
                    until_ms,
                },
            )
        };
        let out = mute(&mut e, "222", -1);
        assert!(out.events.is_empty());
        assert_eq!(out.tasks.len(), 1);
        assert_eq!(out.tasks[0].label, MUTE_LABEL);
        assert_eq!(out.tasks[0].queue, "222");
        assert_eq!(
            out.tasks[0].payload,
            serde_json::json!({"thread_key": 222, "mailbox_type": 0, "mute_expire_time_ms": -1, "sync_group": 1})
        );
        let out = e.on_event(sync(vec![mute_row("222", "-1")]), now, TS);
        assert!(
            out.events.iter().any(|ev| matches!(ev,
                WireEvent::ConversationUpdated { conversation } if conversation.muted_until_ms == -1)),
            "{:?}",
            out.events
        );
        assert!(
            e.tick(now + ACTION_TIMEOUT, TS).events.is_empty(),
            "settled by the echo"
        );

        mute(&mut e, "222", 0);
        let late = e.tick(now + ACTION_TIMEOUT, TS).events;
        assert!(
            matches!(&late[..], [WireEvent::ActionFailed { action, message, .. }]
                if action == "mute" && message.is_empty()),
            "{late:?}"
        );

        let refused = mute(&mut e, "111", -1);
        assert!(refused.tasks.is_empty());
        assert!(
            matches!(&refused.events[..], [WireEvent::ActionFailed { error, .. }]
            if error.contains("encrypted"))
        );
    }
}
