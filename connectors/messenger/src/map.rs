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
/// Members named in an unnamed group's title before the rest become "+N".
const TITLE_NAMES: usize = 3;

/// What the snapshot and the live stream have told us about threads and people.
#[derive(Default, Debug)]
pub struct Directory {
    /// This account's id: never part of an unnamed group's name.
    pub me: String,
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
    /// 0 not muted, negative muted until turned off, otherwise muted until that time (ms).
    pub muted_until_ms: i64,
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
        react: !encrypted,
        full_history: !encrypted,
        open_marks_read: !encrypted,
    }
}

impl Directory {
    /// Learns from a batch of calls. Returns the thread keys whose metadata changed.
    pub fn learn(&mut self, calls: &[&[Value]], sync_group: u8) -> Vec<String> {
        let mut changed = Vec::new();
        let mut renamed = HashSet::new();
        let mut joined = HashSet::new();
        for op in calls {
            if let Some(p) = ops::participant(op)
                && let Some(name) = p.name
                && self.names.get(&p.fb_user_id) != Some(&name)
            {
                renamed.insert(p.fb_user_id.clone());
                self.names.insert(p.fb_user_id, name);
            }
            if let Some((thread, peer)) = hybrid_peer(op) {
                self.peers.insert(thread.to_owned(), peer.to_owned());
            }
            if let Some(key) = ops::e2ee_thread_key(op) {
                self.encrypted.insert(key);
            }
            if let Some(m) = ops::member(op)
                && self
                    .members
                    .entry(m.thread_key.clone())
                    .or_default()
                    .insert(m.fb_user_id)
            {
                joined.insert(m.thread_key);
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
                muted_until_ms: thread_mute(op).map_or(0, |(_, m)| m),
            };
            let entry = self.threads.entry(info.key.clone());
            let differs = match &entry {
                std::collections::hash_map::Entry::Occupied(o) => {
                    let old = o.get();
                    old.title != info.title
                        || old.is_group != info.is_group
                        || old.muted_until_ms != info.muted_until_ms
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
                        old.muted_until_ms = info.muted_until_ms;
                        old.last_activity_ms = old.last_activity_ms.max(info.last_activity_ms);
                    }
                    std::collections::hash_map::Entry::Vacant(v) => {
                        v.insert(info);
                    }
                }
                changed.push(key);
            }
        }
        for op in calls {
            if let Some((key, until)) = mute_setting(op)
                && let Some(t) = self.threads.get_mut(key)
                && t.muted_until_ms != until
            {
                t.muted_until_ms = until;
                if !changed.iter().any(|k| k == key) {
                    changed.push(key.to_owned());
                }
            }
        }
        // A group lists its members (and an unnamed one is named after them), and a direct
        // chat without a title is named after its peer, so a new member or a name arriving
        // after the thread changes what the host shows.
        let mut later: Vec<String> = self
            .threads
            .values()
            .filter(|t| {
                if !t.is_group(self) {
                    return t.title.is_none()
                        && self.peers.get(&t.key).is_some_and(|p| renamed.contains(p));
                }
                joined.contains(&t.key)
                    || self
                        .members
                        .get(&t.key)
                        .is_some_and(|m| m.iter().any(|id| renamed.contains(id)))
            })
            .map(|t| t.key.clone())
            .filter(|k| !changed.contains(k))
            .collect();
        later.sort();
        changed.extend(later);
        changed
    }

    /// An unnamed group's other members, named ones first by name, then the rest by id.
    fn others(&self, key: &str) -> Vec<WireParticipant> {
        let mut out: Vec<WireParticipant> = self
            .members
            .get(key)
            .into_iter()
            .flatten()
            .filter(|id| **id != self.me)
            .map(|id| WireParticipant {
                id: id.clone(),
                name: self.names.get(id).cloned(),
            })
            .collect();
        out.sort_by(|a, b| match (&a.name, &b.name) {
            (Some(x), Some(y)) => x
                .to_lowercase()
                .cmp(&y.to_lowercase())
                .then_with(|| a.id.cmp(&b.id)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.id.cmp(&b.id),
        });
        out
    }

    pub fn conversation(&self, key: &str) -> Option<WireConversation> {
        let t = self.threads.get(key)?;
        let encrypted = t.encrypted(self);
        let is_group = t.is_group(self);
        let mut participants = Vec::new();
        if let Some(peer) = self.peers.get(key) {
            participants.push(WireParticipant {
                id: peer.clone(),
                name: self.names.get(peer).cloned(),
            });
        } else if is_group {
            // Named groups list their members too: the host tags people by name.
            participants = self.others(key);
        }
        let title = t.title.clone().or_else(|| {
            if is_group {
                let total = self.members.get(key).map_or(0, HashSet::len);
                group_title(&participants, total)
            } else {
                self.peers.get(key).and_then(|p| self.names.get(p)).cloned()
            }
        });
        Some(WireConversation {
            id: key.to_owned(),
            title,
            participants,
            last_activity_ms: t.last_activity_ms,
            unread: None,
            is_group,
            e2ee: encrypted,
            muted_until_ms: t.muted_until_ms,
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
                muted_until_ms: 0,
            },
        );
        true
    }
}

