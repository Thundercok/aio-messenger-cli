use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env, fs, io,
    path::PathBuf,
    process::Command,
    sync::{mpsc::Sender, Arc},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    platform::{BridgeHealth, Platform},
    work_client::{SessionContext, WORK_CLIENT_DISK_ERR},
};

#[derive(Clone, Debug)]
pub struct Room {
    pub id: String,
    pub name: String,
    pub last_ts: i64,
    pub source: Platform,
}

#[derive(Clone, Debug)]
pub struct MsgEvent {
    pub sender: String,
    pub ts_ms: i64,
    pub msgtype: String,
    pub body: String,
    pub url: Option<String>,
}

pub enum UiEvent {
    RoomsLoaded(Vec<Room>),
    RoomTimestamps(HashMap<String, i64>),
    MessagesLoaded {
        room_id: String,
        events: Vec<MsgEvent>,
    },
    MembersLoaded(HashMap<String, String>),
    SyncRoomUpdated {
        room_id: String,
        ts_ms: i64,
        unread_inc: usize,
    },
    ThumbReady {
        mxc: String,
        lines: Vec<Line<'static>>,
    },
    Status(String),
    BridgeHealth(BridgeHealth),
    Error(String),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FrecencyEntry {
    pub sends: u32,
    pub opens: u32,
    pub last_interacted_ms: i64,
}

#[derive(Deserialize)]
struct SessionFile {
    access_token: String,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn txn_id() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

pub fn home_dir() -> PathBuf {
    PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".into()))
}

pub fn load_token() -> io::Result<String> {
    let path = home_dir().join("Library/Application Support/iamb/profiles/messenger/session.json");
    let raw = fs::read_to_string(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("failed to read {}: {e}", path.display())))?;
    let parsed: SessionFile =
        serde_json::from_str(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(parsed.access_token)
}

fn frecency_path() -> PathBuf {
    home_dir().join("Library/Application Support/messenger-tui/frecency.json")
}

pub fn load_frecency() -> HashMap<String, FrecencyEntry> {
    let Ok(raw) = fs::read_to_string(frecency_path()) else {
        return HashMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_frecency(map: &HashMap<String, FrecencyEntry>) {
    let path = frecency_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string(map) {
        let _ = fs::write(path, json);
    }
}

fn time_decay(ts_ms: i64, now: i64, half_life_days: f64) -> f64 {
    if ts_ms <= 0 || now <= ts_ms {
        return if ts_ms > 0 { 1.0 } else { 0.0 };
    }
    let age_days = (now - ts_ms) as f64 / 86_400_000.0;
    0.5_f64.powf(age_days / half_life_days)
}

pub fn frecency_score(room: &Room, entry: Option<&FrecencyEntry>, now: i64) -> f64 {
    let msg_recency = time_decay(room.last_ts, now, 3.0) * 2.0;
    let Some(e) = entry else {
        return msg_recency;
    };
    let send_score = (e.sends as f64).ln_1p() * time_decay(e.last_interacted_ms, now, 14.0) * 3.0;
    let open_score = (e.opens as f64).ln_1p() * time_decay(e.last_interacted_ms, now, 7.0) * 1.0;
    send_score + open_score + msg_recency
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Classify a room by the bridge ghost users in it.
fn room_source(session: &SessionContext, room_id: &str) -> Platform {
    let path = format!("/_matrix/client/v3/rooms/{}/members", url_encode(room_id));
    let Ok(val) = session.api_get(&path) else {
        return Platform::Other;
    };
    let Some(chunk) = val.get("chunk").and_then(|c| c.as_array()) else {
        return Platform::Other;
    };
    for m in chunk {
        let key = m.get("state_key").and_then(|s| s.as_str()).unwrap_or("");
        if let Some(platform) = Platform::from_member_id(key) {
            return platform;
        }
    }
    Platform::Other
}

fn is_encrypted_room(session: &SessionContext, room_id: &str) -> bool {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/state/m.room.encryption",
        url_encode(room_id)
    );
    session.api_get(&path).is_ok()
}

fn room_name(session: &SessionContext, room_id: &str) -> Option<String> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/state/m.room.name",
        url_encode(room_id)
    );
    session
        .api_get(&path)
        .ok()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(String::from))
        .filter(|s| !s.is_empty())
}

pub fn fold_vi(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ấ' | 'ầ'
            | 'ẩ' | 'ẫ' | 'ậ' => 'a',
            'đ' => 'd',
            'é' | 'è' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ế' | 'ề' | 'ể' | 'ễ' | 'ệ' => {
                'e'
            }
            'í' | 'ì' | 'ỉ' | 'ĩ' | 'ị' => 'i',
            'ó' | 'ò' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ố' | 'ồ' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ớ' | 'ờ'
            | 'ở' | 'ỡ' | 'ợ' => 'o',
            'ú' | 'ù' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ứ' | 'ừ' | 'ử' | 'ữ' | 'ự' => {
                'u'
            }
            'ý' | 'ỳ' | 'ỷ' | 'ỹ' | 'ỵ' => 'y',
            _ => c,
        })
        .collect()
}

