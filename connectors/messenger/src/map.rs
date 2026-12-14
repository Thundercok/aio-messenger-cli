//! LightSpeed stored-procedure calls to AIO wire types. Pure functions: the op layouts
//! themselves are read by `messenger_client::ops`, this module only decides what AIO sees.

use std::collections::{HashMap, HashSet};

use messenger_client::ops;
use serde_json::Value;

use crate::wire::{
    WireCapabilities, WireContent, WireConversation, WireMedia, WireMessage, WireParticipant,
};

/// The inbox. Database 95 holds the threads Messenger keeps end-to-end encrypted.
pub const INBOX: u8 = 1;
pub const ENCRYPTED: u8 = 95;

/// What the snapshot and the live stream have told us about threads and people.
#[derive(Default, Debug)]
pub struct Directory {
    pub names: HashMap<String, String>,
    /// A direct thread's other participant, from `verifyHybridThreadExists`.
    pub peers: HashMap<String, String>,
    /// Threads named by an E2EE metadata op.
    pub encrypted: HashSet<String>,
    /// Members per thread, from `addParticipantIdToGroupThread`.
    pub members: HashMap<String, HashSet<String>>,
    pub threads: HashMap<String, ThreadInfo>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadInfo {
    pub key: String,
    pub sync_group: u8,
    pub title: Option<String>,
    pub is_group: bool,
    pub last_activity_ms: i64,
}

impl ThreadInfo {
    /// Meta drops plaintext gateway sends to encrypted chats without an error, and the
    /// gateway returns no history for them. Direct (untitled) threads are encrypted by
    /// default on Messenger, so they are treated as such unless proven otherwise: a send
    /// that silently disappears is worse than one that is refused.
    pub fn encrypted(&self, dir: &Directory) -> bool {
        self.sync_group == ENCRYPTED || !self.is_group(dir) || dir.encrypted.contains(&self.key)
    }

    /// Upstream calls a thread a group only when it has a title, so an unnamed group reads
    /// as a direct chat. More than two members makes it a group; a thread with a hybrid
    /// peer stays direct.
    pub fn is_group(&self, dir: &Directory) -> bool {
        self.is_group
            || (!dir.peers.contains_key(&self.key)
                && dir.members.get(&self.key).is_some_and(|m| m.len() > 2))
    }
}

pub fn capabilities(encrypted: bool) -> WireCapabilities {
    WireCapabilities {
        send_text: !encrypted,
        send_attachment: false,
        react: false,
        full_history: !encrypted,
        open_marks_read: false,
    }
}

impl Directory {
    /// Learns from a batch of calls. Returns the thread keys whose metadata changed.
    pub fn learn(&mut self, calls: &[&[Value]], sync_group: u8) -> Vec<String> {
        let mut changed = Vec::new();
        for op in calls {
            if let Some(p) = ops::participant(op)
                && let Some(name) = p.name
            {
                self.names.insert(p.fb_user_id, name);
            }
            if let Some((thread, peer)) = hybrid_peer(op) {
                self.peers.insert(thread.to_owned(), peer.to_owned());
            }
            if let Some(key) = ops::e2ee_thread_key(op) {
                self.encrypted.insert(key);
            }
            if let Some(m) = ops::member(op) {
                self.members
                    .entry(m.thread_key)
                    .or_default()
                    .insert(m.fb_user_id);
            }
        }
        for op in calls {
            let Some(t) = ops::thread(op, sync_group) else {
                continue;
            };
            let info = ThreadInfo {
                last_activity_ms: t.last_activity_ms.unwrap_or(0),
                key: t.thread_key,
                sync_group,
                title: t.title,
                is_group: t.is_group,
            };
            let entry = self.threads.entry(info.key.clone());
            let differs = match &entry {
                std::collections::hash_map::Entry::Occupied(o) => {
                    let old = o.get();
                    old.title != info.title
                        || old.is_group != info.is_group
                        || info.last_activity_ms > old.last_activity_ms
                }
                std::collections::hash_map::Entry::Vacant(_) => true,
            };
            if differs {
                let key = info.key.clone();
                match entry {
                    std::collections::hash_map::Entry::Occupied(mut o) => {
                        let old = o.get_mut();
                        old.title = info.title;
                        old.is_group = info.is_group;
                        old.last_activity_ms = old.last_activity_ms.max(info.last_activity_ms);
                    }
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(info);
                    }
                }
                changed.push(key);
            }
        }
        changed
    }

