//! Direct mode: AIO Core fed by a connector process, with no Matrix, Synapse, bridge or
//! iamb token involved. The TUI reads `AppEvent`s from here and projects the core's state
//! into its view; it never waits on the network.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use crate::aio_core::{
    Account, AccountId, Change, Command, ConnectionStatus, ConnectorEvent, ConversationId,
    Delivery, Message, MessageContent, MessageId, Participant, Store,
};
use crate::connector::{ConnectorHost, HostEvent, Timed};
use crate::matrix::MsgEvent;

/// The session user id the TUI uses for this account's own messages in direct mode, so the
/// existing renderer labels them "me".
pub const ME: &str = "direct:me";
pub const HISTORY_CACHE: usize = 24;
pub const HISTORY_PAGE: usize = 50;
/// Restarts of a connector that stopped by itself, before giving up until `/reconnect`.
pub const MAX_RESTARTS: u32 = 3;
/// Rotate the connector log past this size (one old copy is kept).
const LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Largest attachment `/s` and `/o` download.
const MEDIA_MAX_BYTES: u64 = 200 * 1024 * 1024;

pub mod metric {
    /// TUI start to the first conversation list from the connector.
    pub const STARTUP_FIRST_LIST: &str = "startup.first_list";
    /// Opening a conversation to its messages being in the view model.
    pub const SWITCH: &str = "ui.switch";
    /// A connector line read to the view model updated (the frame is drawn right after).
    pub const INCOMING: &str = "ui.incoming";
}

#[derive(Debug, Clone, PartialEq)]
pub enum SendResult {
    Confirmed(ConversationId),
    Failed {
        conversation: ConversationId,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AppError {
    /// The connector wrote something that is not the protocol. Its content is not kept.
    Protocol(String),
    ConnectorExited,
    Core(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum AppEvent {
    ConnectionChanged(ConnectionStatus),
    ConversationsLoaded,
    ConversationUpdated(ConversationId),
    /// New messages in a conversation: live, history, or a send that settled.
    MessageReceived(ConversationId),
    MessageSent(SendResult),
    /// A new message from someone else arrived live (not history, not an edit).
    Incoming(ConversationId),
    /// The connector stopped and will be started again after this long.
    Restarting(Duration),
    /// A reaction, edit or unsend did not go through.
    ActionFailed {
        action: String,
        error: String,
    },
    Error(AppError),
}

/// Which message a `/react`, `/reply`, `/edit` or `/unsend` is about.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    /// The newest message someone else sent.
    NewestFromOthers,
    /// The n-th newest message (1 = newest), anyone's.
    Nth(usize),
    /// The newest message this account sent that Messenger has confirmed.
    MyNewest,
}

pub struct Direct {
    pub store: Store,
    host: Option<ConnectorHost>,
    rx: Receiver<Timed>,
    account: Option<AccountId>,
    started: Instant,
    first_list_seen: bool,
    /// The conversation being switched to, since when, and whether its history is awaited.
    switching: Option<(ConversationId, Instant, bool)>,
    /// When each live message not yet in the view model was read from the connector.
    live_unshown: Vec<Instant>,
    /// How to start the connector again, and the channel its events come back on.
    spawn: Option<(String, Vec<String>, Sender<Timed>)>,
    restarts: u32,
    restart_at: Option<Instant>,
    last_status: Option<ConnectionStatus>,
    /// The connection was down since the last `Connected`: cached chats may have gaps.
    was_down: bool,
    /// Newest time each chat was marked read on the server up to.
    read_marks: HashMap<ConversationId, i64>,
    read_receipts: bool,
    /// What the running connector said it understands; empty: it did not say.
    connector_commands: Vec<String>,
}

const OLD_CONNECTOR: &str = "the Messenger connector is older than this AIO and cannot do that: \
     quit and start aio-messenger again, which rebuilds it (or run cargo build --release in \
     connectors/messenger)";

/// An on/off setting such as `AIO_BELL`: 0/false/no/off and 1/true/yes/on in any case;
/// unset, empty or anything else keeps `default`. Only "0" and "1" used to count, so
/// `AIO_READ_RECEIPTS=false` still sent read receipts.
pub fn switch(value: Option<&str>, default: bool) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "false" | "no" | "off") => false,
        Some("1" | "true" | "yes" | "on") => true,
        _ => default,
    }
}

pub fn env_switch(name: &str, default: bool) -> bool {
    switch(std::env::var(name).ok().as_deref(), default)
}

/// `$AIO_CONNECTOR_LOG`, else `$XDG_STATE_HOME/aio/messenger-connector.log`, else
/// `~/.local/state/aio/messenger-connector.log`.
pub fn log_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("AIO_CONNECTOR_LOG") {
        return Some(p.into());
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("aio/messenger-connector.log"))
}

/// `$AIO_PINS`, else `$XDG_CONFIG_HOME/aio/pins.json`, else `~/.config/aio/pins.json`:
/// the ids of pinned chats, nothing else.
pub fn pins_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("AIO_PINS") {
        return Some(p.into());
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("aio/pins.json"))
}

/// Pinned chat ids; a missing or unreadable file is no pins.
pub fn load_pins(path: &std::path::Path) -> HashSet<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|v| v.into_iter().collect())
        .unwrap_or_default()
}

pub fn save_pins(path: &std::path::Path, pins: &HashSet<String>) -> io::Result<()> {
    let mut ids: Vec<&String> = pins.iter().collect();
    ids.sort();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string(&ids).map_err(io::Error::other)?;
    // Written beside it and renamed over it: a crash mid-write used to leave a cut file,
    // which loads as no pins at all.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let written = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Keeps one previous log (`<name>.1`) once the log passes `max` bytes.
pub fn rotate_log(path: &std::path::Path, max: u64) {
    let big = std::fs::metadata(path).is_ok_and(|m| m.len() > max);
    if big {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, PathBuf::from(old));
    }
}

fn log_sink() -> Stdio {
    let Some(path) = log_path() else {
        return Stdio::null();
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    rotate_log(&path, LOG_MAX_BYTES);
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null())
}

/// The connector drops a command line over 1 MiB (`docs/connector-protocol.md`) without an
/// answer. Room is left for the ids around the text.
const MAX_COMMAND_LINE: usize = 1024 * 1024;

/// Whether `text`, escaped as JSON, fits in one command line.
fn text_fits(text: &str) -> bool {
    wire_len(text) + 4096 <= MAX_COMMAND_LINE
}

/// Bytes of `text` once escaped as a JSON string.
fn wire_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |t| t.len())
}

fn too_long(text: &str) -> String {
    let mb = wire_len(text) as f64 / (1024.0 * 1024.0);
    format!("message too long to send ({mb:.1} MB); split it into parts under about 1 MB")
}