/// "Lan, Minh, Tú +2": up to `TITLE_NAMES` known names of the other members, the rest
/// counted. A group whose members have no names yet is named by its size, never by ids.
fn group_title(others: &[WireParticipant], members: usize) -> Option<String> {
    if others.is_empty() {
        return None;
    }
    let names: Vec<&str> = others
        .iter()
        .filter_map(|p| p.name.as_deref())
        .filter(|n| !n.trim().is_empty())
        .take(TITLE_NAMES)
        .collect();
    if names.is_empty() {
        return Some(format!("Group ({members} members)"));
    }
    let rest = others.len() - names.len();
    let mut title = names.join(", ");
    if rest > 0 {
        title.push_str(&format!(" +{rest}"));
    }
    Some(title)
}

/// Reactions in a batch of calls, as wire events.
pub fn reactions(calls: &[&[Value]]) -> Vec<crate::wire::WireEvent> {
    calls
        .iter()
        .filter_map(|op| {
            if let Some(r) = ops::reaction(op) {
                return Some(crate::wire::WireEvent::Reaction {
                    conversation: r.thread_key,
                    message: r.message_id,
                    actor: r.actor_id,
                    emoji: r.emoji,
                });
            }
            let (conversation, message, actor) = deleted_reaction(op)?;
            Some(crate::wire::WireEvent::Reaction {
                conversation: conversation.into(),
                message: message.into(),
                actor: actor.into(),
                emoji: String::new(),
            })
        })
        .collect()
}

/// Read marks of other people: (thread, reader, read up to). From `updateReadReceipt`
/// (watermark 0, thread 1, reader 2) and from each member row of
/// `addParticipantIdToGroupThread` (thread 0, member 1, watermark 2). Positions as listed in
/// mautrix-meta's `LSUpdateReadReceipt` / `LSAddParticipantIdToGroupThread`; not yet seen on
/// a real account.
pub fn read_marks<'a>(calls: &[&'a [Value]]) -> Vec<(&'a str, &'a str, i64)> {
    calls
        .iter()
        .filter_map(|op| match ops::name(op)? {
            "updateReadReceipt" => Some((boxed(op.get(3)?)?, boxed(op.get(4)?)?, int(op.get(2)?)?)),
            "addParticipantIdToGroupThread" => Some((
                boxed(op.get(2)?)?,
                boxed(op.get(3)?)?,
                op.get(4).and_then(int)?,
            )),
            _ => None,
        })
        .filter(|&(_, _, at)| at > 0)
        .collect()
}

/// `deleteMessage`: (thread, message) at arguments 0 and 1, as in mautrix-meta's
/// `LSDeleteMessage`. Not yet seen on a real account.
pub fn deleted_messages<'a>(calls: &[&'a [Value]]) -> Vec<(&'a str, &'a str)> {
    calls
        .iter()
        .filter_map(|op| {
            if ops::name(op)? != "deleteMessage" {
                return None;
            }
            let message = op.get(3)?.as_str().filter(|m| m.starts_with("mid."))?;
            Some((boxed(op.get(2)?)?, message))
        })
        .collect()
}

/// `updateTypingIndicator`: (thread, sender, typing), at arguments 0, 1 and 2 as in
/// mautrix-meta's `LSUpdateTypingIndicator`. Not yet seen on a real account.
pub fn typing<'a>(calls: &[&'a [Value]]) -> Vec<(&'a str, &'a str, bool)> {
    calls
        .iter()
        .filter_map(|op| {
            if ops::name(op)? != "updateTypingIndicator" {
                return None;
            }
            let on = match op.get(4)? {
                Value::Bool(b) => *b,
                v => int(v)? != 0,
            };
            Some((boxed(op.get(2)?)?, boxed(op.get(3)?)?, on))
        })
        .collect()
}