/// `s` in the form to search it with `typed`, lowercased: without Vietnamese marks when
/// `typed` has none, so "lan" finds "Lân"; with them when it has some, so "lân" finds
/// "Lân" and not "Lan". Compare against `typed.to_lowercase()`.
pub fn search_form(typed: &str, s: &str) -> String {
    if fold_vi(typed) == typed.to_lowercase() {
        fold_vi(s)
    } else {
        s.to_lowercase()
    }
}

pub fn sender_label(
    sender: &str,
    session: &SessionContext,
    member_names: &HashMap<String, String>,
) -> String {
    if session.is_me(sender) {
        return "me".to_string();
    }
    if let Some(name) = member_names.get(sender) {
        if !name.is_empty() {
            return name.clone();
        }
    }
    let local = sender
        .split(':')
        .next()
        .unwrap_or(sender)
        .trim_start_matches('@');
    if let Some(rest) = local.strip_prefix("facebook_") {
        return format!("fb {rest}");
    }
    if let Some(rest) = local.strip_prefix("zalo_") {
        return format!("zalo {rest}");
    }
    if let Some(rest) = local.strip_prefix("imessage_") {
        return format!("im {rest}");
    }
    local.to_string()
}

pub fn format_rel_time(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let now = now_ms();
    let secs = ((now - ts_ms) / 1000).max(0);
    if secs < 60 {
        "now".into()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

pub fn sender_color(sender: &str, session: &SessionContext) -> Color {
    if session.is_me(sender) {
        return Color::Cyan;
    }
    const PALETTE: &[Color] = &[
        Color::LightRed,
        Color::LightGreen,
        Color::LightYellow,
        Color::LightMagenta,
        Color::LightBlue,
        Color::Green,
        Color::Yellow,
    ];
    let sum: usize = sender.bytes().map(|b| b as usize).sum();
    PALETTE[sum % PALETTE.len()]
}

pub fn spawn_load_rooms(session: Arc<SessionContext>, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        if session.is_shutdown() {
            return;
        }
        match session.api_get("/_matrix/client/v3/joined_rooms") {
            Ok(val) => {
                let ids = val
                    .get("joined_rooms")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let mut rooms: Vec<Room> = ids
                    .into_iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .filter(|id| !session.is_shutdown() && !is_encrypted_room(&session, id))
                    .map(|id| {
                        let name = room_name(&session, &id)
                            .unwrap_or_else(|| "(unnamed room)".to_string());
                        let source = room_source(&session, &id);
                        Room {
                            id,
                            name,
                            last_ts: 0,
                            source,
                        }
                    })
                    .collect();
                rooms.sort_by_key(|a| a.name.to_lowercase());
                let _ = tx.send(UiEvent::RoomsLoaded(rooms));
            }
            Err(e) => {
                if !session.is_shutdown() {
                    let _ = tx.send(UiEvent::Error(format!("rooms: {e}")));
                }
            }
        }
    });
}

