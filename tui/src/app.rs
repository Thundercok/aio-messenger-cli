use ratatui::{text::Line, widgets::ListState};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc,
    },
};

use crate::{
    aio_core::{ConnectionStatus, ConversationId},
    bridges::{spawn_health_check, spawn_health_check_once, spawn_login},
    direct::{self, AppError, AppEvent, Direct, SendResult, Target},
    matrix::{
        as_file_path, clipboard_image, frecency_score, load_frecency, now_ms, save_frecency,
        search_form, spawn_fetch_media, spawn_fetch_thumb, spawn_load_messages, spawn_load_rooms,
        spawn_send_file, spawn_send_message, spawn_sync_loop, FrecencyEntry, MsgEvent, Room,
        UiEvent,
    },
    platform::{BridgeHealth, BridgeStatus, PlatformFilter},
    work_client::{wipe_string, SessionContext, WORK_CLIENT_DISK_ERR, WORK_CLIENT_LOGIN_ERR},
};

pub const MIN_INLINE_LINES: u16 = 6;
pub const DEFAULT_INLINE_LINES: u16 = 10;

/// How long the first chat list may take before the screen says more than "Loading chats…".
const SLOW_LOAD: std::time::Duration = std::time::Duration::from_secs(20);

/// A command that acts on a chat, typed before one is open.
const NO_CHAT_OPEN: &str = "No chat is open yet: open one (^O) and type the command again";

/// What /help shows in direct mode, one entry per line, most used first.
pub const DIRECT_HELP: [&str; 11] = [
    "Type a message and press Enter · ^J (or Alt+Enter) new line · a paste keeps its line breaks",
    "In a group, @name tags someone; Tab after @ and a few letters completes the name",
    "/reply TEXT · /react 👍|like|love|haha [N] · /unreact [N] · /edit TEXT · /unsend · /delete [N] (twice)",
    "/o [N] open · /s [N] save an attachment · /link [N] open a link · /copy [N] copy text",
    "N counts back from the newest message: 1 is the newest, 2 the one before",
    "/find TEXT search the loaded messages · /older earlier messages · /more older chats",
    "/mute [15m|1h|8h|1d|forever] · /unmute · /pin keeps a chat at the top · /unpin",
    "/retry resend a failed message · /reconnect · /status connection and timings",
    "Keys: ←→ chat · ^U next unread (docked) · ^O pick a chat · PgUp/PgDn scroll · ^F dock or full screen · ^Z suspend · ^C quit",
    "/lines N or /tall changes the dock height",
    "AIO_NOTIFY=1 desktop notifications · AIO_BELL=0 no bell · AIO_READ_RECEIPTS=0 (README)",
];
pub const MAX_INLINE_LINES: u16 = 24;

