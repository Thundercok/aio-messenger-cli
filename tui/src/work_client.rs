use crossterm::{
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode},
};
use serde_json::{json, Value};
use std::{
    fmt,
    io::{self, Write},
    ptr,
    sync::{
        atomic::{compiler_fence, AtomicBool, Ordering},
        RwLock,
    },
    time::Duration,
};

use crate::{
    app::{DEFAULT_INLINE_LINES, MAX_INLINE_LINES, MIN_INLINE_LINES},
    platform::PlatformFilter,
};

pub const DEFAULT_HOMESERVER: &str = "http://127.0.0.1:8008";
pub const DEFAULT_USER_ID: &str = "@me:localhost";
pub const WORK_CLIENT_DISK_ERR: &str = "Disabled in --work-client (zero-disk) mode";
pub const WORK_CLIENT_LOGIN_ERR: &str = "Bridge cookie login disabled in --work-client mode";

/// Overwrite a byte slice in place with zeroes using volatile writes so the
/// compiler cannot optimize the wipe away.
pub fn wipe_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, aligned, mutable reference to a `u8`.
        unsafe { ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Zero all initialized bytes of a `String` and clear its length.
pub fn wipe_string(s: &mut String) {
    // SAFETY: We only overwrite existing bytes with 0x00 (valid UTF-8) and
    // immediately clear the string.
    unsafe {
        wipe_bytes(s.as_bytes_mut());
    }
    s.clear();
}

/// Heap string whose contents are wiped with volatile zeroes on drop and
/// redacted in `Debug` output.
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn wipe(&mut self) {
        wipe_string(&mut self.0);
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Prevent core dumps from writing process memory (tokens/messages) to disk.
#[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
pub fn disable_core_dumps() -> io::Result<()> {
    #[repr(C)]
    struct Rlimit {
        rlim_cur: u64,
        rlim_max: u64,
    }
    const RLIMIT_CORE: i32 = 4;
    extern "C" {
        fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
    }
    let zero = Rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `zero` is a valid initialized `Rlimit` struct for `RLIMIT_CORE`.
    let rc = unsafe { setrlimit(RLIMIT_CORE, &zero) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(all(unix, any(target_os = "macos", target_os = "linux"))))]
pub fn disable_core_dumps() -> io::Result<()> {
    Ok(())
}

/// Clear visible terminal screen and scrollback buffer so chat history does
/// not linger in the work PC's terminal history after exit.
pub fn clear_terminal_and_scrollback() {
    let mut out = io::stdout();
    let _ = out.write_all(b"\x1b[2J\x1b[3J\x1b[H");
    let _ = out.flush();
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOptions {
    pub work_client: bool,
    pub sidebar: bool,
    pub inline_lines: u16,
    pub platform_filter: PlatformFilter,
    pub homeserver: String,
    pub user_id: Option<String>,
    pub login_user: Option<String>,
    pub logout_on_exit: bool,
    pub allow_remote_https: bool,
    pub initial_chat: Option<String>,
    pub show_help: bool,
    pub show_version: bool,
    /// Talk to Messenger through the local connector process, with no Matrix at all.
    pub direct: bool,
}

pub fn usage_text() -> &'static str {
    // concat! keeps each line's leading spaces; a `\` line continuation would strip them.
    concat!(
        "Usage: messenger-tui [OPTIONS] [CHAT...]\n",
        "\n",
        "CHAT opens the first chat whose name contains it (Vietnamese accents and case ignored).\n",
        "Inside the app, /help lists commands and keys.\n",
        "\n",
        "Options:\n",
        "  --direct                       Messenger through the local connector: no Matrix,\n",
        "                                 Synapse, bridge or token (AIO_MESSENGER_CONNECTOR\n",
        "                                 names the connector binary)\n",
        "  -s, --sidebar, --full          Start in fullscreen sidebar mode\n",
        "  -z, --zen, --inline            Start in compact inline mode\n",
        "  -l, --lines <N>                Inline dock height in lines (6-24, default 10)\n",
        "  -p, --platform <NAME>          Initial platform filter (all|messenger|imessage|zalo)\n",
        "  -h, --help                     Show this help\n",
        "  -V, --version                  Print the version (for bug reports)\n",
        "\n",
        "Matrix mode only:\n",
        "  -w, --work-client, --memory-only\n",
        "                                 Zero-disk, memory-only mode for untrusted work PCs\n",
        "  --homeserver, --hs <URL>       Matrix homeserver URL (default: http://127.0.0.1:8008)\n",
        "  -u, --user <MXID>              Matrix user ID (auto-detected via whoami in work mode)\n",
        "  --login-user <USER>            Username for ephemeral Matrix password login (work mode)\n",
        "  --logout-on-exit               Revoke Matrix session via /logout on exit\n",
        "  --allow-remote-https           Allow non-loopback https:// homeserver in work mode\n",
        "\n",
        "Environment (Matrix mode): AIO_WORK_CLIENT=1 (work-client mode),\n",
        "AIO_HOMESERVER=<URL>, AIO_USER=<MXID>. Direct mode settings: README, section Settings.\n",
        "\n",
        "Secrets on the command line (--token) are rejected so they stay out of process\n",
        "listings and shell history.\n",
    )
}

fn is_truthy_env(v: Option<&str>) -> bool {
    matches!(
        v.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

fn parse_lines_arg(raw: &str) -> Result<u16, String> {
    let val: u16 = raw
        .parse()
        .map_err(|_| format!("invalid --lines value: {raw:?} (expected integer)"))?;
    if !(MIN_INLINE_LINES..=MAX_INLINE_LINES).contains(&val) {
        return Err(format!(
            "--lines {val}: the dock is {MIN_INLINE_LINES} to {MAX_INLINE_LINES} lines \
             (-s starts full screen)"
        ));
    }
    Ok(val)
}

fn parse_platform_arg(raw: &str) -> Result<PlatformFilter, String> {
    PlatformFilter::from_arg(raw).ok_or_else(|| {
        format!("invalid --platform value: {raw:?} (expected all|messenger|imessage|zalo)")
    })
}

pub fn parse_cli_args<I, S>(
    args: I,
    env_homeserver: Option<&str>,
    env_user: Option<&str>,
    env_work_client: Option<&str>,
) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut work_client = is_truthy_env(env_work_client);
    let mut sidebar_override: Option<bool> = None;
    let mut inline_lines = DEFAULT_INLINE_LINES;
    let mut platform_filter = PlatformFilter::All;
    let mut homeserver = env_homeserver
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_HOMESERVER)
        .to_string();
    let mut user_id = env_user
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let mut login_user: Option<String> = None;
    let mut logout_on_exit = false;
    let mut allow_remote_https = false;
    let mut show_help = false;
    let mut show_version = false;
    let mut direct = false;
    let mut query_parts: Vec<String> = Vec::new();

    let mut iter = args.into_iter().map(|s| s.as_ref().to_string());
    while let Some(arg) = iter.next() {
        if arg == "--token"
            || arg == "-t"
            || arg == "--access-token"
            || arg.starts_with("--token=")
            || arg.starts_with("--access-token=")
        {
            return Err(
                "passing secrets via --token is disabled (exposes tokens in process args); \
                 use --work-client interactive prompt instead"
                    .into(),
            );
        }

        match arg.as_str() {
            "--help" | "-h" => show_help = true,
            "--version" | "-V" => show_version = true,
            "--work-client" | "--memory-only" | "-w" => work_client = true,
            "--sidebar" | "-s" | "--full" => sidebar_override = Some(true),
            "--zen" | "-z" | "--inline" => sidebar_override = Some(false),
            "--logout-on-exit" => logout_on_exit = true,
            "--allow-remote-https" => allow_remote_https = true,
            "--direct" => direct = true,
            "--lines" | "-l" => {
                let v = iter
                    .next()
                    .ok_or_else(|| format!("{arg} requires an integer value"))?;
                inline_lines = parse_lines_arg(&v)?;
            }
            "--platform" | "-p" => {
                let v = iter
                    .next()
                    .ok_or_else(|| format!("{arg} requires a platform name"))?;
                platform_filter = parse_platform_arg(&v)?;
            }
            "--homeserver" | "--hs" => {
                let v = iter
                    .next()
                    .ok_or_else(|| format!("{arg} requires a URL value"))?;
                homeserver = v;
            }
            "--user" | "-u" => {
                let v = iter
                    .next()
                    .ok_or_else(|| format!("{arg} requires a Matrix user ID"))?;
                user_id = Some(v);
            }
            "--login-user" => {
                let v = iter
                    .next()
                    .ok_or_else(|| format!("{arg} requires a username"))?;
                login_user = Some(v);
            }
            _ if arg.starts_with("--lines=") => {
                inline_lines = parse_lines_arg(&arg["--lines=".len()..])?;
            }
            _ if arg.starts_with("--platform=") => {
                platform_filter = parse_platform_arg(&arg["--platform=".len()..])?;
            }
            _ if arg.starts_with("--homeserver=") => {
                homeserver = arg["--homeserver=".len()..].to_string();
            }
            _ if arg.starts_with("--hs=") => {
                homeserver = arg["--hs=".len()..].to_string();
            }
            _ if arg.starts_with("--user=") => {
                user_id = Some(arg["--user=".len()..].to_string());
            }
            _ if arg.starts_with("--login-user=") => {
                login_user = Some(arg["--login-user=".len()..].to_string());
            }
            _ if !arg.starts_with('-') => query_parts.push(arg),
            other => {
                return Err(format!("unknown option: {other} (try --help)"));
            }
        }
    }

    if direct && work_client {
        return Err(
            "--direct cannot be combined with --work-client: the connector keeps its \
             session on disk"
                .into(),
        );
    }
    if !show_help && !show_version && !direct {
        homeserver = validate_homeserver_url(&homeserver, work_client, allow_remote_https)?;
    }

    // In work-client mode, default to fullscreen (alternate screen) so chat text
    // does not enter the terminal scrollback buffer unless user opts into inline.
    let sidebar = sidebar_override.unwrap_or(work_client);
    let initial_chat = if query_parts.is_empty() {
        None
    } else {
        Some(query_parts.join(" "))
    };

    Ok(CliOptions {
        work_client,
        sidebar,
        inline_lines,
        platform_filter,
        homeserver,
        user_id,
        login_user,
        logout_on_exit,
        allow_remote_https,
        initial_chat,
        show_help,
        show_version,
        direct,
    })
}

fn is_loopback_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower == "[::1]" || lower == "::1" {
        return true;
    }
    let parts: Vec<&str> = lower.split('.').collect();
    if parts.len() == 4 {
        let parsed: Option<Vec<u8>> = parts.iter().map(|p| p.parse::<u8>().ok()).collect();
        if let Some(octets) = parsed {
            return octets[0] == 127;
        }
    }
    false
}

/// Validate and normalize the Matrix homeserver URL.
///
/// In `work_client` mode:
/// - Plaintext `http://` to any non-loopback host is unconditionally rejected.
/// - Non-loopback `https://` requires `allow_remote_https` so the default path
///   forces a MITM-proof local tunnel (SSH port-forward / WireGuard / Tailscale).
/// - Userinfo (`user@host`) is rejected to avoid authority confusion.
pub fn validate_homeserver_url(
    raw: &str,
    work_client: bool,
    allow_remote_https: bool,
) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("homeserver URL cannot be empty".into());
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("homeserver URL contains whitespace or control characters".into());
    }
    let (is_https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!(
            "homeserver URL must start with http:// or https:// (got: {trimmed})"
        ));
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("homeserver URL is missing host".into());
    }
    if authority.contains('@') {
        return Err("homeserver URL must not contain userinfo (@)".into());
    }

    let host = if authority.starts_with('[') {
        let end = authority
            .find(']')
            .ok_or_else(|| "invalid IPv6 literal in homeserver URL".to_string())?;
        let after = &authority[end + 1..];
        if !after.is_empty() {
            let port = after
                .strip_prefix(':')
                .ok_or_else(|| "invalid port syntax after IPv6 host".to_string())?;
            port.parse::<u16>()
                .map_err(|_| "invalid port number in homeserver URL".to_string())?;
        }
        &authority[..=end]
    } else if let Some((h, port)) = authority.rsplit_once(':') {
        port.parse::<u16>()
            .map_err(|_| "invalid port number in homeserver URL".to_string())?;
        h
    } else {
        authority
    };

    if host.is_empty() {
        return Err("homeserver URL is missing host".into());
    }

    if work_client {
        let loopback = is_loopback_host(host);
        if !is_https && !loopback {
            return Err(format!(
                "work-client mode refuses plaintext http:// to non-loopback host '{host}'; \
                 use a loopback tunnel (e.g. ssh -L 127.0.0.1:8008:127.0.0.1:8008 <home-mac>) \
                 or https:// with --allow-remote-https"
            ));
        }
        if is_https && !loopback && !allow_remote_https {
            return Err(format!(
                "work-client mode requires a loopback tunnel by default (refused remote host '{host}'); \
                 pass --allow-remote-https if using direct TLS"
            ));
        }
    }

    Ok(trimmed.to_string())
}

