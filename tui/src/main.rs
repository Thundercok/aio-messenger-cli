use chrono::{Local, TimeZone};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, List, ListItem, ListState, Paragraph, Wrap},
    Frame, Terminal,
};
use serde::Deserialize;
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
    SyncRoomUpdated(String),
    Status(String),
    Error(String),
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Focus {
    Chats,
    Search,
    Input,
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

fn sender_label(sender: &str) -> String {
    if sender == ME {
        return "me".to_string();
    }
    let local = sender.split(':').next().unwrap_or(sender).trim_start_matches('@');
    local.replacen("facebook_", "fb ", 1)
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
                .filter_map(|id| room_name(&token, &id).map(|name| Room { id, name, last_ts: 0 }))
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
                let _ = tx.send(UiEvent::MessagesLoaded { room_id, events });
            }
            Err(e) => {
                let _ = tx.send(UiEvent::Error(format!("messages: {e}")));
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
                    let filter = url_encode(r#"{"room":{"timeline":{"limit":1}}}"#);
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
                                    .and_then(|a| a.last())
                                    .and_then(|ev| ev.get("origin_server_ts"))
                                    .and_then(|t| t.as_i64())
                                {
                                    ts_map.insert(rid.clone(), ts);
                                }
                            }
                            if !ts_map.is_empty() {
                                let _ = tx.send(UiEvent::RoomTimestamps(ts_map));
                            }
                        } else {
                            for (rid, rdata) in joined {
                                let has_events = rdata
                                    .get("timeline")
                                    .and_then(|t| t.get("events"))
                                    .and_then(|e| e.as_array())
                                    .map(|a| !a.is_empty())
                                    .unwrap_or(false);
                                if has_events {
                                    let _ = tx.send(UiEvent::SyncRoomUpdated(rid.clone()));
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
        let path = format!("/_matrix/media/v3/download/{server}/{mid}");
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

struct App {
    token: String,
    tx: Sender<UiEvent>,
    rx: Receiver<UiEvent>,
    rooms: Vec<Room>,
    list_state: ListState,
    current_room: Option<String>,
    messages: HashMap<String, Vec<MsgEvent>>,
    unread: HashSet<String>,
    focus: Focus,
    filter: String,
    input: String,
    cursor_byte: usize,
    scroll_from_bottom: u16,
    status: String,
}

impl App {
    fn new(token: String) -> Self {
        let (tx, rx) = mpsc::channel();
        spawn_load_rooms(token.clone(), tx.clone());
        spawn_sync_loop(token.clone(), tx.clone());
        Self {
            token,
            tx,
            rx,
            rooms: Vec::new(),
            list_state: ListState::default(),
            current_room: None,
            messages: HashMap::new(),
            unread: HashSet::new(),
            focus: Focus::Chats,
            filter: String::new(),
            input: String::new(),
            cursor_byte: 0,
            scroll_from_bottom: 0,
            status: "Loading chats…".into(),
        }
    }

    fn visible_indices(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.rooms.len()).collect();
        }
        let q = fold_vi(&self.filter);
        self.rooms
            .iter()
            .enumerate()
            .filter(|(_, r)| fold_vi(&r.name).contains(&q))
            .map(|(i, _)| i)
            .collect()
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

    fn sort_rooms(&mut self) {
        self.rooms.sort_by(|a, b| {
            b.last_ts
                .cmp(&a.last_ts)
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
                    self.messages.insert(room_id.clone(), events);
                    if self.current_room.as_deref() == Some(&room_id) {
                        self.scroll_from_bottom = 0;
                    }
                    self.sort_rooms();
                }
                UiEvent::SyncRoomUpdated(room_id) => {
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    if let Some(r) = self.rooms.iter_mut().find(|r| r.id == room_id) {
                        r.last_ts = now_ms;
                    }
                    if self.current_room.as_deref() == Some(&room_id) {
                        spawn_load_messages(self.token.clone(), room_id, self.tx.clone());
                    } else {
                        self.unread.insert(room_id);
                    }
                    self.sort_rooms();
                }
                UiEvent::Status(s) => self.status = s,
                UiEvent::Error(e) => self.status = format!("Error: {e}"),
            }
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

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(28), Constraint::Min(30)])
        .split(root[0]);

    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(3)])
        .split(cols[1]);

    draw_chats(f, app, cols[0]);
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

fn draw_chats(f: &mut Frame, app: &mut App, area: Rect) {
    let vis = app.visible_indices();
    let items: Vec<ListItem> = vis
        .iter()
        .map(|&ri| {
            let r = &app.rooms[ri];
            let dot = if app.unread.contains(&r.id) { "● " } else { "  " };
            let style = if app.unread.contains(&r.id) {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(vec![
                Span::styled(dot, Style::default().fg(Color::Cyan)),
                Span::styled(r.name.clone(), style),
            ]))
        })
        .collect();

    let title = if app.focus == Focus::Search {
        format!(" /{}▏ ", app.filter)
    } else if !app.filter.is_empty() {
        format!(" /{} ", app.filter)
    } else {
        " Chats ".to_string()
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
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

fn draw_messages(f: &mut Frame, app: &App, area: Rect) {
    let title = app
        .selected_room()
        .map(|r| format!(" {} ", r.name))
        .unwrap_or_else(|| " Messages ".into());

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::default().fg(Color::DarkGray));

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

    let mut lines: Vec<Line> = Vec::new();
    let mut last_day = String::new();

    for ev in events {
        let dt = Local
            .timestamp_millis_opt(ev.ts_ms)
            .single()
            .unwrap_or_else(Local::now);
        let day = dt.format("%a %d %b").to_string();
        if day != last_day {
            lines.push(
                Line::from(Span::styled(
                    format!("── {day} ──"),
                    Style::default().fg(Color::DarkGray),
                ))
                .alignment(Alignment::Center),
            );
            last_day = day;
        }

        let hm = dt.format("%H:%M ").to_string();
        let who = sender_label(&ev.sender);
        let color = sender_color(&ev.sender);
        let body_span = match ev.msgtype.as_str() {
            "m.image" => Span::styled(
                format!("🖼  {}  (o open · s save)", ev.body),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::ITALIC),
            ),
            "m.file" | "m.video" | "m.audio" => Span::styled(
                format!("📎 {}  (s save)", ev.body),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::ITALIC),
            ),
            _ => Span::raw(ev.body.clone()),
        };

        let mut line = Line::from(vec![
            Span::styled(hm, Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{who}  "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            body_span,
        ]);
        if ev.sender == ME {
            line = line.alignment(Alignment::Right);
        }
        lines.push(line);
    }

    let width = inner.width.max(1) as usize;
    let total_rows: u16 = lines
        .iter()
        .map(|l| l.width().max(1).div_ceil(width) as u16)
        .sum();
    let max_scroll = total_rows.saturating_sub(inner.height);
    let scroll_y = max_scroll.saturating_sub(app.scroll_from_bottom.min(max_scroll));
    let p = Paragraph::new(lines).wrap(Wrap { trim: false });

    f.render_widget(p.scroll((scroll_y, 0)), inner);
}

fn draw_input(f: &mut Frame, app: &App, area: Rect) {
    let active = app.focus == Focus::Input;
    let block = Block::default()
        .title(if active { " Message (Enter send · Esc back) " } else { " Message " })
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(border_style(active));

    let inner = block.inner(area);
    let text = if app.input.is_empty() && !active {
        Span::styled("Press Enter or Tab to type…", Style::default().fg(Color::DarkGray))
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
    let help = "↑↓/jk chats · / search · Enter/Tab focus · PgUp/Dn scroll · o img · s save · r refresh · q quit";
    let text = if app.status.is_empty() {
        help.to_string()
    } else {
        format!("{}   │   {help}", app.status)
    };
    let bar = Paragraph::new(text).style(Style::default().fg(Color::DarkGray));
    f.render_widget(bar, area);
}

fn main() -> io::Result<()> {
    let token = load_token()?;
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(token);

    loop {
        app.handle_events();
        terminal.draw(|f| draw(f, &mut app))?;

        if event::poll(Duration::from_millis(80))? {
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    break;
                }
                match app.focus {
                    Focus::Chats => match key.code {
                        KeyCode::Char('q') => break,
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
                        KeyCode::Esc | KeyCode::Tab => app.focus = Focus::Chats,
                        KeyCode::Enter => {
                            let msg = app.input.trim().to_string();
                            if !msg.is_empty() {
                                if let Some(rid) = app.current_room.clone() {
                                    app.input.clear();
                                    app.cursor_byte = 0;
                                    spawn_send_message(app.token.clone(), rid, msg, app.tx.clone());
                                }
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
                        KeyCode::Char(c) => app.insert_char(c),
                        _ => {}
                    },
                }
            }
        }
    }

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}