/// What did not go out, for the terminal after quitting.
pub fn quit_note_text(pending: usize, failed: usize) -> Option<String> {
    let n = |k: usize| {
        if k == 1 {
            "1 message".to_string()
        } else {
            format!("{k} messages")
        }
    };
    let mut lines = Vec::new();
    if pending > 0 {
        lines.push(format!(
            "{} not confirmed when you quit: check in Messenger that {} arrived",
            n(pending),
            if pending == 1 { "it" } else { "they" }
        ));
    }
    if failed > 0 {
        lines.push(format!(
            "{} marked \"not sent\" did not go out, and {} text is not kept",
            n(failed),
            if failed == 1 { "its" } else { "their" }
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}
/// Shown when an end-to-end encrypted chat is opened; cleared when another chat is.
const E2EE_STATUS: &str = "End-to-end encrypted: read-only, may look empty";
const TYPED_QUIT_HINT: &str = "Text is typed: ^C clears it, then ^D quits";

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Focus {
    Chats,
    Search,
    Input,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum UiExit {
    Quit,
    SwitchMode,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CommandAction {
    None,
    Quit,
    SwitchMode,
    OpenPicker,
    ResizeInline(u16),
}

pub struct App {
    pub session: Arc<SessionContext>,
    pub tx: Sender<UiEvent>,
    pub rx: Receiver<UiEvent>,
    pub rooms: Vec<Room>,
    pub list_state: ListState,
    pub current_room: Option<String>,
    pub messages: HashMap<String, Vec<MsgEvent>>,
    pub member_names: HashMap<String, String>,
    pub thumbs: HashMap<String, Vec<Line<'static>>>,
    pub thumb_pending: HashSet<String>,
    /// Chats kept at the top of the list (direct mode), and where they are saved.
    pub pinned: HashSet<String>,
    pub pins_path: Option<std::path::PathBuf>,
    pub unread: HashMap<String, usize>,
    pub frecency: HashMap<String, FrecencyEntry>,
    pub show_sidebar: bool,
    pub initial_chat: Option<String>,
    /// Direct mode: the connector has sent its chat list at least once.
    pub chats_listed: bool,
    /// The connector reported a lost connection it is still retrying.
    reconnecting: bool,
    /// When this app started, to tell a slow first load from a stuck one.
    started: std::time::Instant,
    pub focus: Focus,
    pub filter: String,
    pub platform_filter: PlatformFilter,
    /// True while the input box is collecting Messenger login cookies (masked).
    pub login_mode: bool,
    pub health: BridgeHealth,
    pub inline_lines: u16,
    pub input: String,
    pub cursor_byte: usize,
    /// Unsent text of the chats you switched away from, put back when you return.
    pub drafts: HashMap<String, String>,
    pub scroll_from_bottom: u16,
    /// A message reached the open chat while you were scrolled up reading older ones.
    new_below: bool,
    pub status: String,
    /// The /help text, shown in place of the messages until the next Enter.
    pub help: Option<Vec<String>>,
    /// Set in `--direct` mode: Messenger through the connector, and no Matrix at all.
    pub direct: Option<Direct>,
    /// Largest useful `scroll_from_bottom` for the chat as last drawn.
    pub max_scroll: std::cell::Cell<u16>,
    /// The terminal has focus (from focus events; true when the terminal sends none).
    pub focused: bool,
    bell: bool,
    /// A first `/unsend`: which message, in which chat, until when a second one confirms.
    unsend_armed: Option<(String, crate::aio_core::MessageId, std::time::Instant)>,
    delete_armed: Option<(String, crate::aio_core::MessageId, std::time::Instant)>,
    /// Text for the terminal's clipboard (OSC 52), written with the next frame.
    clipboard: Option<String>,
    /// A desktop notification owed to the terminal (`AIO_NOTIFY=1`): the chat's name only.
    notification: Option<String>,
}

impl Drop for App {
    fn drop(&mut self) {
        if self.session.work_client {
            wipe_string(&mut self.input);
            wipe_string(&mut self.filter);
            wipe_string(&mut self.status);
            for events in self.messages.values_mut() {
                for ev in events.iter_mut() {
                    wipe_string(&mut ev.sender);
                    wipe_string(&mut ev.body);
                    if let Some(u) = ev.url.as_mut() {
                        wipe_string(u);
                    }
                }
            }
            for r in self.rooms.iter_mut() {
                wipe_string(&mut r.id);
                wipe_string(&mut r.name);
            }
            for name in self.member_names.values_mut() {
                wipe_string(name);
            }
            self.messages.clear();
            self.rooms.clear();
            self.member_names.clear();
            self.thumbs.clear();
            self.frecency.clear();
        }
    }
}

impl App {
    pub fn new_without_threads(
        session: Arc<SessionContext>,
        zen: bool,
        initial_chat: Option<String>,
        platform_filter: PlatformFilter,
        inline_lines: u16,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let frecency = if session.allow_disk_persistence() {
            load_frecency()
        } else {
            HashMap::new()
        };
        Self {
            session,
            tx,
            rx,
            rooms: Vec::new(),
            list_state: ListState::default(),
            current_room: None,
            messages: HashMap::new(),
            member_names: HashMap::new(),
            thumbs: HashMap::new(),
            thumb_pending: HashSet::new(),
            pinned: HashSet::new(),
            pins_path: None,
            unread: HashMap::new(),
            frecency,
            show_sidebar: !zen,
            initial_chat,
            chats_listed: false,
            reconnecting: false,
            started: std::time::Instant::now(),
            focus: if zen { Focus::Input } else { Focus::Chats },
            filter: String::new(),
            platform_filter,
            login_mode: false,
            health: BridgeHealth::default(),
            inline_lines: inline_lines.clamp(MIN_INLINE_LINES, MAX_INLINE_LINES),
            input: String::new(),
            cursor_byte: 0,
            drafts: HashMap::new(),
            scroll_from_bottom: 0,
            new_below: false,
            status: "Loading chats…".into(),
            help: None,
            direct: None,
            max_scroll: std::cell::Cell::new(u16::MAX),
            focused: true,
            bell: false,
            unsend_armed: None,
            delete_armed: None,
            clipboard: None,
            notification: None,
        }
    }

    /// Direct mode: starts no Matrix, bridge or health thread. Everything arrives from the
    /// connector through `direct`.
    pub fn new_direct(
        session: Arc<SessionContext>,
        zen: bool,
        initial_chat: Option<String>,
        platform_filter: PlatformFilter,
        inline_lines: u16,
        direct: Direct,
    ) -> Self {
        let mut app =
            Self::new_without_threads(session, zen, initial_chat, platform_filter, inline_lines);
        // The frecency file holds Matrix room ids; direct mode keeps its own in memory.
        app.frecency.clear();
        app.health = BridgeHealth {
            meta: BridgeStatus::Checking,
            imessage: BridgeStatus::Unconfigured,
            zalo: BridgeStatus::Unconfigured,
        };
        app.direct = Some(direct);
        if app.session.allow_disk_persistence() {
            app.pins_path = direct::pins_path();
            if let Some(p) = &app.pins_path {
                app.pinned = direct::load_pins(p);
            }
        }
        app.status = "Connecting to Messenger…".into();
        app
    }

    pub fn new(
        session: Arc<SessionContext>,
        zen: bool,
        initial_chat: Option<String>,
        platform_filter: PlatformFilter,
        inline_lines: u16,
    ) -> Self {
        let app =
            Self::new_without_threads(session, zen, initial_chat, platform_filter, inline_lines);
        spawn_load_rooms(Arc::clone(&app.session), app.tx.clone());
        spawn_sync_loop(Arc::clone(&app.session), app.tx.clone());
        if app.session.allow_bridge_probes() {
            spawn_health_check(Arc::clone(&app.session), app.tx.clone());
        }
        app
    }

    /// What the message area says when the open chat shows no message: still loading, or
    /// really empty.
    pub fn empty_chat_text(&self, rid: &str) -> &'static str {
        let id = ConversationId(rid.to_string());
        if self
            .direct
            .as_ref()
            .is_some_and(|d| d.history_on_its_way(&id))
        {
            "Loading messages…"
        } else {
            "No messages"
        }
    }

    /// What the message area says when no chat is shown.
    pub fn no_chat_text(&self) -> &'static str {
        match (self.direct.is_some(), self.rooms.is_empty()) {
            (true, true) if self.chats_listed => {
                "No chats yet: a chat started in the Messenger app shows up here"
            }
            (true, true) if self.started.elapsed() >= SLOW_LOAD => {
                "Still loading chats after 20 s: /status says why; --direct doctor checks sign-in"
            }
            (_, true) => "Loading chats…",
            (true, false) => "No chat matches the search",
            (false, false) => "No chats in this filter (press ^T or /all)",
        }
    }

    pub fn visible_indices(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.rooms.len())
                .filter(|&i| self.platform_filter.matches(self.rooms[i].source))
                .collect();
        }
        let q = self.filter.to_lowercase();
        let mut prefix = Vec::new();
        let mut substr = Vec::new();
        for (i, r) in self.rooms.iter().enumerate() {
            if !self.platform_filter.matches(r.source) {
                continue;
            }
            let name = search_form(&self.filter, &r.name);
            if name.starts_with(&q) {
                prefix.push(i);
            } else if name.contains(&q) {
                substr.push(i);
            }
        }
        prefix.extend(substr);
        prefix
    }

    pub fn selected_room(&self) -> Option<&Room> {
        let vis = self.visible_indices();
        self.list_state
            .selected()
            .and_then(|i| vis.get(i))
            .and_then(|&ri| self.rooms.get(ri))
    }

    /// A lasting note while direct mode is not connected, kept in the footer after other
    /// status text replaces the one that said so (the dot alone is only a color).
    pub fn link_note(&self) -> Option<&'static str> {
        // Not while the status line itself is about the connection.
        if self.direct.is_none() || self.status.contains("onnect") {
            return None;
        }
        match self.health.meta {
            BridgeStatus::Offline => Some("not connected: /reconnect"),
            BridgeStatus::Checking if self.reconnecting => Some("reconnecting…"),
            _ => None,
        }
    }

    /// Why nothing can be typed into the chat on screen, shown where the input would be so a
    /// narrow terminal does not cut it off like a status line.
    pub fn read_only_reason(&self) -> Option<&'static str> {
        if self.direct.is_some() && matches!(self.health.meta, BridgeStatus::LoggedOut(_)) {
            return Some("signed out: quit, then ./aio-messenger --direct login --replace");
        }
        let id = ConversationId(self.selected_room()?.id.clone());
        self.direct
            .as_ref()?
            .store
            .conversation(&id)
            .is_some_and(|c| c.end_to_end_encrypted)
            .then_some("🔒 read-only here: reply in the Messenger app")
    }

    pub fn select_index(&mut self, idx: usize) {
        let vis = self.visible_indices();
        if vis.is_empty() {
            self.list_state.select(None);
            self.park_draft();
            self.current_room = None;
            return;
        }
        let idx = idx.min(vis.len() - 1);
        self.list_state.select(Some(idx));
        let rid = self.rooms[vis[idx]].id.clone();
        let switched = self.current_room.as_deref() != Some(rid.as_str());
        if switched {
            self.swap_draft(&rid);
        }
        self.current_room = Some(rid.clone());
        self.scroll_from_bottom = 0;
        self.new_below = false;
        if self.direct.is_some() {
            if switched {
                self.open_direct(rid);
            }
            return;
        }
        spawn_load_messages(Arc::clone(&self.session), rid, self.tx.clone());
    }

    /// Keeps what was typed with the chat it was typed in, so half a message never
    /// follows you into another chat. Text typed before any chat was open stays.
    fn swap_draft(&mut self, to: &str) {
        let had_chat = self.current_room.is_some();
        self.park_draft();
        if had_chat || self.input.is_empty() {
            self.input = self.drafts.remove(to).unwrap_or_default();
            self.cursor_byte = self.input.len();
        }
    }

    /// Puts the open chat's unsent text aside (or forgets it when empty).
    fn park_draft(&mut self) {
        let Some(from) = self.current_room.clone() else {
            return;
        };
        let draft = std::mem::take(&mut self.input);
        self.cursor_byte = 0;
        if draft.trim().is_empty() || self.login_mode || draft.starts_with("/login") {
            self.drafts.remove(&from);
        } else {
            self.drafts.insert(from, draft);
        }
    }

    /// ^C or ^D: quits only when nothing is typed. With text, ^C clears it and ^D says so,
    /// so a message being written is never lost to a stray key.
    pub fn quit_requested(&mut self, key: char) -> bool {
        if self.input.is_empty() {
            return true;
        }
        if key == 'c' {
            self.input.clear();
            self.cursor_byte = 0;
            if self.status == TYPED_QUIT_HINT {
                self.status.clear();
            }
        } else {
            self.status = TYPED_QUIT_HINT.into();
        }
        false
    }

    pub fn move_selection(&mut self, delta: isize) {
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

    pub fn cycle_platform_filter(&mut self) {
        if self.direct.is_some() {
            self.status = "Direct mode has Messenger chats only".into();
            return;
        }
        self.set_platform_filter(self.platform_filter.next());
    }

    pub fn set_platform_filter(&mut self, filter: PlatformFilter) {
        // Direct mode has Messenger chats only: an iMessage or Zalo filter would show nothing.
        if self.direct.is_some()
            && !matches!(filter, PlatformFilter::All | PlatformFilter::Messenger)
        {
            self.status = "Direct mode has Messenger chats only".into();
            return;
        }
        self.platform_filter = filter;
        self.select_index(0);
        let count = self.visible_indices().len();
        self.status = format!("Showing: {} ({count})", filter.label());
    }

    pub fn refresh(&mut self) {
        if let Some(d) = self.direct.as_mut() {
            self.status = match d.refresh() {
                Some(_) => "Messenger connector is not running".into(),
                None => "Refreshing chats…".into(),
            };
            return;
        }
        spawn_load_rooms(Arc::clone(&self.session), self.tx.clone());
        if let Some(rid) = self.current_room.clone() {
            spawn_load_messages(Arc::clone(&self.session), rid, self.tx.clone());
        }
        if self.session.allow_bridge_probes() {
            spawn_health_check_once(Arc::clone(&self.session), self.tx.clone());
        }
        self.status = "Refreshed".into();
    }

    pub fn jump_unread(&mut self) {
        self.filter.clear();
        let vis = self.visible_indices();
        if let Some(pos) = vis
            .iter()
            .position(|&ri| self.unread.get(&self.rooms[ri].id).copied().unwrap_or(0) > 0)
        {
            self.select_index(pos);
        } else {
            self.status = "No unread chats".into();
        }
    }

    /// Execute one submitted input line (slash commands, login cookies, files, or text).
    pub fn execute_input(&mut self, msg: String, is_fullscreen: bool) -> CommandAction {
        if self.help.take().is_some() && self.status.ends_with("Enter closes it") {
            self.status.clear();
        }
        if self.direct.is_some() {
            // Cookie entry belongs to the Matrix bridge; direct mode never takes it here.
            self.login_mode = false;
            if self.direct_command(&msg) {
                return CommandAction::None;
            }
        }
        if self.login_mode {
            self.login_mode = false;
            if !self.session.allow_bridge_login() {
                self.status = WORK_CLIENT_LOGIN_ERR.into();
            } else if msg.is_empty() {
                self.status = "Login cancelled".into();
            } else {
                self.status = "Login: sending cookies…".into();
                spawn_login(Arc::clone(&self.session), Some(msg), self.tx.clone());
            }
            return CommandAction::None;
        }
        if msg.is_empty() {
            return CommandAction::None;
        }
        if let Some(cookies) = msg.strip_prefix("/login ") {
            self.login_mode = false;
            if !self.session.allow_bridge_login() {
                self.status = WORK_CLIENT_LOGIN_ERR.into();
            } else {
                let cookies = cookies.trim().to_string();
                self.status = "Login: sending cookies…".into();
                spawn_login(Arc::clone(&self.session), Some(cookies), self.tx.clone());
            }
            return CommandAction::None;
        }
        if let Some(n_str) = msg.strip_prefix("/lines ") {
            if let Ok(n) = n_str.trim().parse::<u16>() {
                let clamped = n.clamp(MIN_INLINE_LINES, MAX_INLINE_LINES);
                self.inline_lines = clamped;
                self.status = if clamped == n {
                    format!("Dock height: {clamped} lines")
                } else {
                    format!(
                        "Dock height: {clamped} lines ({MIN_INLINE_LINES} to {MAX_INLINE_LINES})"
                    )
                };
                return CommandAction::ResizeInline(clamped);
            }
            self.status = format!("Usage: /lines {MIN_INLINE_LINES}..{MAX_INLINE_LINES}");
            return CommandAction::None;
        }

        match msg.as_str() {
            "/login" => {
                if !self.session.allow_bridge_login() {
                    self.status = WORK_CLIENT_LOGIN_ERR.into();
                } else {
                    self.status = "Login: reading cookies from clipboard…".into();
                    spawn_login(Arc::clone(&self.session), None, self.tx.clone());
                }
                CommandAction::None
            }
            "/q" | "/quit" => CommandAction::Quit,
            "/full" | "/sidebar" => {
                if is_fullscreen {
                    CommandAction::None
                } else {
                    CommandAction::SwitchMode
                }
            }
            "/quick" | "/zen" | "/inline" => {
                if is_fullscreen {
                    CommandAction::SwitchMode
                } else {
                    CommandAction::None
                }
            }
            "/chats" => CommandAction::OpenPicker,
            "/all" => {
                self.set_platform_filter(PlatformFilter::All);
                CommandAction::None
            }
            "/m" | "/messenger" | "/fb" => {
                self.set_platform_filter(PlatformFilter::Messenger);
                CommandAction::None
            }
            "/i" | "/imessage" => {
                self.set_platform_filter(PlatformFilter::IMessage);
                CommandAction::None
            }
            "/z" | "/zalo" => {
                self.set_platform_filter(PlatformFilter::Zalo);
                CommandAction::None
            }
            "/status" => {
                if self.session.allow_bridge_probes() {
                    self.status = self.health.summary();
                    spawn_health_check_once(Arc::clone(&self.session), self.tx.clone());
                } else {
                    let mode = if self.session.is_ephemeral() {
                        "ephemeral (auto-logout)"
                    } else {
                        "memory-only token"
                    };
                    self.status = format!(
                        "work-client · zero-disk · {} · {mode}",
                        self.session.homeserver
                    );
                }
                CommandAction::None
            }
            "/tall" => {
                self.inline_lines = 16;
                self.status = "Dock height: 16 lines".into();
                CommandAction::ResizeInline(16)
            }
            "/short" => {
                self.inline_lines = DEFAULT_INLINE_LINES;
                self.status = format!("Dock height: {DEFAULT_INLINE_LINES} lines");
                CommandAction::ResizeInline(DEFAULT_INLINE_LINES)
            }
            "/help" | "/?" => {
                self.status = if self.session.work_client {
                    "/all /m /i /z filter · /status · /lines N · /r refresh · ^O pick · ^T cycle · ^F full · /q"
                        .into()
                } else {
                    "/all /m /i /z filter · /status · /lines N · /login · /o open · /s save · /p paste · ^O pick · ^T cycle · ^F full · /q"
                        .into()
                };
                CommandAction::None
            }
            "/o" | "/open" | "/img" => {
                if !self.session.allow_media_download() {
                    self.status = WORK_CLIENT_DISK_ERR.into();
                } else if let Some(ev) =
                    self.latest_media(true).or_else(|| self.latest_media(false))
                {
                    spawn_fetch_media(Arc::clone(&self.session), ev, true, self.tx.clone());
                } else {
                    self.status = "No image in this chat".into();
                }
                CommandAction::None
            }
            "/s" | "/save" => {
                if !self.session.allow_media_download() {
                    self.status = WORK_CLIENT_DISK_ERR.into();
                } else if let Some(ev) = self.latest_media(false) {
                    spawn_fetch_media(Arc::clone(&self.session), ev, false, self.tx.clone());
                } else {
                    self.status = "No media in this chat".into();
                }
                CommandAction::None
            }
            "/r" | "/refresh" => {
                self.refresh();
                CommandAction::None
            }
            _ => {
                self.submit(msg);
                CommandAction::None
            }
        }
    }

    /// Send the input: `/paste` sends the clipboard image, `/send <path>` or a
    /// dragged-in file path sends that file, anything else is text.
    pub fn submit(&mut self, msg: String) {
        let Some(rid) = self.current_room.clone() else {
            // Nowhere to send it yet (chats still loading, or none open): hand the text
            // back instead of dropping it.
            let loading = self.rooms.is_empty() && !(self.direct.is_some() && self.chats_listed);
            self.status = format!(
                "{}: your text is kept; Enter sends it once a chat is open (^O picks one)",
                if loading {
                    "Chats are still loading"
                } else {
                    "No chat is open"
                }
            );
            self.cursor_byte = msg.len();
            self.input = msg;
            return;
        };
        if self.direct.is_some() {
            self.submit_direct(rid, msg);
            return;
        }
        if !self.session.allow_file_upload() {
            if msg == "/paste" || msg == "/p" || msg == "/send" || msg.starts_with("/send ") {
                self.status = WORK_CLIENT_DISK_ERR.into();
                return;
            }
            self.record_send(&rid);
            spawn_send_message(Arc::clone(&self.session), rid, msg, self.tx.clone());
            return;
        }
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
            spawn_send_message(Arc::clone(&self.session), rid, msg, self.tx.clone());
            return;
        };
        self.record_send(&rid);
        self.status = format!(
            "Uploading {}…",
            file.file_name().unwrap_or_default().to_string_lossy()
        );
        spawn_send_file(Arc::clone(&self.session), rid, file, self.tx.clone());
    }

    fn persist_frecency(&self) -> bool {
        self.direct.is_none() && self.session.allow_disk_persistence()
    }

    pub fn record_send(&mut self, room_id: &str) {
        let entry = self.frecency.entry(room_id.to_string()).or_default();
        entry.sends = entry.sends.saturating_add(1);
        entry.last_interacted_ms = now_ms();
        if self.persist_frecency() {
            save_frecency(&self.frecency);
        }
        self.sort_rooms();
    }

    pub fn record_open(&mut self, room_id: &str) {
        let entry = self.frecency.entry(room_id.to_string()).or_default();
        entry.opens = entry.opens.saturating_add(1);
        entry.last_interacted_ms = entry.last_interacted_ms.max(now_ms());
        if self.persist_frecency() {
            save_frecency(&self.frecency);
        }
        self.sort_rooms();
    }

    fn seed_frecency_from_history(&mut self, room_id: &str, events: &[MsgEvent]) {
        if self.frecency.contains_key(room_id) {
            return;
        }
        let my_msgs: Vec<&MsgEvent> = events
            .iter()
            .filter(|e| self.session.is_me(&e.sender))
            .collect();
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
        if self.persist_frecency() {
            save_frecency(&self.frecency);
        }
    }

    pub fn sort_rooms(&mut self) {
        let now = now_ms();
        let frecency = &self.frecency;
        let unread = &self.unread;
        let pinned = &self.pinned;
        self.rooms.sort_by(|a, b| {
            let pa = pinned.contains(&a.id);
            let pb = pinned.contains(&b.id);
            let ua = unread.get(&a.id).copied().unwrap_or(0) > 0;
            let ub = unread.get(&b.id).copied().unwrap_or(0) > 0;
            let sa = frecency_score(a, frecency.get(&a.id), now);
            let sb = frecency_score(b, frecency.get(&b.id), now);
            pb.cmp(&pa)
                .then_with(|| ub.cmp(&ua))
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

    pub fn latest_media(&self, images_only: bool) -> Option<MsgEvent> {
        self.nth_media(images_only, 1)
    }

    /// The n-th newest attachment shown in the current chat (1 = newest).
    pub fn nth_media(&self, images_only: bool, n: usize) -> Option<MsgEvent> {
        let rid = self.current_room.as_ref()?;
        let evs = self.messages.get(rid)?;
        evs.iter()
            .rev()
            .filter(|e| {
                if images_only {
                    e.msgtype == "m.image"
                } else {
                    matches!(
                        e.msgtype.as_str(),
                        "m.image" | "m.file" | "m.video" | "m.audio"
                    )
                }
            })
            .nth(n.max(1) - 1)
            .cloned()
    }

    /// Applies what arrived since the last frame; true if anything did.
    /// Whether a message came in below while you read older ones, shown until you are back
    /// at the newest.
    pub fn new_below(&self) -> bool {
        self.new_below && self.scroll_from_bottom > 0
    }

    /// On quit: gives messages on their way up to `wait` to be confirmed, then says what did
    /// not go out, to print once the screen is closed. Nothing in Matrix mode.
    pub fn quit_note(&mut self, wait: std::time::Duration) -> Option<String> {
        let unsent = |app: &App| app.direct.as_ref().map_or((0, 0), |d| d.store.unsent());
        if unsent(self).0 > 0 {
            eprintln!("messenger-tui: waiting for Messenger to confirm what you sent…");
        }
        let deadline = std::time::Instant::now() + wait;
        while unsent(self).0 > 0 && std::time::Instant::now() < deadline {
            self.handle_events();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let (pending, failed) = unsent(self);
        quit_note_text(pending, failed)
    }

    pub fn handle_events(&mut self) -> bool {
        let mut changed = self.poll_direct();
        if self.scroll_from_bottom == 0 {
            self.new_below = false;
        }
        if let (true, Some(d), Some(cur)) = (
            self.focused,
            self.direct.as_mut(),
            self.current_room.as_ref(),
        ) {
            d.mark_read(&ConversationId(cur.clone()));
        }
        while let Ok(ev) = self.rx.try_recv() {
            changed = true;
            match ev {
                UiEvent::RoomsLoaded(mut rooms) => {
                    let had_current = self.current_room.clone();
                    let old_ts: HashMap<String, i64> = self
                        .rooms
                        .iter()
                        .map(|r| (r.id.clone(), r.last_ts))
                        .collect();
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
                            let needle = q.to_lowercase();
                            let vis = self.visible_indices();
                            let matched = vis
                                .iter()
                                .position(|&ri| {
                                    search_form(&q, &self.rooms[ri].name).contains(&needle)
                                })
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
                    for mxc in new_thumbs(&events, &self.thumbs, &mut self.thumb_pending) {
                        spawn_fetch_thumb(Arc::clone(&self.session), mxc, self.tx.clone());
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
                        spawn_load_messages(Arc::clone(&self.session), room_id, self.tx.clone());
                    } else if unread_inc > 0 {
                        *self.unread.entry(room_id).or_insert(0) += unread_inc;
                    }
                    self.sort_rooms();
                }
                UiEvent::Status(s) => self.status = s,
                UiEvent::BridgeHealth(h) => self.health = h,
                UiEvent::Error(e) => self.status = format!("Error: {e}"),
            }
        }
        changed
    }

    // --- Direct mode ---

    /// Slash commands that mean something else, or nothing, without Matrix. Returns true
    /// when the command was handled here.
    fn direct_command(&mut self, msg: &str) -> bool {
        let cmd = msg.split_whitespace().next().unwrap_or("");
        self.status = match cmd {
            // Never echo what follows /login: it may be a cookie someone pasted.
            "/login" => "Direct mode signs in outside the chat: quit, run \
                         `./aio-messenger --direct login --replace`, then start again"
                .into(),
            "/o" | "/open" | "/img" | "/s" | "/save" => {
                let open = matches!(cmd, "/o" | "/open" | "/img");
                let n = msg.split_whitespace().nth(1).map(str::parse::<usize>);
                let ev = match n {
                    Some(Ok(n)) if n >= 1 => self.nth_media(false, n),
                    Some(_) => {
                        self.status = format!("{cmd} N picks the N-th newest attachment: 1, 2, 3…");
                        return true;
                    }
                    // The newest attachment of any kind, as the chat numbers them.
                    None => self.latest_media(false),
                };
                match ev.and_then(|e| e.url.clone().map(|u| (u, e.body.clone()))) {
                    None if n.is_some() => {
                        "Not that many attachments with a link in this chat".into()
                    }
                    None => "No media with a link in this chat".into(),
                    Some(_) if !self.session.allow_media_download() => WORK_CLIENT_DISK_ERR.into(),
                    Some((url, name)) => {
                        let tx = self.tx.clone();
                        std::thread::spawn(move || {
                            let msg = match direct::fetch_media(&url, &name) {
                                Ok(path) if open && direct::runs_when_opened(&path) => format!(
                                    "Saved {}, not opened: this kind of file runs a program; \
                                     open it yourself only if you trust the sender",
                                    path.display()
                                ),
                                Ok(path) => {
                                    if open {
                                        open_path(&path);
                                    }
                                    format!("Saved {}", path.display())
                                }
                                Err(e) => format!("Not saved: {e}"),
                            };
                            let _ = tx.send(UiEvent::Status(msg));
                        });
                        "Downloading…".into()
                    }
                }
            }
            "/retry" => {
                let Some(rid) = self.current_room.clone() else {
                    self.status = NO_CHAT_OPEN.into();
                    return true;
                };
                let id = ConversationId(rid.clone());
                let d = self.direct.as_mut().expect("direct mode");
                let res = d.retry(&id);
                self.project_messages(&id);
                match res {
                    Ok(()) => {
                        self.record_send(&rid);
                        "Sending again…".into()
                    }
                    Err(e) => format!("Not sent: {e}"),
                }
            }
            "/more" => match self
                .direct
                .as_mut()
                .expect("direct mode")
                .load_more_conversations()
            {
                Ok(()) => "Loading older chats…".into(),
                Err(e) => format!("Cannot load more chats: {e}"),
            },
            "/reconnect" => match self.direct.as_mut().expect("direct mode").reconnect() {
                Ok(_) => "Starting the Messenger connector again…".into(),
                Err(e) => format!("Not restarted: {e}"),
            },
            "/p" | "/paste" | "/send" => "Sending files is not available in direct mode yet".into(),
            "/find" => {
                let Some(rid) = self.current_room.clone() else {
                    self.status = NO_CHAT_OPEN.into();
                    return true;
                };
                let query = msg.trim_start()["/find".len()..].trim();
                let d = self.direct.as_ref().expect("direct mode");
                let msgs = d.store.messages(&ConversationId(rid));
                let hits = direct::find(msgs, query);
                if query.is_empty() {
                    "/find TEXT looks through the loaded messages of this chat".into()
                } else if hits.is_empty() {
                    format!(
                        "Nothing with “{query}” in the {} loaded messages; /older loads more",
                        msgs.len()
                    )
                } else {
                    let shown: Vec<String> = hits
                        .iter()
                        .take(3)
                        .map(|(n, m)| format!("{n}: {}", direct::preview(m)))
                        .collect();
                    let more = hits.len().saturating_sub(3);
                    format!(
                        "{} found (number = how far back, for /copy N /react N): {}{}",
                        hits.len(),
                        shown.join(" · "),
                        if more > 0 {
                            format!(" · {more} more")
                        } else {
                            String::new()
                        }
                    )
                }
            }
            "/link" | "/copy" => {
                let Some(rid) = self.current_room.clone() else {
                    self.status = NO_CHAT_OPEN.into();
                    return true;
                };
                let n = match msg.split_whitespace().nth(1).map(str::parse::<usize>) {
                    None => 1,
                    Some(Ok(n)) if n >= 1 => n,
                    Some(_) => {
                        self.status = format!("{cmd} N counts back from the newest: 1, 2, 3…");
                        return true;
                    }
                };
                let id = ConversationId(rid);
                let d = self.direct.as_ref().expect("direct mode");
                if cmd == "/link" {
                    let found = d
                        .store
                        .messages(&id)
                        .iter()
                        .rev()
                        .filter_map(|m| match &m.content {
                            crate::aio_core::MessageContent::Text(t) => Some(direct::links(t)),
                            _ => None,
                        })
                        .flat_map(|l| l.into_iter().rev())
                        .nth(n - 1);
                    match found {
                        Some(url) => {
                            open_path(std::path::Path::new(&url));
                            format!("Opening {url}")
                        }
                        None if n == 1 => "No link in the loaded messages of this chat".into(),
                        None => "Not that many links in the loaded messages of this chat".into(),
                    }
                } else {
                    match d.target(&id, Target::Nth(n)) {
                        Ok(m) => match &m.content {
                            crate::aio_core::MessageContent::Text(t) if t.len() <= 64 * 1024 => {
                                let what = direct::preview(m);
                                // Terminal.app ignores OSC 52, so the system clipboard tool goes
                                // first where there is one on this machine.
                                let local = copy_locally(t);
                                self.clipboard = Some(t.clone());
                                if local {
                                    format!("Copied {what}")
                                } else {
                                    format!("Copied {what} (through the terminal; some terminals ask first or do not allow it)")
                                }
                            }
                            crate::aio_core::MessageContent::Text(_) => {
                                "Too long for the terminal clipboard".into()
                            }
                            _ => "Only text can be copied; /s saves attachments".into(),
                        },
                        Err(e) => format!("Nothing copied: {e}"),
                    }
                }
            }
            "/react" | "/unreact" | "/reply" | "/edit" | "/unsend" | "/delete" => {
                let Some(rid) = self.current_room.clone() else {
                    self.status = NO_CHAT_OPEN.into();
                    return true;
                };
                self.message_action(cmd, rid, msg)
            }
            "/pin" | "/unpin" => {
                let Some(rid) = self.current_room.clone() else {
                    self.status = NO_CHAT_OPEN.into();
                    return true;
                };
                let pin = cmd == "/pin";
                let changed = if pin {
                    self.pinned.insert(rid.clone())
                } else {
                    self.pinned.remove(&rid)
                };
                self.project_rooms();
                let kept = match &self.pins_path {
                    _ if !changed => String::new(),
                    Some(p) => match direct::save_pins(p, &self.pinned) {
                        Ok(()) => String::new(),
                        Err(e) => format!(" (not saved: {e}; kept until AIO closes)"),
                    },
                    None => " (kept until AIO closes)".into(),
                };
                match (pin, changed) {
                    (true, true) => format!("Pinned: this chat stays at the top{kept}"),
                    (true, false) => "Already pinned (/unpin to undo)".into(),
                    (false, true) => format!("Unpinned{kept}"),
                    (false, false) => "This chat is not pinned".into(),
                }
            }
            "/mute" | "/unmute" => {
                let Some(rid) = self.current_room.clone() else {
                    self.status = NO_CHAT_OPEN.into();
                    return true;
                };
                let arg = msg.split_whitespace().nth(1).unwrap_or("");
                let until = if cmd == "/unmute" {
                    Ok(0)
                } else {
                    mute_until(arg, now_ms())
                };
                let name = self
                    .rooms
                    .iter()
                    .find(|r| r.id == rid)
                    .map_or_else(|| "this chat".to_owned(), |r| r.name.clone());
                let d = self.direct.as_mut().expect("direct mode");
                let muted = d
                    .store
                    .conversation(&ConversationId(rid.clone()))
                    .is_some_and(|c| c.muted_until_ms < 0 || c.muted_until_ms > now_ms());
                match until {
                    Err(e) => e,
                    Ok(0) if !muted => format!("Notifications for {name} are already on"),
                    Ok(until) => {
                        use chrono::TimeZone;
                        match d.mute(&ConversationId(rid), until) {
                            Err(e) => format!("Not done: {e}"),
                            Ok(()) if until == 0 => {
                                format!("Turning notifications for {name} back on…")
                            }
                            Ok(()) if until < 0 => {
                                format!("Muting {name} until you turn it back on (/unmute)…")
                            }
                            Ok(()) => format!(
                                "Muting {name} until {}…",
                                chrono::Local
                                    .timestamp_millis_opt(until)
                                    .single()
                                    .map_or_else(String::new, |t| t.format("%a %H:%M").to_string())
                            ),
                        }
                    }
                }
            }
            "/status" | "/metrics" => {
                let d = self.direct.as_ref().expect("direct mode");
                let state = if d.running() { "running" } else { "stopped" };
                let report = d.metrics_report();
                let link = match &self.health.meta {
                    BridgeStatus::Connected => "connected",
                    BridgeStatus::Checking if self.reconnecting => "connection lost, reconnecting",
                    BridgeStatus::Checking => "connecting",
                    BridgeStatus::LoggedOut(_) => "signed out (--direct login --replace)",
                    BridgeStatus::Offline => "not connected (/reconnect)",
                    BridgeStatus::Unconfigured => "not set up",
                };
                let chats = if self.chats_listed {
                    format!("{} chats listed", self.rooms.len())
                } else {
                    format!(
                        "chat list not received yet ({} s)",
                        self.started.elapsed().as_secs()
                    )
                };
                let log = direct::log_path()
                    .map(|p| format!("connector log: {}", p.display()))
                    .unwrap_or_default();
                // The whole report, one figure per line: the status line cuts it off.
                self.help = Some(
                    [
                        format!("connector {state}"),
                        format!("Messenger {link} · {chats}"),
                        log,
                    ]
                    .into_iter()
                    .filter(|l| !l.is_empty())
                    .chain(report.split(" · ").map(String::from))
                    .collect(),
                );
                "Status is shown above the input; Enter closes it".into()
            }
            "/older" => {
                let Some(rid) = self.current_room.clone() else {
                    self.status = NO_CHAT_OPEN.into();
                    return true;
                };
                let d = self.direct.as_mut().expect("direct mode");
                match d.load_older(&ConversationId(rid)) {
                    Ok(true) => "Loading older messages…".into(),
                    Ok(false) => "No older messages to load".into(),
                    Err(e) => direct_error_text(&e),
                }
            }
            "/help" | "/?" => {
                self.help = Some(DIRECT_HELP.iter().map(|l| l.to_string()).collect());
                "Help is shown above the input; Enter closes it".into()
            }
            _ => return false,
        };
        true
    }

    /// `/reply TEXT` answers the newest message from someone else; `/react EMOJI [N]` and
    /// `/unreact [N]` act on that message, or on the N-th newest; `/edit TEXT` and
    /// `/unsend` act on your newest sent message, `/unsend` only when typed twice.
    fn message_action(&mut self, cmd: &str, rid: String, msg: &str) -> String {
        let id = ConversationId(rid.clone());
        let rest = msg[cmd.len()..].trim();
        let d = self.direct.as_mut().expect("direct mode");
        if cmd != "/unsend" {
            self.unsend_armed = None;
        }
        if cmd != "/delete" {
            self.delete_armed = None;
        }
        let res = match cmd {
            "/reply" if rest.is_empty() => Err("type the reply after /reply".into()),
            "/reply" => {
                let r = d.reply(&id, rest.to_owned());
                if r.is_ok() {
                    self.record_send(&rid);
                }
                r.map(|to| format!("Sending your reply to {to}…"))
            }
            "/react" | "/unreact" => {
                let mut words = rest.split_whitespace();
                let (word, n) = if cmd == "/react" {
                    match (words.next().unwrap_or(""), words.next()) {
                        // `/react 2 👍` means the same as `/react 👍 2`.
                        (a, Some(b)) if a.parse::<usize>().is_ok() => (b, Some(a)),
                        pair => pair,
                    }
                } else {
                    ("", words.next())
                };
                let named = reaction_emoji(word);
                let emoji = named.as_deref().unwrap_or("");
                let which = match n.map(str::parse::<usize>) {
                    None => Ok(Target::NewestFromOthers),
                    Some(Ok(n)) if n >= 1 => Ok(Target::Nth(n)),
                    Some(_) => Err("N counts back from the newest message: 1, 2, 3…".to_string()),
                };
                if named.is_none() {
                    Err(format!(
                        "“{word}” is not an emoji: /react 👍, or like, love, haha, wow, sad, angry"
                    ))
                } else if cmd == "/react" && emoji.is_empty() {
                    Err("type an emoji after /react, like /react 👍".into())
                } else {
                    which.and_then(|w| d.react(&id, w, emoji)).map(|to| {
                        if emoji.is_empty() {
                            format!("Removing your reaction on {to}…")
                        } else {
                            format!("Reacting {emoji} to {to}…")
                        }
                    })
                }
            }
            "/edit" if rest.is_empty() => Err("type the new text after /edit".into()),
            "/edit" => d.edit_last(&id, rest).map(|m| format!("Changing {m}…")),
            "/delete" => {
                let now = std::time::Instant::now();
                match self.delete_armed.take() {
                    Some((r, m, until)) if r == rid && now < until => d
                        .delete_for_me(&id, m)
                        .map(|()| "Removing it from your view; the others still see it…".into()),
                    _ => {
                        let which = match rest {
                            "" => Ok(Target::Nth(1)),
                            n => match n.parse::<usize>() {
                                Ok(n) if n >= 1 => Ok(Target::Nth(n)),
                                _ => Err("N counts back from the newest message: 1, 2, 3…".into()),
                            },
                        };
                        which.and_then(|w| d.target(&id, w)).map(|m| {
                            let what = direct::preview(m);
                            self.delete_armed =
                                Some((rid, m.id.clone(), now + std::time::Duration::from_secs(10)));
                            format!(
                                "Type /delete again within 10 s to remove {what} from your view \
                                 (the others keep it; /unsend removes your own for everyone)"
                            )
                        })
                    }
                }
            }
            _ => {
                let now = std::time::Instant::now();
                match self.unsend_armed.take() {
                    Some((r, m, until)) if r == rid && now < until => d
                        .unsend(&id, m)
                        .map(|()| "Removing it for everyone…".into()),
                    _ => match d.target(&id, Target::MyNewest) {
                        Ok(m) => {
                            let what = direct::preview(m);
                            self.unsend_armed =
                                Some((rid, m.id.clone(), now + std::time::Duration::from_secs(10)));
                            Ok(format!(
                                "Type /unsend again within 10 s to remove {what} for everyone"
                            ))
                        }
                        Err(e) => Err(e),
                    },
                }
            }
        };
        if cmd == "/reply" {
            self.project_messages(&id);
        }
        res.unwrap_or_else(|e| format!("Not done: {e}"))
    }

    /// Puts text that could not go out back in the input, so nothing typed is lost.
    fn hand_back(&mut self, text: String) {
        self.cursor_byte = text.len();
        self.input = text;
    }

    fn submit_direct(&mut self, rid: String, msg: String) {
        if as_file_path(&msg).is_some() {
            self.status = "Sending files is not available in direct mode yet".into();
            self.hand_back(msg);
            return;
        }
        let typed = msg.clone();
        // Every command was handled before this point, so a `/word` here is a typo of one;
        // sending it would post the typo to the chat. `//` sends text that starts with `/`.
        let msg = match msg.strip_prefix("//") {
            Some(rest) => format!("/{rest}"),
            None => {
                if let Some(word) = command_word(&msg) {
                    self.status = if matches!(word, "/paste" | "/p" | "/send") {
                        "Sending files is not available in direct mode yet".into()
                    } else {
                        format!("Unknown command {word} (/help lists them; // sends text starting with /)")
                    };
                    self.hand_back(msg);
                    return;
                }
                msg
            }
        };
        let id = ConversationId(rid.clone());
        let d = self.direct.as_mut().expect("direct mode");
        let shown = d.store.messages(&id).len();
        let res = d.send_text(&id, msg);
        // A refusal that left no failed copy in the chat (read-only chat, nothing to send)
        // would otherwise lose the text; a failed copy is kept for /retry instead.
        let kept_in_chat = d.store.messages(&id).len() > shown;
        match res {
            Ok(()) => {
                self.record_send(&rid);
                self.project_messages(&id);
            }
            Err(e) => {
                self.status = format!("Not sent: {e}");
                if kept_in_chat {
                    self.project_messages(&id);
                } else {
                    self.hand_back(typed);
                }
            }
        }
    }

    fn open_direct(&mut self, rid: String) {
        let id = ConversationId(rid);
        let Some(d) = self.direct.as_mut() else {
            return;
        };
        if let Some(AppEvent::Error(e)) = d.open(&id) {
            self.status = direct_error_text(&e);
        } else if d
            .store
            .conversation(&id)
            .is_some_and(|c| c.end_to_end_encrypted)
        {
            self.status = E2EE_STATUS.into();
        } else if self.status == E2EE_STATUS {
            self.status.clear();
        }
        self.project_messages(&id);
        self.project_unread();
        if let Some(d) = self.direct.as_mut() {
            d.switch_shown(&id);
        }
    }

    /// Applies what the connector sent since the last frame. Never blocks.
    fn poll_direct(&mut self) -> bool {
        let Some(d) = self.direct.as_mut() else {
            return false;
        };
        let events = d.poll();
        if events.is_empty() {
            return false;
        }
        let mut rooms_changed = false;
        let mut first_list = false;
        let mut touched: Vec<ConversationId> = Vec::new();
        for (_, ev) in events {
            match ev {
                AppEvent::ConnectionChanged(s) => {
                    self.health.meta = match &s {
                        ConnectionStatus::Connected => BridgeStatus::Connected,
                        ConnectionStatus::Connecting | ConnectionStatus::Reconnecting { .. } => {
                            BridgeStatus::Checking
                        }
                        ConnectionStatus::AuthExpired => {
                            BridgeStatus::LoggedOut("sign in again".into())
                        }
                        ConnectionStatus::Disconnected | ConnectionStatus::Failed(_) => {
                            BridgeStatus::Offline
                        }
                    };
                    self.reconnecting = matches!(s, ConnectionStatus::Reconnecting { .. });
                    self.status = connection_text(&s);
                }
                AppEvent::ConversationsLoaded => {
                    first_list |= self.rooms.is_empty();
                    self.chats_listed = true;
                    rooms_changed = true;
                }
                AppEvent::ConversationUpdated(_) => rooms_changed = true,
                AppEvent::MessageReceived(c) | AppEvent::MessageSent(SendResult::Confirmed(c)) => {
                    touched.push(c);
                }
                AppEvent::ActionFailed { action, error } => {
                    let what = match action.as_str() {
                        "react" => "Reaction",
                        "edit" => "Edit",
                        "unsend" => "Unsend",
                        "delete_for_me" => "Delete",
                        "mute" => "Mute change",
                        _ => "Action",
                    };
                    self.status = format!("{what} not done: {error}");
                }
                AppEvent::MessageSent(SendResult::Failed {
                    conversation,
                    error,
                }) => {
                    self.status = format!("Not sent: {error}");
                    touched.push(conversation);
                }
                AppEvent::Incoming(c) => {
                    let here = self.current_room.as_deref() == Some(c.0.as_str());
                    if here && self.scroll_from_bottom > 0 {
                        self.new_below = true;
                    }
                    if !here || !self.focused {
                        self.bell = bell_enabled();
                        if notify_enabled() {
                            let name = self
                                .rooms
                                .iter()
                                .find(|r| r.id == c.0)
                                .map_or("a chat", |r| r.name.as_str());
                            self.notification = Some(notification_text(name));
                        }
                    }
                }
                AppEvent::Restarting(wait) => {
                    self.status = format!(
                        "Messenger connector stopped; starting it again in {} s (/reconnect now)",
                        wait.as_secs().max(1)
                    );
                }
                AppEvent::Error(e) => {
                    if e == AppError::ConnectorExited {
                        self.health.meta = BridgeStatus::Offline;
                    }
                    self.status = direct_error_text(&e);
                }
            }
        }
        touched.sort_by(|a, b| a.0.cmp(&b.0));
        touched.dedup();
        for c in &touched {
            self.project_messages(c);
        }
        if rooms_changed || !touched.is_empty() {
            self.project_rooms();
        }
        if first_list && self.rooms.is_empty() {
            self.status = self.no_chat_text().into();
        } else if first_list {
            self.status = format!("{} chats", self.rooms.len());
            let vis = self.visible_indices();
            let mut idx = 0;
            if let Some(q) = self.initial_chat.take() {
                let needle = q.to_lowercase();
                self.focus = Focus::Input;
                match vis
                    .iter()
                    .position(|&ri| search_form(&q, &self.rooms[ri].name).contains(&needle))
                {
                    Some(i) => idx = i,
                    None => self.status = format!("No chat name contains “{q}”; opened the newest"),
                }
            }
            self.select_index(idx);
        }
        if let Some(d) = self.direct.as_mut() {
            d.projected();
            if let Some(cur) = self.current_room.clone() {
                d.switch_shown(&ConversationId(cur));
            }
        }
        true
    }

    fn project_rooms(&mut self) {
        let Some(d) = self.direct.as_ref() else {
            return;
        };
        let now = now_ms();
        let mut names = Vec::new();
        self.rooms = d
            .store
            .conversation_list()
            .into_iter()
            .map(|c| {
                for p in &c.participants {
                    names.push((p.id.clone(), p.display_name.clone()));
                }
                Room {
                    id: c.id.0.clone(),
                    name: format!(
                        "{}{}{}{}",
                        if self.pinned.contains(&c.id.0) {
                            "📌 "
                        } else {
                            ""
                        },
                        c.title,
                        if c.end_to_end_encrypted { " 🔒" } else { "" },
                        if c.muted_at(now) { " 🔕" } else { "" }
                    ),
                    last_ts: c.last_activity_ms,
                    source: c.platform,
                }
            })
            .collect();
        for (id, name) in names {
            if !name.is_empty() && name != id {
                self.member_names.insert(id, name);
            }
        }
        self.project_unread();
        self.sort_rooms();
    }

    fn project_unread(&mut self) {
        let Some(d) = self.direct.as_ref() else {
            return;
        };
        self.unread = d
            .store
            .conversation_list()
            .into_iter()
            .filter(|c| c.unread_count > 0)
            .map(|c| (c.id.0.clone(), c.unread_count))
            .collect();
    }

    fn project_messages(&mut self, id: &ConversationId) {
        let Some(d) = self.direct.as_ref() else {
            return;
        };
        let msgs = d.store.messages(id);
        for m in msgs.iter().filter(|m| !m.from_me) {
            let p = &m.sender;
            if !p.display_name.is_empty() && p.display_name != p.id {
                self.member_names
                    .insert(p.id.clone(), p.display_name.clone());
            }
        }
        let mut events: Vec<MsgEvent> = direct::to_msg_events(msgs);
        // Under your newest sent message: who has read up to it.
        if let Some(i) = msgs
            .iter()
            .rposition(|m| m.from_me && m.delivery == crate::aio_core::Delivery::Sent)
        {
            let names = d.store.seen_by(id, msgs[i].timestamp_ms);
            if let (Some(note), Some(e)) = (direct::seen_note(&names), events.get_mut(i)) {
                e.body.push('\n');
                e.body.push_str(&note);
            }
        }
        if let Some(latest) = events.last().map(|e| e.ts_ms) {
            if let Some(r) = self.rooms.iter_mut().find(|r| r.id == id.0) {
                r.last_ts = r.last_ts.max(latest);
            }
        }
        for url in new_thumbs(&events, &self.thumbs, &mut self.thumb_pending) {
            crate::matrix::spawn_fetch_url_thumb(Arc::clone(&self.session), url, self.tx.clone());
        }
        // The scroll position is left alone: someone reading older messages is not pulled
        // back to the bottom by a new one or by an older page arriving. Switching chats
        // resets it (select_index).
        self.messages.insert(id.0.clone(), events);
    }

    /// Tab after `@` and the start of a member's name, in a direct-mode group: one fitting
    /// member completes to `@` and their whole name; several are listed on the status line.
    /// False when there is no `@` word at the cursor, so Tab keeps its other meaning.
    pub fn complete_mention(&mut self) -> bool {
        let Some(d) = self.direct.as_ref() else {
            return false;
        };
        let Some(cur) = self.current_room.clone() else {
            return false;
        };
        let before = &self.input[..self.cursor_byte];
        let Some(at) = before.rfind('@') else {
            return false;
        };
        let starts = before[..at]
            .chars()
            .last()
            .is_none_or(|c| c.is_whitespace() || c == '(');
        let typed = &before[at + 1..];
        if !starts || typed.chars().any(|c| !c.is_alphanumeric()) {
            return false;
        }
        let names: Vec<String> = d
            .store
            .conversation(&ConversationId(cur))
            .map(|c| mention_candidates(&c.participants, typed))
            .unwrap_or_default();
        match names.as_slice() {
            [] => {
                self.status = format!("Nobody in this chat has a name starting “{typed}”");
            }
            [one] => {
                let done = format!("@{one} ");
                self.input.replace_range(at..self.cursor_byte, &done);
                self.cursor_byte = at + done.len();
            }
            many => {
                let shown: Vec<&str> = many.iter().take(5).map(String::as_str).collect();
                let more = many.len().saturating_sub(5);
                self.status = if more > 0 {
                    format!("Tab: type more of {} … and {more} more", shown.join(", "))
                } else {
                    format!("Tab: type more of {}", shown.join(", "))
                };
            }
        }
        true
    }

    /// "Lan is typing…" for the chat on screen, while someone is.
    pub fn typing_text(&self) -> Option<String> {
        let d = self.direct.as_ref()?;
        let id = ConversationId(self.current_room.clone()?);
        direct::typing_note(&d.store.typing(&id, std::time::Instant::now()))
    }

    /// Scrolls toward older messages. At the top of a direct-mode chat the next older page
    /// is asked for, so reading back needs no `/older`.
    pub fn scroll_up(&mut self, n: u16) {
        let max = self.max_scroll.get();
        let at_top = self.scroll_from_bottom >= max;
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(n).min(max);
        if !at_top {
            return;
        }
        let rid = self.current_room.clone();
        if let (Some(d), Some(rid)) = (self.direct.as_mut(), rid) {
            if let Ok(true) = d.load_older(&ConversationId(rid)) {
                self.status = "Loading older messages…".into();
            }
        }
    }

    pub fn scroll_down(&mut self, n: u16) {
        self.scroll_from_bottom = self
            .scroll_from_bottom
            .min(self.max_scroll.get())
            .saturating_sub(n);
    }

    /// A desktop notification owed to the terminal; clears it.
    pub fn take_notification(&mut self) -> Option<String> {
        self.notification.take()
    }

    /// Text owed to the terminal clipboard; clears it.
    pub fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.take()
    }

    /// Whether a terminal bell is owed; clears it.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.bell)
    }

    // --- Input editing (with readline shortcuts) ---

    /// A pasted block keeps its line breaks, so a multi-line message goes out
    /// as one message with its lines. Login cookies and slash commands stay on
    /// one line.
    pub fn handle_paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let one_line = self.login_mode
            || self.input.starts_with('/')
            || (self.input.is_empty() && text.starts_with('/'));
        let text = if one_line {
            text.replace("\\\n", " ").replace('\n', " ")
        } else {
            text.trim_end_matches('\n').to_string()
        };
        for c in text.chars() {
            self.insert_char(c);
        }
    }

    /// Inserts a line break (^J or Alt+Enter), except in login or a slash command.
    pub fn insert_newline(&mut self) {
        if !self.login_mode && !self.input.starts_with('/') {
            self.insert_char('\n');
        }
    }

    /// The input as shown in its one-line box: each line break is drawn as ↵,
    /// one column wide, so cursor columns stay the same as char counts.
    pub fn input_display(&self) -> String {
        self.input
            .chars()
            .map(|c| if c == '\n' { '↵' } else { c })
            .collect()
    }

    pub fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor_byte, c);
        self.cursor_byte += c.len_utf8();
    }

    pub fn backspace(&mut self) {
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

    pub fn delete_forward(&mut self) {
        if self.cursor_byte >= self.input.len() {
            return;
        }
        if let Some(c) = self.input[self.cursor_byte..].chars().next() {
            self.input
                .drain(self.cursor_byte..self.cursor_byte + c.len_utf8());
        }
    }

    pub fn move_cursor_left(&mut self) {
        if self.cursor_byte == 0 {
            return;
        }
        self.cursor_byte = self.input[..self.cursor_byte]
            .char_indices()
            .last()
            .map(|(i, _)| i)
            .unwrap_or(0);
    }

    pub fn move_cursor_right(&mut self) {
        if self.cursor_byte >= self.input.len() {
            return;
        }
        if let Some(c) = self.input[self.cursor_byte..].chars().next() {
            self.cursor_byte += c.len_utf8();
        }
    }

    pub fn move_cursor_home(&mut self) {
        self.cursor_byte = 0;
    }

    pub fn move_cursor_end(&mut self) {
        self.cursor_byte = self.input.len();
    }

    pub fn delete_word_back(&mut self) {
        if self.cursor_byte == 0 {
            return;
        }
        let before = &self.input[..self.cursor_byte];
        let trimmed_end = before.trim_end_matches(|c: char| c.is_whitespace()).len();
        let word_start = before[..trimmed_end]
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + before[i..].chars().next().map_or(1, |c| c.len_utf8()))
            .unwrap_or(0);
        self.input.drain(word_start..self.cursor_byte);
        self.cursor_byte = word_start;
    }

    pub fn kill_to_end(&mut self) {
        self.input.truncate(self.cursor_byte);
    }

    pub fn kill_to_start(&mut self) {
        self.input.drain(..self.cursor_byte);
        self.cursor_byte = 0;
    }
}

