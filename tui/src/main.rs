use chrono::{Local, TimeZone};
use crossterm::{
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, List, ListItem, ListState, Padding, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Wrap,
    },
    Frame, Terminal, TerminalOptions, Viewport,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    path::PathBuf,
    process::Command,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const HS: &str = "http://127.0.0.1:8008";
const ME: &str = "@me:localhost";

#[derive(Clone, Debug)]
struct Room {
    id: String,
    name: String,
    last_ts: i64,
    /// "messenger", "imessage", or "other" (from bridge ghost members).
    source: &'static str,
}

/// Classify a room by the bridge ghost users in it.
fn room_source(token: &str, room_id: &str) -> &'static str {
    let path = format!("/_matrix/client/v3/rooms/{}/members", url_encode(room_id));
    let Ok(val) = api_get(token, &path) else {
        return "other";
    };
    let Some(chunk) = val.get("chunk").and_then(|c| c.as_array()) else {
        return "other";
    };
    for m in chunk {
        let key = m.get("state_key").and_then(|s| s.as_str()).unwrap_or("");
        if key.starts_with("@imessage_") {
            return "imessage";
        }
        if key.starts_with("@facebook_") || key.starts_with("@facebookbot") {
            return "messenger";
        }
    }
    "other"
}

#[derive(Clone, Debug)]
struct MsgEvent {
    sender: String,
    ts_ms: i64,
    msgtype: String,
    body: String,
    url: Option<String>,
}