impl Direct {
    /// Starts the connector. `program` and `args` must not carry secrets.
    pub fn start(program: &str, args: &[String]) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let host = ConnectorHost::spawn(program, args, log_sink(), tx.clone())?;
        let mut d = Self::with(Some(host), rx);
        d.spawn = Some((program.to_owned(), args.to_vec(), tx));
        Ok(d)
    }

    pub fn with(host: Option<ConnectorHost>, rx: Receiver<Timed>) -> Self {
        Self {
            store: Store::new(HISTORY_CACHE, HISTORY_PAGE),
            host,
            rx,
            account: None,
            started: Instant::now(),
            first_list_seen: false,
            switching: None,
            live_unshown: Vec::new(),
            spawn: None,
            restarts: 0,
            restart_at: None,
            last_status: None,
            was_down: false,
            read_marks: HashMap::new(),
            read_receipts: env_switch("AIO_READ_RECEIPTS", true),
            connector_commands: Vec::new(),
        }
    }

    /// Marks the shown chat read on the server up to its newest message, once per newer
    /// message. `AIO_READ_RECEIPTS=0` turns it off; so does a connector that cannot.
    pub fn mark_read(&mut self, id: &ConversationId) {
        if !self.read_receipts {
            return;
        }
        if !self
            .store
            .conversation(id)
            .is_some_and(|c| c.capabilities.open_marks_read)
        {
            return;
        }
        let Some(newest) = self
            .store
            .messages(id)
            .iter()
            .filter(|m| !m.id.0.starts_with("local:"))
            .map(|m| m.timestamp_ms)
            .max()
        else {
            return;
        };
        if self.read_marks.get(id).is_some_and(|&t| t >= newest) {
            return;
        }
        let cmd = Command::MarkRead {
            conversation: id.clone(),
            up_to_ms: newest,
        };
        // An older connector would only log a line it cannot read.
        if !self.connector_knows(&cmd) {
            return;
        }
        self.read_marks.insert(id.clone(), newest);
        let _ = self.send(cmd);
    }

    /// Wait before restart number `n` (0-based): 1 s, 4 s, 16 s.
    pub fn restart_delay(n: u32) -> Duration {
        Duration::from_secs(4u64.saturating_pow(n.min(4)))
    }

    /// A stopped connector is started again unless it stopped because the sign-in is gone
    /// or it gave up for good: restarting would fail the same way.
    fn may_restart(&self) -> bool {
        self.host.is_none()
            && self.restarts < MAX_RESTARTS
            && !matches!(
                self.last_status,
                Some(ConnectionStatus::AuthExpired | ConnectionStatus::Failed(_))
            )
    }

    fn restart(&mut self, now: Instant, out: &mut Vec<(Instant, AppEvent)>) {
        self.restart_at = None;
        let Some((program, args, tx)) = self.spawn.clone() else {
            return;
        };
        self.restarts += 1;
        self.was_down = true;
        match ConnectorHost::spawn(&program, &args, log_sink(), tx) {
            Ok(host) => {
                self.host = Some(host);
                self.last_status = None;
                out.push((
                    now,
                    AppEvent::ConnectionChanged(ConnectionStatus::Connecting),
                ));
            }
            Err(e) => {
                out.push((
                    now,
                    AppEvent::Error(AppError::Core(format!("restart failed: {e}"))),
                ));
                self.schedule_restart(now, out);
            }
        }
    }

    fn schedule_restart(&mut self, now: Instant, out: &mut Vec<(Instant, AppEvent)>) {
        if self.spawn.is_some() && self.may_restart() {
            let wait = Self::restart_delay(self.restarts);
            self.restart_at = Some(now + wait);
            out.push((now, AppEvent::Restarting(wait)));
        }
    }

    /// `/reconnect`: starts a stopped connector now and resets the restart budget. A
    /// running connector reconnects to Messenger by itself, so it is left alone.
    pub fn reconnect(&mut self) -> Result<Vec<(Instant, AppEvent)>, String> {
        if self.host.is_some() {
            return Err("the connector is running and reconnects by itself".into());
        }
        if self.spawn.is_none() {
            return Err("nothing to restart".into());
        }
        self.restarts = 0;
        self.last_status = None;
        let mut out = Vec::new();
        self.restart(Instant::now(), &mut out);
        Ok(out)
    }

    fn send(&mut self, cmd: Command) -> Option<AppEvent> {
        let host = self.host.as_mut()?;
        host.send(cmd)
            .err()
            .map(|_| AppEvent::Error(AppError::ConnectorExited))
    }

    /// Applies everything the connector has sent so far. Never blocks.
    pub fn poll(&mut self) -> Vec<(Instant, AppEvent)> {
        let mut out = Vec::new();
        if self.restart_at.is_some_and(|t| Instant::now() >= t) {
            self.restart(Instant::now(), &mut out);
        }
        while let Ok((at, ev)) = self.rx.try_recv() {
            self.handle(at, ev, &mut out);
        }
        out
    }

    fn handle(&mut self, at: Instant, ev: HostEvent, out: &mut Vec<(Instant, AppEvent)>) {
        match ev {
            HostEvent::Hello {
                account,
                platform,
                display_name,
                commands,
            } => {
                self.connector_commands = commands;
                // The connector lists conversations by itself once connected; asking now
                // would only be answered from an empty cache.
                let _ = self.store.add_account(
                    Account {
                        id: account.clone(),
                        platform,
                        display_name,
                        status: ConnectionStatus::Connecting,
                    },
                    at,
                );
                self.account = Some(account);
                out.push((
                    at,
                    AppEvent::ConnectionChanged(ConnectionStatus::Connecting),
                ));
            }
            HostEvent::Event(ev) => {
                let mut refresh = None;
                let app = match &ev {
                    ConnectorEvent::Status { status, .. } => {
                        match status {
                            ConnectionStatus::Reconnecting { .. }
                            | ConnectionStatus::Disconnected => self.was_down = true,
                            ConnectionStatus::Connected if self.was_down => {
                                self.was_down = false;
                                refresh = Some(());
                            }
                            _ => {}
                        }
                        self.last_status = Some(status.clone());
                        AppEvent::ConnectionChanged(status.clone())
                    }
                    ConnectorEvent::Reaction { conversation, .. }
                    | ConnectorEvent::Removed { conversation, .. }
                    | ConnectorEvent::ReadBy { conversation, .. }
                    | ConnectorEvent::Typing { conversation, .. } => {
                        AppEvent::MessageReceived(conversation.clone())
                    }
                    ConnectorEvent::Conversations { .. } => AppEvent::ConversationsLoaded,
                    ConnectorEvent::ConversationUpdated(c) => {
                        AppEvent::ConversationUpdated(c.id.clone())
                    }
                    ConnectorEvent::History { conversation, .. } => {
                        if let Some((id, _, waiting)) = &mut self.switching {
                            if id == conversation {
                                *waiting = false;
                            }
                        }
                        AppEvent::MessageReceived(conversation.clone())
                    }
                    ConnectorEvent::Received(m) => {
                        self.live_unshown.push(at);
                        AppEvent::MessageReceived(m.conversation_id.clone())
                    }
                    ConnectorEvent::SendConfirmed { conversation, .. } => {
                        AppEvent::MessageSent(SendResult::Confirmed(conversation.clone()))
                    }
                    ConnectorEvent::SendFailed {
                        conversation,
                        error,
                        ..
                    } => AppEvent::MessageSent(SendResult::Failed {
                        conversation: conversation.clone(),
                        error: error.clone(),
                    }),
                    ConnectorEvent::ActionFailed { action, error, .. } => AppEvent::ActionFailed {
                        action: action.clone(),
                        error: error.clone(),
                    },
                };
                let is_list = matches!(ev, ConnectorEvent::Conversations { .. });
                let incoming = match &ev {
                    ConnectorEvent::Received(m) if !m.from_me && !m.edited => {
                        Some(m.conversation_id.clone())
                    }
                    _ => None,
                };
                let changes = self.store.apply(ev, at);
                let now_ms = chrono::Utc::now().timestamp_millis();
                let muted = |c: &ConversationId| {
                    self.store
                        .conversation(c)
                        .is_some_and(|c| c.muted_at(now_ms))
                };
                if let Some(c) = incoming.filter(|c| !changes.is_empty() && !muted(c)) {
                    out.push((at, AppEvent::Incoming(c)));
                }
                if refresh.is_some() {
                    // Messages sent while the connection was down are not replayed: ask
                    // for the open chat's newest page again; others refresh when opened.
                    if let Some(cmd) = self.store.reconnected(at) {
                        if let Some(e) = self.send(cmd) {
                            out.push((at, e));
                        }
                    }
                }
                if is_list && !self.first_list_seen {
                    self.first_list_seen = true;
                    self.store
                        .metrics
                        .record(metric::STARTUP_FIRST_LIST, at.duration_since(self.started));
                }
                out.push((at, app));
            }
            HostEvent::Ignored { .. } => {}
            HostEvent::ProtocolError { line_len, error } => out.push((
                at,
                AppEvent::Error(AppError::Protocol(format!(
                    "connector sent an invalid line ({line_len} bytes): {error}"
                ))),
            )),
            HostEvent::Exited { .. } => {
                self.host = None;
                self.was_down = true;
                for c in self.store.connector_lost(
                    "the connector stopped before Messenger confirmed it; /retry sends it again",
                ) {
                    if let Change::Messages(id) = c {
                        out.push((at, AppEvent::MessageReceived(id)));
                    }
                }
                out.push((at, AppEvent::Error(AppError::ConnectorExited)));
                self.schedule_restart(at, out);
            }
        }
    }

    /// Makes `id` active. Cached messages show at once; otherwise one history request goes
    /// out. Never reloads anything else.
    pub fn open(&mut self, id: &ConversationId) -> Option<AppEvent> {
        let now = Instant::now();
        match self.store.open(id, now) {
            Ok(cmd) => {
                self.switching = Some((id.clone(), now, cmd.is_some()));
                cmd.and_then(|c| self.send(c))
            }
            Err(e) => Some(AppEvent::Error(AppError::Core(format!("{e:?}")))),
        }
    }

    /// Whether the first page of `id`'s history was asked for and has not come yet.
    pub fn history_on_its_way(&self, id: &ConversationId) -> bool {
        matches!(&self.switching, Some((sid, _, true)) if sid == id)
    }

    /// Records the switch latency once the opened conversation's messages are in the view.
    pub fn switch_shown(&mut self, id: &ConversationId) {
        let done = match &self.switching {
            Some((sid, since, waiting)) if sid == id && !waiting => Some(since.elapsed()),
            _ => None,
        };
        if let Some(d) = done {
            self.store.metrics.record(metric::SWITCH, d);
            self.switching = None;
        }
    }

    /// Call once the view model holds everything `poll` returned.
    pub fn projected(&mut self) {
        for at in self.live_unshown.drain(..) {
            self.store.metrics.record(metric::INCOMING, at.elapsed());
        }
    }

    /// Asks for the page before the oldest loaded message. `Ok(false)`: nothing to ask for,
    /// because the start was reached or a page is already on its way.
    pub fn load_older(&mut self, id: &ConversationId) -> Result<bool, AppError> {
        let Some(cmd) = self.store.load_older(id, Instant::now()) else {
            return Ok(false);
        };
        match self.send(cmd) {
            None => Ok(true),
            Some(_) => Err(AppError::ConnectorExited),
        }
    }

    /// `/retry`: sends the newest failed message in `id` again.
    pub fn retry(&mut self, id: &ConversationId) -> Result<(), String> {
        match self.store.take_last_failed(id) {
            Some((MessageContent::Text(t), reply_to)) => self.send_text_reply(id, t, reply_to),
            Some(_) => Err("only text can be sent again".into()),
            None => Err("no failed message in this chat".into()),
        }
    }

    /// Asks for conversations older than the ones listed.
    pub fn load_more_conversations(&mut self) -> Result<(), String> {
        let account = self.account.clone().ok_or("not connected yet")?;
        match self.send(Command::LoadMoreConversations { account }) {
            None if self.host.is_some() => Ok(()),
            _ => Err("the connector is not running".into()),
        }
    }

    /// Shows `text` as pending at once and hands it to the connector.
    pub fn send_text(&mut self, id: &ConversationId, text: String) -> Result<(), String> {
        self.send_text_reply(id, text, None)
    }

    /// The message a command is about: one with a server id, never a pending local copy.
    pub fn target(&self, id: &ConversationId, which: Target) -> Result<&Message, String> {
        let sent = |m: &&Message| !m.id.0.starts_with("local:");
        let msgs = self.store.messages(id);
        let found = match which {
            Target::NewestFromOthers => msgs.iter().rev().filter(sent).find(|m| !m.from_me),
            Target::Nth(n) => msgs.iter().rev().filter(sent).nth(n.max(1) - 1),
            Target::MyNewest => msgs
                .iter()
                .rev()
                .filter(sent)
                .find(|m| m.from_me && !matches!(m.content, MessageContent::Unsupported(_))),
        };
        found.ok_or_else(|| {
            match which {
                Target::NewestFromOthers => "no message from anyone else loaded in this chat",
                Target::Nth(_) => "that many messages are not loaded in this chat",
                Target::MyNewest => "no sent message of yours loaded in this chat",
            }
            .to_string()
        })
    }

    /// Sends a reaction (empty `emoji` removes yours); the result shows when Messenger
    /// echoes it.
    pub fn react(
        &mut self,
        id: &ConversationId,
        which: Target,
        emoji: &str,
    ) -> Result<String, String> {
        let m = self.target(id, which)?;
        let (message, preview) = (m.id.clone(), preview(m));
        self.act(Command::React {
            conversation: id.clone(),
            message,
            emoji: emoji.trim().to_owned(),
        })?;
        Ok(preview)
    }

    pub fn edit_last(&mut self, id: &ConversationId, text: &str) -> Result<String, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("nothing to change it to".into());
        }
        if !text_fits(text) {
            return Err(too_long(text));
        }
        let m = self.target(id, Target::MyNewest)?;
        let (message, preview) = (m.id.clone(), preview(m));
        self.act(Command::Edit {
            conversation: id.clone(),
            message,
            text: text.to_owned(),
        })?;
        Ok(preview)
    }

    pub fn unsend(&mut self, id: &ConversationId, message: MessageId) -> Result<(), String> {
        self.act(Command::Unsend {
            conversation: id.clone(),
            message,
        })
    }

    /// Out of your own view only; the others still see it.
    pub fn delete_for_me(&mut self, id: &ConversationId, message: MessageId) -> Result<(), String> {
        self.act(Command::DeleteForMe {
            conversation: id.clone(),
            message,
        })
    }

    /// Notifications for `id` off until `until_ms` (negative: until turned on; 0: on now).
    pub fn mute(&mut self, id: &ConversationId, until_ms: i64) -> Result<(), String> {
        self.act(Command::Mute {
            conversation: id.clone(),
            until_ms,
        })
    }

    pub fn reply(&mut self, id: &ConversationId, text: String) -> Result<String, String> {
        let m = self.target(id, Target::NewestFromOthers)?;
        let (to, preview) = (m.id.clone(), preview(m));
        self.send_text_reply(id, text, Some(to))?;
        Ok(preview)
    }

    fn act(&mut self, cmd: Command) -> Result<(), String> {
        let (Command::React { conversation, .. }
        | Command::Edit { conversation, .. }
        | Command::Unsend { conversation, .. }
        | Command::DeleteForMe { conversation, .. }
        | Command::Mute { conversation, .. }) = &cmd
        else {
            return Err("not an action on a chat".into());
        };
        if self
            .store
            .conversation(conversation)
            .is_some_and(|c| c.end_to_end_encrypted)
        {
            return Err("end-to-end encrypted chats are read-only in direct mode for now".into());
        }
        if self.host.is_none() {
            return Err("the connector is not running".into());
        }
        if !self.connector_knows(&cmd) {
            return Err(OLD_CONNECTOR.into());
        }
        match self.send(cmd) {
            None => Ok(()),
            Some(_) => Err("the connector is not running".into()),
        }
    }

    /// False only when the connector listed its commands and this one is not among them.
    fn connector_knows(&self, cmd: &Command) -> bool {
        let name = crate::connector::command_name(cmd);
        self.connector_commands.is_empty() || self.connector_commands.iter().any(|c| c == name)
    }

    /// Shows `text` as pending at once and hands it to the connector, as a reply to
    /// `reply_to` when given.
    pub fn send_text_reply(
        &mut self,
        id: &ConversationId,
        text: String,
        reply_to: Option<MessageId>,
    ) -> Result<(), String> {
        let text = text.trim().to_owned();
        if text.is_empty() {
            return Err("nothing to send".into());
        }
        if !text_fits(&text) {
            return Err(too_long(&text));
        }
        let me = Participant {
            id: ME.into(),
            display_name: "me".into(),
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        let e2ee = self
            .store
            .conversation(id)
            .is_some_and(|c| c.end_to_end_encrypted);
        let (cmd, _) = self
            .store
            .send_reply(
                id,
                MessageContent::Text(text),
                reply_to,
                me,
                now_ms,
                Instant::now(),
            )
            .map_err(|e| match e {
                crate::aio_core::CoreError::NotSupported(_) if e2ee => {
                    "end-to-end encrypted chats are read-only in direct mode for now; \
                     reply from the Messenger app"
                        .to_string()
                }
                crate::aio_core::CoreError::NotSupported(why) => why.to_string(),
                e => format!("{e:?}"),
            })?;
        let Command::Send { local, .. } = &cmd else {
            unreachable!("send returns a send command");
        };
        let local = *local;
        if self.host.is_none() {
            // The message stays in the chat as failed; /retry sends it once the connector
            // is back.
            self.store.apply(
                ConnectorEvent::SendFailed {
                    conversation: id.clone(),
                    local,
                    error: "the connector is not running; /retry once it is back".into(),
                },
                Instant::now(),
            );
            return Err("the connector is not running".into());
        }
        match self.send(cmd) {
            None => Ok(()),
            Some(_) => Err("the connector is not running".into()),
        }
    }

    pub fn refresh(&mut self) -> Option<AppEvent> {
        let account = self.account.clone()?;
        self.send(Command::LoadConversations { account })
    }

    pub fn running(&self) -> bool {
        self.host.is_some()
    }

    /// One line per metric, for `/metrics`. Durations only; no content.
    pub fn metrics_report(&self) -> String {
        use crate::aio_core::metric as core;
        let names = [
            metric::STARTUP_FIRST_LIST,
            core::CONVERSATIONS_LOAD,
            metric::SWITCH,
            core::HISTORY_LOAD,
            core::SEND_ACK,
            metric::INCOMING,
            core::EVENT_APPLY,
        ];
        let mut parts: Vec<String> = names
            .iter()
            .filter_map(|n| {
                self.store.metrics.summary(n).map(|s| {
                    format!(
                        "{n} n={} p50={}ms p95={}ms",
                        s.count,
                        s.p50.as_millis(),
                        s.p95.as_millis()
                    )
                })
            })
            .collect();
        parts.push(format!(
            "reconnects={}",
            self.store.metrics.counter(core::RECONNECTS)
        ));
        parts.join(" · ")
    }
}

