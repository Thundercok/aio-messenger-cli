//! `run`: the connector process. One gateway socket per connection, kept open; on loss it
//! reconnects with backoff; on de-authorisation it reports `auth_expired` and stops trying.
//!
//! stdout carries protocol lines only. stderr carries short diagnostics: states, timings,
//! counts and error kinds, never cookies, page config or message text.

use std::path::Path;
use std::time::{Duration, Instant};

use messenger_client::gateway::{Gateway, GatewayError, Socket};
use messenger_client::ls;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender, error::TryRecvError};

use crate::engine::{Engine, Output};
use crate::map;
use crate::session::{self, Session};
use crate::web::{PageState, Web};
use crate::wire::{self, WireCommand, WireEvent, WireStatus};

const MAX_COMMAND_LINE: usize = 1024 * 1024;
/// How long the loop waits on the socket before looking at commands again.
const POLL: Duration = Duration::from_millis(25);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// A connection that ends sooner than this counts as a failed attempt, so a socket that
/// keeps dropping right after connecting backs off instead of reconnecting every second.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// The attempt number after a connection that was up for `lasted`.
pub fn attempt_after_loss(previous: u32, lasted: Duration) -> u32 {
    if lasted >= STABLE_AFTER {
        1
    } else {
        previous.saturating_add(1).max(1)
    }
}

/// How long to wait before attempt `attempt`: 1, 2, 4 … 60 s.
pub fn backoff_for(attempt: u32) -> Duration {
    let secs = 1u64 << attempt.saturating_sub(1).min(6);
    Duration::from_secs(secs).min(BACKOFF_MAX)
}

macro_rules! diag {
    ($($arg:tt)*) => { eprintln!("aio-messenger-connector: {}", one_line(&format!($($arg)*))) };
}

/// A log line as `doctor` and the TUI show it: errors can quote what a server sent, and a
/// control character (ESC, a line break) would act on the terminal or forge another line.
fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn wall_us() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

enum Exit {
    Shutdown,
    AuthExpired,
    Lost(String),
}

enum ConnectError {
    /// The session cannot be used without the user: signed out or a checkpoint.
    NeedsUser(WireStatus, String),
    Transient(String),
}

struct Io {
    out: UnboundedSender<WireEvent>,
    cmds: UnboundedReceiver<WireCommand>,
}

impl Io {
    fn emit(&self, e: WireEvent) {
        let _ = self.out.send(e);
    }
    fn emit_all(&self, out: Output) -> Vec<crate::engine::Task> {
        for e in out.events {
            self.emit(e);
        }
        out.tasks
    }
    fn status(&self, status: WireStatus, attempt: u32, detail: Option<String>) {
        self.emit(WireEvent::Status {
            status,
            attempt,
            detail,
        });
    }
}

pub async fn run(path: &Path) -> i32 {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<WireEvent>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(e) = out_rx.recv().await {
            let mut line = wire::encode(&e);
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                // The host is gone.
                std::process::exit(0);
            }
        }
    });
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<WireCommand>();
    tokio::spawn(read_commands(cmd_tx));
    let mut io = Io {
        out: out_tx,
        cmds: cmd_rx,
    };

    let code = match session::load(path) {
        Ok(s) => supervise(s, &mut io).await,
        Err(e) => {
            diag!("{e}");
            io.emit(WireEvent::Hello {
                platform: "messenger".into(),
                account: "signed-out".into(),
                display_name: None,
                commands: wire::command_list(),
            });
            io.status(
                WireStatus::AuthExpired,
                0,
                Some(format!("{e}. Sign in with: ./aio-messenger --direct login")),
            );
            idle(&mut io, &mut Engine::new(String::new())).await;
            2
        }
    };
    drop(io);
    let _ = writer.await;
    code
}

