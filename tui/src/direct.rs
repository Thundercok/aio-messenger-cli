//! Direct mode: AIO Core fed by a connector process, with no Matrix, Synapse, bridge or
//! iamb token involved. The TUI reads `AppEvent`s from here and projects the core's state
//! into its view; it never waits on the network.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver};
use std::time::Instant;

use crate::aio_core::{
    Account, AccountId, Command, ConnectionStatus, ConnectorEvent, ConversationId, Delivery,
    Message, MessageContent, Participant, Store,
};
use crate::connector::{ConnectorHost, HostEvent, Timed};
use crate::matrix::MsgEvent;

/// The session user id the TUI uses for this account's own messages in direct mode, so the
/// existing renderer labels them "me".
pub const ME: &str = "direct:me";
pub const HISTORY_CACHE: usize = 24;
pub const HISTORY_PAGE: usize = 50;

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
    Error(AppError),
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

fn log_sink() -> Stdio {
    let Some(path) = log_path() else {
        return Stdio::null();
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null())
}

impl Direct {
    /// Starts the connector. `program` and `args` must not carry secrets.
    pub fn start(program: &str, args: &[String]) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let host = ConnectorHost::spawn(program, args, log_sink(), tx)?;
        Ok(Self::with(Some(host), rx))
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
        }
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
            } => {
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
                out.push((at, AppEvent::ConnectionChanged(ConnectionStatus::Connecting)));
            }
            HostEvent::Event(ev) => {
                let app = match &ev {
                    ConnectorEvent::Status { status, .. } => {
                        AppEvent::ConnectionChanged(status.clone())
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
                };
                let is_list = matches!(ev, ConnectorEvent::Conversations { .. });
                self.store.apply(ev, at);
                if is_list && !self.first_list_seen {
                    self.first_list_seen = true;
                    self.store
                        .metrics
                        .record(metric::STARTUP_FIRST_LIST, at.duration_since(self.started));
                }
                out.push((at, app));
            }
            HostEvent::ProtocolError { line_len, error } => out.push((
                at,
                AppEvent::Error(AppError::Protocol(format!(
                    "connector sent an invalid line ({line_len} bytes): {error}"
                ))),
            )),
            HostEvent::Exited { .. } => {
                self.host = None;
                out.push((at, AppEvent::Error(AppError::ConnectorExited)));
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

    /// Shows `text` as pending at once and hands it to the connector.
    pub fn send_text(&mut self, id: &ConversationId, text: String) -> Result<(), String> {
        let me = Participant {
            id: ME.into(),
            display_name: "me".into(),
        };
        let now_ms = chrono::Utc::now().timestamp_millis();
        let (cmd, _) = self
            .store
            .send(id, MessageContent::Text(text), me, now_ms, Instant::now())
            .map_err(|e| match e {
                crate::aio_core::CoreError::NotSupported(why) => why.to_string(),
                e => format!("{e:?}"),
            })?;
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

/// A core message as the existing renderer's row. Direct mode does not download media yet.
pub fn to_msg_event(m: &Message) -> MsgEvent {
    // Media shows as a text row: the renderer's media rows offer /o and /s, which direct
    // mode cannot serve yet.
    let (msgtype, body) = match &m.content {
        MessageContent::Text(t) => ("m.text", t.clone()),
        MessageContent::Image(x) => ("m.text", format!("[image: {}, not loaded]", x.name)),
        MessageContent::File(x) => ("m.text", format!("[file: {}, not loaded]", x.name)),
        MessageContent::Video(x) => ("m.text", format!("[video: {}, not loaded]", x.name)),
        MessageContent::Audio(x) => ("m.text", format!("[audio: {}, not loaded]", x.name)),
        MessageContent::Unsupported(k) => ("m.notice", format!("[not shown here: {k}]")),
    };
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
        url: None,
    }
}

#[cfg(test)]
mod tests {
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
            },
        ))
        .unwrap();
    }

    fn ev(tx: &mpsc::Sender<Timed>, e: ConnectorEvent) {
        tx.send((Instant::now(), HostEvent::Event(e))).unwrap();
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
        assert!(d.store.metrics.summary(metric::STARTUP_FIRST_LIST).is_some());

        // Sending is refused where the capability is missing, accepted (pending) elsewhere.
        assert!(d.send_text(&ConversationId("2".into()), "x".into()).is_err());
        assert!(d.send_text(&ConversationId("1".into()), "hi".into()).is_ok());
        let pending = &d.store.messages(&ConversationId("1".into()))[0];
        assert!(to_msg_event(pending).body.ends_with("(sending…)"));
        assert_eq!(to_msg_event(pending).sender, ME);

        tx.send((Instant::now(), HostEvent::Exited { code: None })).unwrap();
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
        assert!(d.store.metrics.summary(metric::SWITCH).is_none(), "history still awaited");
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
        assert!(d.store.metrics.summary(metric::INCOMING).is_none(), "history is not live");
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
}