pub fn spawn_load_messages(session: Arc<SessionContext>, room_id: String, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        if session.is_shutdown() {
            return;
        }
        let path = format!(
            "/_matrix/client/v3/rooms/{}/messages?dir=b&limit=60",
            url_encode(&room_id)
        );
        match session.api_get(&path) {
            Ok(val) => {
                let chunk = val
                    .get("chunk")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let events = chunk
                    .into_iter()
                    .rev()
                    .filter(|e| e.get("type").and_then(|t| t.as_str()) == Some("m.room.message"))
                    .map(|e| {
                        let content = e.get("content").cloned().unwrap_or(Value::Null);
                        MsgEvent {
                            sender: e
                                .get("sender")
                                .and_then(|s| s.as_str())
                                .unwrap_or("")
                                .to_string(),
                            ts_ms: e
                                .get("origin_server_ts")
                                .and_then(|t| t.as_i64())
                                .unwrap_or(0),
                            msgtype: content
                                .get("msgtype")
                                .and_then(|m| m.as_str())
                                .unwrap_or("m.text")
                                .to_string(),
                            body: content
                                .get("body")
                                .and_then(|b| b.as_str())
                                .unwrap_or("")
                                .to_string(),
                            url: content
                                .get("url")
                                .and_then(|u| u.as_str())
                                .map(String::from),
                        }
                    })
                    .collect();
                let _ = tx.send(UiEvent::MessagesLoaded {
                    room_id: room_id.clone(),
                    events,
                });

                if session.is_shutdown() {
                    return;
                }
                let mpath = format!("/_matrix/client/v3/rooms/{}/members", url_encode(&room_id));
                if let Ok(mval) = session.api_get(&mpath) {
                    let mut names = HashMap::new();
                    if let Some(mchunk) = mval.get("chunk").and_then(|v| v.as_array()) {
                        for m in mchunk {
                            if let (Some(uid), Some(name)) = (
                                m.get("state_key").and_then(|s| s.as_str()),
                                m.get("content")
                                    .and_then(|c| c.get("displayname"))
                                    .and_then(|d| d.as_str()),
                            ) {
                                if !name.is_empty() {
                                    names.insert(uid.to_string(), name.to_string());
                                }
                            }
                        }
                    }
                    if !names.is_empty() {
                        let _ = tx.send(UiEvent::MembersLoaded(names));
                    }
                }
            }
            Err(e) => {
                if !session.is_shutdown() {
                    let _ = tx.send(UiEvent::Error(format!("messages: {e}")));
                }
            }
        }
    });
}

/// A pasted/dragged path (`'/a b.png'`, `/a\ b.png`, `~/x.png`, `file://…`)
/// that points at an existing file.
pub fn as_file_path(s: &str) -> Option<PathBuf> {
    let s = s.trim();
    let s = s
        .strip_prefix('\'')
        .and_then(|x| x.strip_suffix('\''))
        .or_else(|| s.strip_prefix('"').and_then(|x| x.strip_suffix('"')))
        .unwrap_or(s);
    let s = s.strip_prefix("file://").unwrap_or(s);
    if !(s.starts_with('/') || s.starts_with("~/")) {
        return None;
    }
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    let out = out.replace("%20", " ");
    let path = match out.strip_prefix("~/") {
        Some(rest) => home_dir().join(rest),
        None => PathBuf::from(out),
    };
    path.is_file().then_some(path)
}

/// Save a clipboard image (screenshot) to a temp PNG.
pub fn clipboard_image() -> Option<PathBuf> {
    let path = env::temp_dir().join(format!("paste-{}.png", txn_id()));
    let script = format!(
        "set f to open for access POSIX file \"{}\" with write permission\n\
         try\n write (the clipboard as «class PNGf») to f\n end try\n close access f",
        path.display()
    );
    let ok = Command::new("osascript")
        .args(["-e", &script])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if ok && size > 0 {
        Some(path)
    } else {
        let _ = fs::remove_file(&path);
        None
    }
}