/// The http(s) links in a message's text, in order. Trailing punctuation that usually
/// closes a sentence is not part of a link.
pub fn links(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"')
        .filter_map(|w| {
            let start = w.find("https://").or_else(|| w.find("http://"))?;
            let link = w[start..].trim_end_matches(['.', ',', ')', ']', '!', '?', '\'', ';', ':']);
            let ok = link.len() > "https://".len()
                && !link.chars().any(|c| c.is_control())
                && link
                    .split("://")
                    .nth(1)
                    .is_some_and(|rest| !rest.is_empty());
            ok.then(|| link.to_owned())
        })
        .collect()
}

/// Standard base64, for the terminal clipboard sequence (OSC 52).
pub fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A few words of a message, to say which one a command acted on.
/// Messages in `msgs` (oldest first) whose text or file name holds `query`, ignoring case
/// and, when `query` has none, Vietnamese marks, newest first, each with its count back from the newest sent
/// message: the `N` that `/copy N`, `/react N` and `/link` use.
pub fn find<'a>(msgs: &'a [Message], query: &str) -> Vec<(usize, &'a Message)> {
    let query = query.trim();
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    msgs.iter()
        .rev()
        .filter(|m| !m.id.0.starts_with("local:"))
        .enumerate()
        .filter(|(_, m)| {
            let hay = match &m.content {
                MessageContent::Text(t) => t.as_str(),
                MessageContent::File(x) | MessageContent::Video(x) | MessageContent::Audio(x) => {
                    &x.name
                }
                _ => return false,
            };
            crate::matrix::search_form(query, hay).contains(&needle)
        })
        .map(|(i, m)| (i + 1, m))
        .collect()
}