/// `AIO_BELL=0` turns the bell for incoming messages off.
/// `AIO_NOTIFY=1`: a desktop notification through the terminal (OSC 9: iTerm2, kitty,
/// WezTerm, Ghostty). Off by default: other terminals may print it or ignore it.
fn notify_enabled() -> bool {
    direct::env_switch("AIO_NOTIFY", false)
}

/// The notification names the chat and nothing from the message; control characters,
/// which could end the escape sequence early, are dropped.
fn notification_text(chat: &str) -> String {
    let clean: String = chat.chars().filter(|c| !c.is_control()).take(60).collect();
    format!("New message in {clean}")
}

/// `/mute` with nothing or `forever`: until turned back on (-1); `15m`, `8h`, `2d`: until
/// then, as milliseconds since the epoch. At most a year.
fn mute_until(arg: &str, now_ms: i64) -> Result<i64, String> {
    let usage = "/mute [15m | 1h | 8h | 1d | forever], /unmute".to_string();
    let arg = arg.trim().to_lowercase();
    if arg.is_empty() || arg == "forever" {
        return Ok(-1);
    }
    let cut = arg.char_indices().last().map_or(0, |(i, _)| i);
    let (num, unit) = arg.split_at(cut);
    let unit_ms: i64 = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(usage),
    };
    match num.parse::<i64>().ok().and_then(|n| n.checked_mul(unit_ms)) {
        Some(ms) if (1..=365 * 86_400_000).contains(&ms) => Ok(now_ms + ms),
        _ => Err(usage),
    }
}

