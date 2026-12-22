//! The two HTTPS requests a connection starts with: messenger.com's page (session state and
//! the config the gateway needs) and the GraphQL snapshot of a sync database (thread list
//! and its sync cursor). Request shapes follow Beirun/messenger-cli (AGPL-3.0-only).

use anyhow::{Context, Result, bail};
use chrono::Utc;
use messenger_client::cookies::Jar;
use messenger_client::{graphql, page};
use serde_json::Value;

const HOME: &str = "https://www.messenger.com/";
const GRAPHQL: &str = "https://www.messenger.com/api/graphql/";
/// Redirects followed by hand, so each hop's cookies are kept and sent.
const MAX_REDIRECTS: usize = 5;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum PageState {
    Active,
    /// Signed out: the session expired or was revoked.
    LoginRequired,
    /// Meta wants something confirmed in a browser (checkpoint, suspicious-login review).
    Checkpoint,
    /// Meta refused the request ("Your Request Couldn't be Processed").
    Blocked,
    Unknown,
}

impl PageState {
    /// What `check` tells a person, with the next step.
    pub fn explain(self) -> &'static str {
        match self {
            Self::Active => "signed in: Messenger accepts this session",
            Self::LoginRequired => {
                "signed out: sign in again with ./aio-messenger --direct login --replace"
            }
            Self::Checkpoint => {
                "Meta wants a confirmation: open messenger.com in a browser, confirm, then \
                 sign in again with ./aio-messenger --direct login --replace"
            }
            Self::Blocked => "Meta refused the request for now: try again later",
            Self::Unknown => {
                "Messenger's page was not recognised: run ./aio-messenger --direct doctor and \
                 include its output in a bug report"
            }
        }
    }
}

/// Thresholds and markers from Beirun/messenger-cli's `classify`, plus the checkpoint URL.
pub fn classify(url: &str, body: &str) -> PageState {
    if url.contains("/checkpoint") {
        PageState::Checkpoint
    } else if url.contains("/login") || body.contains("name=\"pass\"") {
        PageState::LoginRequired
    } else if body.contains("Inbox") && body.len() >= 100_000 {
        PageState::Active
    } else if body.len() <= 20_000
        && (body.contains("Your Request Couldn&#039;t be Processed")
            || body.contains("Your Request Couldn't be Processed"))
    {
        PageState::Blocked
    } else {
        PageState::Unknown
    }
}

pub struct Web {
    http: reqwest::Client,
}

impl Web {
    pub fn new() -> Result<Self> {
        Self::build(reqwest::Client::builder())
    }

    fn build(builder: reqwest::ClientBuilder) -> Result<Self> {
        let http = builder
            .user_agent(messenger_client::gateway::USER_AGENT)
            // Redirects are followed in `fetch`, which keeps every hop's Set-Cookie.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .context("building the HTTP client")?;
        Ok(Self { http })
    }

    /// The page, its state, and its config when signed in. Cookies Meta sets or rotates on
    /// the way go into `jar`: a session that stops taking rotations is signed out.
    pub async fn home(&self, jar: &mut Jar) -> Result<(PageState, Option<page::PageConfig>)> {
        self.home_at(jar, HOME).await
    }

    async fn home_at(
        &self,
        jar: &mut Jar,
        start: &str,
    ) -> Result<(PageState, Option<page::PageConfig>)> {
        let mut url = reqwest::Url::parse(start).context("the page address")?;
        let mut hops = 0;
        let response = loop {
            let response = self
                .http
                .get(url.clone())
                .header("Accept", "text/html,application/xhtml+xml")
                .header("Accept-Language", "en-US,en;q=0.9")
                .header("Sec-Fetch-Dest", "document")
                .header("Sec-Fetch-Mode", "navigate")
                .header("Sec-Fetch-Site", "none")
                .header("Cookie", cookie_header(jar, &url))
                .send()
                .await
                .map_err(|e| anyhow::anyhow!("requesting messenger.com: {}", short(&e)))?;
            take_cookies(jar, response.headers(), &url);
            match redirect_target(&response, &url) {
                Some(next) if hops < MAX_REDIRECTS => {
                    hops += 1;
                    url = next;
                }
                Some(_) => bail!("requesting messenger.com: too many redirects"),
                None => break response,
            }
        };
        let url = response.url().to_string();
        let body = response
            .text()
            .await
            .map_err(|e| anyhow::anyhow!("reading messenger.com: {}", short(&e)))?;
        let state = classify(&url, &body);
        let config = match state {
            PageState::Active | PageState::Unknown => page::scrape(&body).ok(),
            _ => None,
        };
        Ok((state, config))
    }

    /// A sync database's snapshot. Cookies the response sets go into `jar`.
    pub async fn snapshot(
        &self,
        jar: &mut Jar,
        config: &page::PageConfig,
        preloader: &page::Preloader,
    ) -> Result<Value> {
        let form = graphql::snapshot_form(config, preloader);
        let url = reqwest::Url::parse(GRAPHQL).context("the snapshot address")?;
        let response = self
            .http
            .post(url.clone())
            .header("Accept", "*/*")
            .header("Origin", HOME)
            .header("Referer", HOME)
            .header("Sec-Fetch-Dest", "empty")
            .header("Sec-Fetch-Mode", "cors")
            .header("Sec-Fetch-Site", "same-origin")
            .header(
                "X-Fb-Friendly-Name",
                "LSPlatformGraphQLLightspeedRequestQuery",
            )
            .header("X-Fb-Lsd", config.lsd.clone().unwrap_or_default())
            .header("Cookie", cookie_header(jar, &url))
            .form(&form)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("requesting the snapshot: {}", short(&e)))?;
        take_cookies(jar, response.headers(), &url);
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| anyhow::anyhow!("reading the snapshot: {}", short(&e)))?;
        if !status.is_success() {
            // The body is not quoted: it can carry account data.
            bail!("snapshot returned HTTP {status}");
        }
        let payload = graphql::snapshot_payload(&body)
            .map_err(|_| anyhow::anyhow!("snapshot: unexpected response shape"))?;
        let data: Value = serde_json::from_str(&payload).context("parsing the snapshot")?;
        Ok(data.get("step").cloned().unwrap_or(Value::Null))
    }
}