/// "✓ Seen by Lan, Minh", or nothing when nobody has.
pub fn seen_note(names: &[String]) -> Option<String> {
    match names {
        [] => None,
        [a, b, c, d, rest @ ..] if !rest.is_empty() => Some(format!(
            "✓ Seen by {a}, {b}, {c}, {d} and {} more",
            rest.len()
        )),
        _ => Some(format!("✓ Seen by {}", names.join(", "))),
    }
}

/// "Lan is typing…", "Lan and Minh are typing…", or nothing.
pub fn typing_note(names: &[String]) -> Option<String> {
    match names {
        [] => None,
        [one] => Some(format!("{one} is typing…")),
        [a, b] => Some(format!("{a} and {b} are typing…")),
        [a, rest @ ..] => Some(format!("{a} and {} others are typing…", rest.len())),
    }
}

/// What a message this app cannot show is, in words, with where to see it.
pub fn unsupported_label(kind: &str) -> String {
    match kind {
        "share" => "[a shared post or link: open Messenger to see it]".into(),
        "sticker" => "[a sticker]".into(),
        "no_text" => {
            "[no text: a call, poll or other item this app cannot show yet; open Messenger]".into()
        }
        k => format!("[not shown here: {k}]"),
    }
}

pub fn preview(m: &Message) -> String {
    let text = match &m.content {
        MessageContent::Text(t) => t.split_whitespace().collect::<Vec<_>>().join(" "),
        MessageContent::Image(_) => "an image".into(),
        MessageContent::File(x) | MessageContent::Video(x) | MessageContent::Audio(x) => {
            x.name.clone()
        }
        MessageContent::Unsupported(k) => k.clone(),
    };
    let short: String = text.chars().take(30).collect();
    let short = if short.chars().count() < text.chars().count() {
        format!("{short}…")
    } else {
        short
    };
    if m.from_me {
        format!("your “{short}”")
    } else {
        format!("{}'s “{short}”", m.sender.display_name)
    }
}