fn bell_enabled() -> bool {
    direct::env_switch("AIO_BELL", true)
}

fn open_path(path: &std::path::Path) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// The clipboard program of the machine the user sits at, if this runs on it: pbcopy on
/// macOS, wl-copy or xclip on a Linux desktop, nothing over SSH (it would fill the server's).
fn clipboard_command(
    macos: bool,
    ssh: bool,
    wayland: bool,
    x11: bool,
) -> Option<(&'static str, &'static [&'static str])> {
    match () {
        _ if ssh => None,
        _ if macos => Some(("pbcopy", &[])),
        _ if wayland => Some(("wl-copy", &[])),
        _ if x11 => Some(("xclip", &["-selection", "clipboard"])),
        _ => None,
    }
}

/// Puts `text` on the system clipboard; false when there is no clipboard program here or it
/// failed (OSC 52 through the terminal is then the only way).
fn copy_locally(text: &str) -> bool {
    use std::io::Write;
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    let Some((prog, args)) = clipboard_command(
        cfg!(target_os = "macos"),
        set("SSH_CONNECTION") || set("SSH_TTY"),
        set("WAYLAND_DISPLAY"),
        set("DISPLAY"),
    ) else {
        return false;
    };
    let Ok(mut child) = std::process::Command::new(prog)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    let wrote = child
        .stdin
        .take()
        .is_some_and(|mut i| i.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|s| s.success()) && wrote
}

fn connection_text(s: &ConnectionStatus) -> String {
    match s {
        ConnectionStatus::Disconnected => "Messenger: disconnected".into(),
        ConnectionStatus::Connecting => "Connecting to Messenger…".into(),
        ConnectionStatus::Connected => "Messenger connected".into(),
        ConnectionStatus::Reconnecting {
            attempt,
            detail: None,
        } => format!("Messenger connection lost, reconnecting (attempt {attempt})…"),
        ConnectionStatus::Reconnecting {
            attempt,
            detail: Some(why),
        } => format!("Messenger connection lost ({why}), reconnecting (attempt {attempt})…"),
        ConnectionStatus::AuthExpired => "Messenger needs you to sign in: quit, run \
                                          `./aio-messenger --direct login --replace`, then \
                                          start again"
            .into(),
        ConnectionStatus::Failed(why) => format!("Messenger: {why}"),
    }
}

fn direct_error_text(e: &AppError) -> String {
    match e {
        AppError::Protocol(why) => format!("Connector error: {why}"),
        AppError::ConnectorExited => match direct::log_path() {
            Some(p) => match log_tail(&p).as_deref().and_then(last_log_line) {
                Some(why) => format!("Messenger connector stopped: {why} (log: {})", p.display()),
                None => format!("Messenger connector stopped; its log is {}", p.display()),
            },
            None => "Messenger connector stopped".into(),
        },
        AppError::Core(why) => format!("Error: {why}"),
    }
}

/// The `/word` a message starts with, when it looks like a command rather than text such as
/// a path (`/usr/bin`) or a lone slash.
fn command_word(msg: &str) -> Option<&str> {
    let word = msg.split_whitespace().next()?;
    let name = word.strip_prefix('/')?;
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphabetic())).then_some(word)
}