enum UiEvent {
    RoomsLoaded(Vec<Room>),
    RoomTimestamps(HashMap<String, i64>),
    MessagesLoaded { room_id: String, events: Vec<MsgEvent> },
    MembersLoaded(HashMap<String, String>),
    SyncRoomUpdated { room_id: String, ts_ms: i64, unread_inc: usize },
    ThumbReady { mxc: String, lines: Vec<Line<'static>> },
    Status(String),
    MetaState(String),
    Error(String),
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Focus {
    Chats,
    Search,
    Input,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum UiExit {
    Quit,
    SwitchMode,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FrecencyEntry {
    sends: u32,
    opens: u32,
    last_interacted_ms: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn frecency_path() -> PathBuf {
    home_dir().join("Library/Application Support/messenger-tui/frecency.json")
}

fn load_frecency() -> HashMap<String, FrecencyEntry> {
    let Ok(raw) = fs::read_to_string(frecency_path()) else {
        return HashMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_frecency(map: &HashMap<String, FrecencyEntry>) {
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

fn frecency_score(room: &Room, entry: Option<&FrecencyEntry>, now: i64) -> f64 {
    let msg_recency = time_decay(room.last_ts, now, 3.0) * 2.0;
    let Some(e) = entry else {
        return msg_recency;
    };
    let send_score = (e.sends as f64).ln_1p() * time_decay(e.last_interacted_ms, now, 14.0) * 3.0;
    let open_score = (e.opens as f64).ln_1p() * time_decay(e.last_interacted_ms, now, 7.0) * 1.0;
    send_score + open_score + msg_recency
}

#[derive(Deserialize)]
struct SessionFile {
    access_token: String,
}

fn home_dir() -> PathBuf {
    PathBuf::from(env::var("HOME").unwrap_or_else(|_| ".".into()))
}

fn load_token() -> io::Result<String> {
    let path = home_dir().join("Library/Application Support/iamb/profiles/messenger/session.json");
    let raw = fs::read_to_string(&path).map_err(|e| {
        io::Error::new(e.kind(), format!("failed to read {}: {e}", path.display()))
    })?;
    let parsed: SessionFile = serde_json::from_str(&raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(parsed.access_token)
}

fn url_encode(s: &str) -> String {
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

fn api_get(token: &str, path: &str) -> Result<Value, String> {
    let url = format!("{HS}{path}");
    let resp = ureq::get(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .timeout(Duration::from_secs(30))
        .call()
        .map_err(|e| e.to_string())?;
    resp.into_json::<Value>().map_err(|e| e.to_string())
}

fn api_get_bytes(token: &str, path: &str) -> Result<Vec<u8>, String> {
    let url = format!("{HS}{path}");
    let resp = ureq::get(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .timeout(Duration::from_secs(30))
        .call()
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}

fn api_put(token: &str, path: &str, body: Value) -> Result<(), String> {
    let url = format!("{HS}{path}");
    ureq::put(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .timeout(Duration::from_secs(15))
        .send_json(body)
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn api_post(token: &str, path: &str, body: Value) -> Result<(), String> {
    let url = format!("{HS}{path}");
    ureq::post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .timeout(Duration::from_secs(15))
        .send_json(body)
        .map_err(|e| e.to_string())?;
    Ok(())
}

const LOGIN_BOT: &str = "@facebookbot:localhost";

fn login_room_file() -> PathBuf {
    home_dir().join("Library/Application Support/iamb/profiles/messenger/login_room_id")
}

fn api_json(method: &str, token: &str, path: &str, body: Value) -> Result<Value, String> {
    let url = format!("{HS}{path}");
    let req = match method {
        "PUT" => ureq::put(&url),
        _ => ureq::post(&url),
    };
    req.set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .timeout(Duration::from_secs(15))
        .send_json(body)
        .map_err(|e| e.to_string())?
        .into_json::<Value>()
        .map_err(|e| e.to_string())
}

/// Returns the DM room with the Facebook bot, creating it on first use.
fn login_room(token: &str) -> Result<String, String> {
    let file = login_room_file();
    if let Ok(id) = fs::read_to_string(&file) {
        let id = id.trim().to_string();
        if !id.is_empty() {
            return Ok(id);
        }
    }
    let v = api_json(
        "POST",
        token,
        "/_matrix/client/v3/createRoom",
        json!({
            "is_direct": true,
            "preset": "trusted_private_chat",
            "invite": [LOGIN_BOT],
            "name": "Messenger login"
        }),
    )?;
    let id = v["room_id"].as_str().ok_or("createRoom: no room_id")?.to_string();
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    fs::write(&file, &id).map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_secs(3));
    Ok(id)
}

fn txn_id() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn latest_bot_reply(token: &str, room: &str) -> Option<String> {
    let path = format!("/_matrix/client/v3/rooms/{}/messages?dir=b&limit=6", url_encode(room));
    let v = api_get(token, &path).ok()?;
    v["chunk"]
        .as_array()?
        .iter()
        .find(|e| e["sender"] == LOGIN_BOT && e["type"] == "m.room.message")
        .and_then(|e| e["content"]["body"].as_str())
        .map(|s| s.replace('\n', " "))
}

/// Messenger bridge login state from the provisioning API:
/// "CONNECTED", "BAD_CREDENTIALS", "NONE", "OFFLINE", or "NO_CONFIG".
fn meta_login_state() -> String {
    let Some(secret) = meta_provision_secret() else {
        return "NO_CONFIG".into();
    };
    let url = "http://127.0.0.1:29319/_matrix/provision/v3/whoami?user_id=%40me%3Alocalhost";
    let resp = ureq::get(url)
        .set("Authorization", &format!("Bearer {secret}"))
        .timeout(Duration::from_secs(5))
        .call();
    let v: Value = match resp {
        Ok(r) => match r.into_json() {
            Ok(v) => v,
            Err(_) => return "OFFLINE".into(),
        },
        Err(_) => return "OFFLINE".into(),
    };
    let logins = v["logins"].as_array().cloned().unwrap_or_default();
    if logins.iter().any(|l| l["state_event"] == "CONNECTED") {
        return "CONNECTED".into();
    }
    logins
        .first()
        .and_then(|l| l["state_event"].as_str())
        .unwrap_or("NONE")
        .to_string()
}

fn meta_provision_secret() -> Option<String> {
    let cfg = home_dir().join("Documents/Github/aio-messenger-cli/bridge/meta/config.yaml");
    let text = fs::read_to_string(cfg).ok()?;
    text.lines().find_map(|line| {
        let v = line.trim().strip_prefix("shared_secret:")?.trim().trim_matches('"').to_string();
        (!v.is_empty() && v != "generate" && v != "null").then_some(v)
    })
}

/// Warning text shown in the status bar when Messenger needs attention.
fn meta_banner(state: &str) -> Option<&'static str> {
    match state {
        "CONNECTED" | "CHECKING" | "NO_CONFIG" => None,
        "OFFLINE" => Some("Messenger bridge offline (start ./aio-messenger)"),
        _ => Some("Messenger not logged in: type /login"),
    }
}

fn spawn_meta_check(tx: Sender<UiEvent>) {
    thread::spawn(move || loop {
        let _ = tx.send(UiEvent::MetaState(meta_login_state()));
        thread::sleep(Duration::from_secs(60));
    });
}

/// Cookies the bridge needs; checked locally so errors are clear.
const FB_REQUIRED: [&str; 3] = ["c_user", "xs", "datr"];

/// Pull the cookie string out of a pasted cURL / cookie header / JSON and
/// return it as a JSON object, or an error naming what is missing.
fn extract_fb_cookies(raw: &str) -> Result<Value, String> {
    let raw = raw.replace("\\\n", " ").replace(['\r', '\n'], " ");
    let raw = raw.trim();
    let mut map = serde_json::Map::new();
    if raw.starts_with('{') {
        let v: Value = serde_json::from_str(raw).map_err(|e| format!("bad JSON: {e}"))?;
        map = v.as_object().cloned().ok_or("JSON is not an object")?;
    } else {
        let lower = raw.to_lowercase();
        // cURL: -b '...' / --cookie '...' / -H 'cookie: ...'
        let header = ["-b $'", "-b '", "-b \"", "--cookie '", "--cookie \"", "cookie: "]
            .iter()
            .find_map(|m| lower.find(m).map(|i| (i + m.len(), m.chars().last().unwrap())))
            .map(|(i, q)| {
                let rest = &raw[i..];
                let stop = if q == ' ' { ['\'', '"'] } else { [q, q] };
                rest.split(|c| stop.contains(&c)).next().unwrap_or("")
            })
            .unwrap_or(raw);
        for part in header.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                map.insert(k.trim().to_string(), Value::String(v.trim().to_string()));
            }
        }
    }
    let missing: Vec<&str> = FB_REQUIRED.iter().copied().filter(|k| !map.contains_key(*k)).collect();
    if !missing.is_empty() {
        return Err(format!(
            "clipboard lacks {} — copy a messenger.com request as cURL (DevTools › Network), then /login",
            missing.join(" ")
        ));
    }
    Ok(Value::Object(map))
}

fn read_clipboard() -> String {
    std::process::Command::new("pbpaste")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn clear_clipboard() {
    use std::io::Write;
    if let Ok(mut c) = std::process::Command::new("pbcopy").stdin(std::process::Stdio::piped()).spawn() {
        if let Some(mut i) = c.stdin.take() {
            let _ = i.write_all(b"");
        }
        let _ = c.wait();
    }
}

/// One-step login: `None` reads cookies from the clipboard, `Some(text)` uses
/// pasted text. Starts the cookie flow, sends only the cookies, redacts them.
fn spawn_login(token: String, cookies: Option<String>, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        let from_clipboard = cookies.is_none();
        let result = (|| -> Result<String, String> {
            let raw = cookies.unwrap_or_else(read_clipboard);
            let jar = extract_fb_cookies(&raw)?;
            // Cookies only work on the site they came from.
            let flow = if raw.contains("messenger.com") { "messenger" } else { "facebook" };
            let room = login_room(&token)?;
            let send = |text: String| -> Result<String, String> {
                let path = format!(
                    "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
                    url_encode(&room),
                    txn_id()
                );
                let sent = api_json("PUT", &token, &path, json!({ "msgtype": "m.text", "body": text }))?;
                Ok(sent["event_id"].as_str().ok_or("send: no event_id")?.to_string())
            };
            // Drop any half-finished login, else cookies go to the old flow.
            send("!fb cancel".into())?;
            thread::sleep(Duration::from_secs(1));
            send(format!("!fb login {flow}"))?;
            thread::sleep(Duration::from_secs(2));
            let event_id = send(format!("!fb {jar}"))?;
            let path = format!(
                "/_matrix/client/v3/rooms/{}/redact/{}/{}",
                url_encode(&room),
                url_encode(&event_id),
                txn_id()
            );
            api_json("PUT", &token, &path, json!({ "reason": "login cookies" }))?;
            if from_clipboard {
                clear_clipboard();
            }
            thread::sleep(Duration::from_secs(4));
            Ok(latest_bot_reply(&token, &room).unwrap_or_else(|| "sent, waiting for bot".into()))
        })();
        let _ = tx.send(match result {
            Ok(s) => UiEvent::Status(format!("Login: {s}")),
            Err(e) => UiEvent::Error(format!("login: {e}")),
        });
    });
}

fn is_encrypted_room(token: &str, room_id: &str) -> bool {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/state/m.room.encryption",
        url_encode(room_id)
    );
    api_get(token, &path).is_ok()
}

fn room_name(token: &str, room_id: &str) -> Option<String> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/state/m.room.name",
        url_encode(room_id)
    );
    api_get(token, &path)
        .ok()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(String::from))
        .filter(|s| !s.is_empty())
}

fn fold_vi(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ả' | 'ã' | 'ạ' | 'ă' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' | 'â' | 'ấ'
            | 'ầ' | 'ẩ' | 'ẫ' | 'ậ' => 'a',
            'đ' => 'd',
            'é' | 'è' | 'ẻ' | 'ẽ' | 'ẹ' | 'ê' | 'ế' | 'ề' | 'ể' | 'ễ' | 'ệ' => 'e',
            'í' | 'ì' | 'ỉ' | 'ĩ' | 'ị' => 'i',
            'ó' | 'ò' | 'ỏ' | 'õ' | 'ọ' | 'ô' | 'ố' | 'ồ' | 'ổ' | 'ỗ' | 'ộ' | 'ơ' | 'ớ'
            | 'ờ' | 'ở' | 'ỡ' | 'ợ' => 'o',
            'ú' | 'ù' | 'ủ' | 'ũ' | 'ụ' | 'ư' | 'ứ' | 'ừ' | 'ử' | 'ữ' | 'ự' => 'u',
            'ý' | 'ỳ' | 'ỷ' | 'ỹ' | 'ỵ' => 'y',
            _ => c,
        })
        .collect()
}

fn sender_label(sender: &str, member_names: &HashMap<String, String>) -> String {
    if sender == ME {
        return "me".to_string();
    }
    if let Some(name) = member_names.get(sender) {
        if !name.is_empty() {
            return name.clone();
        }
    }
    let local = sender.split(':').next().unwrap_or(sender).trim_start_matches('@');
    local.replacen("facebook_", "fb ", 1)
}

fn format_rel_time(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(ts_ms);
    let secs = ((now_ms - ts_ms) / 1000).max(0);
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

fn sender_color(sender: &str) -> Color {
    if sender == ME {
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

fn spawn_load_rooms(token: String, tx: Sender<UiEvent>) {
    thread::spawn(move || match api_get(&token, "/_matrix/client/v3/joined_rooms") {
        Ok(val) => {
            let ids = val
                .get("joined_rooms")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut rooms: Vec<Room> = ids
                .into_iter()
                .filter_map(|v| v.as_str().map(String::from))
                .filter(|id| !is_encrypted_room(&token, id))
                .map(|id| {
                    let name = room_name(&token, &id).unwrap_or_else(|| "(unnamed room)".to_string());
                    let source = room_source(&token, &id);
                    Room { id, name, last_ts: 0, source }
                })
                .collect();
            rooms.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            let _ = tx.send(UiEvent::RoomsLoaded(rooms));
        }
        Err(e) => {
            let _ = tx.send(UiEvent::Error(format!("rooms: {e}")));
        }
    });
}

fn spawn_load_messages(token: String, room_id: String, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/messages?dir=b&limit=60",
            url_encode(&room_id)
        );
        match api_get(&token, &path) {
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
                let _ = tx.send(UiEvent::MessagesLoaded { room_id: room_id.clone(), events });

                let mpath = format!("/_matrix/client/v3/rooms/{}/members", url_encode(&room_id));
                if let Ok(mval) = api_get(&token, &mpath) {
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
                let _ = tx.send(UiEvent::Error(format!("messages: {e}")));
            }
        }
    });
}

/// A pasted/dragged path (`'/a b.png'`, `/a\ b.png`, `~/x.png`, `file://…`)
/// that points at an existing file.
fn as_file_path(s: &str) -> Option<PathBuf> {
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
fn clipboard_image() -> Option<PathBuf> {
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
fn spawn_send_file(token: String, room_id: String, path: PathBuf, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        let result = (|| -> Result<String, String> {
            let mut path = path;
            let mut mime = mime_for(&path);
            // Messenger can't show HEIC; convert iPhone photos to JPEG.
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
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let url = format!("{HS}/_matrix/media/v3/upload?filename={}", url_encode(&name));
            let resp: Value = ureq::post(&url)
                .set("Authorization", &format!("Bearer {token}"))
                .set("Content-Type", mime)
                .timeout(Duration::from_secs(120))
                .send_bytes(&bytes)
                .map_err(|e| format!("upload: {e}"))?
                .into_json()
                .map_err(|e| e.to_string())?;
            let mxc = resp["content_uri"].as_str().ok_or("upload: no content_uri")?;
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
            api_put(
                &token,
                &path_api,
                json!({ "msgtype": msgtype, "body": name, "url": mxc, "info": info }),
            )?;
            Ok(name)
        })();
        match result {
            Ok(name) => {
                let _ = tx.send(UiEvent::Status(format!("Sent {name}")));
                spawn_load_messages(token, room_id, tx);
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Error(e));
            }
        }
    });
}

fn spawn_send_message(token: String, room_id: String, text: String, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        let txn = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = format!(
            "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
            url_encode(&room_id),
            txn
        );
        let body = json!({ "msgtype": "m.text", "body": text });
        match api_put(&token, &path, body) {
            Ok(()) => spawn_load_messages(token, room_id, tx),
            Err(e) => {
                let _ = tx.send(UiEvent::Error(format!("send: {e}")));
            }
        }
    });
}

