use serde_json::{json, Value};
use std::{
    env, fs,
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    sync::{mpsc::Sender, Arc},
    thread,
    time::Duration,
};

use crate::{
    matrix::{home_dir, txn_id, url_encode, UiEvent},
    platform::{BridgeHealth, BridgeStatus},
    work_client::{SessionContext, WORK_CLIENT_LOGIN_ERR},
};

const LOGIN_BOT: &str = "@facebookbot:localhost";
const FB_REQUIRED: [&str; 3] = ["c_user", "xs", "datr"];

fn bridge_dir() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        // tui/target/release/messenger-tui -> repo root -> bridge/
        if let Some(root) = exe
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
            let candidate = root.join("bridge");
            if candidate.is_dir() {
                return candidate;
            }
        }
    }
    home_dir().join("Documents/Github/aio-messenger-cli/bridge")
}

fn read_provision_secret(rel_path: &str) -> Option<String> {
    let cfg = bridge_dir().join(rel_path);
    let text = fs::read_to_string(cfg).ok()?;
    text.lines().find_map(|line| {
        let v = line
            .trim()
            .strip_prefix("shared_secret:")?
            .trim()
            .trim_matches('"')
            .to_string();
        (!v.is_empty() && v != "generate" && v != "null").then_some(v)
    })
}

fn check_mautrix_provision(port: u16, rel_cfg: &str) -> BridgeStatus {
    let Some(secret) = read_provision_secret(rel_cfg) else {
        return BridgeStatus::Unconfigured;
    };
    let url =
        format!("http://127.0.0.1:{port}/_matrix/provision/v3/whoami?user_id=%40me%3Alocalhost");
    let resp = ureq::get(&url)
        .set("Authorization", &format!("Bearer {secret}"))
        .timeout(Duration::from_secs(3))
        .call();
    let v: Value = match resp {
        Ok(r) => match r.into_json() {
            Ok(v) => v,
            Err(_) => return BridgeStatus::Offline,
        },
        Err(_) => return BridgeStatus::Offline,
    };
    let logins = v["logins"].as_array().cloned().unwrap_or_default();
    if logins.iter().any(|l| l["state_event"] == "CONNECTED") {
        return BridgeStatus::Connected;
    }
    let state = logins
        .first()
        .and_then(|l| l["state_event"].as_str())
        .unwrap_or("NONE")
        .to_string();
    BridgeStatus::LoggedOut(state)
}

fn check_tcp_open(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(800)).is_ok()
}

fn check_imessage() -> BridgeStatus {
    if !bridge_dir().join("imessage/config.yaml").is_file() {
        return BridgeStatus::Unconfigured;
    }
    if check_tcp_open(29320) {
        BridgeStatus::Connected
    } else {
        BridgeStatus::Offline
    }
}

fn check_zalo() -> BridgeStatus {
    let bridge = check_mautrix_provision(29340, "zalo/config.yaml");
    if !matches!(bridge, BridgeStatus::Connected) {
        return bridge;
    }
    // Also confirm the Node sidecar session is logged in.
    let Ok(token) = fs::read_to_string(bridge_dir().join("zalo/state/sidecar.token")) else {
        return BridgeStatus::Offline;
    };
    let token = token.trim();
    if token.is_empty() {
        return BridgeStatus::Offline;
    }
    let resp = ureq::get("http://127.0.0.1:29341/status")
        .set("Authorization", &format!("Bearer {token}"))
        .timeout(Duration::from_secs(2))
        .call();
    match resp {
        Ok(r) => match r.into_json::<Value>() {
            Ok(v) if v["state"] == "logged_in" => BridgeStatus::Connected,
            Ok(v) => {
                BridgeStatus::LoggedOut(v["state"].as_str().unwrap_or("logged_out").to_string())
            }
            Err(_) => BridgeStatus::Offline,
        },
        Err(_) => BridgeStatus::Offline,
    }
}

pub fn check_all_bridges() -> BridgeHealth {
    BridgeHealth {
        meta: check_mautrix_provision(29319, "meta/config.yaml"),
        imessage: check_imessage(),
        zalo: check_zalo(),
    }
}

pub fn spawn_health_check(session: Arc<SessionContext>, tx: Sender<UiEvent>) {
    if !session.allow_bridge_probes() {
        return;
    }
    thread::spawn(move || loop {
        if session.is_shutdown() {
            break;
        }
        let _ = tx.send(UiEvent::BridgeHealth(check_all_bridges()));
        thread::sleep(Duration::from_secs(30));
    });
}

pub fn spawn_health_check_once(session: Arc<SessionContext>, tx: Sender<UiEvent>) {
    if !session.allow_bridge_probes() {
        return;
    }
    thread::spawn(move || {
        if session.is_shutdown() {
            return;
        }
        let health = check_all_bridges();
        let summary = health.summary();
        let _ = tx.send(UiEvent::BridgeHealth(health));
        let _ = tx.send(UiEvent::Status(summary));
    });
}