/// Build an HTTP client that NEVER reads `HTTP_PROXY` / `HTTPS_PROXY` env vars
/// and uses `rustls` + Mozilla `webpki-roots` (not the OS/MDM trust store).
pub fn build_direct_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .build()
}

/// Shared runtime session state. Holds the single heap copy of the Matrix
/// access token inside a `SecretString` so wiping it zeroes the secret across
/// all threads before exit.
pub struct SessionContext {
    pub homeserver: String,
    user_id: RwLock<String>,
    token: RwLock<SecretString>,
    pub work_client: bool,
    logout_on_exit: AtomicBool,
    shutdown: AtomicBool,
    agent: ureq::Agent,
}

impl SessionContext {
    pub fn new(
        homeserver: String,
        user_id: String,
        token: SecretString,
        work_client: bool,
        logout_on_exit: bool,
    ) -> Self {
        Self {
            homeserver,
            user_id: RwLock::new(user_id),
            token: RwLock::new(token),
            work_client,
            logout_on_exit: AtomicBool::new(logout_on_exit),
            shutdown: AtomicBool::new(false),
            agent: build_direct_agent(),
        }
    }

    pub fn allow_disk_persistence(&self) -> bool {
        !self.work_client
    }

    pub fn allow_bridge_probes(&self) -> bool {
        !self.work_client
    }