fn spawn_sync_loop(token: String, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        let mut since: Option<String> = None;
        loop {
            let path = match &since {
                Some(s) => format!("/_matrix/client/v3/sync?timeout=10000&since={}", url_encode(s)),
                None => {
                    let filter =
                        url_encode(r#"{"room":{"timeline":{"limit":1,"types":["m.room.message"]}}}"#);
                    format!("/_matrix/client/v3/sync?timeout=0&filter={filter}")
                }
            };
            match api_get(&token, &path) {
                Ok(val) => {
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
                            let tok = token.clone();
                            let tx2 = tx.clone();
                            thread::spawn(move || {
                                let mut joined = 0usize;
                                for rid in rids {
                                    let jpath = format!("/_matrix/client/v3/join/{}", url_encode(&rid));
                                    if api_post(&tok, &jpath, json!({})).is_ok() {
                                        joined += 1;
                                        if joined % 25 == 0 {
                                            spawn_load_rooms(tok.clone(), tx2.clone());
                                        }
                                    }
                                }
                                if joined > 0 {
                                    spawn_load_rooms(tok, tx2);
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
                                    if ev.get("sender").and_then(|s| s.as_str()) != Some(ME) {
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
                Err(_) => thread::sleep(Duration::from_secs(5)),
            }
        }
    });
}

fn spawn_fetch_media(token: String, ev: MsgEvent, then_open: bool, tx: Sender<UiEvent>) {
    thread::spawn(move || {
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
        match api_get_bytes(&token, &path) {
            Ok(bytes) => {
                let dir = home_dir().join("Downloads/messenger");
                if let Err(e) = fs::create_dir_all(&dir) {
                    let _ = tx.send(UiEvent::Error(format!("mkdir: {e}")));
                    return;
                }
                let raw_name = if ev.body.is_empty() {
                    format!("{mid}.bin")
                } else {
                    ev.body.replace('/', "_")
                };
                let dest = dir.join(raw_name);
                if let Err(e) = fs::write(&dest, bytes) {
                    let _ = tx.send(UiEvent::Error(format!("write: {e}")));
                    return;
                }
                if then_open {
                    let _ = Command::new("open").arg(&dest).spawn();
                }
                let _ = tx.send(UiEvent::Status(format!("Saved {}", dest.display())));
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Error(format!("media: {e}")));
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
    let stride = (width * bytes_pp).div_ceil(4) * 4;
    if bmp.len() < off + stride * height {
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

fn spawn_fetch_thumb(token: String, mxc: String, tx: Sender<UiEvent>) {
    thread::spawn(move || {
        let Some(rest) = mxc.strip_prefix("mxc://") else {
            return;
        };
        let Some((server, mid)) = rest.split_once('/') else {
            return;
        };
        let thumb_path =
            format!("/_matrix/client/v1/media/thumbnail/{server}/{mid}?width=96&height=96&method=scale");
        let bytes = api_get_bytes(&token, &thumb_path).or_else(|_| {
            let dl_path = format!("/_matrix/client/v1/media/download/{server}/{mid}");
            api_get_bytes(&token, &dl_path)
        });
        let Ok(bytes) = bytes else {
            return;
        };

        let tag: String = mid
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(32)
            .collect();
        let tmp = env::temp_dir();
        let in_path = tmp.join(format!("mthumb_{tag}.img"));
        let out_path = tmp.join(format!("mthumb_{tag}.bmp"));
        if fs::write(&in_path, bytes).is_err() {
            return;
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

        if let Some(lines) = bmp.and_then(|b| render_bmp_halfblocks(&b)) {
            let _ = tx.send(UiEvent::ThumbReady { mxc, lines });
        }
    });
}

struct App {
    token: String,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,
    rooms: Vec<Room>,
    list_state: ListState,
    current_room: Option<String>,
    messages: HashMap<String, Vec<MsgEvent>>,
    member_names: HashMap<String, String>,
    thumbs: HashMap<String, Vec<Line<'static>>>,
    thumb_pending: HashSet<String>,
    unread: HashMap<String, usize>,
    frecency: HashMap<String, FrecencyEntry>,
    show_sidebar: bool,
    initial_chat: Option<String>,
    focus: Focus,
    filter: String,
    /// 0 = all, 1 = messenger only, 2 = imessage only (cycled with Ctrl+T).
    source_filter: u8,
    /// True while the input box is collecting Messenger login cookies (masked).
    login_mode: bool,
    /// Messenger bridge login state (see `meta_login_state`).
    meta_state: String,
    input: String,
    cursor_byte: usize,
    scroll_from_bottom: u16,
    status: String,
}

impl App {
    fn new(token: String, zen: bool, initial_chat: Option<String>) -> Self {
        let (tx, rx) = mpsc::channel();
        spawn_load_rooms(token.clone(), tx.clone());
        spawn_sync_loop(token.clone(), tx.clone());
        spawn_meta_check(tx.clone());
        Self {
            token,
            tx,
            rx,
            rooms: Vec::new(),
            list_state: ListState::default(),
            current_room: None,
            messages: HashMap::new(),
            member_names: HashMap::new(),
            thumbs: HashMap::new(),
            thumb_pending: HashSet::new(),
            unread: HashMap::new(),
            frecency: load_frecency(),
            show_sidebar: !zen,
            initial_chat,
            focus: if zen { Focus::Input } else { Focus::Chats },
            filter: String::new(),
            source_filter: 0,
            login_mode: false,
            meta_state: "CHECKING".into(),
            input: String::new(),
            cursor_byte: 0,
            scroll_from_bottom: 0,
            status: "Loading chats…".into(),
        }
    }

    fn source_allowed(&self, r: &Room) -> bool {
        match self.source_filter {
            1 => r.source == "messenger",
            2 => r.source == "imessage",
            _ => true,
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.rooms.len())
                .filter(|&i| self.source_allowed(&self.rooms[i]))
                .collect();
        }
        let q = fold_vi(&self.filter);
        let mut prefix = Vec::new();
        let mut substr = Vec::new();
        for (i, r) in self.rooms.iter().enumerate() {
            if !self.source_allowed(r) {
                continue;
            }
            let name = fold_vi(&r.name);
            if name.starts_with(&q) {
                prefix.push(i);
            } else if name.contains(&q) {
                substr.push(i);
            }
        }
        prefix.extend(substr);
        prefix
    }

    fn selected_room(&self) -> Option<&Room> {
        let vis = self.visible_indices();
        self.list_state
            .selected()
            .and_then(|i| vis.get(i))
            .and_then(|&ri| self.rooms.get(ri))
    }

    fn select_index(&mut self, idx: usize) {
        let vis = self.visible_indices();
        if vis.is_empty() {
            self.list_state.select(None);
            return;
        }
        let idx = idx.min(vis.len() - 1);
        self.list_state.select(Some(idx));
        let rid = self.rooms[vis[idx]].id.clone();
        self.current_room = Some(rid.clone());
        self.scroll_from_bottom = 0;
        spawn_load_messages(self.token.clone(), rid, self.tx.clone());
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.visible_indices().len();
        if len == 0 {
            return;
        }
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, (len - 1) as isize) as usize;
        if Some(next) != self.list_state.selected() {
            self.select_index(next);
        }
    }

    /// Send the input: `/paste` sends the clipboard image, `/send <path>` or a
    /// dragged-in file path sends that file, anything else is text.
    fn submit(&mut self, msg: String) {
        let Some(rid) = self.current_room.clone() else {
            return;
        };
        let file = if msg == "/paste" || msg == "/p" {
            match clipboard_image() {
                Some(p) => p,
                None => {
                    self.status = "Clipboard has no image".into();
                    return;
                }
            }
        } else if let Some(rest) = msg.strip_prefix("/send ") {
            match as_file_path(rest) {
                Some(p) => p,
                None => {
                    self.status = format!("No such file: {}", rest.trim());
                    return;
                }
            }
        } else if let Some(p) = as_file_path(&msg) {
            p
        } else {
            self.record_send(&rid);
            spawn_send_message(self.token.clone(), rid, msg, self.tx.clone());
            return;
        };
        self.record_send(&rid);
        self.status = format!("Uploading {}…", file.file_name().unwrap_or_default().to_string_lossy());
        spawn_send_file(self.token.clone(), rid, file, self.tx.clone());
    }

    fn record_send(&mut self, room_id: &str) {
        let entry = self.frecency.entry(room_id.to_string()).or_default();
        entry.sends = entry.sends.saturating_add(1);
        entry.last_interacted_ms = now_ms();
        save_frecency(&self.frecency);
        self.sort_rooms();
    }

    fn record_open(&mut self, room_id: &str) {
        let entry = self.frecency.entry(room_id.to_string()).or_default();
        entry.opens = entry.opens.saturating_add(1);
        entry.last_interacted_ms = entry.last_interacted_ms.max(now_ms());
        save_frecency(&self.frecency);
        self.sort_rooms();
    }

    fn seed_frecency_from_history(&mut self, room_id: &str, events: &[MsgEvent]) {
        if self.frecency.contains_key(room_id) {
            return;
        }
        let my_msgs: Vec<&MsgEvent> = events.iter().filter(|e| e.sender == ME).collect();
        if my_msgs.is_empty() {
            return;
        }
        let last_ts = my_msgs.iter().map(|e| e.ts_ms).max().unwrap_or(0);
        self.frecency.insert(
            room_id.to_string(),
            FrecencyEntry {
                sends: my_msgs.len() as u32,
                opens: 1,
                last_interacted_ms: last_ts,
            },
        );
        save_frecency(&self.frecency);
    }

    fn sort_rooms(&mut self) {
        let now = now_ms();
        let frecency = &self.frecency;
        let unread = &self.unread;
        self.rooms.sort_by(|a, b| {
            let ua = unread.get(&a.id).copied().unwrap_or(0) > 0;
            let ub = unread.get(&b.id).copied().unwrap_or(0) > 0;
            let sa = frecency_score(a, frecency.get(&a.id), now);
            let sb = frecency_score(b, frecency.get(&b.id), now);
            ub.cmp(&ua)
                .then_with(|| sb.total_cmp(&sa))
                .then_with(|| b.last_ts.cmp(&a.last_ts))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        if let Some(cur) = &self.current_room {
            let vis = self.visible_indices();
            if let Some(pos) = vis.iter().position(|&ri| self.rooms[ri].id == *cur) {
                self.list_state.select(Some(pos));
            }
        }
    }

    fn latest_media(&self, images_only: bool) -> Option<MsgEvent> {
        let rid = self.current_room.as_ref()?;
        let evs = self.messages.get(rid)?;
        evs.iter()
            .rev()
            .find(|e| {
                if images_only {
                    e.msgtype == "m.image"
                } else {
                    matches!(
                        e.msgtype.as_str(),
                        "m.image" | "m.file" | "m.video" | "m.audio"
                    )
                }
            })
            .cloned()
    }

    fn handle_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                UiEvent::RoomsLoaded(mut rooms) => {
                    let had_current = self.current_room.clone();
                    let old_ts: HashMap<String, i64> =
                        self.rooms.iter().map(|r| (r.id.clone(), r.last_ts)).collect();
                    for r in &mut rooms {
                        if let Some(&ts) = old_ts.get(&r.id) {
                            r.last_ts = ts;
                        }
                    }
                    self.rooms = rooms;
                    self.sort_rooms();
                    if self.rooms.is_empty() {
                        self.status = "No chats found".into();
                    } else {
                        self.status = format!("{} chats", self.rooms.len());
                        if let Some(q) = self.initial_chat.take() {
                            let needle = fold_vi(&q);
                            let vis = self.visible_indices();
                            let matched = vis
                                .iter()
                                .position(|&ri| fold_vi(&self.rooms[ri].name).contains(&needle))
                                .unwrap_or(0);
                            self.select_index(matched);
                            self.focus = Focus::Input;
                        } else {
                            let idx = had_current
                                .and_then(|id| {
                                    self.visible_indices()
                                        .iter()
                                        .position(|&ri| self.rooms[ri].id == id)
                                })
                                .unwrap_or(0);
                            self.select_index(idx);
                        }
                    }
                }
                UiEvent::RoomTimestamps(ts_map) => {
                    for r in &mut self.rooms {
                        if let Some(&ts) = ts_map.get(&r.id) {
                            if ts > r.last_ts {
                                r.last_ts = ts;
                            }
                        }
                    }
                    self.sort_rooms();
                }
                UiEvent::MessagesLoaded { room_id, events } => {
                    let latest = events.last().map(|e| e.ts_ms).unwrap_or(0);
                    if let Some(r) = self.rooms.iter_mut().find(|r| r.id == room_id) {
                        if latest > r.last_ts {
                            r.last_ts = latest;
                        }
                    }
                    for ev in &events {
                        if ev.msgtype == "m.image" {
                            if let Some(mxc) = &ev.url {
                                if !self.thumbs.contains_key(mxc)
                                    && self.thumb_pending.insert(mxc.clone())
                                {
                                    spawn_fetch_thumb(
                                        self.token.clone(),
                                        mxc.clone(),
                                        self.tx.clone(),
                                    );
                                }
                            }
                        }
                    }
                    self.seed_frecency_from_history(&room_id, &events);
                    self.messages.insert(room_id.clone(), events);
                    if self.current_room.as_deref() == Some(&room_id) {
                        self.scroll_from_bottom = 0;
                    }
                    self.sort_rooms();
                }
                UiEvent::MembersLoaded(names) => {
                    self.member_names.extend(names);
                }
                UiEvent::ThumbReady { mxc, lines } => {
                    self.thumb_pending.remove(&mxc);
                    self.thumbs.insert(mxc, lines);
                }
                UiEvent::SyncRoomUpdated {
                    room_id,
                    ts_ms,
                    unread_inc,
                } => {
                    if let Some(r) = self.rooms.iter_mut().find(|r| r.id == room_id) {
                        if ts_ms > r.last_ts {
                            r.last_ts = ts_ms;
                        }
                    }
                    if self.current_room.as_deref() == Some(&room_id) {
                        spawn_load_messages(self.token.clone(), room_id, self.tx.clone());
                    } else if unread_inc > 0 {
                        *self.unread.entry(room_id).or_insert(0) += unread_inc;
                    }
                    self.sort_rooms();
                }
                UiEvent::Status(s) => self.status = s,
                UiEvent::MetaState(s) => self.meta_state = s,
                UiEvent::Error(e) => self.status = format!("Error: {e}"),
            }
        }
    }

    /// Pasted text goes into the input box as one line; newlines become spaces.
    fn handle_paste(&mut self, text: &str) {
        let flat = text
            .replace("\\\r\n", " ")
            .replace("\\\n", " ")
            .replace(|c| c == '\r' || c == '\n', " ");
        for c in flat.chars() {
            self.insert_char(c);
        }
    }

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor_byte, c);
        self.cursor_byte += c.len_utf8();
    }

    fn backspace(&mut self) {
        if self.cursor_byte == 0 {
            return;
        }
        let prev = self.input[..self.cursor_byte]
            .char_indices()
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.input.drain(prev..self.cursor_byte);
        self.cursor_byte = prev;
    }

    fn move_cursor_left(&mut self) {
        if self.cursor_byte == 0 {
            return;
        }
        self.cursor_byte = self.input[..self.cursor_byte]
            .char_indices()
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0);
    }

    fn move_cursor_right(&mut self) {
        if self.cursor_byte >= self.input.len() {
            return;
        }
        if let Some(c) = self.input[self.cursor_byte..].chars().next() {
            self.cursor_byte += c.len_utf8();
        }
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(1)])
        .split(f.area());

    let chat_area = if app.show_sidebar {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(30), Constraint::Min(30)])
            .split(root[0]);
        draw_chats(f, app, cols[0]);
        cols[1]
    } else {
        root[0]
    };

    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(3)])
        .split(chat_area);

    draw_messages(f, app, right[0]);
    draw_input(f, app, right[1]);
    draw_status(f, app, root[1]);
}

