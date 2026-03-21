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
use crate::wire::{WireCommand, WireContent, WireEvent, WireMessage};

/// Messages remembered so a later edit, which names only the message, can be placed.
const KNOWN_MESSAGES: usize = 5_000;

pub const HISTORY_TIMEOUT: Duration = Duration::from_secs(10);
pub const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_LABEL: &str = "46";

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
    /// A request for older conversations waits for the history fetch in flight, so the
    /// gateway's task answers stay attributable.
    more_pending: bool,
    known: HashMap<String, WireMessage>,
    known_order: VecDeque<String>,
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

/// `LSSendMessage`'s task payload as Beirun/messenger-cli builds it (text only).
pub fn send_task(thread_key: i64, text: &str, sync_group: u8, otid_us: i64) -> Value {
    let has_links = text.contains("http://") || text.contains("https://");
    serde_json::json!({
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
            more_pending: false,
            known: HashMap::new(),
            known_order: VecDeque::new(),
        }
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
        let s = self.sends.iter().map(|s| s.deadline).min();
        match (h, s) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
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
            WireCommand::Send {
                conversation,
                local,
                content,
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
                    _ if !self.connected => Some(fail("not connected to Messenger")),
                    (Some(t), Some(key), WireContent::Text { text }) => {
                        out.tasks.push(Task {
                            label: SEND_LABEL,
                            queue: key.to_string(),
                            payload: send_task(key, text, t.sync_group, wall_us),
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
            WireCommand::Shutdown => {}
        }
        out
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
                    out.events.extend(
                        self.dir
                            .conversation(&key)
                            .map(|conversation| WireEvent::ConversationUpdated { conversation }),
                    );
                }
                for msg in map::messages(&calls, sync_group, &self.me, &self.dir) {
                    self.remember(&msg);
                    self.route(msg, sync_group, &mut out);
                }
                // An edit names only the message: place it through what was seen of it.
                for e in calls.iter().filter_map(|op| ops::edit(op)) {
                    if let Some(mut msg) = self.known.get(&e.message_id).cloned() {
                        msg.content = WireContent::Text { text: e.text };
                        msg.edited = true;
                        self.remember(&msg);
                        out.events.push(WireEvent::Received { message: msg });
                    }
                }
                out.events.extend(map::reactions(&calls));
            }
        }
        self.finish_history_if_ready(now, wall_ms, false, &mut out);
        out
    }

    pub fn tick(&mut self, now: Instant, wall_ms: i64) -> Output {
        let mut out = Output::default();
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

    fn route(&mut self, msg: WireMessage, sync_group: u8, out: &mut Output) {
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
            let live = msg.ts_ms > f.started_ms || f.req.before_ms.is_some_and(|b| msg.ts_ms >= b);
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

    fn finish_history_if_ready(&mut self, now: Instant, wall_ms: i64, force: bool, out: &mut Output) {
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
        let skip = msgs.len().saturating_sub(f.req.limit);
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
    use crate::map::fixtures::*;
    use crate::map::INBOX;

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
        assert!(matches!(&out.events[0], WireEvent::ConversationUpdated { conversation } if conversation.id == "333"));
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
        assert!(matches!(&out.events[0], WireEvent::History { messages, reached_start: false, .. } if messages.is_empty()));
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
            assert!(matches!(&out.events[0], WireEvent::History { messages, .. } if messages.is_empty()));
            let out = e.on_command(
                WireCommand::Send {
                    conversation: conv.into(),
                    local: 1,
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
                content: WireContent::Text { text: "xin chào".into() },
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
            sync(vec![message("222", "mid.o", "200", TS + 1, Some("xin chào"))]),
            now,
            TS,
        );
        assert!(matches!(&out.events[0], WireEvent::Received { .. }));

        let out = e.on_event(
            sync(vec![message("222", "mid.me", "100", TS + 2, Some("xin chào"))]),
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
            content: WireContent::Text { text: "x".into() },
        };
        e.on_command(send(1), now, TS * 1000);
        assert!(e.tick(now + SEND_TIMEOUT - Duration::from_millis(1), TS).events.is_empty());
        let out = e.tick(now + SEND_TIMEOUT, TS);
        assert!(matches!(&out.events[0], WireEvent::SendFailed { local: 1, .. }));

        e.on_command(send(2), now, TS * 1000);
        let out = e.on_disconnected();
        assert!(matches!(&out.events[0], WireEvent::SendFailed { local: 2, .. }));
        // Offline sends fail at once instead of queueing silently.
        let out = e.on_command(send(3), now, TS * 1000);
        assert!(out.tasks.is_empty());
        assert!(matches!(&out.events[0], WireEvent::SendFailed { local: 3, .. }));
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
        assert!(matches!(&out.events[0], WireEvent::ConversationUpdated { conversation } if conversation.title.as_deref() == Some("Team 2")));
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
        assert!(matches!(&out.events[..], [WireEvent::Received { message }] if message.id == "mid.new"));
        let out = e.on_event(Event::TaskDone, now, TS);
        assert!(matches!(&out.events[0], WireEvent::History { messages, .. } if messages.len() == 1));

        // Older page: a message newer than the page is live, not filtered away.
        history(&mut e, now, "222", Some(TS - 100));
        let out = e.on_event(
            sync(vec![message("222", "mid.mid", "200", TS - 50, Some("between"))]),
            now,
            TS - 1000,
        );
        assert!(matches!(&out.events[..], [WireEvent::Received { message }] if message.id == "mid.mid"));
    }

    #[test]
    fn an_echo_with_other_whitespace_still_confirms() {
        let (mut e, now) = engine();
        e.on_command(
            WireCommand::Send {
                conversation: "222".into(),
                local: 3,
                content: WireContent::Text {
                    text: "  hai\r\ndòng ".into(),
                },
            },
            now,
            TS * 1000,
        );
        let out = e.on_event(
            sync(vec![message("222", "mid.w", "100", TS + 1, Some("hai\ndòng"))]),
            now,
            TS,
        );
        assert!(matches!(&out.events[..], [WireEvent::SendConfirmed { local: 3, .. }]));
    }

    #[test]
    fn edits_and_reactions_reach_the_host() {
        let (mut e, now) = engine();
        e.on_event(sync(vec![message("222", "mid.1", "200", TS, Some("helo"))]), now, TS);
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
            sync(vec![serde_json::Value::Array(edit), serde_json::Value::Array(react)]),
            now,
            TS,
        );
        let WireEvent::Received { message } = &out.events[0] else {
            panic!("{:?}", out.events)
        };
        assert!(message.edited);
        assert_eq!(message.content, WireContent::Text { text: "hello".into() });
        assert_eq!(message.sender.id, "200");
        assert!(matches!(&out.events[1], WireEvent::Reaction { message, actor, emoji, .. }
            if message == "mid.1" && actor == "100" && emoji == "👍"));
        // An edit of a message never seen is not invented.
        let mut unknown = vec![serde_json::Value::Null; 5];
        unknown[0] = serde_json::json!(5);
        unknown[1] = serde_json::json!("editMessage");
        unknown[2] = serde_json::json!("mid.zzz");
        unknown[4] = serde_json::json!("x");
        assert!(e.on_event(sync(vec![serde_json::Value::Array(unknown)]), now, TS).events.is_empty());
    }

    #[test]
    fn a_closed_engine_answers_at_once() {
        let (mut e, now) = engine();
        history(&mut e, now, "222", None);
        let out = e.close();
        assert!(matches!(&out.events[..], [WireEvent::History { messages, .. }] if messages.is_empty()));
        let out = history(&mut e, now, "222", None);
        assert!(out.tasks.is_empty());
        assert!(matches!(&out.events[..], [WireEvent::History { .. }]));
        let out = e.on_command(
            WireCommand::Send {
                conversation: "222".into(),
                local: 1,
                content: WireContent::Text { text: "x".into() },
            },
            now,
            TS * 1000,
        );
        assert!(matches!(&out.events[..], [WireEvent::SendFailed { error, .. }] if error.contains("signed out")));
    }

    #[test]
    fn older_conversations_start_from_the_oldest_listed_and_wait_for_history() {
        let (mut e, now) = engine();
        history(&mut e, now, "222", None);
        let out = e.on_command(WireCommand::LoadMoreConversations, now, TS * 1000);
        assert!(out.tasks.is_empty(), "waits for the history fetch");
        let out = e.tick(now + HISTORY_TIMEOUT, TS);
        let t = out.tasks.iter().find(|t| t.label == "145").expect("thread fetch");
        assert_eq!(t.queue, "trq");
        assert_eq!(t.payload["reference_thread_key"], 111);
        assert_eq!(t.payload["reference_activity_timestamp"], TS);
        assert_eq!(t.payload["sync_group"], 1);
    }
}