fn mime_for(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn image_size(path: &std::path::Path) -> Option<(u64, u64)> {
    let out = Command::new("sips")
        .args(["-g", "pixelWidth", "-g", "pixelHeight"])
        .arg(path)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let num = |key: &str| {
        text.lines()
            .find(|l| l.contains(key))
            .and_then(|l| l.split_whitespace().last())
            .and_then(|n| n.parse().ok())
    };
    Some((num("pixelWidth")?, num("pixelHeight")?))
}

/// Upload a file and post it: images as `m.image`, the rest by type.
pub fn spawn_send_file(
    session: Arc<SessionContext>,
    room_id: String,
    path: PathBuf,
    tx: Sender<UiEvent>,
) {
    if !session.allow_file_upload() {
        let _ = tx.send(UiEvent::Status(WORK_CLIENT_DISK_ERR.into()));
        return;
    }
    thread::spawn(move || {
        if session.is_shutdown() {
            return;
        }
        let result = (|| -> Result<String, String> {
            let mut path = path;
            let mut mime = mime_for(&path);
            if mime == "image/heic" {
                let jpg = env::temp_dir().join(format!("send-{}.jpg", txn_id()));
                let ok = Command::new("sips")
                    .args(["-s", "format", "jpeg"])
                    .arg(&path)
                    .arg("--out")
                    .arg(&jpg)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok {
                    path = jpg;
                    mime = "image/jpeg";
                }
            }
            let bytes = fs::read(&path).map_err(|e| format!("read: {e}"))?;
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let upload_path = format!("/_matrix/media/v3/upload?filename={}", url_encode(&name));
            let resp = session.upload_bytes(&upload_path, mime, &bytes)?;
            let mxc = resp["content_uri"]
                .as_str()
                .ok_or("upload: no content_uri")?;
            let msgtype = match mime.split('/').next() {
                Some("image") => "m.image",
                Some("video") => "m.video",
                Some("audio") => "m.audio",
                _ => "m.file",
            };
            let mut info = json!({ "mimetype": mime, "size": bytes.len() });
            if msgtype == "m.image" {
                if let Some((w, h)) = image_size(&path) {
                    info["w"] = json!(w);
                    info["h"] = json!(h);
                }
            }
            let path_api = format!(
                "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
                url_encode(&room_id),
                txn_id()
            );
            session.api_put(
                &path_api,
                json!({ "msgtype": msgtype, "body": name, "url": mxc, "info": info }),
            )?;
            Ok(name)
        })();
        match result {
            Ok(name) => {
                let _ = tx.send(UiEvent::Status(format!("Sent {name}")));
                spawn_load_messages(session, room_id, tx);
            }
            Err(e) => {
                if !session.is_shutdown() {
                    let _ = tx.send(UiEvent::Error(e));
                }
            }
        }
    });
}

pub fn spawn_send_message(
    session: Arc<SessionContext>,
    room_id: String,
    text: String,
    tx: Sender<UiEvent>,
) {
    thread::spawn(move || {
        if session.is_shutdown() {
            return;
        }
        let path = format!(
            "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
            url_encode(&room_id),
            txn_id()
        );
        let body = json!({ "msgtype": "m.text", "body": text });
        match session.api_put(&path, body) {
            Ok(()) => spawn_load_messages(session, room_id, tx),
            Err(e) => {
                if !session.is_shutdown() {
                    let _ = tx.send(UiEvent::Error(format!("send: {e}")));
                }
            }
        }
    });
}

pub fn spawn_sync_loop(session: Arc<SessionContext>, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        let mut since: Option<String> = None;
        loop {
            if session.is_shutdown() {
                break;
            }
            let path = match &since {
                Some(s) => format!(
                    "/_matrix/client/v3/sync?timeout=10000&since={}",
                    url_encode(s)
                ),
                None => {
                    let filter = url_encode(
                        r#"{"room":{"timeline":{"limit":1,"types":["m.room.message"]}}}"#,
                    );
                    format!("/_matrix/client/v3/sync?timeout=0&filter={filter}")
                }
            };
            match session.api_get(&path) {
                Ok(val) => {
                    if session.is_shutdown() {
                        break;
                    }
                    let first = since.is_none();
                    if let Some(next) = val.get("next_batch").and_then(|v| v.as_str()) {
                        since = Some(next.to_string());
                    }
                    if let Some(invites) = val
                        .get("rooms")
                        .and_then(|r| r.get("invite"))
                        .and_then(|i| i.as_object())
                    {
                        let rids: Vec<String> = invites.keys().cloned().collect();
                        if !rids.is_empty() {
                            let sess2 = Arc::clone(&session);
                            let tx2 = tx.clone();
                            thread::spawn(move || {
                                let mut joined = 0usize;
                                for rid in rids {
                                    if sess2.is_shutdown() {
                                        break;
                                    }
                                    let jpath =
                                        format!("/_matrix/client/v3/join/{}", url_encode(&rid));
                                    if sess2.api_post(&jpath, json!({})).is_ok() {
                                        joined += 1;
                                        if joined.is_multiple_of(25) {
                                            spawn_load_rooms(Arc::clone(&sess2), tx2.clone());
                                        }
                                    }
                                }
                                if joined > 0 && !sess2.is_shutdown() {
                                    spawn_load_rooms(sess2, tx2);
                                }
                            });
                        }
                    }
                    if let Some(joined) = val
                        .get("rooms")
                        .and_then(|r| r.get("join"))
                        .and_then(|j| j.as_object())
                    {
                        if first {
                            let mut ts_map = HashMap::new();
                            for (rid, rdata) in joined {
                                if let Some(ts) = rdata
                                    .get("timeline")
                                    .and_then(|t| t.get("events"))
                                    .and_then(|e| e.as_array())
                                    .and_then(|a| {
                                        a.iter()
                                            .rev()
                                            .find(|ev| {
                                                ev.get("type").and_then(|t| t.as_str())
                                                    == Some("m.room.message")
                                            })
                                            .and_then(|ev| ev.get("origin_server_ts"))
                                            .and_then(|t| t.as_i64())
                                    })
                                {
                                    ts_map.insert(rid.clone(), ts);
                                }
                            }
                            if !ts_map.is_empty() {
                                let _ = tx.send(UiEvent::RoomTimestamps(ts_map));
                            }
                        } else {
                            let fallback_now = now_ms();
                            for (rid, rdata) in joined {
                                let Some(events) = rdata
                                    .get("timeline")
                                    .and_then(|t| t.get("events"))
                                    .and_then(|e| e.as_array())
                                else {
                                    continue;
                                };
                                let mut latest_ts: Option<i64> = None;
                                let mut unread_inc = 0usize;
                                for ev in events {
                                    if ev.get("type").and_then(|t| t.as_str())
                                        != Some("m.room.message")
                                    {
                                        continue;
                                    }
                                    let ts = ev
                                        .get("origin_server_ts")
                                        .and_then(|t| t.as_i64())
                                        .unwrap_or(fallback_now);
                                    latest_ts = Some(latest_ts.map_or(ts, |cur| cur.max(ts)));
                                    let sender =
                                        ev.get("sender").and_then(|s| s.as_str()).unwrap_or("");
                                    if !session.is_me(sender) {
                                        unread_inc += 1;
                                    }
                                }
                                if let Some(ts_ms) = latest_ts {
                                    let _ = tx.send(UiEvent::SyncRoomUpdated {
                                        room_id: rid.clone(),
                                        ts_ms,
                                        unread_inc,
                                    });
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    if session.is_shutdown() {
                        break;
                    }
                    thread::sleep(Duration::from_secs(5));
                }
            }
        }
    });
}

pub fn spawn_fetch_media(
    session: Arc<SessionContext>,
    ev: MsgEvent,
    then_open: bool,
    tx: Sender<UiEvent>,
) {
    if !session.allow_media_download() {
        let _ = tx.send(UiEvent::Status(WORK_CLIENT_DISK_ERR.into()));
        return;
    }
    thread::spawn(move || {
        if session.is_shutdown() {
            return;
        }
        let Some(mxc) = ev.url.as_deref() else {
            let _ = tx.send(UiEvent::Status("No media URL".into()));
            return;
        };
        let Some(rest) = mxc.strip_prefix("mxc://") else {
            return;
        };
        let Some((server, mid)) = rest.split_once('/') else {
            return;
        };
        let path = format!("/_matrix/client/v1/media/download/{server}/{mid}");
        match session.api_get_bytes(&path) {
            Ok(bytes) => {
                let dir = home_dir().join("Downloads/messenger");
                if let Err(e) = fs::create_dir_all(&dir) {
                    let _ = tx.send(UiEvent::Error(format!("mkdir: {e}")));
                    return;
                }
                let raw_name = if ev.body.is_empty() {
                    format!("{mid}.bin")
                } else {
                    ev.body.clone()
                };
                // The name comes from the sender: it must not leave the folder (".."), hide
                // itself (".x") or replace a file already saved there.
                let dest = crate::direct::media_file_name(&dir, &raw_name);
                let written = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dest)
                    .and_then(|mut f| std::io::Write::write_all(&mut f, &bytes));
                if let Err(e) = written {
                    let _ = tx.send(UiEvent::Error(format!("write: {e}")));
                    return;
                }
                crate::direct::mark_downloaded(&dest);
                if then_open && crate::direct::runs_when_opened(&dest) {
                    let _ = tx.send(UiEvent::Status(format!(
                        "Saved {}, not opened: this kind of file runs a program; open it \
                         yourself only if you trust the sender",
                        dest.display()
                    )));
                    return;
                }
                if then_open {
                    let _ = Command::new("open").arg(&dest).spawn();
                }
                let _ = tx.send(UiEvent::Status(format!("Saved {}", dest.display())));
            }
            Err(e) => {
                if !session.is_shutdown() {
                    let _ = tx.send(UiEvent::Error(format!("media: {e}")));
                }
            }
        }
    });
}

fn render_bmp_halfblocks(bmp: &[u8]) -> Option<Vec<Line<'static>>> {
    if bmp.len() < 54 || &bmp[0..2] != b"BM" {
        return None;
    }
    let off = u32::from_le_bytes(bmp[10..14].try_into().ok()?) as usize;
    let w = i32::from_le_bytes(bmp[18..22].try_into().ok()?);
    let h_raw = i32::from_le_bytes(bmp[22..26].try_into().ok()?);
    let bpp = u16::from_le_bytes(bmp[28..30].try_into().ok()?) as usize;
    if w <= 0 || h_raw == 0 || (bpp != 24 && bpp != 32) {
        return None;
    }
    let width = w as usize;
    let height = h_raw.unsigned_abs() as usize;
    let top_down = h_raw < 0;
    let bytes_pp = bpp / 8;
    // Sizes come from the file: checked, so a forged header cannot wrap past the length test.
    let stride = width.checked_mul(bytes_pp)?.div_ceil(4).checked_mul(4)?;
    if bmp.len() < off.checked_add(stride.checked_mul(height)?)? {
        return None;
    }

    let pixel = |x: usize, y: usize| -> (u8, u8, u8) {
        let row = if top_down { y } else { height - 1 - y };
        let i = off + row * stride + x * bytes_pp;
        (bmp[i + 2], bmp[i + 1], bmp[i])
    };

    let mut lines = Vec::with_capacity(height.div_ceil(2));
    let mut y = 0;
    while y < height {
        let mut spans = Vec::with_capacity(width + 1);
        spans.push(Span::raw("  "));
        for x in 0..width {
            let (r1, g1, b1) = pixel(x, y);
            let style = if y + 1 < height {
                let (r2, g2, b2) = pixel(x, y + 1);
                Style::default()
                    .fg(Color::Rgb(r1, g1, b1))
                    .bg(Color::Rgb(r2, g2, b2))
            } else {
                Style::default().fg(Color::Rgb(r1, g1, b1))
            };
            spans.push(Span::styled("▀", style));
        }
        lines.push(Line::from(spans));
        y += 2;
    }
    Some(lines)
}

pub fn spawn_fetch_thumb(session: Arc<SessionContext>, mxc: String, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        if session.is_shutdown() {
            return;
        }
        let Some(rest) = mxc.strip_prefix("mxc://") else {
            return;
        };
        let Some((server, mid)) = rest.split_once('/') else {
            return;
        };
        let thumb_path = format!(
            "/_matrix/client/v1/media/thumbnail/{server}/{mid}?width=96&height=96&method=scale"
        );
        let bytes = session.api_get_bytes(&thumb_path).or_else(|_| {
            let dl_path = format!("/_matrix/client/v1/media/download/{server}/{mid}");
            session.api_get_bytes(&dl_path)
        });
        let Ok(bytes) = bytes else {
            return;
        };
        let tag: String = mid
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(32)
            .collect();
        if let Some(lines) = thumb_lines(&session, &tag, bytes) {
            let _ = tx.send(UiEvent::ThumbReady { mxc, lines });
        }
    });
}