    pub fn conversation(&self, key: &str) -> Option<WireConversation> {
        let t = self.threads.get(key)?;
        let encrypted = t.encrypted(self);
        let mut participants = Vec::new();
        if let Some(peer) = self.peers.get(key) {
            participants.push(WireParticipant {
                id: peer.clone(),
                name: self.names.get(peer).cloned(),
            });
        }
        let title = t.title.clone().or_else(|| {
            self.peers
                .get(key)
                .and_then(|p| self.names.get(p))
                .cloned()
        });
        Some(WireConversation {
            id: key.to_owned(),
            title,
            participants,
            last_activity_ms: t.last_activity_ms,
            unread: None,
            is_group: t.is_group(self),
            e2ee: encrypted,
            capabilities: capabilities(encrypted),
        })
    }

    /// Counts for the connector log: no names, keys or content.
    pub fn summary(&self) -> String {
        let total = self.threads.len();
        let titled = self.threads.values().filter(|t| t.is_group).count();
        let groups = self.threads.values().filter(|t| t.is_group(self)).count();
        let with_members = self
            .threads
            .keys()
            .filter(|k| self.members.contains_key(*k))
            .count();
        let encrypted = self.threads.values().filter(|t| t.encrypted(self)).count();
        format!(
            "threads {total}: titled {titled}, groups {groups}, with member list \
             {with_members}, treated as encrypted {encrypted}"
        )
    }