fn border_style(active: bool) -> Style {
    if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn draw_chats(f: &mut Frame, app: &mut App, area: Rect) {
    let vis = app.visible_indices();
    let inner_w = area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = vis
        .iter()
        .map(|&ri| {
            let r = &app.rooms[ri];
            let count = app.unread.get(&r.id).copied().unwrap_or(0);
            let is_cur = app.current_room.as_deref() == Some(r.id.as_str());
            let prefix = if is_cur {
                "▸ "
            } else if count > 0 {
                "● "
            } else {
                "  "
            };
            let prefix_style = if is_cur {
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Cyan)
            };
            let style = if count > 0 {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else if is_cur {
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let count_str = if count > 0 { format!(" ({count})") } else { String::new() };
            let rel = format_rel_time(r.last_ts);
            let rel_str = if rel.is_empty() { String::new() } else { format!(" · {rel}") };
            let used = 2 + count_str.chars().count() + rel_str.chars().count();
            let name_max = inner_w.saturating_sub(used).max(4);
            let mut spans = vec![
                Span::styled(prefix, prefix_style),
                Span::styled(truncate_chars(&r.name, name_max), style),
            ];
            if !count_str.is_empty() {
                spans.push(Span::styled(
                    count_str,
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                ));
            }
            if !rel_str.is_empty() {
                spans.push(Span::styled(rel_str, Style::default().fg(Color::DarkGray)));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let total_unread: usize = app.unread.values().sum();
    let title = if app.focus == Focus::Search {
        format!(" /{}▏ ", app.filter)
    } else if !app.filter.is_empty() {
        format!(" /{} ", app.filter)
    } else if total_unread > 0 {
        format!(" Chats ({total_unread}) ")
    } else {
        " Chats ".to_string()
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .border_style(border_style(matches!(app.focus, Focus::Chats | Focus::Search)));

    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );

    f.render_stateful_widget(list, area, &mut app.list_state);
}

fn build_message_lines(
    events: &[MsgEvent],
    thumbs: &HashMap<String, Vec<Line<'static>>>,
    member_names: &HashMap<String, String>,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut last_day = String::new();
    let mut last_sender = String::new();
    let mut last_ts_ms: i64 = 0;

    for ev in events {
        let dt = Local
            .timestamp_millis_opt(ev.ts_ms)
            .single()
            .unwrap_or_else(Local::now);
        let day = dt.format("%a %d %b").to_string();
        let mut new_section = false;
        if day != last_day {
            if !lines.is_empty() || !last_day.is_empty() {
                lines.push(Line::default());
            }
            lines.push(
                Line::from(Span::styled(
                    format!("── {day} ──"),
                    Style::default().fg(Color::DarkGray),
                ))
                .alignment(Alignment::Center),
            );
            last_day = day;
            last_sender.clear();
            new_section = true;
        }

        let grouped = !last_sender.is_empty()
            && ev.sender == last_sender
            && (ev.ts_ms - last_ts_ms).abs() < 5 * 60 * 1000;

        if !grouped {
            if !lines.is_empty() && !new_section {
                lines.push(Line::default());
            }
            let hm = dt.format("%H:%M").to_string();
            let who = sender_label(&ev.sender, member_names);
            let color = sender_color(&ev.sender);
            lines.push(Line::from(vec![
                Span::styled(who, Style::default().fg(color).add_modifier(Modifier::BOLD)),
                Span::styled(format!("  {hm}"), Style::default().fg(Color::DarkGray)),
            ]));
        }

        last_sender = ev.sender.clone();
        last_ts_ms = ev.ts_ms;

        match ev.msgtype.as_str() {
            "m.image" => {
                if let Some(thumb) = ev.url.as_ref().and_then(|u| thumbs.get(u)) {
                    lines.extend(thumb.iter().cloned());
                }
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("🖼  {}  (/o open · /s save)", ev.body),
                        Style::default().fg(Color::Yellow).add_modifier(Modifier::ITALIC),
                    ),
                ]));
            }
            "m.file" | "m.video" | "m.audio" => {
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("📎 {}  (/s save)", ev.body),
                        Style::default().fg(Color::Yellow).add_modifier(Modifier::ITALIC),
                    ),
                ]));
            }
            _ => {
                if ev.body.is_empty() {
                    lines.push(Line::from(Span::raw("  ")));
                } else {
                    for part in ev.body.lines() {
                        lines.push(Line::from(vec![
                            Span::raw("  "),
                            Span::raw(part.to_string()),
                        ]));
                    }
                }
            }
        }
    }
    lines
}