/// A core message as the existing renderer's row. Media rows carry the attachment's https
/// address as `url`, which `/o` and `/s` fetch.
#[cfg(test)]
pub fn to_msg_event(m: &Message) -> MsgEvent {
    to_msg_event_with(m, None)
}

/// Rows for a chat's loaded messages; a reply quotes the message it answers when that one is
/// loaded too.
pub fn to_msg_events(msgs: &[Message]) -> Vec<MsgEvent> {
    let by_id: HashMap<&MessageId, &Message> = msgs.iter().map(|m| (&m.id, m)).collect();
    msgs.iter()
        .map(|m| {
            let answered = m.reply_to.as_ref().and_then(|r| by_id.get(r).copied());
            to_msg_event_with(m, answered)
        })
        .collect()
}

fn to_msg_event_with(m: &Message, answered: Option<&Message>) -> MsgEvent {
    let media = |x: &crate::aio_core::Media| x.remote_ref.clone().filter(|u| allowed_media_url(u));
    let (msgtype, body, url) = match &m.content {
        MessageContent::Text(t) => ("m.text", t.clone(), None),
        MessageContent::Image(x) => match media(x) {
            Some(u) => ("m.image", x.name.clone(), Some(u)),
            None => ("m.text", format!("[image: {}, no link]", x.name), None),
        },
        MessageContent::File(x) | MessageContent::Video(x) | MessageContent::Audio(x) => {
            let kind = match &m.content {
                MessageContent::Video(_) => "m.video",
                MessageContent::Audio(_) => "m.audio",
                _ => "m.file",
            };
            match media(x) {
                Some(u) => (kind, x.name.clone(), Some(u)),
                None => ("m.text", format!("[file: {}, no link]", x.name), None),
            }
        }
        MessageContent::Unsupported(k) if k == "unsent" => {
            ("m.notice", "(message removed)".to_string(), None)
        }
        MessageContent::Unsupported(k) => ("m.notice", unsupported_label(k), None),
    };
    let mut body = body;
    if m.reply_to.is_some() {
        body = match answered {
            Some(a) => format!("↪ {}\n{body}", preview(a)),
            None => format!("↪ reply to an earlier message (/older loads more)\n{body}"),
        };
    }
    if m.edited {
        body.push_str("  (edited)");
    }
    if !m.reactions.is_empty() {
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for (_, e) in &m.reactions {
            match counts.iter_mut().find(|(x, _)| *x == e.as_str()) {
                Some((_, n)) => *n += 1,
                None => counts.push((e.as_str(), 1)),
            }
        }
        let shown: Vec<String> = counts
            .into_iter()
            .map(|(e, n)| {
                if n > 1 {
                    format!("{e}{n}")
                } else {
                    e.to_owned()
                }
            })
            .collect();
        body.push_str(&format!("  [{}]", shown.join(" ")));
    }
    let body = match &m.delivery {
        Delivery::Pending(_) => format!("{body}  (sending…)"),
        Delivery::Failed(e) => format!("{body}  (not sent: {e})"),
        Delivery::Sent => body,
    };
    MsgEvent {
        sender: if m.from_me {
            ME.to_string()
        } else {
            m.sender.id.clone()
        },
        ts_ms: m.timestamp_ms,
        msgtype: msgtype.into(),
        body,
        url,
    }
}

/// Only plain https addresses are opened or downloaded: an attachment address comes from
/// the network and must not start a local program or reach a local file.
pub fn allowed_media_url(u: &str) -> bool {
    u.strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|host| {
            !host.is_empty()
                && !host.contains('@')
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        })
}

/// A file name for a download that cannot leave `dir` or replace an existing file.
pub fn media_file_name(dir: &std::path::Path, name: &str) -> PathBuf {
    let clean: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim_start_matches('.').trim();
    let clean = if clean.is_empty() {
        "attachment"
    } else {
        clean
    };
    let clean: String = clean.chars().take(120).collect();
    let mut path = dir.join(&clean);
    let mut n = 1;
    while path.exists() {
        let (stem, ext) = match clean.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
            _ => (clean.clone(), String::new()),
        };
        path = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    path
}

/// Kinds of file that run something when opened with `open` or `xdg-open`, rather than
/// show it: a `.command` or `.terminal` file runs commands in Terminal, an app or installer
/// starts, a script or `.desktop` entry may execute. An attachment's name is the sender's
/// choice, so `/o` saves these and leaves opening them to the reader.
const RUNS_WHEN_OPENED: [&str; 31] = [
    "app",
    "applescript",
    "appimage",
    "bash",
    "bat",
    "bin",
    "cmd",
    "command",
    "csh",
    "desktop",
    "exe",
    "fileloc",
    "inetloc",
    "jar",
    "js",
    "jse",
    "ksh",
    "mpkg",
    "msi",
    "pkg",
    "pl",
    "ps1",
    "py",
    "rb",
    "run",
    "scpt",
    "sh",
    "terminal",
    "tool",
    "workflow",
    "zsh",
];

pub fn runs_when_opened(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| RUNS_WHEN_OPENED.contains(&e.to_ascii_lowercase().as_str()))
}

/// The `com.apple.quarantine` value a browser puts on what it downloads ("downloaded from the
/// internet", by this app, at `unix_secs`), so Finder and Gatekeeper ask before a saved
/// attachment from a stranger runs.
pub fn quarantine_value(unix_secs: u64) -> String {
    format!("0083;{unix_secs:08x};AIO Messenger;")
}

/// Marks a saved attachment as downloaded from the internet. macOS only; best effort.
pub fn mark_downloaded(path: &std::path::Path) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let _ = std::process::Command::new("xattr")
        .args(["-w", "com.apple.quarantine", &quarantine_value(secs)])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The HTTP client for attachment links: through HTTPS_PROXY / ALL_PROXY when set, as the
/// connector's own requests go (it reached Messenger while downloads failed to connect), and
/// never redirected to plain http.
pub fn media_agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .try_proxy_from_env(true)
        .https_only(true)
        .timeout(timeout)
        .build()
}