/// Largest image fetched only to draw its thumbnail.
const THUMB_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// A direct-mode image's thumbnail, from its https link; drawn like a Matrix one.
pub fn spawn_fetch_url_thumb(session: Arc<SessionContext>, url: String, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        use std::hash::{Hash, Hasher};
        use std::io::Read;
        if session.is_shutdown() || !crate::direct::allowed_media_url(&url) {
            return;
        }
        let Ok(resp) = crate::direct::media_agent(std::time::Duration::from_secs(30))
            .get(&url)
            .call()
        else {
            return;
        };
        let mut bytes = Vec::new();
        if resp
            .into_reader()
            .take(THUMB_MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > THUMB_MAX_BYTES
        {
            return;
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        url.hash(&mut h);
        let tag = format!("d{:016x}", h.finish());
        if let Some(lines) = thumb_lines(&session, &tag, bytes) {
            let _ = tx.send(UiEvent::ThumbReady { mxc: url, lines });
        }
    });
}

/// Half-block lines for an image: BMP is drawn in memory; anything else goes through
/// macOS `sips` via two temp files, never in work-client mode.
fn thumb_lines(session: &SessionContext, tag: &str, bytes: Vec<u8>) -> Option<Vec<Line<'static>>> {
    if let Some(lines) = render_bmp_halfblocks(&bytes) {
        return Some(lines);
    }
    if !session.allow_temp_thumb_convert() {
        return None;
    }
    let tmp = env::temp_dir();
    let in_path = tmp.join(format!("mthumb_{tag}.img"));
    let out_path = tmp.join(format!("mthumb_{tag}.bmp"));
    if fs::write(&in_path, bytes).is_err() {
        return None;
    }
    let ok = Command::new("sips")
        .args(["-s", "format", "bmp", "-Z", "32"])
        .arg(&in_path)
        .arg("--out")
        .arg(&out_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let bmp = if ok { fs::read(&out_path).ok() } else { None };
    let _ = fs::remove_file(&in_path);
    let _ = fs::remove_file(&out_path);
    bmp.and_then(|b| render_bmp_halfblocks(&b))
}

