//! The two HTTPS requests a connection starts with: messenger.com's page (session state and
//! the config the gateway needs) and the GraphQL snapshot of a sync database (thread list
//! and its sync cursor). Request shapes follow Beirun/messenger-cli (AGPL-3.0-only).

use anyhow::{Context, Result, bail};
use chrono::Utc;
use messenger_client::cookies::Jar;
use messenger_client::{graphql, page};
use serde_json::Value;

const HOME: &str = "https://www.messenger.com/";
const HOST: &str = "www.messenger.com";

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
        let http = reqwest::Client::builder()
            .user_agent(messenger_client::gateway::USER_AGENT)
            .redirect(reqwest::redirect::Policy::limited(5))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .context("building the HTTP client")?;
        Ok(Self { http })
    }

    fn cookie(jar: &Jar) -> String {
        jar.header(HOST, "/", Utc::now())
    }

    /// The page, its state, and its config when signed in.
    pub async fn home(&self, jar: &Jar) -> Result<(PageState, Option<page::PageConfig>)> {
        let response = self
            .http
            .get(HOME)
            .header("Accept", "text/html,application/xhtml+xml")
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Sec-Fetch-Dest", "document")
            .header("Sec-Fetch-Mode", "navigate")
            .header("Sec-Fetch-Site", "none")
            .header("Cookie", Self::cookie(jar))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("requesting messenger.com: {}", short(&e)))?;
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

    pub async fn snapshot(
        &self,
        jar: &Jar,
        config: &page::PageConfig,
        preloader: &page::Preloader,
    ) -> Result<Value> {
        let form = graphql::snapshot_form(config, preloader);
        let response = self
            .http
            .post("https://www.messenger.com/api/graphql/")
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
            .header("Cookie", Self::cookie(jar))
            .form(&form)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("requesting the snapshot: {}", short(&e)))?;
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
