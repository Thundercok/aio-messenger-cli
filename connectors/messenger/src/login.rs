//! `login`: the user signs in to messenger.com in a Chrome window this command opens, by
//! hand (password, 2FA, checkpoints: all theirs). Once the browser holds a signed-in
//! messenger.com session (`c_user` and `xs` for messenger.com, not only facebook.com) and
//! messenger.com itself serves the signed-in page for those cookies, they are saved.
//!
//! Adapted from Beirun/messenger-cli `src/login.rs` (AGPL-3.0-only). Differences: no flag
//! that hides automation from the site; the session goes through `session::save_login`
//! (atomic, 0600, no silent replace); full cookie attributes are kept so the jar can send
//! them correctly; nothing printed contains a cookie value.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use messenger_client::cookies::Jar;
use serde_json::{Value, json};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

use crate::session;
use crate::web::{PageState, Web};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

const LOGIN_URL: &str = "https://www.messenger.com/";

pub async fn run(path: &Path, replace: bool) -> Result<()> {
    if path.exists() && !replace {
        bail!(
            "a session is already saved at {}; pass --replace to sign in again over it",
            path.display()
        );
    }
    login_timeout(std::env::var("AIO_LOGIN_TIMEOUT").ok().as_deref())?;
    if let Some(why) = no_screen(
        cfg!(target_os = "linux"),
        std::env::var_os("DISPLAY"),
        std::env::var_os("WAYLAND_DISPLAY"),
        path,
    ) {
        bail!(why);
    }
    let chrome = find_chrome()?;
    let profile = profile_dir()?;
    make_private_dir(&profile).context("creating the browser profile directory")?;
    let mut child = launch(&chrome, &profile)?;
    eprintln!(
        "Sign in to Messenger in the Chrome window that opened. Waiting up to {} s.",
        timeout().as_secs()
    );
    let outcome = capture(&profile).await;
    let _ = child.kill();
    let _ = child.wait();
    let jar = outcome?;
    let account = session::save_login(path, &jar, replace)?;
    eprintln!("{}", signed_in_text(&account, path));
    Ok(())
}

/// The last thing `login` prints: what happened and what to run next.
fn signed_in_text(account: &str, path: &Path) -> String {
    format!(
        "Signed in as account {account}. Session saved to {} (mode 600).\n\
         Start chatting with: ./aio-messenger --direct",
        path.display()
    )
}

/// `login` with a session already saved: nothing is wrong, so say what to run instead.
pub fn already_signed_in_text(path: &Path) -> String {
    format!(
        "Already signed in: a session is saved at {}.\n\
         Start chatting: ./aio-messenger --direct · test it: ./aio-messenger --direct check\n\
         Signed out by Meta? Sign in again over it: ./aio-messenger --direct login --replace",
        path.display()
    )
}

/// Why `login` gave up waiting, and how to get more time.
fn timed_out_text(last: Option<&str>, secs: u64) -> String {
    let why = match last {
        Some(v) => format!("messenger.com never accepted the session ({v})"),
        None => "the sign-in was not finished".into(),
    };
    format!(
        "timed out after {secs} s: {why}. Run login again; AIO_LOGIN_TIMEOUT=600 gives \
         10 minutes"
    )
}

fn timeout() -> Duration {
    login_timeout(std::env::var("AIO_LOGIN_TIMEOUT").ok().as_deref()).unwrap_or(DEFAULT_TIMEOUT)
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// `AIO_LOGIN_TIMEOUT`: whole seconds, 30 to 3600. Anything else is refused with what it
/// takes, rather than quietly waiting the default 300 s.
fn login_timeout(raw: Option<&str>) -> Result<Duration> {
    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(DEFAULT_TIMEOUT);
    };
    match raw.parse::<u64>() {
        Ok(secs) if (30..=3600).contains(&secs) => Ok(Duration::from_secs(secs)),
        _ => bail!(
            "AIO_LOGIN_TIMEOUT={raw} is not a number of seconds from 30 to 3600 \
             (600 is 10 minutes)"
        ),
    }
}

fn launch(chrome: &Path, profile: &Path) -> Result<Child> {
    let _ = fs::remove_file(profile.join("DevToolsActivePort"));
    Command::new(chrome)
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(LOGIN_URL)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("launching {}", chrome.display()))
}

async fn capture(profile: &Path) -> Result<Jar> {
    let (port, path) = wait_for_devtools(&profile.join("DevToolsActivePort")).await?;
    let mut ws = connect(port, &path).await?;
    let result = poll(&mut ws).await;
    let _ = ws
        .send(Message::Text(
            json!({"id": 0, "method": "Browser.close"})
                .to_string()
                .into(),
        ))
        .await;
    result
}