async fn read_commands(tx: UnboundedSender<WireCommand>) {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut too_long = false;
        loop {
            let buf = match stdin.fill_buf().await {
                Ok(b) => b,
                Err(_) => return drop(tx.send(WireCommand::Shutdown)),
            };
            if buf.is_empty() {
                // EOF: the host closed our stdin.
                return drop(tx.send(WireCommand::Shutdown));
            }
            let (chunk, done) = match buf.iter().position(|&b| b == b'\n') {
                Some(i) => (&buf[..i], i + 1),
                None => (buf, buf.len()),
            };
            if line.len() + chunk.len() > MAX_COMMAND_LINE {
                too_long = true;
            } else {
                line.extend_from_slice(chunk);
            }
            let ended = done <= buf.len() && buf.get(done - 1) == Some(&b'\n');
            stdin.consume(done);
            if ended {
                break;
            }
        }
        if too_long {
            diag!("dropped a command line over {MAX_COMMAND_LINE} bytes");
            continue;
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            diag!("dropped a command line that is not UTF-8");
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        match wire::decode(text) {
            Ok(cmd) => {
                if tx.send(cmd).is_err() {
                    return;
                }
            }
            Err(e) => diag!("{e}"),
        }
    }
}

async fn supervise(mut session: Session, io: &mut Io) -> i32 {
    io.emit(WireEvent::Hello {
        platform: "messenger".into(),
        account: session.account.clone(),
        display_name: None,
        commands: wire::command_list(),
    });
    let web = match Web::new() {
        Ok(w) => w,
        Err(e) => {
            io.status(WireStatus::Failed, 0, Some(e.to_string()));
            return 1;
        }
    };
    let mut engine = Engine::new(session.account.clone());
    let mut attempt: u32 = 0;
    loop {
        if attempt == 0 {
            io.status(WireStatus::Connecting, 0, None);
        } else {
            io.status(WireStatus::Reconnecting, attempt, None);
        }
        let started = Instant::now();
        match connect(&web, &mut session, &mut engine).await {
            Ok(mut socket) => {
                io.emit(engine.conversations());
                io.status(WireStatus::Connected, 0, None);
                diag!(
                    "connected in {} ms with {} conversations",
                    started.elapsed().as_millis(),
                    engine.dir.threads.len()
                );
                let up_since = Instant::now();
                let tasks = io.emit_all(engine.on_connected(Instant::now(), wall_us() / 1000));
                let exit = match send_tasks(&mut socket, tasks).await {
                    Ok(()) => drive(&mut socket, &mut engine, io).await,
                    Err(e) => exit_for(e),
                };
                io.emit_all(engine.on_disconnected());
                match exit {
                    Exit::Shutdown => {
                        socket.close().await;
                        io.status(WireStatus::Disconnected, 0, None);
                        return 0;
                    }
                    Exit::AuthExpired if adopt_newer(&mut session) => {
                        attempt = attempt_after_loss(attempt, up_since.elapsed());
                    }
                    Exit::AuthExpired => {
                        io.status(
                            WireStatus::AuthExpired,
                            0,
                            Some(
                                "Messenger signed this session out. Sign in again with: \
                                 ./aio-messenger --direct login --replace"
                                    .into(),
                            ),
                        );
                        idle(io, &mut engine).await;
                        return 3;
                    }
                    Exit::Lost(why) => {
                        let lasted = up_since.elapsed();
                        diag!("connection lost after {} s: {why}", lasted.as_secs());
                        attempt = attempt_after_loss(attempt, lasted);
                    }
                }
            }
            Err(ConnectError::NeedsUser(status, detail)) => {
                diag!("{detail}");
                io.status(status, 0, Some(detail));
                idle(io, &mut engine).await;
                return 3;
            }
            Err(ConnectError::Transient(why)) => {
                diag!(
                    "connect failed after {} ms: {why}",
                    started.elapsed().as_millis()
                );
                attempt = attempt.saturating_add(1);
                io.status(WireStatus::Reconnecting, attempt, Some(why));
            }
        }
        if backoff(io, &mut engine, attempt).await {
            io.status(WireStatus::Disconnected, 0, None);
            return 0;
        }
    }
}