/// The end of the connector's log: enough for its last line, without reading a large file.
fn log_tail(path: &std::path::Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(4096))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// The connector's last words, so a stop says why without opening the log.
fn last_log_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    let line = line
        .strip_prefix("aio-messenger-connector: ")
        .unwrap_or(line);
    let line = crate::aio_core::terminal_safe(line);
    let mut out: String = line.chars().take(120).collect();
    if line.chars().count() > 120 {
        out.push('…');
    }
    Some(out)
}

/// Image links among `events` with no thumbnail yet and none being fetched; each one
/// returned is marked as being fetched, so it is asked for once.
fn new_thumbs(
    events: &[MsgEvent],
    have: &HashMap<String, Vec<Line<'static>>>,
    pending: &mut HashSet<String>,
) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.msgtype == "m.image")
        .filter_map(|e| e.url.clone())
        .filter(|u| !have.contains_key(u) && pending.insert(u.clone()))
        .collect()
}

/// What `/react WORD` sends: an emoji as typed, or Messenger's own reaction for one of its
/// names (like, love, haha, wow, sad, angry), for terminals where an emoji is hard to type.
/// Empty stays empty (no emoji given); a plain word that is not one of those is refused, so
/// `/react xyz` never reaches Messenger as a "reaction".
fn reaction_emoji(word: &str) -> Option<String> {
    let named = match word.to_lowercase().as_str() {
        "" => "",
        "like" | "+1" | ":+1:" => "👍",
        "love" | "heart" | "<3" => "❤️",
        "haha" | "lol" => "😆",
        "wow" => "😮",
        "sad" => "😢",
        "angry" => "😠",
        _ => {
            let emoji_like = !word.is_ascii() && !word.chars().any(|c| c.is_alphanumeric());
            return emoji_like.then(|| word.to_owned());
        }
    };
    Some(named.to_owned())
}