fn draw_messages(f: &mut Frame, app: &App, area: Rect) {
    let title = app
        .selected_room()
        .map(|r| format!(" {} ", r.name))
        .unwrap_or_else(|| " Messages ".into());

    let mut block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));

    if app.scroll_from_bottom > 0 {
        block = block.title_bottom(
            Line::from(Span::styled(
                " ↑ scrolled · End to jump ",
                Style::default().fg(Color::Yellow),
            ))
            .alignment(Alignment::Right),
        );
    }

    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(rid) = &app.current_room else {
        return;
    };
    let Some(events) = app.messages.get(rid) else {
        let p = Paragraph::new("Loading…").style(Style::default().fg(Color::DarkGray));
        f.render_widget(p, inner);
        return;
    };

    let lines = build_message_lines(events, &app.thumbs, &app.member_names);

    let text_area = Rect {
        width: inner.width.saturating_sub(1).max(1),
        ..inner
    };
    let width = text_area.width.max(1) as usize;
    let total_rows: u16 = lines
        .iter()
        .map(|l| l.width().max(1).div_ceil(width) as u16)
        .sum();
    let max_scroll = total_rows.saturating_sub(inner.height);
    let scroll_y = max_scroll.saturating_sub(app.scroll_from_bottom.min(max_scroll));
    let p = Paragraph::new(lines).wrap(Wrap { trim: false });

    f.render_widget(p.scroll((scroll_y, 0)), text_area);

    if max_scroll > 0 {
        let mut sb_state = ScrollbarState::new(max_scroll as usize).position(scroll_y as usize);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .style(Style::default().fg(Color::DarkGray));
        f.render_stateful_widget(sb, inner, &mut sb_state);
    }
}