/// `deleteReaction`: thread, message, actor (field order as mautrix-meta's
/// `LSDeleteReaction`; not yet seen on a real account here).
fn deleted_reaction(op: &[Value]) -> Option<(&str, &str, &str)> {
    if ops::name(op)? != "deleteReaction" {
        return None;
    }
    let thread = boxed(op.get(2)?)?;
    let message = op.get(3)?.as_str().filter(|m| m.starts_with("mid."))?;
    let actor = boxed(op.get(4)?)?;
    Some((thread, message, actor))
}

/// `deleteThenInsertThread` carries the mute expiry at argument 14 and the thread at 7;
/// `updateThreadMuteSetting` carries the thread at 0 and the expiry at 1. Positions as
/// listed in mautrix-meta's `LSDeleteThenInsertThread` / `LSUpdateThreadMuteSetting`;
/// negative means muted until turned off. Not yet seen on a real account.
fn thread_mute(op: &[Value]) -> Option<(&str, i64)> {
    if ops::name(op)? != "deleteThenInsertThread" {
        return None;
    }
    Some((boxed(op.get(9)?)?, op.get(16).and_then(int).unwrap_or(0)))
}

fn mute_setting(op: &[Value]) -> Option<(&str, i64)> {
    if ops::name(op)? != "updateThreadMuteSetting" {
        return None;
    }
    Some((boxed(op.get(2)?)?, int(op.get(3)?)?))
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| match v.as_array()?.as_slice() {
        [tag, Value::String(s)] if tag.as_u64() == Some(19) => s.parse().ok(),
        _ => None,
    })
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

fn media_label(a: &ops::Attachment) -> &'static str {
    if a.kind == "xma" {
        return "link";
    }
    match media_kind(a.mime_type.as_deref()) {
        "image" => "image",
        "video" => "video",
        "audio" => "voice message",
        _ => "file",
    }
}

/// "[+ image]", "[+ 2 images]", "[+ image, file]": what a message carries besides what
/// `content` shows.
fn attachment_note(atts: &[&ops::Attachment]) -> Option<String> {
    if atts.is_empty() {
        return None;
    }
    let mut kinds: Vec<(&str, usize)> = Vec::new();
    for a in atts {
        let label = media_label(a);
        match kinds.iter_mut().find(|(k, _)| *k == label) {
            Some((_, n)) => *n += 1,
            None => kinds.push((label, 1)),
        }
    }
    let parts: Vec<String> = kinds
        .into_iter()
        .map(|(k, n)| {
            if n == 1 {
                k.to_owned()
            } else {
                format!("{n} {k}s")
            }
        })
        .collect();
    Some(format!("[+ {}]", parts.join(", ")))
}

/// What a sticker or a shared link carries besides the generic attachment row.
#[derive(Default, Clone)]
struct Extra {
    /// `insertStickerAttachment`: its picture and its description.
    sticker: Option<(Option<String>, Option<String>, Option<String>)>,
    /// `insertXmaAttachment`: title, subtitle and link of a share.
    card: Option<(Option<String>, Option<String>, Option<String>)>,
}