/// Display names of members whose name, or a word of it, starts with `typed` (any case),
/// named members only, sorted and without repeats. Typed without accents it matches
/// Vietnamese names with them ("duc" finds "Đức"); typed with accents it matches only
/// those accents, so "Lân" can still be told from "Lan".
fn mention_candidates(people: &[crate::aio_core::Participant], typed: &str) -> Vec<String> {
    let lower = typed.to_lowercase();
    let key = |s: &str| search_form(typed, s);
    let mut out: Vec<String> = people
        .iter()
        .filter(|p| !p.display_name.trim().is_empty() && p.display_name != p.id)
        .filter(|p| {
            key(&p.display_name).starts_with(&lower)
                || p.display_name
                    .split_whitespace()
                    .any(|w| key(w).starts_with(&lower))
        })
        .map(|p| p.display_name.clone())
        .collect();
    out.sort_by_key(|n| n.to_lowercase());
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_sent_before_any_chat_is_open_is_handed_back() {
        let mut app = test_app();
        assert!(app.current_room.is_none());
        app.execute_input("chào cả nhà".into(), false);
        assert_eq!(app.input, "chào cả nhà");
        assert_eq!(app.cursor_byte, "chào cả nhà".len());
        assert!(
            app.status
                .starts_with("Chats are still loading: your text is kept"),
            "{}",
            app.status
        );
    }

    #[test]
    fn reactions_take_an_emoji_or_messengers_own_names() {
        assert_eq!(reaction_emoji("👍").as_deref(), Some("👍"));
        assert_eq!(reaction_emoji("❤").as_deref(), Some("❤"));
        assert_eq!(reaction_emoji("Like").as_deref(), Some("👍"));
        assert_eq!(reaction_emoji("haha").as_deref(), Some("😆"));
        assert_eq!(reaction_emoji("<3").as_deref(), Some("❤️"));
        assert_eq!(reaction_emoji("").as_deref(), Some(""));
        assert_eq!(reaction_emoji("xyz"), None);
        assert_eq!(reaction_emoji("2"), None);
        assert_eq!(
            reaction_emoji("đẹp"),
            None,
            "a Vietnamese word is not an emoji"
        );
    }

    #[test]
    fn tags_complete_with_or_without_vietnamese_accents() {
        let p = |id: &str, name: &str| crate::aio_core::Participant {
            id: id.into(),
            display_name: name.into(),
        };
        let people = [p("1", "Đức Anh"), p("2", "Lân"), p("3", "Lan"), p("4", "4")];
        assert_eq!(mention_candidates(&people, "duc"), ["Đức Anh"]);
        assert_eq!(mention_candidates(&people, "Đức"), ["Đức Anh"]);
        assert_eq!(mention_candidates(&people, "lan"), ["Lan", "Lân"]);
        assert_eq!(mention_candidates(&people, "lân"), ["Lân"]);
        assert_eq!(mention_candidates(&people, "anh"), ["Đức Anh"]);
        assert!(mention_candidates(&people, "4").is_empty());
    }

    #[test]
    fn mute_durations_are_read_and_bounded() {
        let now = 1_000_000;
        assert_eq!(mute_until("", now), Ok(-1));
        assert_eq!(mute_until("Forever", now), Ok(-1));
        assert_eq!(mute_until("15m", now), Ok(now + 15 * 60_000));
        assert_eq!(mute_until("8h", now), Ok(now + 8 * 3_600_000));
        assert_eq!(mute_until("1d", now), Ok(now + 86_400_000));
        for bad in [
            "0h",
            "-1h",
            "h",
            "2w",
            "366d",
            "1ờ",
            "abc",
            "9223372036854775807m",
        ] {
            assert!(mute_until(bad, now).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_notification_names_the_chat_and_cannot_end_its_escape_early() {
        assert_eq!(notification_text("Team 🔕"), "New message in Team 🔕");
        assert_eq!(
            notification_text("evil\x07\x1b]52;c;aGk=\x07"),
            "New message in evil]52;c;aGk="
        );
        assert_eq!(
            notification_text(&"x".repeat(100)).len(),
            "New message in ".len() + 60
        );
    }
    use crate::work_client::{SecretString, DEFAULT_HOMESERVER, DEFAULT_USER_ID};

    fn test_app() -> App {
        let session = Arc::new(SessionContext::new(
            DEFAULT_HOMESERVER.into(),
            DEFAULT_USER_ID.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        App::new_without_threads(
            session,
            true,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
        )
    }

    fn work_app() -> App {
        let session = Arc::new(SessionContext::new(
            "http://127.0.0.1:9".into(),
            DEFAULT_USER_ID.into(),
            SecretString::new("syt_test".into()),
            true,
            true,
        ));
        let mut app = App::new_without_threads(
            session,
            false,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
        );
        app.current_room = Some("!room:localhost".into());
        app
    }

    #[test]
    fn readline_editing_handles_vietnamese_utf8() {
        let mut app = test_app();
        app.handle_paste("xin chào thế giới");
        app.delete_word_back();
        assert_eq!(app.input, "xin chào thế ");
        app.move_cursor_home();
        assert_eq!(app.cursor_byte, 0);
        app.move_cursor_right();
        app.delete_forward();
        assert_eq!(app.input, "xn chào thế ");
        app.move_cursor_end();
        app.move_cursor_left();
        app.kill_to_end();
        assert_eq!(app.input, "xn chào thế");
        app.move_cursor_left();
        app.kill_to_start();
        assert_eq!(app.input, "ế");
    }

    #[test]
    fn a_pasted_block_keeps_its_lines_but_commands_and_login_stay_flat() {
        let mut app = test_app();
        app.handle_paste("dòng một\r\ndòng hai\n");
        assert_eq!(app.input, "dòng một\ndòng hai");
        assert_eq!(app.input_display(), "dòng một↵dòng hai");
        assert_eq!(
            app.input_display().chars().count(),
            app.input.chars().count()
        );
        app.insert_newline();
        app.insert_char('3');
        assert_eq!(app.input, "dòng một\ndòng hai\n3");

        let mut app = test_app();
        app.handle_paste("/send a\nb");
        assert_eq!(app.input, "/send a b");
        app.insert_newline();
        assert_eq!(app.input, "/send a b");

        let mut app = test_app();
        app.login_mode = true;
        app.handle_paste("c_user=1\nxs=2");
        assert_eq!(app.input, "c_user=1 xs=2");
    }

    #[test]
    fn attachments_are_picked_by_how_far_back_they_are() {
        let mut app = test_app();
        app.current_room = Some("!room:localhost".into());
        let ev = |msgtype: &str, body: &str| MsgEvent {
            sender: "x".into(),
            ts_ms: 1,
            msgtype: msgtype.into(),
            body: body.into(),
            url: Some(format!("https://cdn.example/{body}")),
        };
        app.messages.insert(
            "!room:localhost".into(),
            vec![
                ev("m.image", "a"),
                ev("m.text", "t"),
                ev("m.file", "b"),
                ev("m.image", "c"),
            ],
        );
        let pick = |app: &App, images: bool, n| app.nth_media(images, n).map(|e| e.body);
        assert_eq!(pick(&app, false, 1).as_deref(), Some("c"));
        assert_eq!(pick(&app, false, 2).as_deref(), Some("b"));
        assert_eq!(pick(&app, false, 3).as_deref(), Some("a"));
        assert_eq!(pick(&app, false, 4), None);
        assert_eq!(pick(&app, true, 2).as_deref(), Some("a"));
        assert_eq!(
            pick(&app, false, 0).as_deref(),
            Some("c"),
            "0 reads as the newest"
        );
        assert_eq!(
            app.latest_media(false).map(|e| e.body).as_deref(),
            Some("c")
        );
    }

    #[test]
    fn a_lost_connection_says_why_when_the_connector_does() {
        let with = connection_text(&ConnectionStatus::Reconnecting {
            attempt: 2,
            detail: Some("gateway: end of stream".into()),
        });
        assert_eq!(
            with,
            "Messenger connection lost (gateway: end of stream), reconnecting (attempt 2)…"
        );
        let without = connection_text(&ConnectionStatus::Reconnecting {
            attempt: 1,
            detail: None,
        });
        assert_eq!(
            without,
            "Messenger connection lost, reconnecting (attempt 1)…"
        );
    }

    #[test]
    fn lines_command_clamps_height() {
        let mut app = test_app();
        assert_eq!(
            app.execute_input("/lines 14".into(), false),
            CommandAction::ResizeInline(14)
        );
        assert_eq!(app.inline_lines, 14);
        assert_eq!(
            app.execute_input("/lines 99".into(), false),
            CommandAction::ResizeInline(MAX_INLINE_LINES)
        );
        assert_eq!(
            app.execute_input("/lines 2".into(), false),
            CommandAction::ResizeInline(MIN_INLINE_LINES)
        );
        assert_eq!(
            app.status, "Dock height: 6 lines (6 to 24)",
            "says why not 2"
        );
        app.execute_input("/lines 10".into(), false);
        assert_eq!(app.status, "Dock height: 10 lines");
    }

    #[test]
    fn work_client_blocks_disk_and_login_commands() {
        let mut app = work_app();
        assert!(app.frecency.is_empty());

        app.submit("/paste".into());
        assert_eq!(app.status, WORK_CLIENT_DISK_ERR);
        assert!(app.frecency.is_empty());

        app.status.clear();
        app.submit("/send /etc/hosts".into());
        assert_eq!(app.status, WORK_CLIENT_DISK_ERR);
        assert!(app.frecency.is_empty());

        app.status.clear();
        app.execute_input("/open".into(), true);
        assert_eq!(app.status, WORK_CLIENT_DISK_ERR);

        app.status.clear();
        app.execute_input("/save".into(), true);
        assert_eq!(app.status, WORK_CLIENT_DISK_ERR);

        app.status.clear();
        app.execute_input("/login".into(), true);
        assert_eq!(app.status, WORK_CLIENT_LOGIN_ERR);

        app.status.clear();
        app.execute_input("/status".into(), true);
        assert!(app.status.contains("work-client · zero-disk"));
        assert!(app.status.contains("ephemeral"));
    }

    /// Direct mode end to end against a fake connector process: list, open, history,
    /// send and its confirmation, a live message, and the refusals, with no Matrix thread.
    #[cfg(unix)]
    #[test]
    fn an_older_connector_is_not_sent_what_it_does_not_list() {
        use crate::connector::ConnectorHost;
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        let log = std::env::temp_dir().join(format!("aio-old-conn-{}", std::process::id()));
        let _ = std::fs::remove_file(&log);
        const CAPS: &str = r#"{"send_text":true,"send_attachment":false,"react":true,"full_history":true,"open_marks_read":true}"#;
        let script = format!(
            r#"echo '{{"v":1,"event":"hello","platform":"messenger","account":"100","commands":["load_conversations","load_history","send","load_more_conversations","shutdown"]}}'
echo '{{"v":1,"event":"status","status":"connected"}}'
echo '{{"v":1,"event":"conversations","conversations":[{{"id":"222","title":"Team","is_group":true,"last_activity_ms":20,"capabilities":{CAPS}}}]}}'
while IFS= read -r line; do
  case "$line" in
    *'"cmd":"load_history"'*) echo '{{"v":1,"event":"history","conversation":"222","reached_start":true,"messages":[{{"id":"mid.1","conversation":"222","sender":{{"id":"200","name":"Lan"}},"ts_ms":15,"content":{{"type":"text","text":"chào"}}}}]}}' ;;
    *'"cmd":"shutdown"'*) exit 0 ;;
    *) printf '%s\n' "$line" >> '{log}' ;;
  esac
done
"#,
            log = log.display()
        );
        let (tx, rx) = mpsc::channel();
        let host = ConnectorHost::spawn("sh", &["-c".into(), script], Stdio::null(), tx).unwrap();
        let session = Arc::new(SessionContext::new(
            "direct:".into(),
            direct::ME.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut app = App::new_direct(
            session,
            true,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
            Direct::with(Some(host), rx),
        );
        app.focused = true;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.messages.get("222").is_some_and(|m| !m.is_empty()) {
            assert!(Instant::now() < deadline, "timed out waiting for history");
            app.handle_events();
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..5 {
            app.handle_events();
        }
        app.execute_input("/react 👍".into(), false);
        assert!(app.status.contains("older than this AIO"), "{}", app.status);
        app.execute_input("/mute".into(), false);
        assert!(app.status.contains("older than this AIO"), "{}", app.status);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            std::fs::read_to_string(&log).unwrap_or_default(),
            "",
            "no mark_read, react or mute went out"
        );
        let _ = std::fs::remove_file(&log);
        // This connector never confirms a send: quitting says so instead of staying silent.
        assert_eq!(app.quit_note(Duration::from_millis(50)), None);
        app.execute_input("hẹn mai".into(), false);
        assert_eq!(
            app.quit_note(Duration::from_millis(100)).as_deref(),
            Some("1 message not confirmed when you quit: check in Messenger that it arrived")
        );
        let _ = std::fs::remove_file(&log);
    }

    #[cfg(unix)]
    #[test]
    fn the_shown_chat_is_marked_read_once_per_newest_message_and_only_when_focused() {
        use crate::connector::ConnectorHost;
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        let log = std::env::temp_dir().join(format!("aio-mark-read-{}", std::process::id()));
        let _ = std::fs::remove_file(&log);
        const CAPS: &str = r#"{"send_text":true,"send_attachment":false,"react":true,"full_history":true,"open_marks_read":true}"#;
        let script = format!(
            r#"echo '{{"v":1,"event":"hello","platform":"messenger","account":"100"}}'
echo '{{"v":1,"event":"status","status":"connected"}}'
echo '{{"v":1,"event":"conversations","conversations":[{{"id":"222","title":"Team","is_group":true,"last_activity_ms":20,"capabilities":{CAPS}}}]}}'
while IFS= read -r line; do
  case "$line" in
    *'"cmd":"load_history"'*) echo '{{"v":1,"event":"history","conversation":"222","reached_start":true,"messages":[{{"id":"mid.1","conversation":"222","sender":{{"id":"200","name":"Lan"}},"ts_ms":15,"content":{{"type":"text","text":"chào"}}}}]}}' ;;
    *'"cmd":"mark_read"'*) printf '%s\n' "$line" >> '{log}' ;;
    *'"cmd":"shutdown"'*) exit 0 ;;
  esac
done
"#,
            log = log.display()
        );
        let (tx, rx) = mpsc::channel();
        let host = ConnectorHost::spawn("sh", &["-c".into(), script], Stdio::null(), tx).unwrap();
        let session = Arc::new(SessionContext::new(
            "direct:".into(),
            direct::ME.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut app = App::new_direct(
            session,
            true,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
            Direct::with(Some(host), rx),
        );
        app.focused = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.messages.get("222").is_some_and(|m| !m.is_empty()) {
            assert!(Instant::now() < deadline, "timed out waiting for history");
            app.handle_events();
            std::thread::sleep(Duration::from_millis(5));
        }
        let lines = || {
            std::thread::sleep(Duration::from_millis(150));
            std::fs::read_to_string(&log).unwrap_or_default()
        };
        assert_eq!(lines(), "", "not focused: nothing marked");

        app.focused = true;
        for _ in 0..5 {
            app.handle_events();
        }
        let got = lines();
        assert_eq!(got.lines().count(), 1, "{got}");
        assert!(
            got.contains(r#""conversation":"222""#) && got.contains(r#""up_to_ms":15"#),
            "{got}"
        );
        let _ = std::fs::remove_file(&log);
    }

    #[test]
    fn a_typo_of_a_command_is_caught_and_paths_are_not() {
        assert_eq!(command_word("/unsnd"), Some("/unsnd"));
        assert_eq!(command_word("/foo bar"), Some("/foo"));
        assert_eq!(command_word("/usr/bin/env"), None);
        assert_eq!(command_word("/ "), None);
        assert_eq!(command_word("hello /foo"), None);
        assert_eq!(command_word("/2"), None);
    }

    #[test]
    fn a_stopped_connector_is_explained_by_its_last_log_line() {
        assert_eq!(
            last_log_line("starting\nlogin failed: no session\n\n").as_deref(),
            Some("login failed: no session")
        );
        assert_eq!(last_log_line("\n  \n"), None);
        assert_eq!(
            last_log_line("aio-messenger-connector: signed out by Messenger\n").as_deref(),
            Some("signed out by Messenger")
        );
        let long = "x".repeat(200);
        assert_eq!(last_log_line(&long).unwrap().chars().count(), 121);
    }

    #[cfg(unix)]
    #[test]
    fn copy_uses_the_local_clipboard_only_on_the_users_own_machine() {
        assert_eq!(
            clipboard_command(true, false, false, false).unwrap().0,
            "pbcopy"
        );
        assert_eq!(
            clipboard_command(false, false, true, true).unwrap().0,
            "wl-copy"
        );
        assert_eq!(
            clipboard_command(false, false, false, true).unwrap().0,
            "xclip"
        );
        assert_eq!(
            clipboard_command(true, true, false, false),
            None,
            "over SSH"
        );
        assert_eq!(clipboard_command(false, false, false, false), None);
    }

    #[test]
    fn quitting_says_which_messages_did_not_go_out() {
        assert_eq!(quit_note_text(0, 0), None);
        assert_eq!(
            quit_note_text(2, 1).unwrap(),
            "2 messages not confirmed when you quit: check in Messenger that they arrived\n\
             1 message marked \"not sent\" did not go out, and its text is not kept"
        );
    }

    #[test]
    fn direct_mode_against_a_fake_connector() {
        use crate::connector::ConnectorHost;
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        const FULL: &str = r#"{"send_text":true,"send_attachment":false,"react":false,"full_history":true,"open_marks_read":false}"#;
        const NONE: &str = r#"{"send_text":false,"send_attachment":false,"react":false,"full_history":false,"open_marks_read":false}"#;
        let script = format!(
            r#"echo '{{"v":1,"event":"hello","platform":"messenger","account":"100"}}'
echo '{{"v":1,"event":"status","status":"connected"}}'
echo '{{"v":1,"event":"conversations","conversations":[{{"id":"222","title":"Team","is_group":true,"last_activity_ms":20,"capabilities":{FULL}}},{{"id":"111","participants":[{{"id":"200","name":"Lan"}}],"e2ee":true,"muted_until_ms":-1,"last_activity_ms":10,"capabilities":{NONE}}}]}}'
while IFS= read -r line; do
  case "$line" in
    *'"cmd":"load_history"'*'"222"'*) echo '{{"v":1,"event":"history","conversation":"222","reached_start":true,"messages":[{{"id":"mid.1","conversation":"222","sender":{{"id":"200","name":"Lan"}},"ts_ms":15,"content":{{"type":"text","text":"chào cả nhóm"}}}}]}}' ;;
    *'"cmd":"load_history"'*) echo '{{"v":1,"event":"history","conversation":"111","reached_start":true,"messages":[]}}' ;;
    *'"cmd":"send"'*) echo '{{"v":1,"event":"send_confirmed","conversation":"222","local":1,"id":"mid.2","ts_ms":30}}'
                      echo '{{"v":1,"event":"received","message":{{"id":"mid.3","conversation":"222","sender":{{"id":"200","name":"Lan"}},"ts_ms":31,"content":{{"type":"text","text":"ok"}}}}}}' ;;
    *'"cmd":"shutdown"'*) exit 0 ;;
  esac
done
"#
        );
        let (tx, rx) = mpsc::channel();
        let host = ConnectorHost::spawn("sh", &["-c".into(), script], Stdio::null(), tx).unwrap();
        let session = Arc::new(SessionContext::new(
            "direct:".into(),
            direct::ME.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut app = App::new_direct(
            session,
            true,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
            Direct::with(Some(host), rx),
        );
        // Pins go to a file of this test's own, not the real one.
        let pins = std::env::temp_dir().join(format!("aio-pins-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&pins);
        app.pinned.clear();
        app.pins_path = Some(pins.clone());
        let wait = |app: &mut App, what: &str, done: &dyn Fn(&App) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(app) {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                app.handle_events();
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        wait(&mut app, "the list", &|a| a.rooms.len() == 2);
        assert_eq!(app.rooms[0].name, "Team", "most recent first");
        assert_eq!(app.rooms[1].name, "Lan 🔒 🔕");
        assert_eq!(
            app.current_room.as_deref(),
            Some("222"),
            "first chat opens itself"
        );

        wait(&mut app, "history", &|a| {
            a.messages.get("222").is_some_and(|m| !m.is_empty())
        });
        assert_eq!(app.messages["222"][0].body, "chào cả nhóm");
        assert_eq!(app.member_names.get("200").map(String::as_str), Some("Lan"));

        app.execute_input("chào".into(), false);
        app.scroll_from_bottom = 3;
        assert!(app.messages["222"]
            .last()
            .unwrap()
            .body
            .ends_with("(sending…)"));
        wait(&mut app, "the confirmation and the reply", &|a| {
            a.messages["222"].len() == 3
        });
        let bodies: Vec<&str> = app.messages["222"]
            .iter()
            .map(|m| m.body.as_str())
            .collect();
        assert_eq!(bodies, ["chào cả nhóm", "chào", "ok"]);
        assert_eq!(app.messages["222"][1].sender, direct::ME);
        // "ok" came in from Lan while reading older messages: said, until back at the newest.
        assert!(app.new_below(), "scrolled up when Lan's reply came");
        app.scroll_from_bottom = 0;
        app.handle_events();
        app.scroll_from_bottom = 3;
        assert!(!app.new_below(), "cleared once the newest was on screen");
        app.scroll_from_bottom = 0;

        // A mistyped command stays here; `//` sends text that starts with a slash.
        app.execute_input("/unsnd".into(), false);
        assert!(
            app.status.starts_with("Unknown command /unsnd"),
            "{}",
            app.status
        );
        assert_eq!(app.messages["222"].len(), 3, "the typo was not sent");
        app.execute_input("//shrug".into(), false);
        assert!(
            app.messages["222"][3].body.starts_with("/shrug"),
            "{}",
            app.messages["222"][3].body
        );

        assert_eq!(app.read_only_reason(), None);
        // Switching to the encrypted chat: read-only, and sending is refused locally.
        app.select_index(1);
        assert_eq!(app.empty_chat_text("111"), "Loading messages…");
        wait(&mut app, "the encrypted chat's history", &|a| {
            a.empty_chat_text("111") == "No messages"
        });
        assert!(
            app.status.contains("End-to-end encrypted"),
            "{}",
            app.status
        );
        assert_eq!(
            app.read_only_reason(),
            Some("🔒 read-only here: reply in the Messenger app")
        );
        let health = app.health.meta.clone();
        app.health.meta = BridgeStatus::LoggedOut("sign in again".into());
        assert!(app
            .read_only_reason()
            .is_some_and(|r| r.contains("--direct login --replace")));
        // Once other status text replaces "reconnecting", the footer still says so.
        let status = std::mem::replace(&mut app.status, "Pinned".into());
        app.health.meta = BridgeStatus::Connected;
        assert_eq!(app.link_note(), None);
        app.health.meta = BridgeStatus::Checking;
        assert_eq!(app.link_note(), None, "starting up is not reconnecting");
        app.reconnecting = true;
        assert_eq!(app.link_note(), Some("reconnecting…"));
        app.status = connection_text(&ConnectionStatus::Reconnecting {
            attempt: 2,
            detail: None,
        });
        assert_eq!(app.link_note(), None, "the status already says it");
        app.status = "Pinned".into();
        app.health.meta = BridgeStatus::Offline;
        assert_eq!(app.link_note(), Some("not connected: /reconnect"));
        app.reconnecting = false;
        app.status = status;
        app.health.meta = health;
        app.execute_input("x".into(), false);
        assert!(app.status.starts_with("Not sent:"), "{}", app.status);
        assert!(app.messages.get("111").is_none_or(|m| m.is_empty()));

        // A pinned chat goes to the top, marked, and is saved by id alone.
        app.execute_input("/pin".into(), false);
        assert!(app.status.starts_with("Pinned"), "{}", app.status);
        assert_eq!(app.rooms[0].name, "📌 Lan 🔒 🔕");
        assert_eq!(std::fs::read_to_string(&pins).unwrap(), r#"["111"]"#);
        assert_eq!(direct::load_pins(&pins), HashSet::from(["111".to_string()]));
        app.execute_input("/pin".into(), false);
        assert!(app.status.starts_with("Already pinned"), "{}", app.status);
        app.execute_input("/unpin".into(), false);
        assert_eq!(app.status, "Unpinned");
        assert_eq!(app.rooms[0].name, "Team");
        assert_eq!(std::fs::read_to_string(&pins).unwrap(), "[]");
        let _ = std::fs::remove_file(&pins);

        // Matrix-only commands are refused, and what follows /login is never echoed.
        app.execute_input("/login c_user=1; xs=secret".into(), false);
        assert!(!app.status.contains("secret"));
        app.execute_input("/p".into(), false);
        assert!(app.status.contains("not available in direct mode"));
        app.execute_input("/o".into(), false);
        assert!(app.status.contains("No media"), "{}", app.status);
        app.execute_input("/status".into(), false);
        let shown = app.help.clone().unwrap_or_default();
        // Two "ok" replies came in: one for "chào", one for "/shrug".
        for metric in ["send.ack n=1", "startup.first_list n=1", "ui.incoming n=2"] {
            assert!(shown.iter().any(|l| l.starts_with(metric)), "{shown:?}");
        }
        assert_eq!(shown[0], "connector running");
        assert!(
            shown[1].starts_with("Messenger connected · ") && shown[1].ends_with("chats listed"),
            "{shown:?}"
        );
        assert!(
            shown.iter().any(|l| l.starts_with("send.ack n=1")),
            "{shown:?}"
        );

        // Nothing went through the Matrix channel.
        assert!(app.rx.try_recv().is_err());
        assert!(app.frecency.contains_key("222"));
        drop(app);
    }

    #[test]
    fn each_image_link_is_asked_for_once() {
        let ev = |t: &str, url: Option<&str>| MsgEvent {
            sender: "200".into(),
            ts_ms: 1,
            msgtype: t.into(),
            body: "x".into(),
            url: url.map(Into::into),
        };
        let events = vec![
            ev("m.image", Some("https://a/1")),
            ev("m.file", Some("https://a/2")),
            ev("m.image", None),
            ev("m.image", Some("https://a/3")),
            ev("m.image", Some("https://a/1")),
        ];
        let mut have = HashMap::new();
        have.insert("https://a/3".to_string(), Vec::new());
        let mut pending = HashSet::new();
        assert_eq!(new_thumbs(&events, &have, &mut pending), ["https://a/1"]);
        assert!(new_thumbs(&events, &have, &mut pending).is_empty());
    }

    #[test]
    fn replies_reactions_edits_and_unsends_against_a_fake_connector() {
        use crate::connector::ConnectorHost;
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        const FULL: &str = r#"{"send_text":true,"send_attachment":false,"react":true,"full_history":true,"open_marks_read":false}"#;
        let script = format!(
            r#"echo '{{"v":1,"event":"hello","platform":"messenger","account":"100"}}'
echo '{{"v":1,"event":"status","status":"connected"}}'
echo '{{"v":1,"event":"conversations","conversations":[{{"id":"222","title":"Team","is_group":true,"last_activity_ms":20,"participants":[{{"id":"200","name":"Lan"}},{{"id":"300","name":"Minh Anh"}}],"capabilities":{FULL}}}]}}'
while IFS= read -r line; do
  case "$line" in
    *'"cmd":"load_history"'*) echo '{{"v":1,"event":"history","conversation":"222","reached_start":true,"messages":[{{"id":"mid.0","conversation":"222","sender":{{"id":"100","name":"Me"}},"from_me":true,"ts_ms":14,"content":{{"type":"text","text":"của tôi"}}}},{{"id":"mid.1","conversation":"222","sender":{{"id":"200","name":"Lan"}},"ts_ms":15,"content":{{"type":"text","text":"chào cả nhóm"}}}}]}}' ;;
    *'"cmd":"send"'*'"reply_to":"mid.1"'*) echo '{{"v":1,"event":"send_confirmed","conversation":"222","local":1,"id":"mid.5","ts_ms":40}}'
      echo '{{"v":1,"event":"read_by","conversation":"222","reader":"200","up_to_ms":40}}'
      echo '{{"v":1,"event":"typing","conversation":"222","sender":"200","typing":true}}' ;;
    *'"cmd":"send"'*) echo '{{"v":1,"event":"send_failed","conversation":"222","local":1,"error":"no reply_to"}}' ;;
    *'"cmd":"react"'*'"mid.1"'*'"👍"'*) echo '{{"v":1,"event":"reaction","conversation":"222","message":"mid.1","actor":"100","emoji":"👍"}}' ;;
    *'"cmd":"react"'*'"emoji":""'*) echo '{{"v":1,"event":"reaction","conversation":"222","message":"mid.1","actor":"100","emoji":""}}' ;;
    *'"cmd":"react"'*) echo '{{"v":1,"event":"action_failed","conversation":"222","message":"mid.0","action":"react","error":"Messenger did not confirm it in time; it may still apply"}}' ;;
    *'"cmd":"edit"'*'"mid.5"'*) echo '{{"v":1,"event":"received","message":{{"id":"mid.5","conversation":"222","sender":{{"id":"100","name":"Me"}},"from_me":true,"ts_ms":40,"content":{{"type":"text","text":"ừ nhé"}},"reply_to":"mid.1","edited":true}}}}' ;;
    *'"cmd":"mute"'*'"until_ms":-1'*) echo '{{"v":1,"event":"conversation_updated","conversation":{{"id":"222","title":"Team","is_group":true,"last_activity_ms":20,"muted_until_ms":-1,"capabilities":{FULL}}}}}' ;;
    *'"cmd":"mute"'*) echo '{{"v":1,"event":"action_failed","conversation":"222","message":"","action":"mute","error":"Messenger did not confirm it in time; it may still apply"}}' ;;
    *'"cmd":"delete_for_me"'*'"mid.0"'*) echo '{{"v":1,"event":"removed","conversation":"222","message":"mid.0"}}' ;;
    *'"cmd":"unsend"'*'"mid.5"'*) echo '{{"v":1,"event":"received","message":{{"id":"mid.5","conversation":"222","sender":{{"id":"100","name":"Me"}},"from_me":true,"ts_ms":40,"content":{{"type":"unsupported","kind":"unsent"}}}}}}' ;;
    *'"cmd":"shutdown"'*) exit 0 ;;
  esac