/// Opens a connection, then saves whatever cookies Meta rotated on the way (page, snapshots
/// and gateway alike), also when the attempt failed for a transient reason: the rotated
/// ones may be the only valid ones now. Not after a sign-out, which may only have deleted.
/// Takes newer cookies another process saved for this account, so a sign-out caused only by
/// holding retired cookies reconnects instead of asking for a new login.
fn adopt_newer(session: &mut Session) -> bool {
    match session::newer_on_disk(session) {
        Some(jar) => {
            diag!(
                "signed out with the cookies held; the session file has newer ones, reconnecting"
            );
            session.jar = jar;
            true
        }
        None => false,
    }
}

async fn connect(
    web: &Web,
    session: &mut Session,
    engine: &mut Engine,
) -> Result<Socket, ConnectError> {
    let mut before = session.jar.to_json();
    let mut result = open(web, session, engine).await;
    if matches!(
        result,
        Err(ConnectError::NeedsUser(WireStatus::AuthExpired, _))
    ) && let Some(jar) = session::newer_on_disk(session)
    {
        diag!("signed out with the cookies held; the session file has newer ones, trying those");
        session.jar = jar;
        before = session.jar.to_json();
        result = open(web, session, engine).await;
    }
    if !matches!(result, Err(ConnectError::NeedsUser(..))) && session.jar.to_json() != before {
        match session::save_rotation(session) {
            Ok(()) => diag!("saved rotated cookies"),
            Err(e) => diag!("rotated cookies not saved: {e}"),
        }
    }
    result
}

async fn open(
    web: &Web,
    session: &mut Session,
    engine: &mut Engine,
) -> Result<Socket, ConnectError> {
    let t = Instant::now();
    let (state, config) = web
        .home(&mut session.jar)
        .await
        .map_err(|e| ConnectError::Transient(e.to_string()))?;
    let page_ms = t.elapsed().as_millis();
    match state {
        PageState::LoginRequired => {
            return Err(ConnectError::NeedsUser(
                WireStatus::AuthExpired,
                "Messenger shows the sign-in page: the saved session expired. Sign in again \
                 with: ./aio-messenger --direct login --replace"
                    .into(),
            ));
        }
        PageState::Checkpoint => {
            return Err(ConnectError::NeedsUser(
                WireStatus::Failed,
                "Messenger wants a security check confirmed. Open messenger.com in your \
                 browser, complete it there, then restart AIO."
                    .into(),
            ));
        }
        PageState::Blocked => {
            return Err(ConnectError::Transient(
                "Messenger refused the request; waiting before retrying".into(),
            ));
        }
        PageState::Active | PageState::Unknown => {}
    }
    let config = config.ok_or_else(|| {
        ConnectError::Transient("the Messenger page did not carry its client config".into())
    })?;

    let t = Instant::now();
    let mut cursors = Vec::new();
    for preloader in &config.preloaders {
        let Ok(group) = u8::try_from(preloader.database) else {
            continue;
        };
        if group != map::INBOX && group != map::ENCRYPTED {
            continue;
        }
        let steps = web
            .snapshot(&mut session.jar, &config, preloader)
            .await
            .map_err(|e| ConnectError::Transient(e.to_string()))?;
        engine.snapshot(&steps, group);
        match ls::sync_cursor(&steps) {
            Some(c) => cursors.push(c),
            None => diag!("snapshot of database {group} had no sync cursor"),
        }
    }
    let snapshot_ms = t.elapsed().as_millis();
    diag!("{}", engine.dir.summary());
    if !cursors.iter().any(|c| c.database == u32::from(map::INBOX)) {
        return Err(ConnectError::Transient(
            "no sync cursor for the inbox".into(),
        ));
    }

    let t = Instant::now();
    let mut socket = Socket::connect(&config, &mut session.jar)
        .await
        .map_err(|e| match e {
            GatewayError::Deauth => ConnectError::NeedsUser(
                WireStatus::AuthExpired,
                "Messenger signed this session out. Sign in again with: \
                 ./aio-messenger --direct login --replace"
                    .into(),
            ),
            e => ConnectError::Transient(describe(&e)),
        })?;
    for c in &cursors {
        socket
            .open_sync(c.database, &c.next)
            .await
            .map_err(|e| ConnectError::Transient(describe(&e)))?;
    }
    diag!(
        "page {page_ms} ms, snapshots {snapshot_ms} ms, gateway {} ms, sync streams {}",
        t.elapsed().as_millis(),
        cursors.len()
    );
    Ok(socket)
}