async fn poll(ws: &mut Ws) -> Result<Jar> {
    let deadline = Instant::now() + timeout();
    let web = Web::new()?;
    let mut id = 0u64;
    let mut last: Option<String> = None;
    loop {
        let cookies = get_cookies(ws, &mut id)
            .await
            .context("the browser closed before sign-in finished")?;
        if signed_in(&cookies) {
            let mut jar = to_jar(&cookies)?;
            // The cookies alone do not prove messenger.com accepts them: confirm with the
            // same request `run` starts with before anything is saved. Cookies it rotates
            // are saved with the rest.
            let verdict = match web.home(&mut jar).await {
                Ok((state, config)) if accepted(state, config.is_some()) => return Ok(jar),
                Ok((state, _)) => format!("messenger.com answered {state:?}"),
                Err(e) => format!("{e}"),
            };
            if last.as_deref() != Some(verdict.as_str()) {
                eprintln!("Cookies found, but not accepted yet ({verdict}); still waiting.");
                last = Some(verdict);
            }
        }
        if Instant::now() >= deadline {
            bail!(timed_out_text(last.as_deref(), timeout().as_secs()));
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// What `run` would go on with: the signed-in page, or an unrecognised page that still
/// carries the client config.
fn accepted(state: PageState, has_config: bool) -> bool {
    state == PageState::Active || (state == PageState::Unknown && has_config)
}

async fn wait_for_devtools(port_file: &Path) -> Result<(u16, String)> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(contents) = fs::read_to_string(port_file) {
            let mut lines = contents.lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next())
                && let Ok(port) = port.trim().parse::<u16>()
            {
                return Ok((port, path.trim().to_owned()));
            }
        }
        if Instant::now() >= deadline {
            bail!("Chrome did not open a DevTools port");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn connect(port: u16, path: &str) -> Result<Ws> {
    let url = format!("ws://127.0.0.1:{port}{path}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match connect_async(&url).await {
            Ok((ws, _)) => return Ok(ws),
            Err(e) if Instant::now() >= deadline => {
                return Err(e).context("connecting to the browser's DevTools");
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

async fn get_cookies(ws: &mut Ws, id: &mut u64) -> Result<Vec<Value>> {
    *id += 1;
    ws.send(Message::Text(
        json!({"id": *id, "method": "Storage.getCookies"})
            .to_string()
            .into(),
    ))
    .await
    .context("asking the browser for cookies")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .context("the browser did not answer")?
            .context("the DevTools socket closed")?
            .context("DevTools socket error")?;
        let Message::Text(text) = msg else { continue };
        let value: Value =
            serde_json::from_str(text.as_str()).context("parsing a DevTools reply")?;
        if value.get("id").and_then(Value::as_u64) != Some(*id) {
            continue;
        }
        if value.get("error").is_some() {
            bail!("the browser refused the cookie request");
        }
        return Ok(value
            .pointer("/result/cookies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default());
    }
}

fn is_meta(domain: &str) -> bool {
    let d = domain.trim_start_matches('.');
    ["facebook.com", "messenger.com", "fb.com"]
        .iter()
        .any(|m| d == *m || d.ends_with(&format!(".{m}")))
}

/// Cookies the connector sends to www.messenger.com. A Facebook sign-in sets `c_user` and
/// `xs` on facebook.com first; messenger.com only sets its own after the redirect back.
fn is_messenger(domain: &str) -> bool {
    let d = domain.trim_start_matches('.');
    d == "messenger.com" || d == "www.messenger.com"
}

fn signed_in(cookies: &[Value]) -> bool {
    let has = |name: &str| {
        cookies.iter().any(|c| {
            c.get("name").and_then(Value::as_str) == Some(name)
                && c.get("domain")
                    .and_then(Value::as_str)
                    .is_some_and(is_messenger)
                && c.get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|v| !v.is_empty())
        })
    };
    has("c_user") && has("xs")
}

/// CDP cookies to the jar's (Playwright) shape, Meta's domains only.
fn to_jar(cookies: &[Value]) -> Result<Jar> {
    let kept: Vec<Value> = cookies
        .iter()
        .filter(|c| c.get("domain").and_then(Value::as_str).is_some_and(is_meta))
        .map(|c| {
            let s = |k: &str| c.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
            let session = c.get("session").and_then(Value::as_bool).unwrap_or(false);
            let expires = if session {
                -1.0
            } else {
                c.get("expires").and_then(Value::as_f64).unwrap_or(-1.0)
            };
            json!({
                "name": s("name"),
                "value": s("value"),
                "domain": s("domain"),
                "path": c.get("path").and_then(Value::as_str).unwrap_or("/"),
                "expires": expires,
                "secure": c.get("secure").and_then(Value::as_bool).unwrap_or(false),
                "httpOnly": c.get("httpOnly").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect();
    if kept.is_empty() {
        bail!("the browser holds no Messenger cookies");
    }
    Jar::from_json(&Value::Array(kept).to_string()).context("building the cookie jar")
}

/// Deletes the sign-in browser profile, which stays signed in to Facebook and Messenger
/// after `login`. `Ok(false)`: there was none.
pub fn forget_profile() -> Result<bool> {
    remove_profile(&profile_dir()?)
}

fn remove_profile(dir: &Path) -> Result<bool> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("removing {}", dir.display())),
    }
}

/// The browser profile holds a signed-in Facebook and Messenger login: only its owner may
/// open it. Folders made here are 0700, and a profile left by an older version is narrowed.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// `$XDG_DATA_HOME/aio/messenger/chrome-profile`, else `~/.local/share/...`. The profile
/// keeps the browser signed in, so a later `login --replace` may not need the password.
pub fn profile_dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("HOME is not set")?;
    Ok(base.join("aio/messenger/chrome-profile"))
}

/// Why sign-in cannot open its browser window here: on Linux with neither an X nor a
/// Wayland display, as over plain SSH. None where a window can open (or on macOS, where
/// the window goes to the Mac's own screen).
fn no_screen(
    linux: bool,
    display: Option<std::ffi::OsString>,
    wayland: Option<std::ffi::OsString>,
    session: &Path,
) -> Option<String> {
    let set = |v: &Option<std::ffi::OsString>| v.as_ref().is_some_and(|v| !v.is_empty());
    if !linux || set(&display) || set(&wayland) {
        return None;
    }
    Some(format!(
        "sign-in opens a Chrome window, and this session has no screen (DISPLAY and \
         WAYLAND_DISPLAY are unset, as over plain SSH). Sign in on a computer with a screen \
         with `./aio-messenger --direct login`, then copy the session file it saves to {} here \
         (for example with scp, keeping it mode 600: it is a secret, never paste it into a \
         chat). `ssh -X` with an X server on your side also works",
        session.display()
    ))
}

pub fn find_chrome() -> Result<PathBuf> {
    pick_chrome(
        std::env::var_os("AIO_CHROME"),
        std::env::var_os("PATH").unwrap_or_default(),
        |p| p.is_file(),
    )
}

const MAC_BROWSERS: [&str; 3] = [
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
];
const PATH_BROWSERS: [&str; 4] = [
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
];

fn pick_chrome(
    chosen: Option<std::ffi::OsString>,
    path: std::ffi::OsString,
    exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf> {
    if let Some(p) = chosen {
        let p = PathBuf::from(p);
        if !exists(&p) {
            bail!(
                "AIO_CHROME is set to {}, which is not a file; point it at the browser \
                 executable itself",
                p.display()
            );
        }
        return Ok(p);
    }
    if let Some(app) = MAC_BROWSERS.iter().find(|a| exists(Path::new(a))) {
        return Ok(app.into());
    }
    if let Some(p) = std::env::split_paths(&path)
        .flat_map(|d| PATH_BROWSERS.iter().map(move |n| d.join(n)))
        .find(|p| exists(p))
    {
        return Ok(p);
    }
    bail!(
        "sign-in needs Google Chrome or Chromium, and none was found (looked for {} in \
         /Applications and on PATH). Install one, or set AIO_CHROME to a Chromium-based \
         browser's executable, e.g. AIO_CHROME=/usr/bin/brave-browser",
        PATH_BROWSERS.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_timeout_is_whole_seconds_or_refused() {
        assert_eq!(login_timeout(None).unwrap(), DEFAULT_TIMEOUT);
        assert_eq!(login_timeout(Some(" ")).unwrap(), DEFAULT_TIMEOUT);
        assert_eq!(
            login_timeout(Some("600")).unwrap(),
            Duration::from_secs(600)
        );
        for bad in ["10m", "-5", "5", "99999", "abc"] {
            let e = login_timeout(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("30 to 3600"), "{bad}: {e}");
        }
    }

    #[test]
    fn the_browser_profile_can_be_removed_once() {
        let base = std::env::temp_dir().join(format!("aio-rmprofile-{}", std::process::id()));
        let profile = base.join("chrome-profile");
        fs::create_dir_all(profile.join("Default")).unwrap();
        fs::write(profile.join("Default/Cookies"), b"x").unwrap();
        assert!(remove_profile(&profile).unwrap());
        assert!(!profile.exists());
        assert!(!remove_profile(&profile).unwrap());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_browser_profile_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("aio-profile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let profile = base.join("aio/messenger/chrome-profile");
        make_private_dir(&profile).unwrap();
        assert_eq!(mode(&profile), 0o700);
        assert_eq!(mode(&base.join("aio")), 0o700);
        // A profile an older version left open is narrowed.
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o755)).unwrap();
        make_private_dir(&profile).unwrap();
        assert_eq!(mode(&profile), 0o700);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn login_ends_by_saying_what_to_run_next() {
        let ok = signed_in_text("100", Path::new("/s.json"));
        assert!(ok.contains("account 100") && ok.contains("/s.json"), "{ok}");
        assert!(ok.ends_with("./aio-messenger --direct"), "{ok}");
        let again = already_signed_in_text(Path::new("/s.json"));
        assert!(
            again.starts_with("Already signed in") && again.contains("/s.json"),
            "{again}"
        );
        assert!(again.ends_with("login --replace"), "{again}");
        let slow = timed_out_text(None, 300);
        assert!(slow.starts_with("timed out after 300 s"), "{slow}");
        assert!(slow.contains("AIO_LOGIN_TIMEOUT=600"), "{slow}");
        let refused = timed_out_text(Some("messenger.com answered Checkpoint"), 300);
        assert!(refused.contains("never accepted the session"), "{refused}");
    }

    #[test]
    fn without_a_screen_sign_in_says_how_to_bring_a_session_over() {
        let p = Path::new("/home/u/.config/aio/messenger/session.json");
        let why = no_screen(true, None, Some("".into()), p).unwrap();
        assert!(why.contains("no screen"), "{why}");
        assert!(why.contains("copy the session file"), "{why}");
        assert!(why.contains(&p.display().to_string()), "{why}");
        assert!(no_screen(true, Some(":0".into()), None, p).is_none());
        assert!(no_screen(true, None, Some("wayland-0".into()), p).is_none());
        assert!(
            no_screen(false, None, None, p).is_none(),
            "macOS opens on its own screen"
        );
    }

    #[test]
    fn a_missing_browser_is_explained_with_what_to_install_or_set() {
        let none = pick_chrome(None, "/nowhere".into(), |_| false)
            .unwrap_err()
            .to_string();
        assert!(none.contains("Install one, or set AIO_CHROME"), "{none}");
        let bad = pick_chrome(Some("/opt/chrom".into()), "".into(), |_| false)
            .unwrap_err()
            .to_string();
        assert!(
            bad.contains("AIO_CHROME is set to /opt/chrom, which is not a file"),
            "{bad}"
        );
        let found = pick_chrome(None, "/a:/b".into(), |p| p == Path::new("/b/chromium")).unwrap();
        assert_eq!(found, Path::new("/b/chromium"));
        let mac = pick_chrome(None, "/b".into(), |p| {
            p.starts_with("/Applications/Chromium.app") || p == Path::new("/b/chromium")
        })
        .unwrap();
        assert!(
            mac.starts_with("/Applications/Chromium.app"),
            "the app bundle comes first"
        );
    }

    fn c(name: &str, value: &str, domain: &str) -> Value {
        json!({"name": name, "value": value, "domain": domain, "path": "/",
               "expires": 1.9e9, "secure": true, "httpOnly": true, "session": false})
    }

    #[test]
    fn signed_in_needs_both_messenger_cookies() {
        let both = vec![
            c("c_user", "100", ".messenger.com"),
            c("xs", "s", ".messenger.com"),
        ];
        assert!(signed_in(&both));
        assert!(!signed_in(&both[..1]));
        // A Facebook sign-in mid-redirect: the session messenger.com needs is not there yet.
        let facebook = vec![
            c("c_user", "100", ".facebook.com"),
            c("xs", "s", ".facebook.com"),
        ];
        assert!(!signed_in(&facebook));
        let mixed = vec![
            c("c_user", "100", ".facebook.com"),
            c("xs", "s", ".messenger.com"),
        ];
        assert!(!signed_in(&mixed));
        let elsewhere = vec![
            c("c_user", "100", ".evilmessenger.com"),
            c("xs", "s", ".messenger.com"),
        ];
        assert!(!signed_in(&elsewhere));
    }

    #[test]
    fn only_a_usable_page_is_accepted() {
        assert!(accepted(PageState::Active, false));
        assert!(accepted(PageState::Unknown, true));
        assert!(!accepted(PageState::Unknown, false));
        assert!(!accepted(PageState::LoginRequired, true));
        assert!(!accepted(PageState::Checkpoint, true));
        assert!(!accepted(PageState::Blocked, true));
    }

    #[test]
    fn keeps_only_meta_cookies_with_attributes() {
        let jar = to_jar(&[
            c("c_user", "100", ".facebook.com"),
            c("xs", "s", ".messenger.com"),
            c("other", "x", "example.com"),
        ])
        .unwrap();
        assert_eq!(jar.get("c_user"), Some("100"));
        assert_eq!(jar.get("other"), None);
        let json = jar.to_json();
        assert!(json.contains("\"httpOnly\":true"));
        assert!(to_jar(&[c("a", "b", "example.com")]).is_err());
    }
}
