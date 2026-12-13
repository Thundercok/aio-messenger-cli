mod app;
mod bridges;
mod matrix;
mod platform;
mod ui;
mod work_client;

use crossterm::{
    event::DisableBracketedPaste,
    execute,
    terminal::{disable_raw_mode, LeaveAlternateScreen},
};
use std::{env, io, sync::Arc};

use app::{App, Focus, UiExit};
use matrix::load_token;
use ui::{run_fullscreen, run_inline};
use work_client::{
    clear_terminal_and_scrollback, disable_core_dumps, parse_cli_args, prompt_work_client_auth,
    usage_text, SecretString, SessionContext, DEFAULT_USER_ID,
};

fn main() -> io::Result<()> {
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
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
        let _ = disable_raw_mode();
        if work_client {
            clear_terminal_and_scrollback();
        }
        default_hook(info);
    }));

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