fn text_at(op: &[Value], i: usize) -> Option<String> {
    op.get(i)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn web_link(s: Option<String>) -> Option<String> {
    s.filter(|u| u.starts_with("https://") || u.starts_with("http://"))
}

/// `insertStickerAttachment`: message 18, preview 4, image 20, image MIME 11, description
/// 13 (field positions as listed in mautrix-meta's `LSInsertStickerAttachment`, two on for
/// the op's name). Not yet seen on a real account.
fn sticker(op: &[Value]) -> Option<(String, Extra)> {
    if ops::name(op)? != "insertStickerAttachment" {
        return None;
    }
    let mid = text_at(op, 20).filter(|m| m.starts_with("mid."))?;
    let url = web_link(text_at(op, 22)).or_else(|| web_link(text_at(op, 6)));
    let sticker = (url, text_at(op, 13), text_at(op, 15));
    Some((
        mid,
        Extra {
            sticker: Some(sticker),
            card: None,
        },
    ))
}

/// `insertXmaAttachment`: message 30, link 57, title 58, subtitle 59 (mautrix-meta's
/// `LSInsertXmaAttachment`, two on). Not yet seen on a real account.
fn card(op: &[Value]) -> Option<(String, Extra)> {
    if ops::name(op)? != "insertXmaAttachment" {
        return None;
    }
    let mid = text_at(op, 32).filter(|m| m.starts_with("mid."))?;
    let card = (text_at(op, 60), text_at(op, 61), web_link(text_at(op, 59)));
    Some((
        mid,
        Extra {
            sticker: None,
            card: Some(card),
        },
    ))
}

fn content(
    text: Option<String>,
    attachments: &[ops::Attachment],
    unsent: bool,
    extra: &Extra,
) -> WireContent {
    if unsent {
        return WireContent::Unsupported {
            kind: "unsent".into(),
        };
    }
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        // Text with attachments: the text, and a note so the attachments are not silently
        // lost from view.
        let all: Vec<&ops::Attachment> = attachments.iter().collect();
        return WireContent::Text {
            text: match attachment_note(&all) {
                Some(note) => format!("{text}\n{note}"),
                None => text,
            },
        };
    }
    let Some(a) = attachments.first() else {
        if let Some((url, mime, about)) = &extra.sticker {
            return match url {
                Some(url) => WireContent::Image(WireMedia {
                    name: about.clone().unwrap_or_else(|| "sticker".into()),
                    mime: mime.clone().unwrap_or_else(|| "image/png".into()),
                    size: None,
                    remote_ref: Some(url.clone()),
                    path: None,
                }),
                None => WireContent::Unsupported {
                    kind: "sticker".into(),
                },
            };
        }
        return WireContent::Unsupported {
            kind: "no_text".into(),
        };
    };
    if a.kind == "xma" {
        // Shares and links: a layout of their own, not a file. Its title and link are
        // shown as text when Messenger sends them.
        if let Some((title, subtitle, link)) = &extra.card {
            let lines: Vec<&str> = [title, subtitle, link]
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect();
            if !lines.is_empty() {
                return WireContent::Text {
                    text: format!("🔗 {}", lines.join("\n")),
                };
            }
        }
        return WireContent::Unsupported {
            kind: "share".into(),
        };
    }
    let rest: Vec<&ops::Attachment> = attachments[1..].iter().collect();
    let base = a
        .attachment_id
        .clone()
        .unwrap_or_else(|| "attachment".into());
    let media = WireMedia {
        name: match attachment_note(&rest) {
            Some(note) => format!("{base} {note}"),
            None => base,
        },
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
pub fn messages(calls: &[&[Value]], sync_group: u8, me: &str, dir: &Directory) -> Vec<WireMessage> {
    let mut attachments: HashMap<String, Vec<ops::Attachment>> = HashMap::new();
    let mut extras: HashMap<String, Extra> = HashMap::new();
    for op in calls {
        if let Some(a) = ops::attachment(op) {
            attachments.entry(a.message_id.clone()).or_default().push(a);
        }
        if let Some((mid, x)) = sticker(op).or_else(|| card(op)) {
            let e = extras.entry(mid).or_default();
            e.sticker = x.sticker.or(e.sticker.take());
            e.card = x.card.or(e.card.take());
        }
    }
    let mut out: Vec<WireMessage> = Vec::new();
    for op in calls {
        let Some(m) = ops::message(op, None, sync_group) else {
            continue;
        };
        let unsent = ops::unsend(op, None).is_some();
        let sender_id = m.sender_id.clone().unwrap_or_default();
        let atts = attachments
            .get(&m.message_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let msg = WireMessage {
            from_me: !sender_id.is_empty() && sender_id == me,
            sender: WireParticipant {
                name: dir.names.get(&sender_id).cloned(),
                id: sender_id,
            },
            content: content(
                m.text,
                atts,
                unsent,
                extras.get(&m.message_id).unwrap_or(&Extra::default()),
            ),
            conversation: m.thread_key,
            ts_ms: m.ts_ms,
            id: m.message_id,
            reply_to: m.reply_to_id,
            edited: false,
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

    pub fn muted_thread(key: &str, ts: i64, until: &str) -> Value {
        let mut v = row("deleteThenInsertThread", 17);
        v[2] = b(&ts.to_string());
        v[5] = json!("Team");
        v[8] = b("80");
        v[9] = b(key);
        v[16] = b(until);
        Value::Array(v)
    }

    pub fn mute_row(key: &str, until: &str) -> Value {
        let mut v = row("updateThreadMuteSetting", 4);
        v[2] = b(key);
        v[3] = b(until);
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

    pub fn read_receipt(thread: &str, reader: &str, at: i64) -> Value {
        let mut v = row("updateReadReceipt", 6);
        v[2] = b(&at.to_string());
        v[3] = b(thread);
        v[4] = b(reader);
        Value::Array(v)
    }

    pub fn deleted(thread: &str, message: &str) -> Value {
        let mut v = row("deleteMessage", 4);
        v[2] = b(thread);
        v[3] = json!(message);
        Value::Array(v)
    }

    pub fn typing(thread: &str, sender: &str, on: bool) -> Value {
        let mut v = row("updateTypingIndicator", 5);
        v[2] = b(thread);
        v[3] = b(sender);
        v[4] = json!(on);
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

    /// `insertXmaAttachment` in the 135-wide layout upstream reads, with a share's title,
    /// subtitle and link at mautrix-meta's positions.
    pub fn xma(thread: &str, mid: &str, title: Option<&str>, link: Option<&str>) -> Value {
        let mut v = row("insertXmaAttachment", 135);
        v[10] = json!("https://cdn.example/preview");
        v[27] = b(thread);
        v[32] = json!(mid);
        v[59] = link.map_or(Value::Null, |l| json!(l));
        v[60] = title.map_or(Value::Null, |t| json!(t));
        v[61] = json!("example.com");
        Value::Array(v)
    }

    pub fn sticker(mid: &str, url: Option<&str>, about: Option<&str>) -> Value {
        let mut v = row("insertStickerAttachment", 34);
        v[6] = json!("https://cdn.example/sticker-preview");
        v[13] = json!("image/webp");
        v[15] = about.map_or(Value::Null, |a| json!(a));
        v[20] = json!(mid);
        v[22] = url.map_or(Value::Null, |u| json!(u));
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
    fn mute_comes_with_the_thread_and_with_later_changes() {
        let mut dir = Directory::default();
        let changed = dir.learn(
            &ls::calls(&steps(vec![
                muted_thread("222", TS, "-1"),
                muted_thread("333", TS, "0"),
            ])),
            INBOX,
        );
        assert_eq!(changed.len(), 2);
        assert_eq!(dir.conversation("222").unwrap().muted_until_ms, -1);
        assert_eq!(dir.conversation("333").unwrap().muted_until_ms, 0);

        let changed = dir.learn(
            &ls::calls(&steps(vec![
                mute_row("222", "0"),
                mute_row("333", "1765000999000"),
                mute_row("999", "-1"),
            ])),
            INBOX,
        );
        assert_eq!(changed, vec!["222".to_owned(), "333".to_owned()]);
        assert_eq!(dir.conversation("222").unwrap().muted_until_ms, 0);
        assert_eq!(
            dir.conversation("333").unwrap().muted_until_ms,
            1_765_000_999_000
        );
        // The same value again is not a change.
        let again = dir.learn(
            &ls::calls(&steps(vec![mute_row("333", "1765000999000")])),
            INBOX,
        );
        assert!(again.is_empty());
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
    fn an_unnamed_group_is_named_after_its_members() {
        let mut dir = Directory {
            me: "100".into(),
            ..Directory::default()
        };
        let calls = steps(vec![
            contact("100", "Me"),
            contact("200", "minh"),
            contact("300", "Lan"),
            contact("400", "Tú"),
            contact("500", "An"),
            thread("444", None, TS),
            member("444", "100"),
            member("444", "200"),
            member("444", "300"),
            member("444", "400"),
            member("444", "500"),
            member("444", "600"),
            // Members nobody has named yet: the size, never the ids.
            thread("555", None, TS),
            member("555", "100"),
            member("555", "700"),
            member("555", "800"),
            // A titled group keeps its title and still lists its members.
            thread("666", Some("Team"), TS),
            member("666", "100"),
            member("666", "200"),
            member("666", "300"),
        ]);
        dir.learn(&ls::calls(&calls), INBOX);
        let g = dir.conversation("444").unwrap();
        // Self left out; named members by name, case-insensitive; unnamed ones counted.
        assert_eq!(g.title.as_deref(), Some("An, Lan, minh +2"));
        let ids: Vec<&str> = g.participants.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["500", "300", "200", "400", "600"]);
        assert_eq!(
            dir.conversation("555").unwrap().title.as_deref(),
            Some("Group (3 members)")
        );
        let t = dir.conversation("666").unwrap();
        assert_eq!(t.title.as_deref(), Some("Team"));
        let ids: Vec<&str> = t.participants.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["300", "200"]);

        // A name or a member arriving later renames the group; nothing else changes.
        let later = steps(vec![contact("700", "Hoa"), member("444", "900")]);
        assert_eq!(dir.learn(&ls::calls(&later), INBOX), ["444", "555"]);
        assert_eq!(
            dir.conversation("555").unwrap().title.as_deref(),
            Some("Hoa +1")
        );
        assert_eq!(
            dir.conversation("444").unwrap().title.as_deref(),
            Some("An, Lan, minh +3")
        );
        // The same facts again are not a change.
        assert!(dir.learn(&ls::calls(&later), INBOX).is_empty());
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
        assert_eq!(
            msgs[0].content,
            WireContent::Text {
                text: "chào".into()
            }
        );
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

    #[test]
    fn attachments_beside_text_or_after_the_first_are_noted() {
        let dir = Directory::default();
        let steps = steps(vec![
            message("222", "mid.t", "200", TS, Some("xem nè")),
            blob("222", "mid.t", "image/png"),
            blob("222", "mid.t", "image/png"),
            message("222", "mid.m", "200", TS + 1, None),
            blob("222", "mid.m", "image/jpeg"),
            blob("222", "mid.m", "application/pdf"),
        ]);
        let msgs = messages(&ls::calls(&steps), INBOX, "100", &dir);
        assert_eq!(
            msgs[0].content,
            WireContent::Text {
                text: "xem nè\n[+ 2 images]".into()
            }
        );
        assert!(matches!(&msgs[1].content, WireContent::Image(m) if m.name == "att1 [+ file]"));
    }

    #[test]
    fn stickers_become_pictures_and_shares_show_their_title_and_link() {
        let dir = Directory::default();
        let steps = steps(vec![
            message("222", "mid.s", "200", TS, None),
            fixtures::sticker(
                "mid.s",
                Some("https://cdn.example/sticker"),
                Some("Thumbs up sticker"),
            ),
            message("222", "mid.p", "200", TS + 1, None),
            fixtures::sticker("mid.p", None, None),
            message("222", "mid.x", "200", TS + 2, None),
            xma(
                "222",
                "mid.x",
                Some("Bài viết"),
                Some("https://example.com/a"),
            ),
            message("222", "mid.y", "200", TS + 3, None),
            xma("222", "mid.y", None, Some("fb://not-a-web-link")),
            message("222", "mid.z", "200", TS + 4, Some("https://example.com/b")),
            xma("222", "mid.z", Some("B"), Some("https://example.com/b")),
        ]);
        let msgs = messages(&ls::calls(&steps), INBOX, "100", &dir);
        assert!(
            matches!(&msgs[0].content, WireContent::Image(m)
                if m.name == "Thumbs up sticker"
                    && m.remote_ref.as_deref() == Some("https://cdn.example/sticker")
                    && m.mime == "image/webp"),
            "{:?}",
            msgs[0].content
        );
        assert!(
            matches!(&msgs[1].content, WireContent::Image(m)
                if m.name == "sticker"
                    && m.remote_ref.as_deref() == Some("https://cdn.example/sticker-preview")),
            "falls back to the preview: {:?}",
            msgs[1].content
        );
        assert_eq!(
            msgs[2].content,
            WireContent::Text {
                text: "🔗 Bài viết\nexample.com\nhttps://example.com/a".into()
            }
        );
        assert_eq!(
            msgs[3].content,
            WireContent::Text {
                text: "🔗 example.com".into()
            },
            "a link that is not http(s) is left out"
        );
        assert_eq!(
            msgs[4].content,
            WireContent::Text {
                text: "https://example.com/b\n[+ link]".into()
            },
            "text with a preview stays the text"
        );
    }

    #[test]
    fn replies_keep_what_they_answer() {
        let dir = Directory::default();
        let mut reply = message("222", "mid.r", "200", TS, Some("ừ"));
        reply[25] = serde_json::json!("mid.q");
        let msgs = messages(&ls::calls(&steps(vec![reply])), INBOX, "100", &dir);
        assert_eq!(msgs[0].reply_to.as_deref(), Some("mid.q"));
        assert!(!msgs[0].edited);
    }

    #[test]
    fn a_direct_chat_is_renamed_when_its_peer_gets_a_name() {
        let mut dir = Directory::default();
        dir.learn(
            &ls::calls(&steps(vec![peer("111", "200"), thread("111", None, TS)])),
            INBOX,
        );
        assert_eq!(dir.conversation("111").unwrap().title, None);
        let later = steps(vec![contact("200", "Lan")]);
        assert_eq!(dir.learn(&ls::calls(&later), INBOX), ["111"]);
        assert_eq!(
            dir.conversation("111").unwrap().title.as_deref(),
            Some("Lan")
        );
    }
}