fn describe(e: &GatewayError) -> String {
    let s = e.to_string();
    s.chars().take(200).collect()
}

fn exit_for(e: GatewayError) -> Exit {
    match e {
        GatewayError::Deauth => Exit::AuthExpired,
        e => Exit::Lost(describe(&e)),
    }
}

async fn send_tasks(
    socket: &mut Socket,
    tasks: Vec<crate::engine::Task>,
) -> Result<(), GatewayError> {
    for t in tasks {
        socket.send_task(t.label, &t.queue, t.payload).await?;
    }
    Ok(())
}

async fn drive(socket: &mut Socket, engine: &mut Engine, io: &mut Io) -> Exit {
    loop {
        loop {
            let cmd = match io.cmds.try_recv() {
                Ok(WireCommand::Shutdown) | Err(TryRecvError::Disconnected) => {
                    return Exit::Shutdown;
                }
                Ok(cmd) => cmd,
                Err(TryRecvError::Empty) => break,
            };
            let tasks = io.emit_all(engine.on_command(cmd, Instant::now(), wall_us()));
            if let Err(e) = send_tasks(socket, tasks).await {
                return exit_for(e);
            }
        }
        let now = Instant::now();
        let deadline = engine
            .next_deadline()
            .map_or(now + POLL, |d| d.min(now + POLL));
        let out = match socket
            .next_event(tokio::time::Instant::from_std(deadline))
            .await
        {
            Ok(Some(event)) => engine.on_event(event, Instant::now(), wall_us() / 1000),
            Ok(None) => engine.tick(Instant::now(), wall_us() / 1000),
            Err(e) => return exit_for(e),
        };
        let tasks = io.emit_all(out);
        if let Err(e) = send_tasks(socket, tasks).await {
            return exit_for(e);
        }
    }
}

/// Waits before the next attempt while still answering AIO. True on shutdown.
async fn backoff(io: &mut Io, engine: &mut Engine, attempt: u32) -> bool {
    let wait = backoff_for(attempt);
    let until = tokio::time::Instant::now() + wait;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(until) => return false,
            cmd = io.cmds.recv() => match cmd {
                None | Some(WireCommand::Shutdown) => return true,
                Some(cmd) => {
                    io.emit_all(engine.on_command(cmd, Instant::now(), wall_us()));
                }
            }
        }
    }
}

/// Signed out or stopped: answer from what is known until AIO shuts the connector down.
async fn idle(io: &mut Io, engine: &mut Engine) {
    io.emit_all(engine.close());
    while let Some(cmd) = io.cmds.recv().await {
        if cmd == WireCommand::Shutdown {
            return;
        }
        io.emit_all(engine.on_command(cmd, Instant::now(), wall_us()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_lines_stay_one_line_without_escapes() {
        assert_eq!(
            one_line("closed: \u{1b}]2;x\u{7}\nforged line"),
            "closed: ?]2;x??forged line"
        );
        assert_eq!(one_line("chào 👋"), "chào 👋");
    }

    #[test]
    fn a_connection_that_keeps_dropping_backs_off() {
        // Up for a minute: the next attempt starts again at 1 s.
        assert_eq!(attempt_after_loss(5, Duration::from_secs(60)), 1);
        // Dropped right after connecting, again and again: the wait grows.
        let mut a = 0;
        for _ in 0..4 {
            a = attempt_after_loss(a, Duration::from_secs(2));
        }
        assert_eq!(a, 4);
        assert_eq!(backoff_for(a), Duration::from_secs(8));
        assert_eq!(backoff_for(1), Duration::from_secs(1));
        assert_eq!(backoff_for(40), BACKOFF_MAX);
    }
}