    pub fn allow_bridge_login(&self) -> bool {
        !self.work_client
    }

    pub fn allow_media_download(&self) -> bool {
        !self.work_client
    }

    pub fn allow_file_upload(&self) -> bool {
        !self.work_client
    }

    pub fn allow_temp_thumb_convert(&self) -> bool {
        !self.work_client
    }

    pub fn is_ephemeral(&self) -> bool {
        self.logout_on_exit.load(Ordering::SeqCst)
    }

    pub fn set_logout_on_exit(&self, v: bool) {
        self.logout_on_exit.store(v, Ordering::SeqCst);
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn set_user_id(&self, id: String) {
        if let Ok(mut u) = self.user_id.write() {
            *u = id;
        }
    }

    pub fn is_me(&self, sender: &str) -> bool {
        self.user_id
            .read()
            .map(|u| u.as_str() == sender)
            .unwrap_or(false)
    }

    fn bearer_header(&self) -> Result<SecretString, String> {
        let guard = self
            .token
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        if guard.is_empty() {
            return Err("session token wiped".into());
        }
        Ok(SecretString::new(format!("Bearer {}", guard.as_str())))
    }

    pub fn api_get(&self, path: &str) -> Result<Value, String> {
        let auth = self.bearer_header()?;
        let url = format!("{}{path}", self.homeserver);
        let resp = self
            .agent
            .get(&url)
            .set("Authorization", auth.as_str())
            .timeout(Duration::from_secs(30))
            .call()
            .map_err(|e| e.to_string())?;
        let mut v = resp.into_json::<Value>().map_err(|e| e.to_string())?;
        // Messages, names and room titles from Matrix go to the terminal.
        crate::aio_core::make_terminal_safe(&mut v);
        Ok(v)
    }

    pub fn api_get_bytes(&self, path: &str) -> Result<Vec<u8>, String> {
        let auth = self.bearer_header()?;
        let url = format!("{}{path}", self.homeserver);
        let resp = self
            .agent
            .get(&url)
            .set("Authorization", auth.as_str())
            .timeout(Duration::from_secs(30))
            .call()
            .map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        resp.into_reader()
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        Ok(bytes)
    }

    pub fn api_put(&self, path: &str, body: Value) -> Result<(), String> {
        let auth = self.bearer_header()?;
        let url = format!("{}{path}", self.homeserver);
        self.agent
            .put(&url)
            .set("Authorization", auth.as_str())
            .set("Content-Type", "application/json")
            .timeout(Duration::from_secs(15))
            .send_json(body)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn api_post(&self, path: &str, body: Value) -> Result<(), String> {
        let auth = self.bearer_header()?;
        let url = format!("{}{path}", self.homeserver);
        self.agent
            .post(&url)
            .set("Authorization", auth.as_str())
            .set("Content-Type", "application/json")
            .timeout(Duration::from_secs(15))
            .send_json(body)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn api_json(&self, method: &str, path: &str, body: Value) -> Result<Value, String> {
        let auth = self.bearer_header()?;
        let url = format!("{}{path}", self.homeserver);
        let req = match method {
            "PUT" => self.agent.put(&url),
            _ => self.agent.post(&url),
        };
        req.set("Authorization", auth.as_str())
            .set("Content-Type", "application/json")
            .timeout(Duration::from_secs(15))
            .send_json(body)
            .map_err(|e| e.to_string())?
            .into_json::<Value>()
            .map_err(|e| e.to_string())
    }

    pub fn upload_bytes(&self, path: &str, mime: &str, bytes: &[u8]) -> Result<Value, String> {
        let auth = self.bearer_header()?;
        let url = format!("{}{path}", self.homeserver);
        self.agent
            .post(&url)
            .set("Authorization", auth.as_str())
            .set("Content-Type", mime)
            .timeout(Duration::from_secs(120))
            .send_bytes(bytes)
            .map_err(|e| format!("upload: {e}"))?
            .into_json::<Value>()
            .map_err(|e| e.to_string())
    }

    pub fn whoami(&self) -> Result<String, String> {
        let val = self.api_get("/_matrix/client/v3/account/whoami")?;
        val.get("user_id")
            .and_then(|u| u.as_str())
            .map(String::from)
            .ok_or_else(|| "whoami response missing user_id".to_string())
    }

    /// Best-effort server-side session revocation.
    pub fn logout(&self) -> Result<(), String> {
        let auth = self.bearer_header()?;
        let url = format!("{}/_matrix/client/v3/logout", self.homeserver);
        self.agent
            .post(&url)
            .set("Authorization", auth.as_str())
            .set("Content-Type", "application/json")
            .timeout(Duration::from_secs(5))
            .send_json(json!({}))
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Signal background threads to stop, revoke the Matrix session if
    /// configured as ephemeral/logout-on-exit, and wipe the token and user ID
    /// from memory.
    pub fn wipe_and_shutdown(&self) -> Option<Result<(), String>> {
        self.shutdown.store(true, Ordering::SeqCst);
        let logout_result = if self.logout_on_exit.swap(false, Ordering::SeqCst) {
            let has_token = self.token.read().map(|t| !t.is_empty()).unwrap_or(false);
            if has_token {
                Some(self.logout())
            } else {
                None
            }
        } else {
            None
        };
        if let Ok(mut tok) = self.token.write() {
            tok.wipe();
        }
        if let Ok(mut uid) = self.user_id.write() {
            wipe_string(&mut uid);
        }
        logout_result
    }
}

/// Authenticate via Matrix `m.login.password` to obtain an ephemeral,
/// revocable device access token. Wipes the password and serialized request
/// payload from memory before returning.
pub fn matrix_password_login(
    agent: &ureq::Agent,
    homeserver: &str,
    user: &str,
    password: &mut SecretString,
) -> Result<(SecretString, String), String> {
    let url = format!("{homeserver}/_matrix/client/v3/login");
    let mut payload = serde_json::to_string(&json!({
        "type": "m.login.password",
        "identifier": {
            "type": "m.id.user",
            "user": user,
        },
        "password": password.as_str(),
        "initial_device_display_name": "aio-work-ephemeral",
    }))
    .map_err(|e| e.to_string())?;

    // Password is no longer needed once serialized into the request buffer.
    password.wipe();

    let call_res = agent
        .post(&url)
        .set("Content-Type", "application/json")
        .timeout(Duration::from_secs(15))
        .send_string(&payload);

    // Wipe the serialized JSON containing the password immediately after send.
    wipe_string(&mut payload);

    let resp = call_res.map_err(|e| format!("login failed: {e}"))?;
    let val: Value = resp
        .into_json()
        .map_err(|e| format!("invalid login response: {e}"))?;
    let token = val
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "login response missing access_token".to_string())?;
    let user_id = val
        .get("user_id")
        .and_then(|v| v.as_str())
        .unwrap_or(user)
        .to_string();
    Ok((SecretString::new(token.to_string()), user_id))
}

/// Read a single line from the terminal in raw mode (no shell history, no
/// local echo when `masked == true`).
fn read_tty_line(prompt: &str, masked: bool) -> io::Result<SecretString> {
    let mut out = io::stdout();
    write!(out, "{prompt}")?;
    out.flush()?;

    enable_raw_mode()?;
    let _ = execute!(out, EnableBracketedPaste);
    let mut buf = String::new();
    let res = loop {
        match event::read() {
            Ok(Event::Paste(text)) => {
                let clean = text.replace(['\r', '\n'], "");
                for c in clean.chars() {
                    buf.push(c);
                    if masked {
                        let _ = out.write_all(b"*");
                    } else {
                        let _ = write!(out, "{c}");
                    }
                }
                let _ = out.flush();
            }
            Ok(Event::Key(key)) => {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                if (key.code == KeyCode::Char('c') || key.code == KeyCode::Char('d'))
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    wipe_string(&mut buf);
                    break Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
                match key.code {
                    KeyCode::Esc => {
                        wipe_string(&mut buf);
                        break Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                    }
                    KeyCode::Enter => {
                        let _ = out.write_all(b"\r\n");
                        let _ = out.flush();
                        break Ok(SecretString::new(std::mem::take(&mut buf)));
                    }
                    KeyCode::Backspace => {
                        if buf.pop().is_some() {
                            let _ = out.write_all(b"\x08 \x08");
                            let _ = out.flush();
                        }
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        buf.push(c);
                        if masked {
                            let _ = out.write_all(b"*");
                        } else {
                            let _ = write!(out, "{c}");
                        }
                        let _ = out.flush();
                    }
                    _ => {}
                }
            }
            Ok(_) => {}
            Err(e) => {
                wipe_string(&mut buf);
                break Err(e);
            }
        }
    };
    let _ = execute!(out, DisableBracketedPaste);
    let _ = disable_raw_mode();
    if res.is_err() {
        let _ = out.write_all(b"\r\n");
        let _ = out.flush();
    }
    res
}

/// Interactive zero-disk authentication flow for `--work-client` mode.
/// Credentials live strictly in RAM and are never read from or written to disk.
pub fn prompt_work_client_auth(opts: &CliOptions) -> io::Result<SessionContext> {
    let mut out = io::stdout();
    writeln!(out, "aio-messenger [WORK-CLIENT · ZERO-DISK · MEMORY-ONLY]")?;
    writeln!(out, "Homeserver: {}", opts.homeserver)?;

    let use_password = if opts.login_user.is_some() {
        true
    } else {
        writeln!(
            out,
            "  [1] Password login (ephemeral device, auto-revoked on exit)"
        )?;
        writeln!(
            out,
            "  [2] Access token (memory-only, validated via whoami)"
        )?;
        let choice = read_tty_line("Auth method [1/2] (default 1): ", false)?;
        let c = choice.as_str().trim();
        !matches!(c, "2" | "t" | "token")
    };

    let agent = build_direct_agent();
    if use_password {
        let user = if let Some(u) = &opts.login_user {
            u.clone()
        } else {
            let default_user = opts.user_id.as_deref().unwrap_or(DEFAULT_USER_ID);
            let prompt = format!("Matrix user [{default_user}]: ");
            let entered = read_tty_line(&prompt, false)?;
            let trimmed = entered.as_str().trim();
            if trimmed.is_empty() {
                default_user.to_string()
            } else {
                trimmed.to_string()
            }
        };
        let mut password = read_tty_line("Matrix password: ", true)?;
        if password.as_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "password cannot be empty",
            ));
        }
        let (token, resolved_user) =
            matrix_password_login(&agent, &opts.homeserver, &user, &mut password)
                .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e))?;
        clear_terminal_and_scrollback();
        Ok(SessionContext::new(
            opts.homeserver.clone(),
            opts.user_id.clone().unwrap_or(resolved_user),
            token,
            true,
            true, // Always revoke ephemeral password-login sessions on exit.
        ))
    } else {
        let token = read_tty_line("Matrix access token: ", true)?;
        let trimmed = token.as_str().trim();
        if trimmed.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "access token cannot be empty",
            ));
        }
        let clean_token = SecretString::new(trimmed.to_string());
        drop(token);
        let ctx = SessionContext::new(
            opts.homeserver.clone(),
            opts.user_id
                .clone()
                .unwrap_or_else(|| DEFAULT_USER_ID.to_string()),
            clean_token,
            true,
            opts.logout_on_exit,
        );
        match ctx.whoami() {
            Ok(uid) => {
                if opts.user_id.is_none() {
                    ctx.set_user_id(uid);
                }
                clear_terminal_and_scrollback();
                Ok(ctx)
            }
            Err(e) => {
                ctx.set_logout_on_exit(false);
                ctx.wipe_and_shutdown();
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("token validation (/account/whoami) failed: {e}"),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_keeps_its_indentation_and_points_to_in_app_help() {
        let text = usage_text();
        for opt in ["--direct", "-s, --sidebar", "-h, --help", "--homeserver"] {
            assert!(
                text.lines().any(|l| l.starts_with(&format!("  {opt}"))),
                "{opt} is not indented"
            );
        }
        assert!(text.contains("/help lists commands and keys"));
        assert!(
            text.lines().all(|l| l.chars().count() <= 92),
            "a line is too wide"
        );
    }

    #[test]
    fn wipe_string_zeroes_bytes_and_clears() {
        let mut s = String::from("syt_super_secret_token_12345");
        let ptr = s.as_ptr();
        let len = s.len();
        wipe_string(&mut s);
        assert!(s.is_empty());
        // SAFETY: Capacity is unchanged after `clear()`, so the first `len`
        // bytes of the allocation are still owned by `s`.
        let raw = unsafe { std::slice::from_raw_parts(ptr, len) };
        assert!(raw.iter().all(|&b| b == 0));
    }

    #[test]
    fn secret_string_redacts_debug() {
        let s = SecretString::new("top_secret".into());
        assert_eq!(format!("{s:?}"), "[REDACTED]");
    }

    #[test]
    fn cli_rejects_token_flag_in_any_form() {
        for bad in [
            vec!["--work-client", "--token", "abc"],
            vec!["--token=abc"],
            vec!["-t", "abc"],
            vec!["--access-token", "abc"],
            vec!["--access-token=abc"],
        ] {
            let err = parse_cli_args(bad, None, None, None).unwrap_err();
            assert!(err.contains("--token is disabled"), "unexpected err: {err}");
        }
    }

    #[test]
    fn cli_work_client_defaults_to_fullscreen_and_validates_transport() {
        let opts = parse_cli_args(["--work-client"], None, None, None).unwrap();
        assert!(opts.work_client);
        assert!(opts.sidebar);
        assert_eq!(opts.homeserver, DEFAULT_HOMESERVER);

        let inline_opts = parse_cli_args(
            ["--memory-only", "--inline", "--lines=14", "-p", "zalo"],
            None,
            None,
            None,
        )
        .unwrap();
        assert!(inline_opts.work_client);
        assert!(!inline_opts.sidebar);
        assert_eq!(inline_opts.inline_lines, 14);
        assert_eq!(inline_opts.platform_filter, PlatformFilter::Zalo);
        // Out of range is said, not quietly changed to the nearest height.
        let err = parse_cli_args(["--direct", "-l", "50"], None, None, None).unwrap_err();
        assert!(err.contains("6 to 24 lines"), "{err}");
        assert!(parse_cli_args(["--direct", "--lines=3"], None, None, None).is_err());
        let ok = parse_cli_args(["--direct", "-l", "24"], None, None, None).unwrap();
        assert_eq!(ok.inline_lines, 24);
    }

    #[test]
    fn transport_validation_enforces_loopback_and_blocks_plaintext_remote() {
        // Loopback http & https allowed in work-client mode
        assert_eq!(
            validate_homeserver_url("http://127.0.0.1:8008/", true, false).unwrap(),
            "http://127.0.0.1:8008"
        );
        assert_eq!(
            validate_homeserver_url("http://localhost:18008", true, false).unwrap(),
            "http://localhost:18008"
        );
        assert_eq!(
            validate_homeserver_url("http://[::1]:8008", true, false).unwrap(),
            "http://[::1]:8008"
        );
        assert_eq!(
            validate_homeserver_url("https://127.0.0.1:8448", true, false).unwrap(),
            "https://127.0.0.1:8448"
        );

        // Plaintext remote http ALWAYS rejected in work-client mode
        assert!(validate_homeserver_url("http://home.example.com:8008", true, false).is_err());
        assert!(validate_homeserver_url("http://home.example.com:8008", true, true).is_err());
        assert!(validate_homeserver_url("http://192.168.1.10:8008", true, true).is_err());

        // Remote https requires explicit opt-in
        assert!(validate_homeserver_url("https://home.example.com", true, false).is_err());
        assert_eq!(
            validate_homeserver_url("https://home.example.com/", true, true).unwrap(),
            "https://home.example.com"
        );

        // Authority confusion rejected
        assert!(validate_homeserver_url("http://127.0.0.1@evil.com:8008", true, false).is_err());
        assert!(validate_homeserver_url("ftp://127.0.0.1:8008", true, false).is_err());
    }

    #[test]
    fn session_wipe_clears_token_and_blocks_further_requests() {
        let ctx = SessionContext::new(
            DEFAULT_HOMESERVER.into(),
            "@alice:localhost".into(),
            SecretString::new("syt_test_token".into()),
            true,
            false,
        );
        assert!(ctx.is_me("@alice:localhost"));
        assert!(!ctx.is_shutdown());
        assert!(!ctx.allow_disk_persistence());
        assert!(!ctx.allow_media_download());
        ctx.wipe_and_shutdown();
        assert!(ctx.is_shutdown());
        assert!(ctx.api_get("/_matrix/client/v3/joined_rooms").is_err());
    }

    #[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn disable_core_dumps_sets_rlimit_core_zero() {
        disable_core_dumps().unwrap();
        #[repr(C)]
        struct Rlimit {
            rlim_cur: u64,
            rlim_max: u64,
        }
        extern "C" {
            fn getrlimit(resource: i32, rlim: *mut Rlimit) -> i32;
        }
        let mut cur = Rlimit {
            rlim_cur: 1,
            rlim_max: 1,
        };
        let rc = unsafe { getrlimit(4, &mut cur) };
        assert_eq!(rc, 0);
        assert_eq!(cur.rlim_cur, 0);
        assert_eq!(cur.rlim_max, 0);
    }

    #[test]
    fn cli_direct_flag() {
        let v = parse_cli_args(["--version"], Some("not a url"), None, None).unwrap();
        assert!(v.show_version, "needs no valid homeserver");
        assert!(
            parse_cli_args(["-V"], None, None, None)
                .unwrap()
                .show_version
        );
        let o = parse_cli_args(["--direct", "team"], None, None, None).unwrap();
        assert!(o.direct && !o.work_client);
        assert_eq!(o.initial_chat.as_deref(), Some("team"));
        // A homeserver that would fail validation does not matter in direct mode.
        assert!(parse_cli_args(["--direct"], Some("http://example.com"), None, None).is_ok());
        assert!(parse_cli_args(["--direct", "-w"], None, None, None).is_err());
        assert!(
            !parse_cli_args(Vec::<String>::new(), None, None, None)
                .unwrap()
                .direct
        );
    }
}