/// Downloads an attachment to `~/Downloads/messenger` and returns where it went. Runs on
/// the caller's thread.
pub fn fetch_media(url: &str, name: &str) -> Result<PathBuf, String> {
    use std::io::Read;
    if !allowed_media_url(url) {
        return Err("not an https link".into());
    }
    let resp = media_agent(Duration::from_secs(60))
        .get(url)
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => {
                format!("download refused (HTTP {code}); the link may have expired")
            }
            other => format!("download failed: {}", other.kind()),
        })?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(MEDIA_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("download failed: {e}"))?;
    if bytes.len() as u64 > MEDIA_MAX_BYTES {
        return Err("attachment larger than 200 MB".into());
    }
    let dir = crate::matrix::home_dir().join("Downloads/messenger");
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {e}"))?;
    let dest = media_file_name(&dir, name);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dest)
        .and_then(|mut f| io::Write::write_all(&mut f, &bytes))
        .map_err(|e| format!("write: {e}"))?;
    mark_downloaded(&dest);
    Ok(dest)
}

#[cfg(test)]
mod tests {
    #[test]
    fn downloads_go_through_the_proxy_the_environment_names() {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let proxy = std::thread::spawn(move || {
            // A download that skips the proxy never connects here: give up after 5 s.
            let deadline = Instant::now() + Duration::from_secs(5);
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(_) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    Err(_) => return String::new(),
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut first = String::new();
            std::io::BufReader::new(&stream)
                .read_line(&mut first)
                .unwrap();
            let _ = (&stream).write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
            first
        });
        std::env::set_var("HTTPS_PROXY", format!("http://127.0.0.1:{port}"));
        let got = fetch_media("https://cdn.example.invalid/a.jpg", "a.jpg");
        std::env::remove_var("HTTPS_PROXY");
        assert!(got.is_err());
        let first = proxy.join().unwrap();
        assert!(
            first.starts_with("CONNECT cdn.example.invalid:443"),
            "{first}"
        );
    }

    #[test]
    fn saved_attachments_carry_the_downloaded_from_the_internet_mark() {
        assert_eq!(
            quarantine_value(0x6790_0000),
            "0083;67900000;AIO Messenger;"
        );
        assert_eq!(quarantine_value(5), "0083;00000005;AIO Messenger;");
    }

    #[test]
    fn files_that_would_run_are_not_opened() {
        for name in [
            "x.command",
            "Invoice.PDF.terminal",
            "a.app",
            "setup.PKG",
            "r.sh",
            "d.desktop",
        ] {
            assert!(runs_when_opened(std::path::Path::new(name)), "{name}");
        }
        for name in [
            "photo.jpg",
            "voice.m4a",
            "doc.pdf",
            "notes",
            "sheet.xlsx",
            "a.command.txt",
        ] {
            assert!(!runs_when_opened(std::path::Path::new(name)), "{name}");
        }
    }

    #[test]
    fn switches_take_the_usual_spellings() {
        for off in ["0", "false", "FALSE", "no", "Off", " off "] {
            assert!(!switch(Some(off), true), "{off}");
        }
        for on in ["1", "true", "Yes", "ON"] {
            assert!(switch(Some(on), false), "{on}");
        }
        for unclear in [None, Some(""), Some("maybe"), Some("2")] {
            assert!(
                switch(unclear, true) && !switch(unclear, false),
                "{unclear:?}"
            );
        }
    }

