//! aio-messenger-connector: AIO Messenger's connector for a personal Messenger account.
//! AGPL-3.0-only (see LICENSE and README.md). It runs as its own process; AIO talks to it
//! over stdin/stdout and never links it.

mod engine;
mod login;
mod map;
mod run;
mod session;
mod web;
mod wire;

use std::path::PathBuf;

const USAGE: &str = "\
usage: aio-messenger-connector [--session PATH] <command>

commands:
  run               speak the AIO connector protocol on stdin/stdout (AIO starts this)
  login [--replace] open Chrome, sign in by hand, save the session
  check             report whether the saved session is signed in
  logout            delete the saved session and the sign-in browser profile (Meta keeps
                    the login listed until you log it out in its own settings)
  path              print where the session is kept
  browser           print the browser login would open, or why none was found

The session file defaults to $AIO_MESSENGER_SESSION, else
$XDG_CONFIG_HOME/aio/messenger/session.json (~/.config/... without XDG_CONFIG_HOME).";

#[tokio::main]
async fn main() {
    std::process::exit(real_main().await);
}

async fn real_main() -> i32 {
    let mut args = std::env::args().skip(1);
    let mut session: Option<PathBuf> = None;
    let mut command: Option<String> = None;
    let mut replace = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--session" => match args.next() {
                Some(p) if !p.is_empty() && !p.starts_with('-') => session = Some(p.into()),
                _ => {
                    eprintln!("--session needs a file path\n\n{USAGE}");
                    return 64;
                }
            },
            "--replace" => replace = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return 0;
            }
            "--version" => {
                println!("aio-messenger-connector {}", env!("CARGO_PKG_VERSION"));
                return 0;
            }
            c if command.is_none() && !c.starts_with('-') => command = Some(c.to_owned()),
            other => {
                eprintln!("unknown argument {other:?}\n\n{USAGE}");
                return 64;
            }
        }
    }
    let Some(path) = session.or_else(session::default_path) else {
        eprintln!("cannot tell where to keep the session: HOME is not set");
        return 1;
    };
    match command.as_deref() {
        Some("run") => run::run(&path).await,
        Some("login") if path.exists() && !replace => {
            println!("{}", login::already_signed_in_text(&path));
            0
        }
        Some("login") => match login::run(&path, replace).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("login failed: {e:#}");
                1
            }
        },
        Some("check") => check(&path).await,
        Some("logout") => logout(&path),
        Some("browser") => match login::find_chrome() {
            Ok(p) => {
                println!("{}", p.display());
                0
            }
            Err(e) => {
                eprintln!("{e:#}");
                1
            }
        },
        Some("path") => {
            println!("{}", path.display());
            0
        }
        _ => {
            eprintln!("{USAGE}");
            64
        }
    }
}

/// Deletes the session and the sign-in browser profile, which stays signed in to Facebook
/// after `login` (deleting the session alone left that login on disk).
fn logout(path: &std::path::Path) -> i32 {
    let mut code = 0;
    match session::forget(path) {
        Ok(true) => println!("removed the session {}", path.display()),
        Ok(false) => println!("no saved session at {}", path.display()),
        Err(e) => {
            eprintln!("{e}");
            code = 1;
        }
    }
    match login::forget_profile() {
        Ok(true) => {
            println!("removed the sign-in browser profile, with any Facebook login it kept")
        }
        Ok(false) => {}
        Err(e) => {
            eprintln!("the sign-in browser profile was not removed: {e:#}");
            code = 1;
        }
    }
    println!(
        "Meta still lists this login until you log it out in its own security settings (the \
         list of devices you're logged in on)"
    );
    code
}

async fn check(path: &std::path::Path) -> i32 {
    let mut s = match session::load(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let web = match web::Web::new() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("{e:#}");
            return 1;
        }
    };
    let before = s.jar.to_json();
    match web.home(&mut s.jar).await {
        Ok((state, config)) => {
            // Cookies Meta rotated while answering are kept, as `run` keeps them.
            if state == web::PageState::Active
                && s.jar.to_json() != before
                && let Err(e) = session::save_rotation(&s)
            {
                eprintln!("rotated cookies not saved: {e}");
            }
            println!(
                "account {}: {} ({:?}{})",
                s.account,
                state.explain(),
                state,
                if config.is_some() {
                    ", client config found"
                } else {
                    ""
                }
            );
            i32::from(state != web::PageState::Active)
        }
        Err(e) => {
            eprintln!("{e:#}");
            1
        }
    }
}