fn draw_input(f: &mut Frame, app: &App, area: Rect) {
    let active = app.focus == Focus::Input;
    let block = Block::default()
        .title(if active { " Message (Enter send · Esc back) " } else { " Message " })
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style(active));

    let inner = block.inner(area);
    let text = if app.input.is_empty() && !active {
        Span::styled("Press Enter or Tab to type…", Style::default().fg(Color::DarkGray))
    } else if app.login_mode {
        Span::raw("•".repeat(app.input.chars().count()))
    } else {
        Span::raw(app.input.as_str())
    };
    let p = Paragraph::new(Line::from(text)).block(block);
    f.render_widget(p, area);

    if active && inner.width > 0 {
        let prefix_cols = app.input[..app.cursor_byte].chars().count() as u16;
        let x = inner.x + prefix_cols.min(inner.width.saturating_sub(1));
        f.set_cursor_position((x, inner.y));
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let help = "↑↓/jk chats · / search · ^b sidebar · ^f quick · Enter/Tab focus · PgUp/Dn/^u^d scroll · r refresh · q quit";
    let mut text = if app.status.is_empty() {
        help.to_string()
    } else {
        format!("{}   │   {help}", app.status)
    };
    if let Some(w) = meta_banner(&app.meta_state) {
        text = format!("⚠ {w}   │   {text}");
    }
    let bar = Paragraph::new(text).style(Style::default().fg(Color::DarkGray));
    f.render_widget(bar, area);
}

fn run_inline_chat_picker(app: &mut App) -> io::Result<Option<usize>> {
    let mut picker = Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(10),
        },
    )?;
    app.filter.clear();
    let mut sel: usize = 0;
    let result = loop {
        app.handle_events();
        let vis = app.visible_indices();
        if vis.is_empty() {
            sel = 0;
        } else {
            sel = sel.min(vis.len() - 1);
        }

        picker.draw(|f| {
            let area = f.area();
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Min(1), Constraint::Length(1)])
                .split(area);

            let prompt = Line::from(vec![
                Span::styled("Chats ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::styled("› ", Style::default().fg(Color::DarkGray)),
                Span::raw(app.filter.as_str()),
            ]);
            f.render_widget(Paragraph::new(prompt), rows[0]);

            let max_items = rows[1].height as usize;
            let start = sel.saturating_sub(max_items.saturating_sub(1));
            let items: Vec<ListItem> = vis
                .iter()
                .enumerate()
                .skip(start)
                .take(max_items)
                .map(|(idx, &ri)| {
                    let r = &app.rooms[ri];
                    let count = app.unread.get(&r.id).copied().unwrap_or(0);
                    let marker = if idx == sel { "▸ " } else { "  " };
                    let mut spans = vec![
                        Span::styled(
                            marker,
                            if idx == sel {
                                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().fg(Color::DarkGray)
                            },
                        ),
                        Span::styled(
                            r.name.clone(),
                            if idx == sel {
                                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)
                            } else if count > 0 {
                                Style::default().fg(Color::Yellow)
                            } else {
                                Style::default()
                            },
                        ),
                    ];
                    if count > 0 {
                        spans.push(Span::styled(
                            format!(" ({count})"),
                            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                        ));
                    }
                    let rel = format_rel_time(r.last_ts);
                    if !rel.is_empty() {
                        spans.push(Span::styled(
                            format!(" · {rel}"),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                    ListItem::new(Line::from(spans))
                })
                .collect();
            f.render_widget(List::new(items), rows[1]);

            let hint = Paragraph::new("↑↓ select · type to filter · Enter switch · Esc cancel")
                .style(Style::default().fg(Color::DarkGray));
            f.render_widget(hint, rows[2]);

            let cx = rows[0].x + 8 + app.filter.chars().count() as u16;
            f.set_cursor_position((cx.min(rows[0].right().saturating_sub(1)), rows[0].y));
        })?;

        if event::poll(Duration::from_millis(80))? {
            let ev = event::read()?;
            if let Event::Paste(text) = &ev {
                app.handle_paste(text);
                continue;
            }
            if let Event::Key(key) = ev {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Esc => break None,
                    KeyCode::Char('c') | KeyCode::Char('o')
                        if key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        break None;
                    }
                    KeyCode::Enter => break if vis.is_empty() { None } else { Some(sel) },
                    KeyCode::Up | KeyCode::Char('p')
                        if key.code == KeyCode::Up || key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        sel = sel.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('n')
                        if key.code == KeyCode::Down || key.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        if !vis.is_empty() {
                            sel = (sel + 1).min(vis.len() - 1);
                        }
                    }
                    KeyCode::Backspace => {
                        app.filter.pop();
                        sel = 0;
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        app.filter.push(c);
                        sel = 0;
                    }
                    _ => {}
                }
            }
        }
    };
    picker.clear()?;
    Ok(result)
}