done
"#
        );
        let (tx, rx) = mpsc::channel();
        let host = ConnectorHost::spawn("sh", &["-c".into(), script], Stdio::null(), tx).unwrap();
        let session = Arc::new(SessionContext::new(
            "direct:".into(),
            direct::ME.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut app = App::new_direct(
            session,
            true,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
            Direct::with(Some(host), rx),
        );
        let wait = |app: &mut App, what: &str, done: &dyn Fn(&App) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(app) {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}: {}",
                    app.status
                );
                app.handle_events();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let last = |a: &App| {
            a.messages["222"]
                .last()
                .map(|m| m.body.clone())
                .unwrap_or_default()
        };
        wait(&mut app, "history", &|a| {
            a.messages.get("222").is_some_and(|m| m.len() == 2)
        });

        // Tab completes a tag from the chat's members.
        let tab = |app: &mut App, typed: &str| {
            app.input = typed.into();
            app.cursor_byte = typed.len();
            app.complete_mention()
        };
        assert!(tab(&mut app, "hỏi @mi"));
        assert_eq!(app.input, "hỏi @Minh Anh ");
        assert!(tab(&mut app, "(@an"));
        assert_eq!(app.input, "(@Minh Anh ");
        assert!(tab(&mut app, "@"));
        assert_eq!(app.input, "@");
        assert_eq!(app.status, "Tab: type more of Lan, Minh Anh");
        assert!(tab(&mut app, "@zz"));
        assert!(
            app.status.starts_with("Nobody in this chat"),
            "{}",
            app.status
        );
        assert!(!tab(&mut app, "a@b"));
        assert!(!tab(&mut app, "no tag"));
        app.input.clear();
        app.cursor_byte = 0;

        app.execute_input("/unmute".into(), false);
        assert_eq!(app.status, "Notifications for Team are already on");
        app.execute_input("/mute 2w".into(), false);
        assert!(app.status.starts_with("/mute [15m"), "{}", app.status);
        app.execute_input("/mute".into(), false);
        assert!(
            app.status
                .starts_with("Muting Team until you turn it back on"),
            "{}",
            app.status
        );
        wait(&mut app, "the mute", &|a| a.rooms[0].name == "Team 🔕");
        app.execute_input("/unmute".into(), false);
        assert!(app.status.contains("back on"), "{}", app.status);
        wait(&mut app, "the refusal", &|a| {
            a.status.starts_with("Mute change not done")
        });

        app.execute_input("/help".into(), false);
        let help = app.help.clone().expect("/help shows its lines");
        assert!(help.iter().any(|l| l.contains("/mute")) && help.len() > 5);
        app.execute_input("".into(), false);
        assert!(app.help.is_none(), "Enter closes the help");
        assert!(!app.status.contains("Enter closes"), "{}", app.status);

        app.execute_input("/find CHAO".into(), false);
        assert!(
            app.status.starts_with("1 found") && app.status.contains("1: Lan's “chào cả nhóm”"),
            "{}",
            app.status
        );
        app.execute_input("/find  tôi ".into(), false);
        assert!(app.status.contains("2: your “của tôi”"), "{}", app.status);
        app.execute_input("/find xyz".into(), false);
        assert!(
            app.status.starts_with("Nothing with “xyz” in the 2 loaded"),
            "{}",
            app.status
        );
        app.execute_input("/find".into(), false);
        assert!(app.status.starts_with("/find TEXT"), "{}", app.status);

        app.execute_input("/copy 2".into(), false);
        assert_eq!(app.take_clipboard().as_deref(), Some("của tôi"));
        assert!(
            app.status.starts_with("Copied your “của tôi”"),
            "{}",
            app.status
        );
        app.execute_input("/copy 7".into(), false);
        assert!(app.status.starts_with("Nothing copied"), "{}", app.status);
        app.execute_input("/link".into(), false);
        assert!(app.status.contains("No link"), "{}", app.status);
        app.execute_input("/link x".into(), false);
        assert!(app.status.contains("counts back"), "{}", app.status);

        app.execute_input("/reply".into(), false);
        assert!(app.status.contains("type the reply"), "{}", app.status);
        app.execute_input("/reply ừ".into(), false);
        assert!(
            app.status.contains("Lan's “chào cả nhóm”"),
            "{}",
            app.status
        );
        wait(&mut app, "the reply's confirmation", &|a| {
            a.messages["222"].len() == 3 && !last(a).contains("sending")
        });
        assert!(
            last(&app).contains("↪ Lan's “chào cả nhóm”"),
            "the reply quotes what it answers: {}",
            last(&app)
        );
        wait(&mut app, "Lan's read mark", &|a| {
            last(a).contains("✓ Seen by Lan")
        });
        assert_eq!(app.typing_text().as_deref(), Some("Lan is typing…"));

        app.execute_input("/react 👍".into(), false);
        assert!(
            app.status.starts_with("Reacting 👍 to Lan's"),
            "{}",
            app.status
        );
        wait(&mut app, "the reaction", &|a| {
            a.messages["222"][1].body.contains("[👍]")
        });
        app.execute_input("/unreact".into(), false);
        wait(&mut app, "the reaction removed", &|a| {
            !a.messages["222"][1].body.contains('👍')
        });
        app.execute_input("/react ❤ 3".into(), false);
        wait(&mut app, "the refused reaction", &|a| {
            a.status.starts_with("Reaction not done")
        });
        app.execute_input("/react ❤ 9".into(), false);
        assert!(app.status.contains("not loaded"), "{}", app.status);
        app.execute_input("/react ❤ x".into(), false);
        assert!(app.status.contains("counts back"), "{}", app.status);
        app.execute_input("/react".into(), false);
        assert!(app.status.contains("type an emoji"), "{}", app.status);
        app.execute_input("/react xyz".into(), false);
        assert!(
            app.status.contains("“xyz” is not an emoji"),
            "{}",
            app.status
        );
        app.execute_input("/react 9 ❤".into(), false);
        assert!(app.status.contains("not loaded"), "{}", app.status);

        app.execute_input("/edit ừ nhé".into(), false);
        assert!(
            app.status.starts_with("Changing your “ừ”"),
            "{}",
            app.status
        );
        wait(&mut app, "the edit", &|a| {
            last(a).contains("ừ nhé") && last(a).contains("(edited)")
        });

        app.execute_input("/unsend".into(), false);
        assert!(app.status.contains("again within 10 s"), "{}", app.status);
        assert!(!last(&app).contains("removed"));
        // Anything else in between disarms it.
        app.execute_input("/react 👍".into(), false);
        app.execute_input("/unsend".into(), false);
        assert!(app.status.contains("again within 10 s"), "{}", app.status);
        app.execute_input("/unsend".into(), false);
        assert!(app.status.contains("Removing it"), "{}", app.status);
        wait(&mut app, "the unsend", &|a| last(a).contains("removed"));

        // Oldest of the three: your "của tôi". Typed once it only asks.
        app.execute_input("/delete 3".into(), false);
        assert!(
            app.status.contains("your “của tôi”") && app.status.contains("again within 10 s"),
            "{}",
            app.status
        );
        assert_eq!(app.messages["222"].len(), 3);
        app.execute_input("/delete".into(), false);
        assert!(
            app.status.starts_with("Removing it from your view"),
            "{}",
            app.status
        );
        wait(&mut app, "the removal", &|a| a.messages["222"].len() == 2);
        assert!(app.messages["222"].iter().all(|m| m.body != "của tôi"));
        drop(app);
    }

    #[test]
    fn scrolling_is_clamped_and_kept_when_messages_arrive() {
        let (_tx, rx) = std::sync::mpsc::channel();
        let session = Arc::new(SessionContext::new(
            "direct:".into(),
            direct::ME.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut app = App::new_direct(
            session,
            true,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
            Direct::with(None, rx),
        );
        app.current_room = Some("1".into());
        app.max_scroll.set(10);
        app.scroll_up(4);
        app.scroll_up(8);
        assert_eq!(app.scroll_from_bottom, 10, "not past the top");
        app.project_messages(&ConversationId("1".into()));
        assert_eq!(
            app.scroll_from_bottom, 10,
            "a new message does not pull the view down"
        );
        app.max_scroll.set(6);
        app.scroll_down(2);
        assert_eq!(app.scroll_from_bottom, 4, "down counts from the real top");
        app.scroll_down(9);
        assert_eq!(app.scroll_from_bottom, 0);
    }

    #[test]
    fn scrolling_past_the_top_asks_for_older_messages() {
        use crate::aio_core::{Account, AccountId, Capabilities, ConnectorEvent, Conversation};
        use crate::connector::HostEvent;
        use crate::platform::Platform;
        let (tx, rx) = std::sync::mpsc::channel();
        let session = Arc::new(SessionContext::new(
            "direct:".into(),
            direct::ME.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut d = Direct::with(None, rx);
        let _ = d.store.add_account(
            Account {
                id: AccountId("100".into()),
                platform: Platform::Messenger,
                display_name: "me".into(),
                status: ConnectionStatus::Connected,
            },
            std::time::Instant::now(),
        );
        let mut app = App::new_direct(
            session,
            true,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
            d,
        );
        let id = ConversationId("1".into());
        let send = |e| {
            tx.send((std::time::Instant::now(), HostEvent::Event(e)))
                .unwrap()
        };
        send(ConnectorEvent::Conversations {
            account: AccountId("100".into()),
            conversations: vec![Conversation {
                id: id.clone(),
                account_id: AccountId("100".into()),
                platform: Platform::Messenger,
                title: "Team".into(),
                participants: vec![],
                last_activity_ms: 1,
                unread_count: 0,
                unread_known: true,
                end_to_end_encrypted: false,
                muted_until_ms: 0,
                capabilities: Capabilities::FULL,
            }],
        });
        app.handle_events();
        app.current_room = Some("1".into());
        let _ = app.direct.as_mut().unwrap().open(&id);
        send(ConnectorEvent::History {
            conversation: id.clone(),
            messages: vec![],
            reached_start: false,
        });
        app.handle_events();
        app.status.clear();
        app.max_scroll.set(0);
        app.scroll_up(4);
        assert_eq!(app.status, "Loading older messages…");
        app.status.clear();
        app.scroll_up(4);
        assert!(app.status.is_empty(), "one page at a time");
    }

    #[test]
    fn chat_list_edge_cases_and_per_chat_notices_are_said_plainly() {
        use crate::aio_core::{Account, AccountId, Capabilities, ConnectorEvent, Conversation};
        use crate::connector::HostEvent;
        use crate::platform::Platform;
        let make = |initial: Option<&str>| {
            let (tx, rx) = std::sync::mpsc::channel();
            let session = Arc::new(SessionContext::new(
                "direct:".into(),
                direct::ME.into(),
                SecretString::new(String::new()),
                false,
                false,
            ));
            let mut d = Direct::with(None, rx);
            let _ = d.store.add_account(
                Account {
                    id: AccountId("100".into()),
                    platform: Platform::Messenger,
                    display_name: "me".into(),
                    status: ConnectionStatus::Connected,
                },
                std::time::Instant::now(),
            );
            let app = App::new_direct(
                session,
                true,
                initial.map(str::to_owned),
                PlatformFilter::All,
                DEFAULT_INLINE_LINES,
                d,
            );
            (app, tx)
        };
        let list = |titles: &[&str]| ConnectorEvent::Conversations {
            account: AccountId("100".into()),
            conversations: titles
                .iter()
                .enumerate()
                .map(|(i, t)| Conversation {
                    id: ConversationId(i.to_string()),
                    account_id: AccountId("100".into()),
                    platform: Platform::Messenger,
                    title: (*t).into(),
                    participants: vec![],
                    last_activity_ms: 10 - i as i64,
                    unread_count: 0,
                    unread_known: true,
                    end_to_end_encrypted: t.starts_with("Khoá"),
                    muted_until_ms: 0,
                    capabilities: if t.starts_with("Khoá") {
                        Capabilities::READ_ONLY
                    } else {
                        Capabilities::FULL
                    },
                })
                .collect(),
        };
        let send = |tx: &std::sync::mpsc::Sender<_>, e| {
            tx.send((std::time::Instant::now(), HostEvent::Event(e)))
                .unwrap()
        };

        let (mut app, tx) = make(None);
        assert_eq!(app.no_chat_text(), "Loading chats…");
        let started = app.started;
        if let Some(earlier) = started.checked_sub(SLOW_LOAD) {
            app.started = earlier;
            assert!(app.no_chat_text().starts_with("Still loading chats"));
            app.started = started;
        }
        send(&tx, list(&[]));
        app.handle_events();
        assert!(app.no_chat_text().starts_with("No chats yet"));
        assert_eq!(app.status, app.no_chat_text());
        for cmd in [
            "/find lan",
            "/react 👍",
            "/copy",
            "/pin",
            "/mute 1h",
            "/older",
        ] {
            app.execute_input(cmd.into(), false);
            assert_eq!(app.status, NO_CHAT_OPEN, "{cmd}");
        }
        app.execute_input("chào".into(), false);
        assert!(app.status.starts_with("No chat is open: your text is kept"));
        assert_eq!(app.input, "chào");
        app.input.clear();
        app.cursor_byte = 0;

        let (mut app, tx) = make(Some("Lam"));
        send(&tx, list(&["Mẹ", "Lan"]));
        app.handle_events();
        assert_eq!(app.status, "No chat name contains “Lam”; opened the newest");
        assert_eq!(app.current_room.as_deref(), Some("0"));

        // Text that cannot go out comes back to the input instead of vanishing.
        let (mut app, tx) = make(Some("khoa"));
        send(&tx, list(&["Mẹ", "Khoá Lan"]));
        app.handle_events();
        assert_eq!(app.current_room.as_deref(), Some("1"));
        app.execute_input("em đây".into(), false);
        assert!(
            app.status.starts_with("Not sent: end-to-end"),
            "{}",
            app.status
        );
        assert_eq!(app.input, "em đây");
        app.execute_input("/unsnd".into(), false);
        assert!(app.status.starts_with("Unknown command /unsnd"));
        assert_eq!(app.input, "/unsnd");
        // Without a connector the message stays in the chat as failed, for /retry,
        // so the input is not filled a second time.
        app.input.clear();
        app.cursor_byte = 0;
        app.select_index(0);
        app.execute_input("về chưa".into(), false);
        assert_eq!(app.status, "Not sent: the connector is not running");
        assert!(app.input.is_empty());

        let (mut app, tx) = make(Some("lan"));
        send(&tx, list(&["Mẹ", "Lan"]));
        app.handle_events();
        assert_eq!(app.status, "2 chats");
        assert_eq!(app.current_room.as_deref(), Some("1"));

        let (mut app, tx) = make(Some("mẹ"));
        app.input = "chiều nay con về".into();
        send(&tx, list(&["Mẹ", "Team"]));
        app.handle_events();
        assert_eq!(app.input, "chiều nay con về", "typed while loading: kept");
        app.select_index(1);
        assert!(app.input.is_empty(), "the draft for Mẹ stays with Mẹ");
        app.input = "ok".into();
        app.select_index(0);
        assert_eq!(app.input, "chiều nay con về");
        assert_eq!(app.cursor_byte, app.input.len());
        app.input.clear();
        app.select_index(1);
        assert_eq!(app.input, "ok");
        app.select_index(0);
        assert!(app.input.is_empty(), "an emptied draft is forgotten");
        app.input = "chiều nay con về".into();
        app.filter = "zzz".into();
        app.select_index(0);
        assert!(app.current_room.is_none() && app.input.is_empty());
        app.filter.clear();
        app.select_index(0);
        assert_eq!(
            app.input, "chiều nay con về",
            "back after a search that found nothing"
        );
        assert!(!app.quit_requested('d'), "^D keeps a message being typed");
        assert!(app.status.contains("^C clears it"), "{}", app.status);
        assert!(!app.quit_requested('c') && app.input.is_empty());
        assert!(app.status.is_empty(), "the hint goes with the text");
        assert!(app.quit_requested('d') && app.quit_requested('c'));

        let (mut app, tx) = make(None);
        send(&tx, list(&["Khoá Lan", "Mẹ"]));
        app.handle_events();
        assert_eq!(app.status, E2EE_STATUS, "the newest chat is encrypted");
        app.select_index(1);
        assert!(app.status.is_empty(), "Mẹ is not encrypted: {}", app.status);
    }
}
