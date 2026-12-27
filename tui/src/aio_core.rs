//! AIO Core: platform-independent account, conversation and message state.
//!
//! Connectors push `ConnectorEvent`s in and receive `Command`s out; the UI reads the
//! `Store` and redraws what `apply` reports as changed. Nothing here knows about Matrix
//! or Facebook. The boundary is event-shaped rather than request/response because on
//! Messenger's LightSpeed gateway the answer to a history request arrives as pushes on
//! the sync stream, not as a reply to the request.
//!
//! Direct mode (`direct.rs`, `--direct`) runs on this store; Matrix mode (`matrix.rs`) does
//! not use it. Some model fields (the account's platform and name, a failed action's ids)
//! are carried for connectors and tests without being shown yet, hence the allow below.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::platform::Platform;

/// Text from the network, made safe to put on a terminal. A message, name or title holding
/// ESC or another control character reached the screen as is: `ESC ] 2 ; … BEL` retitled
/// the window, CSI sequences recoloured or moved text, and OSC 52 can set the clipboard in
/// some terminals. Controls (C0 but newline, DEL, C1) become U+FFFD, a tab a space, a
/// carriage return nothing; bidirectional overrides and isolates, which reorder what
/// follows them on screen, are dropped.
pub fn terminal_safe(s: &str) -> std::borrow::Cow<'_, str> {
    fn unsafe_char(c: char) -> bool {
        (c.is_control() && c != '\n')
            || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    }
    if !s.chars().any(unsafe_char) {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(
        s.chars()
            .filter_map(|c| match c {
                '\t' => Some(' '),
                '\r' => None,
                '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => None,
                c if c.is_control() && c != '\n' => Some('\u{FFFD}'),
                c => Some(c),
            })
            .collect(),
    )
}