#[cfg(test)]
mod file_tests {
    #[test]
    fn a_bmp_header_with_huge_sizes_is_refused_not_trusted() {
        let mut bmp = vec![0u8; 64];
        bmp[0..2].copy_from_slice(b"BM");
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&i32::MAX.to_le_bytes());
        bmp[22..26].copy_from_slice(&i32::MIN.to_le_bytes());
        bmp[28..30].copy_from_slice(&32u16.to_le_bytes());
        assert!(super::render_bmp_halfblocks(&bmp).is_none());
    }

    use super::as_file_path;

    #[test]
    fn dragged_paths() {
        let d = std::env::temp_dir().join("a b.png");
        std::fs::write(&d, b"x").unwrap();
        let p = d.display().to_string();
        assert_eq!(as_file_path(&p.replace(' ', "\\ ")), Some(d.clone()));
        assert_eq!(as_file_path(&format!("'{p}' ")), Some(d.clone()));
        assert_eq!(as_file_path("/nope/x.png"), None);
        assert_eq!(as_file_path("hello"), None);
    }
}

#[cfg(test)]
mod search_tests {
    use super::search_form;

    #[test]
    fn marks_count_only_when_typed() {
        let finds =
            |typed: &str, name: &str| search_form(typed, name).contains(&typed.to_lowercase());
        assert!(finds("lan", "Lân") && finds("lan", "Lan"));
        assert!(finds("Lân", "Lân") && !finds("lân", "Lan"));
        assert!(finds("da nang", "Team Đà Nẵng") && finds("Đà", "Team Đà Nẵng"));
        assert!(
            !finds("đa", "Team Đà Nẵng"),
            "đa and đà differ once marks are typed"
        );
    }
}