fn login_room_file() -> PathBuf {
    home_dir().join("Library/Application Support/iamb/profiles/messenger/login_room_id")
}

/// Returns the DM room with the Facebook bot, creating it on first use.
fn login_room(session: &SessionContext) -> Result<String, String> {
    let file = login_room_file();
    if let Ok(id) = fs::read_to_string(&file) {
        let id = id.trim().to_string();
        if !id.is_empty() {
            return Ok(id);
        }
    }
    let v = session.api_json(
        "POST",
        "/_matrix/client/v3/createRoom",
        json!({
            "is_direct": true,
            "preset": "trusted_private_chat",
            "invite": [LOGIN_BOT],
            "name": "Messenger login"
        }),
    )?;
    let id = v["room_id"]
        .as_str()
        .ok_or("createRoom: no room_id")?
        .to_string();
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    fs::write(&file, &id).map_err(|e| e.to_string())?;
    thread::sleep(Duration::from_secs(3));
    Ok(id)
}

fn latest_bot_reply(session: &SessionContext, room: &str) -> Option<String> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/messages?dir=b&limit=6",
        url_encode(room)
    );
    let v = session.api_get(&path).ok()?;
    v["chunk"]
        .as_array()?
        .iter()
        .find(|e| e["sender"] == LOGIN_BOT && e["type"] == "m.room.message")
        .and_then(|e| e["content"]["body"].as_str())
        .map(|s| s.replace('\n', " "))
}

/// Pull the cookie string out of a pasted cURL / cookie header / JSON and
/// return it as a JSON object, or an error naming what is missing.
pub fn extract_fb_cookies(raw: &str) -> Result<Value, String> {
    let raw = raw.replace("\\\n", " ").replace(['\r', '\n'], " ");
    let raw = raw.trim();
    let mut map = serde_json::Map::new();
    if raw.starts_with('{') {
        let v: Value = serde_json::from_str(raw).map_err(|e| format!("bad JSON: {e}"))?;
        map = v.as_object().cloned().ok_or("JSON is not an object")?;
    } else {
        let lower = raw.to_lowercase();
        // cURL: -b '...' / --cookie '...' / -H 'cookie: ...'
        let header = [
            "-b $'",
            "-b '",
            "-b \"",
            "--cookie '",
            "--cookie \"",
            "cookie: ",
        ]
        .iter()
        .find_map(|m| {
            lower
                .find(m)
                .map(|i| (i + m.len(), m.chars().last().unwrap()))
        })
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
    let missing: Vec<&str> = FB_REQUIRED
        .iter()
        .copied()
        .filter(|k| !map.contains_key(*k))
        .collect();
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
    if let Ok(mut c) = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut i) = c.stdin.take() {
            let _ = i.write_all(b"");
        }
        let _ = c.wait();
    }
}

/// One-step Messenger login: `None` reads cookies from the clipboard, `Some(text)` uses
/// pasted text. Starts the cookie flow, sends only the cookies, redacts them.
pub fn spawn_login(session: Arc<SessionContext>, cookies: Option<String>, tx: Sender<UiEvent>) {
    if !session.allow_bridge_login() {
        let _ = tx.send(UiEvent::Status(WORK_CLIENT_LOGIN_ERR.into()));
        return;
    }
    thread::spawn(move || {
        let from_clipboard = cookies.is_none();
        let result = (|| -> Result<String, String> {
            let raw = cookies.unwrap_or_else(read_clipboard);
            let jar = extract_fb_cookies(&raw)?;
            let flow = if raw.contains("messenger.com") {
                "messenger"
            } else {
                "facebook"
            };
            let room = login_room(&session)?;
            let send = |text: String| -> Result<String, String> {
                let path = format!(
                    "/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
                    url_encode(&room),
                    txn_id()
                );
                let sent =
                    session.api_json("PUT", &path, json!({ "msgtype": "m.text", "body": text }))?;
                Ok(sent["event_id"]
                    .as_str()
                    .ok_or("send: no event_id")?
                    .to_string())
            };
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
            session.api_json("PUT", &path, json!({ "reason": "login cookies" }))?;
            if from_clipboard {
                clear_clipboard();
            }
            thread::sleep(Duration::from_secs(4));
            Ok(latest_bot_reply(&session, &room).unwrap_or_else(|| "sent, waiting for bot".into()))
        })();
        let _ = tx.send(match result {
            Ok(s) => UiEvent::Status(format!("Login: {s}")),
            Err(e) => UiEvent::Error(format!("login: {e}")),
        });
        let _ = tx.send(UiEvent::BridgeHealth(check_all_bridges()));
    });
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