    #[test]
    fn pins_are_replaced_whole_and_leave_nothing_beside_them() {
        let dir = std::env::temp_dir().join(format!("aio-pins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("cfg/pins.json");
        let pins: HashSet<String> = ["2".to_string(), "1".to_string()].into();
        save_pins(&path, &pins).unwrap();
        save_pins(&path, &pins).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"["1","2"]"#);
        assert_eq!(load_pins(&path), pins);
        let names: Vec<_> = std::fs::read_dir(dir.join("cfg")).unwrap().collect();
        assert_eq!(names.len(), 1, "{names:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn links_are_found_without_the_sentence_around_them() {
        assert_eq!(
            links("xem https://example.com/a?b=1, và (http://x.vn/p). hết"),
            ["https://example.com/a?b=1", "http://x.vn/p"]
        );
        assert!(links("ftp://x https:// javascript:alert(1) http:").is_empty());
        assert_eq!(links("<https://a.b/c>"), ["https://a.b/c"]);
    }

    #[test]
    fn base64_matches_the_standard_vectors() {
        for (raw, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(raw.as_bytes()), enc);
        }
        assert_eq!(base64("chào".as_bytes()), "Y2jDoG8=");
    }

    use super::*;
    use crate::aio_core::{Capabilities, Conversation, MessageId};
    use crate::platform::Platform;
    use std::time::Duration;

    fn feed() -> (mpsc::Sender<Timed>, Direct) {
        let (tx, rx) = mpsc::channel();
        (tx, Direct::with(None, rx))
    }

    fn conv(id: &str, caps: Capabilities) -> Conversation {
        Conversation {
            id: ConversationId(id.into()),
            account_id: AccountId("100".into()),
            platform: Platform::Messenger,
            title: id.into(),
            participants: vec![],
            last_activity_ms: 1,
            unread_count: 0,
            unread_known: false,
            end_to_end_encrypted: !caps.send_text,
            muted_until_ms: 0,
            capabilities: caps,
        }
    }

    fn hello(tx: &mpsc::Sender<Timed>) {
        tx.send((
            Instant::now(),
            HostEvent::Hello {
                account: AccountId("100".into()),
                platform: Platform::Messenger,
                display_name: "100".into(),
                commands: vec![],
            },
        ))
        .unwrap();
    }

    fn ev(tx: &mpsc::Sender<Timed>, e: ConnectorEvent) {
        tx.send((Instant::now(), HostEvent::Event(e))).unwrap();
    }

    /// The connector drops a command line over 1 MiB without answering, so such a send
    /// stayed "sending" forever. It is refused here, before it is shown as pending.
    #[test]
    fn a_message_too_long_for_the_protocol_is_refused_not_left_pending() {
        let (tx, mut d) = feed();
        hello(&tx);
        ev(
            &tx,
            ConnectorEvent::Conversations {
                account: AccountId("100".into()),
                conversations: vec![conv("1", Capabilities::FULL)],
            },
        );
        d.poll();
        let id = ConversationId("1".into());
        // Escaping counts: 600k quotes are 1.2 MB on the wire.
        let quotes = "\"".repeat(600_000);
        for text in ["ở".repeat(400_000), quotes] {
            let err = d.send_text(&id, text.clone()).unwrap_err();
            assert!(err.contains("too long"), "{err}");
            assert!(d.store.messages(&id).is_empty(), "nothing shown as sent");
            let err = d.edit_last(&id, &text).unwrap_err();
            assert!(err.contains("too long"), "{err}");
        }
        assert!(text_fits("ở".repeat(300_000).as_str()));
    }

    #[test]
    fn events_become_app_events_and_state() {
        let (tx, mut d) = feed();
        hello(&tx);
        ev(
            &tx,
            ConnectorEvent::Status {
                account: AccountId("100".into()),
                status: ConnectionStatus::Connected,
            },
        );
        ev(
            &tx,
            ConnectorEvent::Conversations {
                account: AccountId("100".into()),
                conversations: vec![
                    conv("1", Capabilities::FULL),
                    conv("2", Capabilities::READ_ONLY),
                ],
            },
        );
        let got: Vec<_> = d.poll().into_iter().map(|(_, e)| e).collect();
        assert_eq!(
            got,
            vec![
                AppEvent::ConnectionChanged(ConnectionStatus::Connecting),
                AppEvent::ConnectionChanged(ConnectionStatus::Connected),
                AppEvent::ConversationsLoaded,
            ]
        );
        assert_eq!(d.store.conversation_list().len(), 2);
        assert!(d
            .store
            .metrics
            .summary(metric::STARTUP_FIRST_LIST)
            .is_some());

        // Sending is refused where the capability is missing, accepted (pending) elsewhere.
        assert!(d
            .send_text(&ConversationId("2".into()), "x".into())
            .is_err());
        // No connector process here: the message stays visible as failed, not pending
        // forever, and /retry can send it later.
        let err = d
            .send_text(&ConversationId("1".into()), " hi ".into())
            .unwrap_err();
        assert!(err.contains("not running"), "{err}");
        let failed = &d.store.messages(&ConversationId("1".into()))[0];
        assert!(
            to_msg_event(failed).body.starts_with("hi  (not sent:"),
            "{}",
            to_msg_event(failed).body
        );
        assert_eq!(to_msg_event(failed).sender, ME);
        assert!(
            d.send_text(&ConversationId("1".into()), "  ".into())
                .is_err(),
            "blank"
        );

        tx.send((Instant::now(), HostEvent::Exited { code: None }))
            .unwrap();
        assert_eq!(
            d.poll().pop().unwrap().1,
            AppEvent::Error(AppError::ConnectorExited)
        );
        assert!(!d.running());
    }

    #[test]
    fn switch_latency_waits_for_history_only_when_needed() {
        let (tx, mut d) = feed();
        hello(&tx);
        ev(
            &tx,
            ConnectorEvent::Conversations {
                account: AccountId("100".into()),
                conversations: vec![conv("1", Capabilities::FULL)],
            },
        );
        d.poll();
        let id = ConversationId("1".into());
        d.open(&id);
        d.switch_shown(&id);
        assert!(
            d.store.metrics.summary(metric::SWITCH).is_none(),
            "history still awaited"
        );
        ev(
            &tx,
            ConnectorEvent::History {
                conversation: id.clone(),
                messages: vec![Message {
                    id: MessageId("m1".into()),
                    conversation_id: id.clone(),
                    sender: Participant {
                        id: "200".into(),
                        display_name: "Lan".into(),
                    },
                    from_me: false,
                    timestamp_ms: 5,
                    content: MessageContent::Text("chào".into()),
                    delivery: Delivery::Sent,
                    reply_to: None,
                    edited: false,
                    reactions: Vec::new(),
                }],
                reached_start: true,
            },
        );
        assert!(matches!(
            d.poll()[0].1,
            AppEvent::MessageReceived(ref c) if c == &id
        ));
        d.switch_shown(&id);
        assert_eq!(d.store.metrics.summary(metric::SWITCH).unwrap().count, 1);
        // Reopening is a cache hit: recorded at once, no request.
        assert!(d.open(&id).is_none());
        d.switch_shown(&id);
        assert_eq!(d.store.metrics.summary(metric::SWITCH).unwrap().count, 2);
        assert!(
            d.store.metrics.summary(metric::INCOMING).is_none(),
            "history is not live"
        );
        let live = Message {
            id: MessageId("m2".into()),
            conversation_id: id.clone(),
            sender: Participant {
                id: "200".into(),
                display_name: "Lan".into(),
            },
            from_me: false,
            timestamp_ms: 6,
            content: MessageContent::Text("ơi".into()),
            delivery: Delivery::Sent,
            reply_to: None,
            edited: false,
            reactions: Vec::new(),
        };
        tx.send((
            Instant::now() - Duration::from_millis(3),
            HostEvent::Event(ConnectorEvent::Received(live)),
        ))
        .unwrap();
        d.poll();
        d.projected();
        assert!(d.metrics_report().contains("ui.incoming n=1"));
        d.projected();
        assert_eq!(d.store.metrics.summary(metric::INCOMING).unwrap().count, 1);
    }

    fn plain(id: &str) -> Message {
        Message {
            id: MessageId(id.into()),
            conversation_id: ConversationId("1".into()),
            sender: Participant {
                id: "200".into(),
                display_name: "Lan".into(),
            },
            from_me: false,
            timestamp_ms: 1,
            content: MessageContent::Text("hi".into()),
            delivery: Delivery::Sent,
            reply_to: None,
            edited: false,
            reactions: Vec::new(),
        }
    }

    #[test]
    fn rows_show_media_links_replies_edits_and_reactions() {
        let media = |u: Option<&str>| crate::aio_core::Media {
            name: "a.jpg".into(),
            mime: "image/jpeg".into(),
            size: None,
            remote_ref: u.map(str::to_owned),
        };
        let mut m = plain("m1");
        m.content = MessageContent::Image(media(Some("https://scontent.xx.fbcdn.net/v/a.jpg?x=1")));
        let r = to_msg_event(&m);
        assert_eq!((r.msgtype.as_str(), r.body.as_str()), ("m.image", "a.jpg"));
        assert!(r.url.is_some());
        m.content = MessageContent::Image(media(Some("file:///etc/passwd")));
        let r = to_msg_event(&m);
        assert_eq!(r.msgtype, "m.text");
        assert!(r.url.is_none() && r.body.contains("no link"));
        m.content = MessageContent::File(media(Some("https://cdn.example/f")));
        assert_eq!(to_msg_event(&m).msgtype, "m.file");

        let mut m = plain("m2");
        m.reply_to = Some(MessageId("mid.$abcdef123456".into()));
        m.edited = true;
        m.reactions = vec![
            ("1".into(), "❤".into()),
            ("2".into(), "❤".into()),
            ("3".into(), "😆".into()),
        ];
        let body = to_msg_event(&m).body;
        assert_eq!(
            body,
            "↪ reply to an earlier message (/older loads more)\nhi  (edited)  [❤2 😆]"
        );
        let mut first = plain("mid.$abcdef123456");
        first.content = MessageContent::Text("đi ăn trưa không mọi người".into());
        let rows = to_msg_events(&[first, m.clone()]);
        assert_eq!(
            rows[1].body,
            "↪ Lan's “đi ăn trưa không mọi người”\nhi  (edited)  [❤2 😆]"
        );

        let mut gone = plain("m3");
        gone.content = MessageContent::Unsupported("unsent".into());
        assert_eq!(to_msg_event(&gone).body, "(message removed)");
    }

    #[test]
    fn only_plain_https_media_links_are_fetched() {
        assert!(allowed_media_url(
            "https://scontent.fsgn5-1.fna.fbcdn.net/v/t1/x.jpg?a=b"
        ));
        assert!(allowed_media_url("https://cdn.example:8443/x"));
        for bad in [
            "http://x/y",
            "file:///etc/passwd",
            "https://",
            "https://user@evil/x",
            "https://a b/x",
            "javascript:alert(1)",
            "https://x\n/y",
        ] {
            assert!(!allowed_media_url(bad), "{bad}");
        }
    }

    #[test]
    fn downloads_stay_in_their_folder_and_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("aio-media-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(media_file_name(&dir, "../../x.png"), dir.join("_.._x.png"));
        assert_eq!(media_file_name(&dir, ".hidden"), dir.join("hidden"));
        assert_eq!(media_file_name(&dir, ""), dir.join("attachment"));
        std::fs::write(dir.join("a.jpg"), b"1").unwrap();
        assert_eq!(media_file_name(&dir, "a.jpg"), dir.join("a (1).jpg"));
        std::fs::write(dir.join("a (1).jpg"), b"1").unwrap();
        assert_eq!(media_file_name(&dir, "a.jpg"), dir.join("a (2).jpg"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_log_keeps_one_old_copy_past_its_size() {
        let dir = std::env::temp_dir().join(format!("aio-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("c.log");
        std::fs::write(&log, b"0123456789").unwrap();
        rotate_log(&log, 100);
        assert!(log.exists(), "small: kept");
        rotate_log(&log, 5);
        assert!(!log.exists());
        assert_eq!(std::fs::read(dir.join("c.log.1")).unwrap(), b"0123456789");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_connector_that_stops_is_started_again_a_few_times() {
        assert_eq!(
            [0, 1, 2].map(Direct::restart_delay),
            [
                Duration::from_secs(1),
                Duration::from_secs(4),
                Duration::from_secs(16)
            ]
        );
        // A real child that exits at once.
        let mut d = Direct::start("sh", &["-c".into(), "exit 0".into()]).unwrap();
        let wait_for = |d: &mut Direct, want: &dyn Fn(&AppEvent) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(Instant::now() < deadline, "timed out");
                if d.poll().iter().any(|(_, e)| want(e)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for(
            &mut d,
            &|e| matches!(e, AppEvent::Restarting(w) if *w == Duration::from_secs(1)),
        );
        assert!(!d.running());
        // Bring the restart forward instead of waiting a second.
        d.restart_at = Some(Instant::now());
        wait_for(&mut d, &|e| {
            *e == AppEvent::ConnectionChanged(ConnectionStatus::Connecting)
        });
        wait_for(
            &mut d,
            &|e| matches!(e, AppEvent::Restarting(w) if *w == Duration::from_secs(4)),
        );
        assert_eq!(d.restarts, 1);
        assert!(d.reconnect().is_ok(), "manual restart while stopped");
        assert_eq!(d.restarts, 1, "budget reset, then one used");
    }

    #[test]
    fn no_restart_once_the_sign_in_is_gone() {
        let (tx, mut d) = feed();
        d.spawn = Some(("sh".into(), vec!["-c".into(), "exit 0".into()], tx.clone()));
        ev(
            &tx,
            ConnectorEvent::Status {
                account: AccountId("100".into()),
                status: ConnectionStatus::AuthExpired,
            },
        );
        tx.send((Instant::now(), HostEvent::Exited { code: Some(0) }))
            .unwrap();
        let got = d.poll();
        assert!(got
            .iter()
            .any(|(_, e)| *e == AppEvent::Error(AppError::ConnectorExited)));
        assert!(!got
            .iter()
            .any(|(_, e)| matches!(e, AppEvent::Restarting(_))));
        assert!(d.restart_at.is_none());
    }

    #[test]
    fn new_messages_from_others_ask_for_attention_edits_do_not() {
        let (tx, mut d) = feed();
        d.handle(
            Instant::now(),
            HostEvent::Hello {
                account: AccountId("100".into()),
                platform: Platform::Messenger,
                display_name: "Me".into(),
                commands: vec![],
            },
            &mut Vec::new(),
        );
        ev(
            &tx,
            ConnectorEvent::Conversations {
                account: AccountId("100".into()),
                conversations: vec![conv("1", Capabilities::FULL)],
            },
        );
        d.poll();
        ev(&tx, ConnectorEvent::Received(plain("m1")));
        let got: Vec<AppEvent> = d.poll().into_iter().map(|(_, e)| e).collect();
        assert!(
            got.contains(&AppEvent::Incoming(ConversationId("1".into()))),
            "{got:?}"
        );
        ev(&tx, ConnectorEvent::Received(plain("m1")));
        assert!(
            !d.poll()
                .iter()
                .any(|(_, e)| matches!(e, AppEvent::Incoming(_))),
            "duplicate"
        );
        let mut edit = plain("m1");
        edit.edited = true;
        edit.content = MessageContent::Text("hey".into());
        ev(&tx, ConnectorEvent::Received(edit));
        assert!(
            !d.poll()
                .iter()
                .any(|(_, e)| matches!(e, AppEvent::Incoming(_))),
            "edit"
        );
    }

    #[test]
    fn a_muted_chat_does_not_ask_for_attention_until_the_mute_ends() {
        let (tx, mut d) = feed();
        let now = chrono::Utc::now().timestamp_millis();
        let rings = |d: &mut Direct, tx: &mpsc::Sender<Timed>, muted: i64, id: &str| {
            let mut c = conv("1", Capabilities::FULL);
            c.muted_until_ms = muted;
            ev(
                tx,
                ConnectorEvent::Conversations {
                    account: AccountId("100".into()),
                    conversations: vec![c],
                },
            );
            d.poll();
            ev(tx, ConnectorEvent::Received(plain(id)));
            d.poll()
                .iter()
                .any(|(_, e)| matches!(e, AppEvent::Incoming(_)))
        };
        assert!(!rings(&mut d, &tx, -1, "m1"), "muted until turned off");
        assert!(
            !rings(&mut d, &tx, now + 60_000, "m2"),
            "muted for a minute"
        );
        assert!(rings(&mut d, &tx, now - 60_000, "m3"), "mute already over");
        assert!(rings(&mut d, &tx, 0, "m4"), "not muted");
    }

    #[test]
    fn seen_and_typing_read_as_short_sentences() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(seen_note(&n(&[])), None);
        assert_eq!(
            seen_note(&n(&["Lan", "Minh"])).unwrap(),
            "✓ Seen by Lan, Minh"
        );
        assert_eq!(
            seen_note(&n(&["A", "B", "C", "D", "E", "F"])).unwrap(),
            "✓ Seen by A, B, C, D and 2 more"
        );
        assert_eq!(typing_note(&n(&[])), None);
        assert_eq!(typing_note(&n(&["Lan"])).unwrap(), "Lan is typing…");
        assert_eq!(
            typing_note(&n(&["Lan", "Minh"])).unwrap(),
            "Lan and Minh are typing…"
        );
        assert_eq!(
            typing_note(&n(&["A", "B", "C"])).unwrap(),
            "A and 2 others are typing…"
        );
    }

    #[test]
    fn items_this_app_cannot_show_are_named_in_words() {
        assert!(unsupported_label("share").contains("shared post or link"));
        assert_eq!(unsupported_label("sticker"), "[a sticker]");
        assert!(unsupported_label("no_text").contains("call, poll"));
        assert_eq!(unsupported_label("story"), "[not shown here: story]");
    }
}