    pub fn conversations(&self) -> Vec<WireConversation> {
        let mut out: Vec<_> = self
            .threads
            .keys()
            .filter_map(|k| self.conversation(k))
            .collect();
        out.sort_by(|a, b| {
            b.last_activity_ms
                .cmp(&a.last_activity_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    /// A thread seen only through a message: listed with what little is known, so the
    /// host does not drop the message.
    pub fn ensure_thread(&mut self, key: &str, sync_group: u8, ts_ms: i64) -> bool {
        if self.threads.contains_key(key) {
            return false;
        }
        self.threads.insert(
            key.to_owned(),
            ThreadInfo {
                key: key.to_owned(),
                sync_group,
                title: None,
                is_group: false,
                last_activity_ms: ts_ms,
            },
        );
        true
    }
}

fn boxed(v: &Value) -> Option<&str> {
    match v.as_array()?.as_slice() {
        [tag, Value::String(s)] if tag.as_u64() == Some(19) => Some(s),
        _ => None,
    }
}

/// `verifyHybridThreadExists`: argument 0 the thread, 1 the other participant
/// (layout as read by Beirun/messenger-cli).
fn hybrid_peer(op: &[Value]) -> Option<(&str, &str)> {
    if ops::name(op)? != "verifyHybridThreadExists" {
        return None;
    }
    let thread = boxed(op.get(2)?)?;
    let peer = boxed(op.get(3)?)?;
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (numeric(thread) && numeric(peer)).then_some((thread, peer))
}

fn media_kind(mime: Option<&str>) -> &'static str {
    match mime.unwrap_or("") {
        m if m.starts_with("image/") => "image",
        m if m.starts_with("video/") => "video",
        m if m.starts_with("audio/") => "audio",
        _ => "file",
    }
}

fn content(text: Option<String>, attachments: &[ops::Attachment], unsent: bool) -> WireContent {
    if unsent {
        return WireContent::Unsupported {
            kind: "unsent".into(),
        };
    }
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        return WireContent::Text { text };
    }
    let Some(a) = attachments.first() else {
        return WireContent::Unsupported {
            kind: "no_text".into(),
        };
    };
    if a.kind == "xma" {
        // Shares, links and stickers: a layout of their own, not a file.
        return WireContent::Unsupported {
            kind: "share".into(),
        };
    }
    let media = WireMedia {
        name: a.attachment_id.clone().unwrap_or_else(|| "attachment".into()),
        mime: a
            .mime_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".into()),
        size: None,
        remote_ref: a.url.clone(),
        path: None,
    };
    match media_kind(a.mime_type.as_deref()) {
        "image" => WireContent::Image(media),
        "video" => WireContent::Video(media),
        "audio" => WireContent::Audio(media),
        _ => WireContent::File(media),
    }
}

/// Every message in a batch of calls, with its attachments, in op order.
pub fn messages(
    calls: &[&[Value]],
    sync_group: u8,
    me: &str,
    dir: &Directory,
) -> Vec<WireMessage> {
    let mut attachments: HashMap<String, Vec<ops::Attachment>> = HashMap::new();
    for op in calls {
        if let Some(a) = ops::attachment(op) {
            attachments.entry(a.message_id.clone()).or_default().push(a);
        }
    }
    let mut out: Vec<WireMessage> = Vec::new();
    for op in calls {
        let Some(m) = ops::message(op, None, sync_group) else {
            continue;
        };
        let unsent = ops::unsend(op, None).is_some();
        let sender_id = m.sender_id.clone().unwrap_or_default();
        let atts = attachments.get(&m.message_id).map(Vec::as_slice).unwrap_or(&[]);
        let msg = WireMessage {
            from_me: !sender_id.is_empty() && sender_id == me,
            sender: WireParticipant {
                name: dir.names.get(&sender_id).cloned(),
                id: sender_id,
            },
            content: content(m.text, atts, unsent),
            conversation: m.thread_key,
            ts_ms: m.ts_ms,
            id: m.message_id,
        };
        // A later op for the same message in one batch replaces the earlier one.
        if let Some(prev) = out.iter_mut().find(|p| p.id == msg.id) {
            *prev = msg;
        } else {
            out.push(msg);
        }
    }
    out
}

#[cfg(test)]
pub mod fixtures {
    //! Op rows in the layouts `messenger_client::ops` reads. Built by hand from those
    //! parsers' positions; they are not captured traffic.
    use serde_json::{Value, json};

    pub fn b(s: &str) -> Value {
        json!([19, s])
    }

    fn row(name: &str, width: usize) -> Vec<Value> {
        let mut v = vec![Value::Null; width];
        v[0] = json!(5);
        v[1] = json!(name);
        v
    }

    pub fn thread(key: &str, title: Option<&str>, ts: i64) -> Value {
        let mut v = row("deleteThenInsertThread", 12);
        v[2] = b(&ts.to_string());
        v[5] = json!(title.unwrap_or(""));
        v[8] = b("80");
        v[9] = b(key);
        Value::Array(v)
    }

    pub fn contact(id: &str, name: &str) -> Value {
        let mut v = row("verifyContactRowExists", 25);
        v[2] = b(id);
        v[5] = json!(name);
        Value::Array(v)
    }

    pub fn member(thread: &str, user: &str) -> Value {
        let mut v = row("addParticipantIdToGroupThread", 17);
        v[2] = b(thread);
        v[3] = b(user);
        v[11] = b("80");
        Value::Array(v)
    }

    pub fn peer(thread: &str, peer: &str) -> Value {
        let mut v = row("verifyHybridThreadExists", 4);
        v[2] = b(thread);
        v[3] = b(peer);
        Value::Array(v)
    }

    pub fn message(thread: &str, mid: &str, sender: &str, ts: i64, text: Option<&str>) -> Value {
        let mut v = row("upsertMessage", 26);
        v[2] = text.map_or(Value::Null, |t| json!(t));
        v[5] = b(thread);
        v[7] = b(&ts.to_string());
        v[10] = json!(mid);
        v[12] = b(sender);
        Value::Array(v)
    }

    pub fn blob(thread: &str, mid: &str, mime: &str) -> Value {
        let mut v = row("insertBlobAttachment", 51);
        v[2] = json!("att1");
        v[5] = json!("https://cdn.example/att1");
        v[8] = json!(mime);
        v[29] = b(thread);
        v[34] = json!(mid);
        Value::Array(v)
    }

    /// A step tree as the gateway delivers it: a block of calls.
    pub fn steps(calls: Vec<Value>) -> Value {
        let mut block = vec![json!(1)];
        block.extend(calls);
        Value::Array(block)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use messenger_client::ls;

    const TS: i64 = 1_765_000_000_000;

    #[test]
    fn threads_titles_and_encryption() {
        let steps = steps(vec![
            contact("200", "Lan"),
            peer("111", "200"),
            thread("111", None, TS),
            thread("222", Some("Team"), TS + 5),
        ]);
        let mut dir = Directory::default();
        let changed = dir.learn(&ls::calls(&steps), INBOX);
        assert_eq!(changed.len(), 2);
        let list = dir.conversations();
        assert_eq!(list[0].id, "222");
        assert_eq!(list[0].title.as_deref(), Some("Team"));
        assert!(list[0].is_group && !list[0].e2ee && list[0].capabilities.send_text);
        assert_eq!(list[1].title.as_deref(), Some("Lan"));
        assert_eq!(list[1].participants[0].id, "200");
        assert!(list[1].e2ee && !list[1].capabilities.send_text);

        // The same thread again with nothing newer is not a change.
        assert!(dir.learn(&ls::calls(&steps), INBOX).is_empty());
        // A group in the encrypted database is encrypted too.
        let enc = super::fixtures::steps(vec![thread("333", Some("Secret"), TS)]);
        dir.learn(&ls::calls(&enc), ENCRYPTED);
        assert!(dir.conversation("333").unwrap().e2ee);
    }

    #[test]
    fn an_unnamed_group_is_a_group() {
        let calls = steps(vec![
            thread("444", None, TS),
            member("444", "100"),
            member("444", "200"),
            member("444", "300"),
            // Two members and no title: still treated as direct, so as encrypted.
            thread("555", None, TS),
            member("555", "100"),
            member("555", "200"),
            // A hybrid peer keeps a thread direct whatever the member list says.
            thread("666", None, TS),
            peer("666", "200"),
            member("666", "100"),
            member("666", "200"),
            member("666", "300"),
        ]);
        let mut dir = Directory::default();
        dir.learn(&ls::calls(&calls), INBOX);
        let g = dir.conversation("444").unwrap();
        assert!(g.is_group && !g.e2ee && g.capabilities.send_text);
        let d = dir.conversation("555").unwrap();
        assert!(!d.is_group && d.e2ee);
        assert!(dir.conversation("666").unwrap().e2ee);
        assert_eq!(
            dir.summary(),
            "threads 3: titled 0, groups 1, with member list 3, treated as encrypted 2"
        );
        // An unnamed group in the encrypted database stays encrypted.
        let enc = steps(vec![
            thread("777", None, TS),
            member("777", "1"),
            member("777", "2"),
            member("777", "3"),
        ]);
        dir.learn(&ls::calls(&enc), ENCRYPTED);
        assert!(dir.conversation("777").unwrap().e2ee);
    }

    #[test]
    fn messages_text_media_and_sender() {
        let mut dir = Directory::default();
        dir.learn(&ls::calls(&steps(vec![contact("200", "Lan")])), INBOX);
        let steps = steps(vec![
            message("222", "mid.a", "200", TS, Some("chào")),
            message("222", "mid.b", "100", TS + 1, None),
            blob("222", "mid.b", "image/jpeg"),
            message("222", "mid.c", "200", TS + 2, None),
        ]);
        let msgs = messages(&ls::calls(&steps), INBOX, "100", &dir);
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].content, WireContent::Text { text: "chào".into() });
        assert_eq!(msgs[0].sender.name.as_deref(), Some("Lan"));
        assert!(!msgs[0].from_me);
        assert!(msgs[1].from_me);
        assert!(matches!(&msgs[1].content, WireContent::Image(m) if m.mime == "image/jpeg"));
        assert_eq!(
            msgs[2].content,
            WireContent::Unsupported {
                kind: "no_text".into()
            }
        );
    }

    #[test]
    fn a_message_for_an_unknown_thread_lists_it() {
        let mut dir = Directory::default();
        assert!(dir.ensure_thread("999", INBOX, TS));
        assert!(!dir.ensure_thread("999", INBOX, TS));
        assert!(dir.conversation("999").unwrap().e2ee);
    }
}
