mod aio_core;
mod app;
mod bridges;
mod connector;
mod direct;
mod matrix;
mod platform;
mod ui;
mod work_client;

use crossterm::{
    event::{DisableBracketedPaste, DisableFocusChange},
    execute,
    terminal::{disable_raw_mode, LeaveAlternateScreen},
};
use std::{env, io, path::PathBuf, sync::Arc};

use app::{App, Focus, UiExit};
use matrix::load_token;
use ui::{run_fullscreen, run_inline};
use work_client::{
    clear_terminal_and_scrollback, disable_core_dumps, parse_cli_args, prompt_work_client_auth,
    usage_text, SecretString, SessionContext, DEFAULT_USER_ID,
};

fn main() {
    // Display, not the Debug form `?` on main would print (`Custom { kind: NotFound, … }`).
    if let Err(e) = run() {
        eprintln!("messenger-tui: {e}");
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    let env_hs = env::var("AIO_HOMESERVER").ok();
    let env_user = env::var("AIO_USER").ok();
    let env_work = env::var("AIO_WORK_CLIENT").ok();

    let opts = match parse_cli_args(
        env::args().skip(1),
        env_hs.as_deref(),
        env_user.as_deref(),
        env_work.as_deref(),
    ) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("messenger-tui: {e}");
            std::process::exit(2);
        }
    };

    if opts.show_version {
        println!("messenger-tui {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if opts.show_help {
        print!("{}", usage_text());
        return Ok(());
    }

    let work_client = opts.work_client;
    if work_client {
        let _ = disable_core_dumps();
    }

    // Restore raw mode / alternate screen if anything panics before auth completes.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableFocusChange,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
        if work_client {
            clear_terminal_and_scrollback();
        }
        default_hook(info);
    }));

    if opts.direct {
        return run_direct(&opts);
    }

    let session = if work_client {
        Arc::new(prompt_work_client_auth(&opts)?)
    } else {
        let token = load_token()?;
        Arc::new(SessionContext::new(
            opts.homeserver.clone(),
            opts.user_id
                .clone()
                .unwrap_or_else(|| DEFAULT_USER_ID.to_string()),
            SecretString::new(token),
            false,
            opts.logout_on_exit,
        ))
    };

    // Upgrade panic hook so a panic during the UI loop also revokes/wipes the session.
    let prev_hook = std::panic::take_hook();
    let panic_session = Arc::clone(&session);
    std::panic::set_hook(Box::new(move |info| {
        let _ = panic_session.wipe_and_shutdown();
        prev_hook(info);
    }));

    let mut app = App::new(
        Arc::clone(&session),
        !opts.sidebar,
        opts.initial_chat.clone(),
        opts.platform_filter,
        opts.inline_lines,
    );
    let mut fullscreen = opts.sidebar;

    let run_res = loop {
        let exit = if fullscreen {
            app.show_sidebar = true;
            run_fullscreen(&mut app)
        } else {
            app.focus = Focus::Input;
            run_inline(&mut app)
        };
        match exit {
            Ok(UiExit::Quit) => break Ok(()),
            Ok(UiExit::SwitchMode) => fullscreen = !fullscreen,
            Err(e) => break Err(e),
        }
    };

    drop(app);
    let _ = session.wipe_and_shutdown();
    if work_client {
        clear_terminal_and_scrollback();
    }

    run_res
}

/// `$AIO_MESSENGER_CONNECTOR`, else the connector built next to this binary in the same
/// checkout, else `aio-messenger-connector` on PATH.
fn connector_program() -> String {
    if let Ok(p) = env::var("AIO_MESSENGER_CONNECTOR") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    let built = env::current_exe().ok().and_then(|exe| {
        // <repo>/tui/target/<profile>/messenger-tui
        let repo = exe.parent()?.parent()?.parent()?.parent()?.to_path_buf();
        let p: PathBuf = repo.join("connectors/messenger/target/release/aio-messenger-connector");
        p.is_file().then_some(p)
    });
    built
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "aio-messenger-connector".into())
}

/// What to tell someone whose connector would not start: the cause, and the one step that
/// fixes the usual causes.
fn connector_start_error(program: &str, e: &io::Error) -> String {
    let fix = match e.kind() {
        io::ErrorKind::NotFound => {
            ": it is not built yet. ./aio-messenger --direct builds it, or run cargo build \
             --release in connectors/messenger, or set AIO_MESSENGER_CONNECTOR to its path"
        }
        io::ErrorKind::PermissionDenied => ": it is not executable (chmod +x it)",
        _ => "",
    };
    format!("cannot start the Messenger connector ({program}): {e}{fix}")
}

/// Messenger through the connector. Loads no Matrix token and starts no Matrix thread; the
/// session context exists only because the renderer asks it who "me" is.
fn run_direct(opts: &work_client::CliOptions) -> io::Result<()> {
    let program = connector_program();
    let host = direct::Direct::start(&program, &["run".to_string()])
        .map_err(|e| io::Error::new(e.kind(), connector_start_error(&program, &e)))?;
    let session = Arc::new(SessionContext::new(
        "direct:".into(),
        direct::ME.into(),
        SecretString::new(String::new()),
        false,
        false,
    ));
    let mut app = App::new_direct(
        Arc::clone(&session),
        !opts.sidebar,
        opts.initial_chat.clone(),
        opts.platform_filter,
        opts.inline_lines,
        host,
    );
    let mut fullscreen = opts.sidebar;
    let res = loop {
        let exit = if fullscreen {
            app.show_sidebar = true;
            run_fullscreen(&mut app)
        } else {
            app.focus = Focus::Input;
            run_inline(&mut app)
        };
        match exit {
            Ok(UiExit::Quit) => break Ok(()),
            Ok(UiExit::SwitchMode) => fullscreen = !fullscreen,
            Err(e) => break Err(e),
        }
    };
    let note = if res.is_ok() {
        app.quit_note(std::time::Duration::from_secs(3))
    } else {
        None
    };
    // Dropping the app stops the connector (shutdown, then kill after 2 s).
    drop(app);
    for line in note.iter().flat_map(|n| n.lines()) {
        eprintln!("messenger-tui: {line}");
    }
    res
}

#[cfg(test)]
mod connector_error_tests {
    use super::connector_start_error;
    use std::io;

    #[test]
    fn a_missing_connector_says_how_to_build_it() {
        let e = io::Error::from(io::ErrorKind::NotFound);
        let msg = connector_start_error("aio-messenger-connector", &e);
        assert!(msg.contains("not built yet"), "{msg}");
        assert!(msg.contains("./aio-messenger --direct"), "{msg}");
        assert!(msg.contains("AIO_MESSENGER_CONNECTOR"), "{msg}");
        let e = io::Error::from(io::ErrorKind::PermissionDenied);
        assert!(connector_start_error("x", &e).contains("chmod +x"));
        let e = io::Error::other("boom");
        assert_eq!(
            connector_start_error("x", &e),
            "cannot start the Messenger connector (x): boom"
        );
    }
}