fn run_inline(app: &mut App) -> io::Result<UiExit> {
    enable_raw_mode()?;
    execute!(io::stdout(), EnableBracketedPaste)?;
    let mut terminal = Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(10),
        },
    )?;

    let exit = loop {
        app.handle_events();
        if let Some(rid) = &app.current_room {
            app.unread.remove(rid);
        }

        terminal.draw(|f| {
            let area = f.area();
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Min(1),
                    Constraint::Length(1),
                    Constraint::Length(1),
                ])
                .split(area);

            let room_name = app
                .selected_room()
                .map(|r| r.name.as_str())
                .unwrap_or("messenger");
            let total_unread: usize = app.unread.values().sum();
            let unread_badge = if total_unread > 0 {
                format!(" ● {total_unread}")
            } else {
                String::new()
            };
            let scroll_badge = if app.scroll_from_bottom > 0 {
                " ↑"
            } else {
                ""
            };
            let rule_w = area
                .width
                .saturating_sub(
                    room_name.chars().count() as u16
                        + unread_badge.chars().count() as u16
                        + scroll_badge.chars().count() as u16
                        + 3,
                ) as usize;
            let header = Line::from(vec![
                Span::styled(format!("─ {room_name} "), Style::default().fg(Color::Cyan)),
                Span::styled("─".repeat(rule_w), Style::default().fg(Color::DarkGray)),
                Span::styled(scroll_badge, Style::default().fg(Color::Yellow)),
                Span::styled(
                    unread_badge,
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ),
            ]);
            f.render_widget(Paragraph::new(header), rows[0]);

            let msg_area = rows[1];
            if let Some(rid) = &app.current_room {
                if let Some(events) = app.messages.get(rid) {
                    if events.is_empty() {
                        f.render_widget(
                            Paragraph::new("No messages").style(Style::default().fg(Color::DarkGray)),
                            msg_area,
                        );
                    } else {
                        let lines = build_message_lines(events, &app.thumbs, &app.member_names);
                        let width = msg_area.width.max(1) as usize;
                        let total_rows: u16 = lines
                            .iter()
                            .map(|l| l.width().max(1).div_ceil(width) as u16)
                            .sum();
                        let max_scroll = total_rows.saturating_sub(msg_area.height);
                        let scroll_y = max_scroll.saturating_sub(app.scroll_from_bottom.min(max_scroll));
                        let p = Paragraph::new(lines).wrap(Wrap { trim: false });
                        f.render_widget(p.scroll((scroll_y, 0)), msg_area);
                    }
                } else {
                    f.render_widget(
                        Paragraph::new("Loading…").style(Style::default().fg(Color::DarkGray)),
                        msg_area,
                    );
                }
            }

            let prompt_prefix = "› ";
            let max_in = rows[2].width.saturating_sub(3) as usize;
            let chars: Vec<char> = app.input.chars().collect();
            let cursor_char = app.input[..app.cursor_byte].chars().count();
            let scroll_x = cursor_char.saturating_sub(max_in);
            let visible: String = chars.iter().skip(scroll_x).take(max_in + 1).collect();
            let input_line = Line::from(vec![
                Span::styled(prompt_prefix, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                if app.input.is_empty() {
                    Span::styled("Message…", Style::default().fg(Color::DarkGray))
                } else {
                    Span::raw(if app.login_mode || app.input.starts_with("/login ") {
                        "•".repeat(visible.chars().count())
                    } else {
                        visible
                    })
                },
            ]);
            f.render_widget(Paragraph::new(input_line), rows[2]);

            let dock = if app.status.is_empty() {
                "←→ switch · ^O people · ^F full · PgUp/Dn · ^D quit".to_string()
            } else {
                format!("{}  │  ←→ switch · ^O people · ^F full · ^D quit", app.status)
            };
            let dock = match meta_banner(&app.meta_state) {
                Some(w) => format!("⚠ {w}  │  {dock}"),
                None => dock,
            };
            f.render_widget(Paragraph::new(dock).style(Style::default().fg(Color::DarkGray)), rows[3]);

            let cx = rows[2].x + 2 + (cursor_char - scroll_x) as u16;
            f.set_cursor_position((cx.min(rows[2].right().saturating_sub(1)), rows[2].y));
        })?;

        if event::poll(Duration::from_millis(80))? {
            let ev = event::read()?;
            if let Event::Paste(text) = &ev {
                app.handle_paste(text);
                continue;
            }
            if let Event::Key(key) = ev {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if app.login_mode && key.code == KeyCode::Esc {
                    app.login_mode = false;
                    app.input.clear();
                    app.cursor_byte = 0;
                    app.status = "Login cancelled".into();
                    continue;
                }
                if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    break UiExit::Quit;
                }
                if key.code == KeyCode::Char('f') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    break UiExit::SwitchMode;
                }
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    if app.input.is_empty() {
                        break UiExit::Quit;
                    }
                    app.input.clear();
                    app.cursor_byte = 0;
                    continue;
                }
                if key.modifiers.contains(KeyModifiers::ALT) {
                    if let KeyCode::Char(c @ '1'..='9') = key.code {
                        let idx = (c as usize) - ('1' as usize);
                        if idx < app.rooms.len() {
                            app.select_index(idx);
                        }
                        continue;
                    }
                }
                if (key.code == KeyCode::Char('u') && key.modifiers.contains(KeyModifiers::CONTROL))
                    || (app.input.is_empty() && key.code == KeyCode::Tab)
                {
                    app.filter.clear();
                    let vis = app.visible_indices();
                    if let Some(pos) = vis
                        .iter()
                        .position(|&ri| app.unread.get(&app.rooms[ri].id).copied().unwrap_or(0) > 0)
                    {
                        app.select_index(pos);
                    } else {
                        app.status = "No unread chats".into();
                    }
                    continue;
                }
                if (key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL))
                    || (app.input.is_empty() && matches!(key.code, KeyCode::Up | KeyCode::Down))
                {
                    terminal.clear()?;
                    if let Some(sel) = run_inline_chat_picker(app)? {
                        app.select_index(sel);
                        if let Some(rid) = app.current_room.clone() {
                            app.record_open(&rid);
                        }
                    }
                    app.filter.clear();
                    terminal = Terminal::with_options(
                        CrosstermBackend::new(io::stdout()),
                        TerminalOptions {
                            viewport: Viewport::Inline(10),
                        },
                    )?;
                    continue;
                }
                if key.code == KeyCode::Char('t') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    app.source_filter = (app.source_filter + 1) % 3;
                    app.select_index(0);
                    app.status = match app.source_filter {
                        1 => "Showing: Messenger".into(),
                        2 => "Showing: iMessage".into(),
                        _ => "Showing: all chats".into(),
                    };
                    continue;
                }
                if key.code == KeyCode::Char('r') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    spawn_load_rooms(app.token.clone(), app.tx.clone());
                    if let Some(rid) = app.current_room.clone() {
                        spawn_load_messages(app.token.clone(), rid, app.tx.clone());
                    }
                    app.status = "Refreshed".into();
                    continue;
                }

                match key.code {
                    KeyCode::Enter => {
                        let msg = app.input.trim().to_string();
                        app.input.clear();
                        app.cursor_byte = 0;
                        match msg.as_str() {
                            _ if app.login_mode => {
                                app.login_mode = false;
                                if msg.is_empty() {
                                    app.status = "Login cancelled".into();
                                } else {
                                    app.status = "Login: sending cookies…".into();
                                    spawn_login(app.token.clone(), Some(msg.clone()), app.tx.clone());
                                }
                            }
                            "" => {}
                            _ if msg.starts_with("/login ") => {
                                let cookies = msg["/login ".len()..].trim().to_string();
                                app.login_mode = false;
                                app.status = "Login: sending cookies…".into();
                                spawn_login(app.token.clone(), Some(cookies), app.tx.clone());
                            }
                            "/login" => {
                                app.status = "Login: reading cookies from clipboard…".into();
                                spawn_login(app.token.clone(), None, app.tx.clone());
                            }
                            "/q" | "/quit" => break UiExit::Quit,
                            "/full" | "/sidebar" => break UiExit::SwitchMode,
                            "/chats" => {
                                terminal.clear()?;
                                if let Some(sel) = run_inline_chat_picker(app)? {
                                    app.select_index(sel);
                                    if let Some(rid) = app.current_room.clone() {
                                        app.record_open(&rid);
                                    }
                                }
                                app.filter.clear();
                                terminal = Terminal::with_options(
                                    CrosstermBackend::new(io::stdout()),
                                    TerminalOptions {
                                        viewport: Viewport::Inline(10),
                                    },
                                )?;
                            }
                            "/o" | "/open" | "/img" => {
                                if let Some(ev) = app.latest_media(true).or_else(|| app.latest_media(false)) {
                                    spawn_fetch_media(app.token.clone(), ev, true, app.tx.clone());
                                } else {
                                    app.status = "No image in this chat".into();
                                }
                            }
                            "/s" | "/save" => {
                                if let Some(ev) = app.latest_media(false) {
                                    spawn_fetch_media(app.token.clone(), ev, false, app.tx.clone());
                                } else {
                                    app.status = "No media in this chat".into();
                                }
                            }
                            "/r" | "/refresh" => {
                                spawn_load_rooms(app.token.clone(), app.tx.clone());
                                if let Some(rid) = app.current_room.clone() {
                                    spawn_load_messages(app.token.clone(), rid, app.tx.clone());
                                }
                                app.status = "Refreshed".into();
                            }
                            _ => app.submit(msg),
                        }
                    }
                    KeyCode::Backspace => app.backspace(),
                    KeyCode::PageUp => {
                        app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(4);
                    }
                    KeyCode::PageDown => {
                        app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(4);
                    }
                    KeyCode::End => {
                        app.scroll_from_bottom = 0;
                    }
                    KeyCode::Left => {
                        if app.input.is_empty() {
                            app.move_selection(-1);
                        } else {
                            app.move_cursor_left();
                        }
                    }
                    KeyCode::Right => {
                        if app.input.is_empty() {
                            app.move_selection(1);
                        } else {
                            app.move_cursor_right();
                        }
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        app.insert_char(c);
                    }
                    _ => {}
                }
            }
        }
    };

    terminal.clear()?;
    execute!(io::stdout(), DisableBracketedPaste)?;
    disable_raw_mode()?;
    if exit == UiExit::Quit {
        println!();
    }
    Ok(exit)
}