/// The `Cookie` header the jar holds for `url`'s host and path.
fn cookie_header(jar: &Jar, url: &reqwest::Url) -> String {
    jar.header(url.host_str().unwrap_or_default(), url.path(), Utc::now())
}

/// Every `Set-Cookie` of a response to `url`, into the jar (removals included).
fn take_cookies(jar: &mut Jar, headers: &reqwest::header::HeaderMap, url: &reqwest::Url) {
    let host = url.host_str().unwrap_or_default();
    for value in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(v) = value.to_str() {
            jar.set(v, host, Utc::now());
        }
    }
}

/// Where a redirect points, when it is one this client follows: https only (plain http
/// on loopback too, for tests), resolved against the address it came from.
fn redirect_target(response: &reqwest::Response, from: &reqwest::Url) -> Option<reqwest::Url> {
    if !response.status().is_redirection() {
        return None;
    }
    let next = from.join(
        response
            .headers()
            .get(reqwest::header::LOCATION)?
            .to_str()
            .ok()?,
    );
    let next = next.ok()?;
    let loopback = next
        .host_str()
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost");
    (next.scheme() == "https" || (next.scheme() == "http" && loopback)).then_some(next)
}

/// A transport error without its URL: request URLs can carry ids.
fn short(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "could not connect"
    } else if e.is_redirect() {
        "too many redirects"
    } else if e.is_body() || e.is_decode() {
        "bad response body"
    } else {
        "request failed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_page_state_says_what_to_do() {
        for s in [
            PageState::Active,
            PageState::LoginRequired,
            PageState::Checkpoint,
            PageState::Blocked,
            PageState::Unknown,
        ] {
            assert!(s.explain().contains(": "), "{s:?}");
        }
        assert!(
            PageState::LoginRequired
                .explain()
                .contains("--direct login --replace")
        );
    }

    #[tokio::test]
    async fn redirects_keep_and_send_every_cookie_meta_sets() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (i, stream) in listener.incoming().take(2).enumerate() {
                let mut stream = stream.unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                }
                let req = String::from_utf8_lossy(&req).into_owned();
                seen.push(
                    req.lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
                        .unwrap_or("")
                        .to_owned(),
                );
                let reply = if i == 0 {
                    "HTTP/1.1 302 Found\r\nLocation: /next\r\n\
                     Set-Cookie: xs=rotated; Path=/; Secure; HttpOnly\r\n\
                     Set-Cookie: gone=deleted; Max-Age=0\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                } else {
                    "HTTP/1.1 200 OK\r\nSet-Cookie: fr=new; Path=/\r\n\
                     Content-Length: 5\r\nConnection: close\r\n\r\nhello"
                        .to_owned()
                };
                stream.write_all(reply.as_bytes()).unwrap();
            }
            seen
        });
        let mut jar = Jar::from_json(
            r#"[{"name":"c_user","value":"1","domain":"127.0.0.1"},
                {"name":"xs","value":"old","domain":"127.0.0.1"},
                {"name":"gone","value":"x","domain":"127.0.0.1"}]"#,
        )
        .unwrap();
        let web = Web::build(reqwest::Client::builder().no_proxy()).unwrap();
        let (state, _) = web
            .home_at(&mut jar, &format!("http://127.0.0.1:{port}/"))
            .await
            .unwrap();
        let seen = server.join().unwrap();
        assert_eq!(state, PageState::Unknown);
        assert!(seen[0].contains("xs=old"), "{}", seen[0]);
        // The redirect's own cookies go out with the next request…
        assert!(seen[1].contains("xs=rotated"), "{}", seen[1]);
        assert!(!seen[1].contains("gone="), "{}", seen[1]);
        // …and stay in the jar, with the final page's, to be saved.
        assert_eq!(jar.get("xs"), Some("rotated"));
        assert_eq!(jar.get("fr"), Some("new"));
        assert_eq!(jar.get("gone"), None);
        assert_eq!(jar.get("c_user"), Some("1"));
    }

    #[test]
    fn classifies_pages() {
        let big = format!("Inbox{}", " ".repeat(100_000));
        assert_eq!(
            classify("https://www.messenger.com/", &big),
            PageState::Active
        );
        assert_eq!(
            classify("https://www.messenger.com/login/?next=x", "x"),
            PageState::LoginRequired
        );
        assert_eq!(
            classify("https://www.facebook.com/checkpoint/1501092823525282/", "x"),
            PageState::Checkpoint
        );
        assert_eq!(
            classify(
                "https://www.messenger.com/",
                "<form><input name=\"pass\"></form>"
            ),
            PageState::LoginRequired
        );
        assert_eq!(
            classify(
                "https://www.messenger.com/",
                "Your Request Couldn't be Processed"
            ),
            PageState::Blocked
        );
        assert_eq!(
            classify("https://www.messenger.com/", "hello"),
            PageState::Unknown
        );
    }
}