/// `terminal_safe` on every string (and object key) of a JSON value from the network.
pub fn make_terminal_safe(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => {
            if let std::borrow::Cow::Owned(clean) = terminal_safe(s) {
                *s = clean;
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(make_terminal_safe),
        serde_json::Value::Object(map) => {
            if map
                .keys()
                .any(|k| matches!(terminal_safe(k), std::borrow::Cow::Owned(_)))
            {
                let old = std::mem::take(map);
                for (k, mut val) in old {
                    make_terminal_safe(&mut val);
                    map.insert(terminal_safe(&k).into_owned(), val);
                }
            } else {
                map.values_mut().for_each(make_terminal_safe);
            }
        }
        _ => {}
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AccountId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConversationId(pub String);

/// A server-assigned id, or `local:<n>` for an optimistic message not yet confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MessageId(pub String);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct LocalId(pub u64);

impl MessageId {
    fn local(id: LocalId) -> Self {
        Self(format!("local:{}", id.0))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    /// `detail`: why the connection was lost, in words safe to show.
    Reconnecting {
        attempt: u32,
        detail: Option<String>,
    },
    /// The session needs a human to sign in again; retrying will not help.
    AuthExpired,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Account {
    pub id: AccountId,
    pub platform: Platform,
    pub display_name: String,
    pub status: ConnectionStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Participant {
    pub id: String,
    pub display_name: String,
}

/// What a conversation supports, as its connector reports it. On Messenger an
/// end-to-end encrypted one-to-one chat differs from a group chat in every row here.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub send_text: bool,
    pub send_attachment: bool,
    pub react: bool,
    /// History reads return a full page, not only what a browser happens to render.
    pub full_history: bool,
    /// Opening the conversation may mark it read on the server.
    pub open_marks_read: bool,
}

impl Capabilities {
    pub const FULL: Self = Self {
        send_text: true,
        send_attachment: true,
        react: true,
        full_history: true,
        open_marks_read: false,
    };
    pub const READ_ONLY: Self = Self {
        send_text: false,
        send_attachment: false,
        react: false,
        full_history: true,
        open_marks_read: false,
    };
}

#[derive(Clone, Debug)]
pub struct Conversation {
    pub id: ConversationId,
    pub account_id: AccountId,
    pub platform: Platform,
    pub title: String,
    pub participants: Vec<Participant>,
    pub last_activity_ms: i64,
    pub unread_count: usize,
    /// False when the connector does not report unread counts: the core keeps its own.
    pub unread_known: bool,
    pub end_to_end_encrypted: bool,
    /// 0: notifications on; negative: muted until turned off; otherwise muted until then (ms).
    pub muted_until_ms: i64,
    pub capabilities: Capabilities,
}

impl Conversation {
    pub fn muted_at(&self, now_ms: i64) -> bool {
        self.muted_until_ms < 0 || self.muted_until_ms > now_ms
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Media {
    pub name: String,
    pub mime: String,
    pub size: Option<u64>,
    /// Connector-specific handle used to fetch the bytes later.
    pub remote_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageContent {
    Text(String),
    Image(Media),
    File(Media),
    Video(Media),
    Audio(Media),
    Unsupported(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    Pending(LocalId),
    Sent,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: MessageId,
    pub conversation_id: ConversationId,
    pub sender: Participant,
    pub from_me: bool,
    pub timestamp_ms: i64,
    pub content: MessageContent,
    pub delivery: Delivery,
    /// The message this one answers.
    pub reply_to: Option<MessageId>,
    /// Edited after sending; `content` holds the current version.
    pub edited: bool,
    /// One reaction per person: (who, emoji).
    pub reactions: Vec<(String, String)>,
}

/// What a connector reports. Snapshots replace metadata; message events merge.
#[derive(Clone, Debug)]
pub enum ConnectorEvent {
    Status {
        account: AccountId,
        status: ConnectionStatus,
    },
    Conversations {
        account: AccountId,
        conversations: Vec<Conversation>,
    },
    ConversationUpdated(Conversation),
    /// A page of history. `reached_start` is true when nothing older exists.
    History {
        conversation: ConversationId,
        messages: Vec<Message>,
        reached_start: bool,
    },
    /// A live message, including the echo of one we sent.
    Received(Message),
    SendConfirmed {
        conversation: ConversationId,
        local: LocalId,
        remote: MessageId,
        timestamp_ms: i64,
    },
    SendFailed {
        conversation: ConversationId,
        local: LocalId,
        error: String,
    },
    /// `actor` reacted with `emoji`, replacing their earlier reaction to that message; an
    /// empty `emoji` takes it away.
    Reaction {
        conversation: ConversationId,
        message: MessageId,
        actor: String,
        emoji: String,
    },
    /// The message is gone from this account's view.
    Removed {
        conversation: ConversationId,
        message: MessageId,
    },
    /// `reader` read the chat up to `up_to_ms`.
    ReadBy {
        conversation: ConversationId,
        reader: String,
        up_to_ms: i64,
    },
    /// `sender` started or stopped typing.
    Typing {
        conversation: ConversationId,
        sender: String,
        typing: bool,
    },
    /// A reaction, edit or unsend did not go through (or was not confirmed).
    ActionFailed {
        conversation: ConversationId,
        message: MessageId,
        action: String,
        error: String,
    },
}

/// What the core asks a connector to do. Answers come back as `ConnectorEvent`s.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    LoadConversations {
        account: AccountId,
    },
    LoadHistory {
        conversation: ConversationId,
        before_ms: Option<i64>,
        limit: usize,
    },
    Send {
        conversation: ConversationId,
        local: LocalId,
        content: MessageContent,
        reply_to: Option<MessageId>,
        /// People the text tags; each one's `@` and display name is in the text, in order.
        mentions: Vec<Participant>,
    },
    /// Conversations older than the ones listed.
    LoadMoreConversations {
        account: AccountId,
    },
    /// This account's reaction on a message; empty `emoji` removes it.
    React {
        conversation: ConversationId,
        message: MessageId,
        emoji: String,
    },
    Edit {
        conversation: ConversationId,
        message: MessageId,
        text: String,
    },
    Unsend {
        conversation: ConversationId,
        message: MessageId,
    },
    /// Out of your own view only; the others still see it.
    DeleteForMe {
        conversation: ConversationId,
        message: MessageId,
    },
    /// Read on the server up to this time; nothing comes back.
    MarkRead {
        conversation: ConversationId,
        up_to_ms: i64,
    },
    /// Notifications off until then (negative: until turned on; 0: on now).
    Mute {
        conversation: ConversationId,
        until_ms: i64,
    },
}

/// What changed, so the UI redraws only that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Account(AccountId),
    ConversationList,
    Messages(ConversationId),
}

#[derive(Debug)]
pub enum CoreError {
    UnknownConversation(ConversationId),
    NotSupported(&'static str),
}

const METRIC_WINDOW: usize = 256;

/// How long one typing signal is shown without a new one.
pub const TYPING_FOR: Duration = Duration::from_secs(6);

/// Finds `@` tags in a text about to be sent to a group. A tag starts at the text's start
/// or after a space or `(`, so `a@b.com` is not one. `@` and a member's whole display name
/// (any case; the longest wins) is that member; `@` and one word that is a word of exactly
/// one member's name (any case: `@lan` for "Nguyễn Lan") is that member too. Each tag is
/// rewritten as `@` and the name exactly as Messenger shows it, so the connector can find
/// it; members without a name, and words that fit several, stay plain text.
pub fn tag_people(text: &str, people: &[Participant]) -> (String, Vec<Participant>) {
    let named: Vec<&Participant> = people
        .iter()
        .filter(|p| !p.display_name.trim().is_empty() && p.display_name != p.id)
        .collect();
    let mut out = String::with_capacity(text.len());
    let mut tagged = Vec::new();
    let mut i = 0;
    let mut prev: Option<char> = None;
    while i < text.len() {
        let c = text[i..].chars().next().unwrap_or(' ');
        let starts = c == '@' && prev.is_none_or(|p| p.is_whitespace() || p == '(');
        if starts {
            let rest = &text[i + 1..];
            if let Some((who, used)) = whole_name(rest, &named).or_else(|| one_word(rest, &named)) {
                out.push('@');
                out.push_str(&who.display_name);
                tagged.push(who.clone());
                prev = rest[..used].chars().last();
                i += 1 + used;
                continue;
            }
        }
        out.push(c);
        prev = Some(c);
        i += c.len_utf8();
    }
    (out, tagged)
}

/// The member whose whole name `rest` starts with (any case, ending at a non-letter), and
/// how many bytes of `rest` it takes.
fn whole_name<'a>(rest: &str, named: &[&'a Participant]) -> Option<(&'a Participant, usize)> {
    named
        .iter()
        .filter_map(|p| {
            let want: Vec<char> = p.display_name.chars().collect();
            let mut used = 0;
            for w in &want {
                let got = rest[used..].chars().next()?;
                if !same_letter(got, *w) {
                    return None;
                }
                used += got.len_utf8();
            }
            let next = rest[used..].chars().next();
            next.is_none_or(|n| !n.is_alphanumeric())
                .then_some((*p, used, want.len()))
        })
        .max_by_key(|(_, _, len)| *len)
        .map(|(p, used, _)| (p, used))
}

/// The one member with a name word equal to the word `rest` starts with (any case).
fn one_word<'a>(rest: &str, named: &[&'a Participant]) -> Option<(&'a Participant, usize)> {
    let used: usize = rest
        .chars()
        .take_while(|c| c.is_alphanumeric())
        .map(char::len_utf8)
        .sum();
    if used == 0 {
        return None;
    }
    let word = &rest[..used];
    let fits = |p: &&&Participant| {
        p.display_name.split_whitespace().any(|w| {
            w.chars().count() == word.chars().count()
                && w.chars().zip(word.chars()).all(|(a, b)| same_letter(a, b))
        })
    };
    let mut hits = named.iter().filter(fits);
    let first = hits.next()?;
    hits.all(|p| p.id == first.id).then_some((*first, used))
}

fn same_letter(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

/// A member's name from the chat's member list, else from a message they sent.
fn participant_name(c: &ConvState, id: &str) -> String {
    c.meta
        .participants
        .iter()
        .chain(c.messages.iter().rev().map(|m| &m.sender))
        .find(|p| p.id == id && !p.display_name.trim().is_empty() && p.display_name != id)
        .map(|p| p.display_name.clone())
        .unwrap_or_else(|| "someone".into())
}
/// How far apart a failed local copy and the server's echo of it may be.
const FAILED_COPY_WINDOW_MS: i64 = 5 * 60 * 1000;

/// Text as compared between a local message and the server's copy.
pub fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Latency samples and counters, kept in memory and bounded.
#[derive(Default, Debug)]
pub struct Metrics {
    samples: HashMap<&'static str, VecDeque<Duration>>,
    counters: HashMap<&'static str, u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Summary {
    pub count: usize,
    pub p50: Duration,
    pub p95: Duration,
    pub max: Duration,
}

impl Metrics {
    pub fn record(&mut self, name: &'static str, d: Duration) {
        let q = self.samples.entry(name).or_default();
        if q.len() == METRIC_WINDOW {
            q.pop_front();
        }
        q.push_back(d);
    }

    pub fn incr(&mut self, name: &'static str) {
        *self.counters.entry(name).or_insert(0) += 1;
    }

    pub fn counter(&self, name: &str) -> u64 {
        self.counters.get(name).copied().unwrap_or(0)
    }

    pub fn summary(&self, name: &str) -> Option<Summary> {
        let q = self.samples.get(name)?;
        let mut v: Vec<Duration> = q.iter().copied().collect();
        v.sort();
        let at = |p: usize| v[((v.len() - 1) * p) / 100];
        Some(Summary {
            count: v.len(),
            p50: at(50),
            p95: at(95),
            max: *v.last()?,
        })
    }
}

pub mod metric {
    pub const CONVERSATIONS_LOAD: &str = "conversations.load";
    pub const HISTORY_LOAD: &str = "history.load";
    pub const SEND_ACK: &str = "send.ack";
    pub const EVENT_APPLY: &str = "event.apply";
    pub const DUPLICATE_EVENTS: &str = "events.duplicate";
    pub const HISTORY_CACHE_HIT: &str = "history.cache_hit";
    pub const HISTORY_EVICTED: &str = "history.evicted";
    pub const RECONNECTS: &str = "reconnects";
}

#[derive(Debug)]
struct ConvState {
    meta: Conversation,
    /// Sorted by (timestamp_ms, id); never contains two messages with one id.
    messages: Vec<Message>,
    ids: HashSet<MessageId>,
    history_loaded: bool,
    /// Cached, but messages may have been missed while the connection was down: the next
    /// open asks for the newest page again and merges it.
    stale: bool,
    reached_start: bool,
    last_access: u64,
    /// How far each other person has read.
    read_by: HashMap<String, i64>,
    /// Who was last seen typing, and when.
    typing: HashMap<String, Instant>,
}

impl ConvState {
    fn new(meta: Conversation) -> Self {
        Self {
            meta,
            messages: Vec::new(),
            ids: HashSet::new(),
            history_loaded: false,
            stale: false,
            reached_start: false,
            last_access: 0,
            read_by: HashMap::new(),
            typing: HashMap::new(),
        }
    }

    /// A message seen again: an edit or unsend replaces what is shown; the same content is
    /// a duplicate. Returns true when something changed.
    fn update(&mut self, msg: &Message) -> bool {
        let Some(m) = self.messages.iter_mut().find(|m| m.id == msg.id) else {
            return false;
        };
        if m.content == msg.content && m.edited == msg.edited {
            return false;
        }
        m.content = msg.content.clone();
        m.edited |= msg.edited;
        if msg.reply_to.is_some() {
            m.reply_to = msg.reply_to.clone();
        }
        true
    }

    /// Our own message arrived from the server while a copy of it is shown as failed (the
    /// connection dropped before the confirmation): the failed copy goes.
    fn drop_failed_copy(&mut self, msg: &Message) -> bool {
        let MessageContent::Text(text) = &msg.content else {
            return false;
        };
        let want = normalized(text);
        let pos = self.messages.iter().position(|m| {
            matches!(m.delivery, Delivery::Failed(_))
                && (msg.timestamp_ms - m.timestamp_ms).abs() <= FAILED_COPY_WINDOW_MS
                && matches!(&m.content, MessageContent::Text(t) if normalized(t) == want)
        });
        match pos {
            Some(i) => {
                let m = self.messages.remove(i);
                self.ids.remove(&m.id);
                true
            }
            None => false,
        }
    }

    /// Inserts in order. Returns false for a duplicate id.
    fn insert(&mut self, msg: Message) -> bool {
        if !self.ids.insert(msg.id.clone()) {
            return false;
        }
        let key = (msg.timestamp_ms, msg.id.clone());
        let pos = self
            .messages
            .partition_point(|m| (m.timestamp_ms, m.id.clone()) <= key);
        if msg.timestamp_ms > self.meta.last_activity_ms {
            self.meta.last_activity_ms = msg.timestamp_ms;
        }
        self.messages.insert(pos, msg);
        true
    }

    fn remove(&mut self, id: &MessageId) -> Option<Message> {
        let pos = self.messages.iter().position(|m| &m.id == id)?;
        self.ids.remove(id);
        Some(self.messages.remove(pos))
    }

    fn evict_history(&mut self) {
        self.messages
            .retain(|m| matches!(m.delivery, Delivery::Pending(_)));
        self.ids = self.messages.iter().map(|m| m.id.clone()).collect();
        self.history_loaded = false;
        self.reached_start = false;
    }
}

pub struct Store {
    accounts: HashMap<AccountId, Account>,
    conversations: HashMap<ConversationId, ConvState>,
    active: Option<ConversationId>,
    history_inflight: HashMap<ConversationId, Instant>,
    conversations_inflight: HashMap<AccountId, Instant>,
    pending_sends: HashMap<LocalId, (ConversationId, Instant)>,
    next_local: u64,
    access_clock: u64,
    /// How many conversations keep their message history in memory.
    history_cache: usize,
    history_page: usize,
    pub metrics: Metrics,
}

impl Store {
    pub fn new(history_cache: usize, history_page: usize) -> Self {
        Self {
            accounts: HashMap::new(),
            conversations: HashMap::new(),
            active: None,
            history_inflight: HashMap::new(),
            conversations_inflight: HashMap::new(),
            pending_sends: HashMap::new(),
            next_local: 1,
            access_clock: 0,
            history_cache: history_cache.max(1),
            history_page: history_page.max(1),
            metrics: Metrics::default(),
        }
    }

    pub fn add_account(&mut self, account: Account, now: Instant) -> Command {
        let id = account.id.clone();
        self.accounts.insert(id.clone(), account);
        self.conversations_inflight.insert(id.clone(), now);
        Command::LoadConversations { account: id }
    }

    pub fn account(&self, id: &AccountId) -> Option<&Account> {
        self.accounts.get(id)
    }

    pub fn conversation(&self, id: &ConversationId) -> Option<&Conversation> {
        self.conversations.get(id).map(|c| &c.meta)
    }

    /// Conversations, most recent activity first.
    pub fn conversation_list(&self) -> Vec<&Conversation> {
        let mut v: Vec<&Conversation> = self.conversations.values().map(|c| &c.meta).collect();
        v.sort_by(|a, b| {
            b.last_activity_ms
                .cmp(&a.last_activity_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        v
    }

    /// Names of the people who have read the chat at least up to `ts_ms`.
    pub fn seen_by(&self, id: &ConversationId, ts_ms: i64) -> Vec<String> {
        let Some(c) = self.conversations.get(id) else {
            return Vec::new();
        };
        let mut names: Vec<String> = c
            .read_by
            .iter()
            .filter(|&(_, &at)| at >= ts_ms)
            .map(|(who, _)| participant_name(c, who))
            .collect();
        names.sort();
        names
    }

    /// Names of the people typing now: Messenger repeats the signal about every 3 s, so one
    /// older than `TYPING_FOR` has ended.
    pub fn typing(&self, id: &ConversationId, now: Instant) -> Vec<String> {
        let Some(c) = self.conversations.get(id) else {
            return Vec::new();
        };
        let mut names: Vec<String> = c
            .typing
            .iter()
            .filter(|&(_, &at)| now.saturating_duration_since(at) < TYPING_FOR)
            .map(|(who, _)| participant_name(c, who))
            .collect();
        names.sort();
        names
    }

    pub fn messages(&self, id: &ConversationId) -> &[Message] {
        self.conversations
            .get(id)
            .map(|c| c.messages.as_slice())
            .unwrap_or(&[])
    }

    pub fn active(&self) -> Option<&ConversationId> {
        self.active.as_ref()
    }

    /// Makes `id` the active conversation. Returns a history request only when nothing
    /// is cached and no request is already out.
    pub fn open(
        &mut self,
        id: &ConversationId,
        now: Instant,
    ) -> Result<Option<Command>, CoreError> {
        self.access_clock += 1;
        let clock = self.access_clock;
        let conv = self
            .conversations
            .get_mut(id)
            .ok_or_else(|| CoreError::UnknownConversation(id.clone()))?;
        conv.last_access = clock;
        conv.meta.unread_count = 0;
        self.active = Some(id.clone());
        if conv.history_loaded && !conv.stale {
            self.metrics.incr(metric::HISTORY_CACHE_HIT);
            return Ok(None);
        }
        if self.history_inflight.contains_key(id) {
            return Ok(None);
        }
        self.history_inflight.insert(id.clone(), now);
        Ok(Some(Command::LoadHistory {
            conversation: id.clone(),
            before_ms: None,
            limit: self.history_page,
        }))
    }

    /// Asks for the page before the oldest loaded message, unless the start was reached.
    pub fn load_older(&mut self, id: &ConversationId, now: Instant) -> Option<Command> {
        let conv = self.conversations.get(id)?;
        if conv.reached_start || self.history_inflight.contains_key(id) {
            return None;
        }
        let before = conv.messages.first().map(|m| m.timestamp_ms);
        self.history_inflight.insert(id.clone(), now);
        Some(Command::LoadHistory {
            conversation: id.clone(),
            before_ms: before,
            limit: self.history_page,
        })
    }

    /// Shows the message at once as pending and returns the command that sends it.
    pub fn send(
        &mut self,
        id: &ConversationId,
        content: MessageContent,
        me: Participant,
        now_ms: i64,
        now: Instant,
    ) -> Result<(Command, Change), CoreError> {
        self.send_reply(id, content, None, me, now_ms, now)
    }

    /// `send`, as a reply to `reply_to` when given.
    pub fn send_reply(
        &mut self,
        id: &ConversationId,
        content: MessageContent,
        reply_to: Option<MessageId>,
        me: Participant,
        now_ms: i64,
        now: Instant,
    ) -> Result<(Command, Change), CoreError> {
        let conv = self
            .conversations
            .get_mut(id)
            .ok_or_else(|| CoreError::UnknownConversation(id.clone()))?;
        let caps = conv.meta.capabilities;
        let allowed = match content {
            MessageContent::Text(_) => caps.send_text,
            MessageContent::Unsupported(_) => false,
            _ => caps.send_attachment,
        };
        if !allowed {
            return Err(CoreError::NotSupported(
                "this conversation cannot send that content",
            ));
        }
        // Tags only where several others can be told apart; a direct chat has one.
        let mut mentions = Vec::new();
        let content = match content {
            MessageContent::Text(text) => {
                let others: Vec<Participant> = conv
                    .meta
                    .participants
                    .iter()
                    .filter(|p| p.id != me.id)
                    .cloned()
                    .collect();
                if others.len() >= 2 {
                    let (tagged, people) = tag_people(&text, &others);
                    mentions = people;
                    MessageContent::Text(tagged)
                } else {
                    MessageContent::Text(text)
                }
            }
            other => other,
        };
        let local = LocalId(self.next_local);
        self.next_local += 1;
        conv.insert(Message {
            id: MessageId::local(local),
            conversation_id: id.clone(),
            sender: me,
            from_me: true,
            timestamp_ms: now_ms,
            content: content.clone(),
            delivery: Delivery::Pending(local),
            reply_to: reply_to.clone(),
            edited: false,
            reactions: Vec::new(),
        });
        self.pending_sends.insert(local, (id.clone(), now));
        Ok((
            Command::Send {
                conversation: id.clone(),
                local,
                content,
                reply_to,
                mentions,
            },
            Change::Messages(id.clone()),
        ))
    }

    /// The connector process is gone: its answers will never come. Pending sends fail
    /// (they may or may not have gone out) and outstanding requests are forgotten, so a
    /// restarted connector is asked again instead of the view waiting forever.
    pub fn connector_lost(&mut self, why: &str) -> Vec<Change> {
        let mut changes = Vec::new();
        for (local, (conv_id, _)) in self.pending_sends.drain() {
            if let Some(conv) = self.conversations.get_mut(&conv_id) {
                let lid = MessageId::local(local);
                if let Some(m) = conv.messages.iter_mut().find(|m| m.id == lid) {
                    m.delivery = Delivery::Failed(why.to_owned());
                    changes.push(Change::Messages(conv_id.clone()));
                }
            }
        }
        self.history_inflight.clear();
        self.conversations_inflight.clear();
        for c in self.conversations.values_mut() {
            if c.history_loaded {
                c.stale = true;
            }
        }
        changes
    }

    /// The connection came back after a gap. Cached conversations may have missed
    /// messages: they are refreshed when next opened, the active one at once.
    pub fn reconnected(&mut self, now: Instant) -> Option<Command> {
        for c in self.conversations.values_mut() {
            if c.history_loaded {
                c.stale = true;
            }
        }
        let id = self.active.clone()?;
        let conv = self.conversations.get(&id)?;
        if !conv.history_loaded || self.history_inflight.contains_key(&id) {
            return None;
        }
        self.history_inflight.insert(id.clone(), now);
        Some(Command::LoadHistory {
            conversation: id,
            before_ms: None,
            limit: self.history_page,
        })
    }

    /// Our messages not confirmed yet, and those that failed and were not sent again.
    pub fn unsent(&self) -> (usize, usize) {
        let failed = self
            .conversations
            .values()
            .flat_map(|c| &c.messages)
            .filter(|m| m.from_me && matches!(m.delivery, Delivery::Failed(_)))
            .count();
        (self.pending_sends.len(), failed)
    }

    /// The newest failed message of ours in `id`, taken out of the view so it can be sent
    /// again.
    pub fn take_last_failed(
        &mut self,
        id: &ConversationId,
    ) -> Option<(MessageContent, Option<MessageId>)> {
        let conv = self.conversations.get_mut(id)?;
        let pos = conv
            .messages
            .iter()
            .rposition(|m| m.from_me && matches!(m.delivery, Delivery::Failed(_)))?;
        let m = conv.messages.remove(pos);
        conv.ids.remove(&m.id);
        Some((m.content, m.reply_to))
    }

    pub fn apply(&mut self, event: ConnectorEvent, now: Instant) -> Vec<Change> {
        let started = Instant::now();
        let changes = self.apply_inner(event, now);
        self.metrics.record(metric::EVENT_APPLY, started.elapsed());
        changes
    }

    fn apply_inner(&mut self, event: ConnectorEvent, now: Instant) -> Vec<Change> {
        match event {
            ConnectorEvent::Status { account, status } => {
                let Some(acc) = self.accounts.get_mut(&account) else {
                    return vec![];
                };
                if matches!(status, ConnectionStatus::Reconnecting { .. })
                    && !matches!(acc.status, ConnectionStatus::Reconnecting { .. })
                {
                    self.metrics.incr(metric::RECONNECTS);
                }
                acc.status = status;
                vec![Change::Account(account)]
            }
            ConnectorEvent::Conversations {
                account,
                conversations,
            } => {
                if let Some(start) = self.conversations_inflight.remove(&account) {
                    self.metrics.record(
                        metric::CONVERSATIONS_LOAD,
                        now.saturating_duration_since(start),
                    );
                }
                for meta in conversations {
                    self.upsert_meta(meta);
                }
                vec![Change::ConversationList]
            }
            ConnectorEvent::ConversationUpdated(meta) => {
                self.upsert_meta(meta);
                vec![Change::ConversationList]
            }
            ConnectorEvent::History {
                conversation,
                messages,
                reached_start,
            } => {
                if let Some(start) = self.history_inflight.remove(&conversation) {
                    self.metrics
                        .record(metric::HISTORY_LOAD, now.saturating_duration_since(start));
                }
                let Some(conv) = self.conversations.get_mut(&conversation) else {
                    return vec![];
                };
                for m in messages {
                    // A page may carry a newer version of a message already shown (edited
                    // or removed while this host was not listening).
                    let changed = if conv.ids.contains(&m.id) {
                        conv.update(&m)
                    } else {
                        conv.insert(m)
                    };
                    if !changed {
                        self.metrics.incr(metric::DUPLICATE_EVENTS);
                    }
                }
                conv.history_loaded = true;
                conv.stale = false;
                conv.reached_start |= reached_start;
                self.evict();
                vec![Change::Messages(conversation), Change::ConversationList]
            }
            ConnectorEvent::Received(msg) => {
                let id = msg.conversation_id.clone();
                let is_active = self.active.as_ref() == Some(&id);
                let Some(conv) = self.conversations.get_mut(&id) else {
                    return vec![];
                };
                let from_me = msg.from_me;
                if conv.ids.contains(&msg.id) {
                    if conv.update(&msg) {
                        return vec![Change::Messages(id)];
                    }
                    self.metrics.incr(metric::DUPLICATE_EVENTS);
                    return vec![];
                }
                if from_me {
                    conv.drop_failed_copy(&msg);
                }
                conv.insert(msg);
                if !from_me && !is_active {
                    conv.meta.unread_count += 1;
                }
                vec![Change::Messages(id), Change::ConversationList]
            }
            ConnectorEvent::SendConfirmed {
                conversation,
                local,
                remote,
                timestamp_ms,
            } => {
                if let Some((_, start)) = self.pending_sends.remove(&local) {
                    self.metrics
                        .record(metric::SEND_ACK, now.saturating_duration_since(start));
                }
                let Some(conv) = self.conversations.get_mut(&conversation) else {
                    return vec![];
                };
                let Some(mut msg) = conv.remove(&MessageId::local(local)) else {
                    return vec![];
                };
                // The live echo may have arrived first; then it already stands in for it.
                if !conv.ids.contains(&remote) {
                    msg.id = remote;
                    msg.timestamp_ms = timestamp_ms;
                    msg.delivery = Delivery::Sent;
                    conv.insert(msg);
                }
                vec![Change::Messages(conversation)]
            }
            ConnectorEvent::SendFailed {
                conversation,
                local,
                error,
            } => {
                self.pending_sends.remove(&local);
                let Some(conv) = self.conversations.get_mut(&conversation) else {
                    return vec![];
                };
                let lid = MessageId::local(local);
                if let Some(m) = conv.messages.iter_mut().find(|m| m.id == lid) {
                    m.delivery = Delivery::Failed(error);
                }
                vec![Change::Messages(conversation)]
            }
            ConnectorEvent::Reaction {
                conversation,
                message,
                actor,
                emoji,
            } => {
                let Some(m) = self
                    .conversations
                    .get_mut(&conversation)
                    .and_then(|c| c.messages.iter_mut().find(|m| m.id == message))
                else {
                    return vec![];
                };
                let pos = m.reactions.iter().position(|(a, _)| *a == actor);
                match pos {
                    None if emoji.is_empty() => return vec![],
                    Some(i) if emoji.is_empty() => {
                        m.reactions.remove(i);
                    }
                    Some(i) if m.reactions[i].1 == emoji => return vec![],
                    Some(i) => m.reactions[i].1 = emoji,
                    None => m.reactions.push((actor, emoji)),
                }
                vec![Change::Messages(conversation)]
            }
            // Nothing to change in the model; the host tells the user.
            ConnectorEvent::Removed {
                conversation,
                message,
            } => {
                let Some(c) = self.conversations.get_mut(&conversation) else {
                    return vec![];
                };
                if !c.ids.remove(&message) {
                    return vec![];
                }
                c.messages.retain(|m| m.id != message);
                vec![Change::Messages(conversation)]
            }
            ConnectorEvent::ReadBy {
                conversation,
                reader,
                up_to_ms,
            } => {
                let Some(c) = self.conversations.get_mut(&conversation) else {
                    return vec![];
                };
                let at = c.read_by.entry(reader).or_insert(0);
                if up_to_ms <= *at {
                    return vec![];
                }
                *at = up_to_ms;
                vec![Change::Messages(conversation)]
            }
            ConnectorEvent::Typing {
                conversation,
                sender,
                typing,
            } => {
                let Some(c) = self.conversations.get_mut(&conversation) else {
                    return vec![];
                };
                if typing {
                    c.typing.insert(sender, now);
                } else {
                    c.typing.remove(&sender);
                }
                vec![]
            }
            ConnectorEvent::ActionFailed { .. } => vec![],
        }
    }

    /// Replaces metadata but keeps cached messages and the local unread count when the
    /// connector does not know better.
    fn upsert_meta(&mut self, mut meta: Conversation) {
        match self.conversations.get_mut(&meta.id) {
            Some(existing) => {
                meta.last_activity_ms = meta.last_activity_ms.max(existing.meta.last_activity_ms);
                if !meta.unread_known {
                    meta.unread_count = existing.meta.unread_count;
                }
                if self.active.as_ref() == Some(&meta.id) {
                    meta.unread_count = 0;
                }
                existing.meta = meta;
            }
            None => {
                self.conversations
                    .insert(meta.id.clone(), ConvState::new(meta));
            }
        }
    }

    /// Drops the message history of the least recently opened conversations beyond the
    /// cache size. Metadata and pending sends stay.
    fn evict(&mut self) {
        let mut loaded: Vec<(u64, ConversationId)> = self
            .conversations
            .values()
            .filter(|c| c.history_loaded && Some(&c.meta.id) != self.active.as_ref())
            .map(|c| (c.last_access, c.meta.id.clone()))
            .collect();
        let keep = self
            .history_cache
            .saturating_sub(usize::from(self.active.is_some()));
        if loaded.len() <= keep {
            return;
        }
        loaded.sort();
        let drop_n = loaded.len() - keep;
        for (_, id) in loaded.into_iter().take(drop_n) {
            if let Some(c) = self.conversations.get_mut(&id) {
                c.evict_history();
                self.metrics.incr(metric::HISTORY_EVICTED);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn network_text_cannot_drive_the_terminal() {
        let hostile =
            "a\u{1b}]2;PWNED\u{7}b \u{1b}[31mred\u{1b}[0m\u{9b}2J\u{7f}\r\ttab\u{202e}cba";
        let clean = terminal_safe(hostile);
        assert!(
            !clean.chars().any(|c| c.is_control() && c != '\n'),
            "{clean:?}"
        );
        assert_eq!(
            clean,
            "a\u{fffd}]2;PWNED\u{fffd}b \u{fffd}[31mred\u{fffd}[0m\u{fffd}2J\u{fffd} tabcba"
        );
        // Ordinary text, Vietnamese, emoji and line breaks are left alone, without copying.
        let fine = "chào cả nhà 👋\nhẹn gặp";
        assert!(matches!(terminal_safe(fine), std::borrow::Cow::Borrowed(_)));
        let mut v = serde_json::json!({"t":"x\u{1b}[2J","a":[{"name":"\u{7}L"}],"k\u{1b}":1,"n":5});
        make_terminal_safe(&mut v);
        assert_eq!(
            v,
            serde_json::json!({"t":"x\u{fffd}[2J","a":[{"name":"\u{fffd}L"}],"k\u{fffd}":1,"n":5})
        );
    }

    use super::*;

    fn acc() -> AccountId {
        AccountId("fb:1".into())
    }

    fn conv(id: &str, ts: i64) -> Conversation {
        Conversation {
            id: ConversationId(id.into()),
            account_id: acc(),
            platform: Platform::Messenger,
            title: id.into(),
            participants: vec![],
            last_activity_ms: ts,
            unread_count: 0,
            unread_known: true,
            end_to_end_encrypted: false,
            muted_until_ms: 0,
            capabilities: Capabilities::FULL,
        }
    }

    fn msg(conv: &str, id: &str, ts: i64, from_me: bool) -> Message {
        Message {
            id: MessageId(id.into()),
            conversation_id: ConversationId(conv.into()),
            sender: Participant {
                id: if from_me { "me" } else { "them" }.into(),
                display_name: String::new(),
            },
            from_me,
            timestamp_ms: ts,
            content: MessageContent::Text(id.into()),
            delivery: Delivery::Sent,
            reply_to: None,
            edited: false,
            reactions: Vec::new(),
        }
    }

    fn me() -> Participant {
        Participant {
            id: "me".into(),
            display_name: "Me".into(),
        }
    }

    fn store_with(convs: Vec<Conversation>) -> (Store, Instant) {
        let t0 = Instant::now();
        let mut s = Store::new(2, 50);
        s.add_account(
            Account {
                id: acc(),
                platform: Platform::Messenger,
                display_name: "me".into(),
                status: ConnectionStatus::Connecting,
            },
            t0,
        );
        s.apply(
            ConnectorEvent::Conversations {
                account: acc(),
                conversations: convs,
            },
            t0 + Duration::from_millis(40),
        );
        (s, t0)
    }

    fn ids(s: &Store, c: &str) -> Vec<String> {
        s.messages(&ConversationId(c.into()))
            .iter()
            .map(|m| m.id.0.clone())
            .collect()
    }

    #[test]
    fn list_is_sorted_by_activity_and_load_time_recorded() {
        let (s, _) = store_with(vec![conv("a", 10), conv("b", 30), conv("c", 20)]);
        let order: Vec<&str> = s
            .conversation_list()
            .iter()
            .map(|c| c.id.0.as_str())
            .collect();
        assert_eq!(order, ["b", "c", "a"]);
        let sum = s.metrics.summary(metric::CONVERSATIONS_LOAD).unwrap();
        assert_eq!(sum.count, 1);
        assert_eq!(sum.max, Duration::from_millis(40));
    }

    #[test]
    fn history_is_requested_once_then_served_from_cache() {
        let (mut s, t0) = store_with(vec![conv("a", 10)]);
        let a = ConversationId("a".into());
        assert!(matches!(
            s.open(&a, t0).unwrap(),
            Some(Command::LoadHistory {
                before_ms: None,
                limit: 50,
                ..
            })
        ));
        assert_eq!(
            s.open(&a, t0).unwrap(),
            None,
            "no second request while one is out"
        );
        s.apply(
            ConnectorEvent::History {
                conversation: a.clone(),
                messages: vec![msg("a", "m1", 1, false)],
                reached_start: false,
            },
            t0 + Duration::from_millis(120),
        );
        assert_eq!(s.open(&a, t0).unwrap(), None);
        assert_eq!(s.metrics.counter(metric::HISTORY_CACHE_HIT), 1);
        assert_eq!(
            s.metrics.summary(metric::HISTORY_LOAD).unwrap().max,
            Duration::from_millis(120)
        );
    }

    #[test]
    fn messages_stay_ordered_and_deduplicated_across_history_and_live() {
        let (mut s, t0) = store_with(vec![conv("a", 0)]);
        let a = ConversationId("a".into());
        s.apply(ConnectorEvent::Received(msg("a", "m3", 30, false)), t0);
        s.apply(
            ConnectorEvent::History {
                conversation: a.clone(),
                messages: vec![
                    msg("a", "m2", 20, false),
                    msg("a", "m1", 10, false),
                    msg("a", "m3", 30, false),
                ],
                reached_start: true,
            },
            t0,
        );
        s.apply(ConnectorEvent::Received(msg("a", "m2", 20, false)), t0);
        assert_eq!(ids(&s, "a"), ["m1", "m2", "m3"]);
        assert_eq!(s.metrics.counter(metric::DUPLICATE_EVENTS), 2);
        assert_eq!(s.conversation(&a).unwrap().last_activity_ms, 30);
        assert_eq!(s.load_older(&a, t0), None, "start reached");
    }

    #[test]
    fn unread_counts_only_others_in_inactive_conversations() {
        let (mut s, t0) = store_with(vec![conv("a", 0), conv("b", 0)]);
        let a = ConversationId("a".into());
        let b = ConversationId("b".into());
        s.open(&a, t0).unwrap();
        s.apply(ConnectorEvent::Received(msg("a", "x", 1, false)), t0);
        s.apply(ConnectorEvent::Received(msg("b", "y", 1, false)), t0);
        s.apply(ConnectorEvent::Received(msg("b", "z", 2, true)), t0);
        assert_eq!(s.conversation(&a).unwrap().unread_count, 0);
        assert_eq!(s.conversation(&b).unwrap().unread_count, 1);
        s.open(&b, t0).unwrap();
        assert_eq!(s.conversation(&b).unwrap().unread_count, 0);
    }

    #[test]
    fn optimistic_send_is_reconciled_with_the_server_id() {
        let (mut s, t0) = store_with(vec![conv("a", 0)]);
        let a = ConversationId("a".into());
        let (cmd, _) = s
            .send(&a, MessageContent::Text("hi".into()), me(), 100, t0)
            .unwrap();
        let Command::Send { local, .. } = cmd else {
            panic!("expected a send")
        };
        assert_eq!(ids(&s, "a"), ["local:1"]);
        assert_eq!(s.messages(&a)[0].delivery, Delivery::Pending(local));
        s.apply(
            ConnectorEvent::SendConfirmed {
                conversation: a.clone(),
                local,
                remote: MessageId("srv9".into()),
                timestamp_ms: 105,
            },
            t0 + Duration::from_millis(300),
        );
        assert_eq!(ids(&s, "a"), ["srv9"]);
        assert_eq!(s.messages(&a)[0].delivery, Delivery::Sent);
        // The live echo of the same message is a duplicate.
        s.apply(ConnectorEvent::Received(msg("a", "srv9", 105, true)), t0);
        assert_eq!(ids(&s, "a"), ["srv9"]);
        assert_eq!(
            s.metrics.summary(metric::SEND_ACK).unwrap().max,
            Duration::from_millis(300)
        );
    }

    #[test]
    fn echo_before_confirmation_leaves_one_copy() {
        let (mut s, t0) = store_with(vec![conv("a", 0)]);
        let a = ConversationId("a".into());
        let (Command::Send { local, .. }, _) = s
            .send(&a, MessageContent::Text("hi".into()), me(), 100, t0)
            .unwrap()
        else {
            panic!("expected a send")
        };
        s.apply(ConnectorEvent::Received(msg("a", "srv9", 104, true)), t0);
        s.apply(
            ConnectorEvent::SendConfirmed {
                conversation: a.clone(),
                local,
                remote: MessageId("srv9".into()),
                timestamp_ms: 104,
            },
            t0,
        );
        assert_eq!(ids(&s, "a"), ["srv9"]);
    }

    #[test]
    fn failed_send_stays_visible_as_failed() {
        let (mut s, t0) = store_with(vec![conv("a", 0)]);
        let a = ConversationId("a".into());
        let (Command::Send { local, .. }, _) = s
            .send(&a, MessageContent::Text("hi".into()), me(), 100, t0)
            .unwrap()
        else {
            panic!("expected a send")
        };
        s.apply(
            ConnectorEvent::SendFailed {
                conversation: a.clone(),
                local,
                error: "dropped".into(),
            },
            t0,
        );
        assert_eq!(
            s.messages(&a)[0].delivery,
            Delivery::Failed("dropped".into())
        );
    }

    #[test]
    fn capabilities_gate_sends() {
        let mut e2ee = conv("dm", 0);
        e2ee.end_to_end_encrypted = true;
        e2ee.capabilities = Capabilities::READ_ONLY;
        let (mut s, t0) = store_with(vec![e2ee]);
        let dm = ConversationId("dm".into());
        assert!(matches!(
            s.send(&dm, MessageContent::Text("x".into()), me(), 1, t0),
            Err(CoreError::NotSupported(_))
        ));
        assert!(s.messages(&dm).is_empty());
    }

    #[test]
    fn reconnecting_keeps_state_and_counts_once() {
        let (mut s, t0) = store_with(vec![conv("a", 5)]);
        s.apply(ConnectorEvent::Received(msg("a", "m1", 6, false)), t0);
        for attempt in 1..=3 {
            s.apply(
                ConnectorEvent::Status {
                    account: acc(),
                    status: ConnectionStatus::Reconnecting {
                        attempt,
                        detail: None,
                    },
                },
                t0,
            );
        }
        s.apply(
            ConnectorEvent::Status {
                account: acc(),
                status: ConnectionStatus::Connected,
            },
            t0,
        );
        assert_eq!(s.metrics.counter(metric::RECONNECTS), 1);
        assert_eq!(ids(&s, "a"), ["m1"]);
        assert_eq!(
            s.account(&acc()).unwrap().status,
            ConnectionStatus::Connected
        );
    }

    #[test]
    fn snapshot_refresh_keeps_messages_and_newer_activity() {
        let (mut s, t0) = store_with(vec![conv("a", 5)]);
        s.apply(ConnectorEvent::Received(msg("a", "m1", 50, false)), t0);
        s.apply(
            ConnectorEvent::Conversations {
                account: acc(),
                conversations: vec![conv("a", 40)],
            },
            t0,
        );
        assert_eq!(ids(&s, "a"), ["m1"]);
        assert_eq!(
            s.conversation(&ConversationId("a".into()))
                .unwrap()
                .last_activity_ms,
            50
        );
    }

    #[test]
    fn refresh_without_counts_keeps_local_unread() {
        let (mut s, t0) = store_with(vec![conv("a", 5)]);
        s.apply(ConnectorEvent::Received(msg("a", "m1", 50, false)), t0);
        let mut unknown = conv("a", 50);
        unknown.unread_known = false;
        s.apply(ConnectorEvent::ConversationUpdated(unknown), t0);
        let a = ConversationId("a".into());
        assert_eq!(s.conversation(&a).unwrap().unread_count, 1);
        // A connector that does know the count wins.
        s.apply(ConnectorEvent::ConversationUpdated(conv("a", 50)), t0);
        assert_eq!(s.conversation(&a).unwrap().unread_count, 0);
    }

    #[test]
    fn history_cache_evicts_least_recently_opened() {
        let (mut s, t0) = store_with(vec![conv("a", 0), conv("b", 0), conv("c", 0)]);
        for c in ["a", "b", "c"] {
            let id = ConversationId(c.into());
            s.open(&id, t0).unwrap();
            s.apply(
                ConnectorEvent::History {
                    conversation: id,
                    messages: vec![msg(c, &format!("{c}1"), 1, false)],
                    reached_start: true,
                },
                t0,
            );
        }
        // Cache of 2 with "c" active: "b" stays, "a" goes.
        assert!(ids(&s, "a").is_empty());
        assert_eq!(ids(&s, "b"), ["b1"]);
        assert_eq!(ids(&s, "c"), ["c1"]);
        assert!(s.open(&ConversationId("a".into()), t0).unwrap().is_some());
        assert_eq!(s.metrics.counter(metric::HISTORY_EVICTED), 1);
    }

    #[test]
    fn metrics_summary_percentiles() {
        let mut m = Metrics::default();
        for ms in 1..=100 {
            m.record("x", Duration::from_millis(ms));
        }
        let sum = m.summary("x").unwrap();
        assert_eq!(sum.count, 100);
        assert_eq!(sum.p50, Duration::from_millis(50));
        assert_eq!(sum.p95, Duration::from_millis(95));
        assert_eq!(sum.max, Duration::from_millis(100));
        for _ in 0..300 {
            m.record("y", Duration::from_millis(1));
        }
        assert_eq!(m.summary("y").unwrap().count, METRIC_WINDOW);
    }

    fn loaded(s: &mut Store, c: &str, msgs: Vec<Message>, t: Instant) {
        let id = ConversationId(c.into());
        let _ = s.open(&id, t);
        s.apply(
            ConnectorEvent::History {
                conversation: id,
                messages: msgs,
                reached_start: true,
            },
            t,
        );
    }

    #[test]
    fn an_edit_replaces_the_shown_text_and_counts_no_unread() {
        let (mut s, t) = store_with(vec![conv("a", 1)]);
        loaded(&mut s, "a", vec![msg("a", "m1", 1, false)], t);
        let mut e = msg("a", "m1", 1, false);
        e.content = MessageContent::Text("fixed".into());
        e.edited = true;
        assert_eq!(
            s.apply(ConnectorEvent::Received(e.clone()), t),
            vec![Change::Messages(ConversationId("a".into()))]
        );
        let m = &s.messages(&ConversationId("a".into()))[0];
        assert!(m.edited && m.content == MessageContent::Text("fixed".into()));
        assert_eq!(s.messages(&ConversationId("a".into())).len(), 1);
        assert!(
            s.apply(ConnectorEvent::Received(e), t).is_empty(),
            "same edit twice"
        );
        // An unsend arrives as the same id with the content gone.
        let mut gone = msg("a", "m1", 1, false);
        gone.content = MessageContent::Unsupported("unsent".into());
        assert!(!s.apply(ConnectorEvent::Received(gone), t).is_empty());
        assert_eq!(
            s.messages(&ConversationId("a".into()))[0].content,
            MessageContent::Unsupported("unsent".into())
        );
    }

    #[test]
    fn tags_find_whole_names_and_unique_name_words_and_leave_the_rest() {
        let person = |id: &str, name: &str| Participant {
            id: id.into(),
            display_name: name.into(),
        };
        let people = [
            person("1", "Nguyễn Lan"),
            person("2", "Lan Anh"),
            person("3", "Minh"),
            person("4", "4"),
            person("5", "Trần Văn Minh Đức"),
        ];
        let ids = |v: &[Participant]| v.iter().map(|p| p.id.clone()).collect::<Vec<_>>();

        let (t, who) = tag_people("@nguyễn lan và @Lan Anh ơi", &people);
        assert_eq!(t, "@Nguyễn Lan và @Lan Anh ơi");
        assert_eq!(ids(&who), ["1", "2"]);
        // One word names a member only when no other member's name has it.
        let (t, who) = tag_people("@anh @đức @lan @minh", &people);
        assert_eq!(t, "@Lan Anh @Trần Văn Minh Đức @lan @Minh");
        assert_eq!(ids(&who), ["2", "5", "3"]);
        // Mail addresses, unnamed members and strangers stay as typed.
        let (t, who) = tag_people("mail a@b.com, @4 @Hoa (@Minh)", &people);
        assert_eq!(t, "mail a@b.com, @4 @Hoa (@Minh)");
        assert_eq!(ids(&who), ["3"]);
        let (t, who) = tag_people("@Minhh", &people);
        assert_eq!((t.as_str(), who.len()), ("@Minhh", 0));

        // Sending tags only in a group; the shown copy carries the tidied text.
        let mut g = conv("g", 1);
        g.participants = people[..3].to_vec();
        let mut d = conv("d", 1);
        d.participants = vec![person("1", "Nguyễn Lan")];
        let (mut s, t0) = store_with(vec![g, d]);
        let (cmd, _) = s
            .send(
                &ConversationId("g".into()),
                MessageContent::Text("@minh xem".into()),
                me(),
                5,
                t0,
            )
            .unwrap();
        let Command::Send {
            content, mentions, ..
        } = cmd
        else {
            panic!("not a send")
        };
        assert_eq!(content, MessageContent::Text("@Minh xem".into()));
        assert_eq!(ids(&mentions), ["3"]);
        assert_eq!(
            s.messages(&ConversationId("g".into()))[0].content,
            MessageContent::Text("@Minh xem".into())
        );
        let (cmd, _) = s
            .send(
                &ConversationId("d".into()),
                MessageContent::Text("@lan hi".into()),
                me(),
                6,
                t0,
            )
            .unwrap();
        let Command::Send {
            content, mentions, ..
        } = cmd
        else {
            panic!("not a send")
        };
        assert_eq!(content, MessageContent::Text("@lan hi".into()));
        assert!(mentions.is_empty());
    }

    #[test]
    fn read_marks_only_move_forward_and_typing_fades() {
        let mut c = conv("a", 1);
        c.participants = vec![Participant {
            id: "2".into(),
            display_name: "Lan".into(),
        }];
        let (mut s, t) = store_with(vec![c]);
        let a = ConversationId("a".into());
        let read = |who: &str, at: i64| ConnectorEvent::ReadBy {
            conversation: a.clone(),
            reader: who.into(),
            up_to_ms: at,
        };
        assert!(!s.apply(read("2", 50), t).is_empty());
        assert!(
            s.apply(read("2", 40), t).is_empty(),
            "an older mark is not news"
        );
        s.apply(read("3", 30), t);
        assert_eq!(s.seen_by(&a, 50), ["Lan"]);
        assert_eq!(s.seen_by(&a, 30), ["Lan", "someone"]);
        assert!(s.seen_by(&a, 51).is_empty());

        let typing = |on: bool| ConnectorEvent::Typing {
            conversation: a.clone(),
            sender: "2".into(),
            typing: on,
        };
        s.apply(typing(true), t);
        assert_eq!(s.typing(&a, t + Duration::from_secs(3)), ["Lan"]);
        assert!(
            s.typing(&a, t + TYPING_FOR).is_empty(),
            "no repeat: it ended"
        );
        s.apply(typing(false), t);
        assert!(s.typing(&a, t).is_empty());
    }

    #[test]
    fn reactions_are_one_per_person() {
        let (mut s, t) = store_with(vec![conv("a", 1)]);
        loaded(&mut s, "a", vec![msg("a", "m1", 1, false)], t);
        let react = |who: &str, e: &str| ConnectorEvent::Reaction {
            conversation: ConversationId("a".into()),
            message: MessageId("m1".into()),
            actor: who.into(),
            emoji: e.into(),
        };
        assert!(!s.apply(react("1", "❤"), t).is_empty());
        assert!(!s.apply(react("2", "❤"), t).is_empty());
        assert!(!s.apply(react("1", "😆"), t).is_empty());
        assert!(s.apply(react("1", "😆"), t).is_empty());
        let r = &s.messages(&ConversationId("a".into()))[0].reactions;
        assert_eq!(
            r,
            &vec![
                ("1".to_string(), "😆".to_string()),
                ("2".to_string(), "❤".to_string())
            ]
        );
        // A reaction to a message not loaded is dropped, not an error.
        assert!(s
            .apply(
                ConnectorEvent::Reaction {
                    conversation: ConversationId("a".into()),
                    message: MessageId("nope".into()),
                    actor: "1".into(),
                    emoji: "👍".into(),
                },
                t
            )
            .is_empty());
        // An empty emoji takes that person's reaction away, once.
        assert!(!s.apply(react("1", ""), t).is_empty());
        assert!(s.apply(react("1", ""), t).is_empty());
        let r = &s.messages(&ConversationId("a".into()))[0].reactions;
        assert_eq!(r, &vec![("2".to_string(), "❤".to_string())]);
    }

    #[test]
    fn a_history_page_updates_messages_already_shown() {
        let (mut s, t) = store_with(vec![conv("a", 1)]);
        let a = ConversationId("a".into());
        let page = |text: &str| ConnectorEvent::History {
            conversation: a.clone(),
            messages: vec![msg("a", "m1", 1, false), {
                let mut m = msg("a", "m2", 2, false);
                m.content = MessageContent::Text(text.into());
                m
            }],
            reached_start: false,
        };
        s.apply(page("old"), t);
        s.apply(page("new"), t);
        let shown = s.messages(&a);
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[1].content, MessageContent::Text("new".into()));
        let mut gone = msg("a", "m2", 2, false);
        gone.content = MessageContent::Unsupported("unsent".into());
        s.apply(
            ConnectorEvent::History {
                conversation: a.clone(),
                messages: vec![gone],
                reached_start: false,
            },
            t,
        );
        assert_eq!(
            s.messages(&a)[1].content,
            MessageContent::Unsupported("unsent".into())
        );
    }

    #[test]
    fn a_lost_connector_fails_pending_sends_and_forgets_requests() {
        let (mut s, t) = store_with(vec![conv("a", 1), conv("b", 2)]);
        loaded(&mut s, "a", vec![msg("a", "m1", 1, false)], t);
        let a = ConversationId("a".into());
        s.send(&a, MessageContent::Text("hi".into()), me(), 10, t)
            .unwrap();
        assert!(s.open(&ConversationId("b".into()), t).unwrap().is_some());
        let changes = s.connector_lost("gone");
        assert_eq!(changes, vec![Change::Messages(a.clone())]);
        assert!(matches!(&s.messages(&a)[1].delivery, Delivery::Failed(w) if w == "gone"));
        // The request for b was forgotten, so opening it again asks again.
        assert!(s.open(&ConversationId("b".into()), t).unwrap().is_some());
        // a was loaded before the loss: it is refreshed, not served from cache.
        assert!(s.open(&a, t).unwrap().is_some());
    }

    #[test]
    fn after_a_reconnect_the_open_chat_is_fetched_again_once() {
        let (mut s, t) = store_with(vec![conv("a", 1), conv("b", 2)]);
        loaded(&mut s, "b", vec![msg("b", "x", 1, false)], t);
        loaded(&mut s, "a", vec![msg("a", "m1", 1, false)], t);
        let cmd = s.reconnected(t);
        assert!(
            matches!(&cmd, Some(Command::LoadHistory { conversation, before_ms: None, .. }) if conversation.0 == "a"),
            "{cmd:?}"
        );
        assert!(s.reconnected(t).is_none(), "already on its way");
        // The newest page merges with what was cached.
        s.apply(
            ConnectorEvent::History {
                conversation: ConversationId("a".into()),
                messages: vec![msg("a", "m1", 1, false), msg("a", "m2", 2, false)],
                reached_start: false,
            },
            t,
        );
        assert_eq!(ids(&s, "a"), ["m1", "m2"]);
        // b refreshes when opened.
        assert!(s.open(&ConversationId("b".into()), t).unwrap().is_some());
    }

    #[test]
    fn the_servers_copy_of_a_failed_message_replaces_it_and_retry_takes_the_newest() {
        let (mut s, t) = store_with(vec![conv("a", 1)]);
        loaded(&mut s, "a", vec![], t);
        let a = ConversationId("a".into());
        s.send(
            &a,
            MessageContent::Text("hello  there".into()),
            me(),
            1_000,
            t,
        )
        .unwrap();
        s.connector_lost("gone");
        let mut echo = msg("a", "mid.9", 2_000, true);
        echo.content = MessageContent::Text("hello there".into());
        s.apply(ConnectorEvent::Received(echo), t);
        assert_eq!(ids(&s, "a"), ["mid.9"], "the failed copy went");

        s.send(&a, MessageContent::Text("one".into()), me(), 3_000, t)
            .unwrap();
        s.send(&a, MessageContent::Text("two".into()), me(), 4_000, t)
            .unwrap();
        s.connector_lost("gone");
        assert_eq!(
            s.take_last_failed(&a),
            Some((MessageContent::Text("two".into()), None))
        );
        assert_eq!(
            s.take_last_failed(&a),
            Some((MessageContent::Text("one".into()), None))
        );
        assert_eq!(s.take_last_failed(&a), None);
    }
}