fn run_fullscreen(app: &mut App) -> io::Result<UiExit> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let exit = loop {
        app.handle_events();
        terminal.draw(|f| draw(f, app))?;

        if event::poll(Duration::from_millis(80))? {
            let ev = event::read()?;
            if let Event::Paste(text) = &ev {
                app.handle_paste(text);
                continue;
            }
            if let Event::Key(key) = ev {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    break UiExit::Quit;
                }
                if key.code == KeyCode::Char('f') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    break UiExit::SwitchMode;
                }
                if key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    app.show_sidebar = !app.show_sidebar;
                    if !app.show_sidebar && matches!(app.focus, Focus::Chats | Focus::Search) {
                        app.focus = Focus::Input;
                    }
                    continue;
                }
                if key.code == KeyCode::Char('u') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(6);
                    continue;
                }
                if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(6);
                    continue;
                }
                match app.focus {
                    Focus::Chats => match key.code {
                        KeyCode::Char('q') => break UiExit::Quit,
                        KeyCode::Char('/') => {
                            app.focus = Focus::Search;
                        }
                        KeyCode::Esc => {
                            if !app.filter.is_empty() {
                                app.filter.clear();
                                app.select_index(0);
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                        KeyCode::Enter | KeyCode::Tab => {
                            if let Some(rid) = &app.current_room {
                                app.unread.remove(rid);
                            }
                            app.focus = Focus::Input;
                        }
                        KeyCode::Char('m') => {
                            if let Some(rid) = &app.current_room {
                                app.unread.remove(rid);
                            }
                        }
                        KeyCode::PageUp => {
                            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(8);
                        }
                        KeyCode::PageDown => {
                            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(8);
                        }
                        KeyCode::End => {
                            app.scroll_from_bottom = 0;
                        }
                        KeyCode::Char('r') => {
                            spawn_load_rooms(app.token.clone(), app.tx.clone());
                            if let Some(rid) = app.current_room.clone() {
                                spawn_load_messages(app.token.clone(), rid, app.tx.clone());
                            }
                            app.status = "Refreshed".into();
                        }
                        KeyCode::Char('o') => {
                            if let Some(ev) = app.latest_media(true).or_else(|| app.latest_media(false)) {
                                spawn_fetch_media(app.token.clone(), ev, true, app.tx.clone());
                            } else {
                                app.status = "No image in this chat".into();
                            }
                        }
                        KeyCode::Char('s') => {
                            if let Some(ev) = app.latest_media(false) {
                                spawn_fetch_media(app.token.clone(), ev, false, app.tx.clone());
                            } else {
                                app.status = "No media in this chat".into();
                            }
                        }
                        _ => {}
                    },
                    Focus::Search => match key.code {
                        KeyCode::Esc => {
                            app.filter.clear();
                            app.focus = Focus::Chats;
                            app.select_index(0);
                        }
                        KeyCode::Enter => {
                            app.focus = Focus::Chats;
                            app.select_index(0);
                        }
                        KeyCode::Backspace => {
                            app.filter.pop();
                            app.select_index(0);
                        }
                        KeyCode::Char(c) => {
                            app.filter.push(c);
                            app.select_index(0);
                        }
                        _ => {}
                    },
                    Focus::Input => match key.code {
                        KeyCode::Esc | KeyCode::Tab => {
                            if !app.show_sidebar {
                                app.show_sidebar = true;
                            }
                            app.focus = Focus::Chats;
                        }
                        KeyCode::Enter => {
                            let msg = app.input.trim().to_string();
                            app.input.clear();
                            app.cursor_byte = 0;
                            match msg.as_str() {
                                _ if app.login_mode => {
                                    app.login_mode = false;
                                    if msg.is_empty() {
                                        app.status = "Login cancelled".into();
                                    } else {
                                        app.status = "Login: sending cookies…".into();
                                        spawn_login(app.token.clone(), Some(msg.clone()), app.tx.clone());
                                    }
                                }
                                "" => {}
                                _ if msg.starts_with("/login ") => {
                                    let cookies = msg["/login ".len()..].trim().to_string();
                                    app.login_mode = false;
                                    app.status = "Login: sending cookies…".into();
                                    spawn_login(app.token.clone(), Some(cookies), app.tx.clone());
                                }
                                "/login" => {
                                    app.status = "Login: reading cookies from clipboard…".into();
                                    spawn_login(app.token.clone(), None, app.tx.clone());
                                }
                                "/q" | "/quit" => break UiExit::Quit,
                                "/quick" | "/zen" | "/inline" => break UiExit::SwitchMode,
                                _ => app.submit(msg),
                            }
                        }
                        KeyCode::Backspace => app.backspace(),
                        KeyCode::Left => app.move_cursor_left(),
                        KeyCode::Right => app.move_cursor_right(),
                        KeyCode::PageUp => {
                            app.scroll_from_bottom = app.scroll_from_bottom.saturating_add(8);
                        }
                        KeyCode::PageDown => {
                            app.scroll_from_bottom = app.scroll_from_bottom.saturating_sub(8);
                        }
                        KeyCode::End => {
                            app.scroll_from_bottom = 0;
                        }
                        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.insert_char(c);
                        }
                        _ => {}
                    },
                }
            }
        }
    };

    execute!(terminal.backend_mut(), DisableBracketedPaste)?;
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(exit)
}

fn main() -> io::Result<()> {
    let mut sidebar = false;
    let mut query_parts: Vec<String> = Vec::new();
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--sidebar" | "-s" => sidebar = true,
            "--zen" | "-z" | "--inline" => sidebar = false,
            _ if !arg.starts_with('-') => query_parts.push(arg),
            _ => {}
        }
    }
    let initial_chat = if query_parts.is_empty() {
        None
    } else {
        Some(query_parts.join(" "))
    };

    // A panic would otherwise leave the shell in raw mode (and maybe on the
    // alternate screen): put the terminal back before the message prints.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
        let _ = disable_raw_mode();
        default_hook(info);
    }));

    let token = load_token()?;
    let mut app = App::new(token, !sidebar, initial_chat);
    let mut fullscreen = sidebar;

    loop {
        let exit = if fullscreen {
            app.show_sidebar = true;
            run_fullscreen(&mut app)?
        } else {
            app.focus = Focus::Input;
            run_inline(&mut app)?
        };
        match exit {
            UiExit::Quit => break Ok(()),
            UiExit::SwitchMode => fullscreen = !fullscreen,
        }
    }
}

#[cfg(test)]
mod login_tests {
    use super::extract_fb_cookies;
    #[test]
    fn curl_b() {
        let c = "curl 'https://www.messenger.com/api' \\\n  -H 'accept: */*' \\\n  -b 'datr=D; sb=S; c_user=1; xs=X%3A1' \\\n  --data-raw 'a=1'";
        let v = extract_fb_cookies(c).unwrap();
        assert_eq!(v["xs"], "X%3A1");
        assert_eq!(v["c_user"], "1");
    }
    #[test]
    fn header_and_missing() {
        assert!(extract_fb_cookies("curl x -H 'cookie: datr=D; c_user=1; xs=X'").is_ok());
        let e = extract_fb_cookies("curl x --data-raw '__csr=abc'").unwrap_err();
        assert!(e.contains("c_user xs datr"));
    }
}

#[cfg(test)]
mod file_tests {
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
