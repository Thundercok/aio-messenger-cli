//! The saved Messenger session: a cookie jar in a 0600 file that only this connector reads.
//!
//! Rules: the file is written atomically (temporary file in the same directory, fsync,
//! rename); a login never replaces a saved session silently; a cookie rotation is saved only
//! over the same account; a file that others can read is refused; nothing here prints a
//! cookie value.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use messenger_client::cookies::Jar;

#[derive(Debug)]
pub enum SessionError {
    Missing(PathBuf),
    /// Group or other users can read it: refuse rather than use a leaked session.
    Exposed {
        path: PathBuf,
        mode: u32,
    },
    Unreadable(String),
    /// The cookies hold no account id (`c_user`), so this is not a signed-in session.
    NotSignedIn,
    /// A different (or any, without `--replace`) account is already saved there.
    WouldReplace {
        path: PathBuf,
        same_account: bool,
    },
    Write(String),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(p) => write!(
                f,
                "no saved session at {}: sign in with ./aio-messenger --direct login",
                p.display()
            ),
            Self::Exposed { path, mode } => write!(
                f,
                "{} is readable by other users (mode {mode:o}); run: chmod 600 '{}'",
                path.display(),
                path.display()
            ),
            Self::Unreadable(e) => write!(
                f,
                "the saved session cannot be read ({e}): sign in again with \
                 ./aio-messenger --direct login --replace"
            ),
            Self::NotSignedIn => write!(
                f,
                "the saved cookies hold no signed-in account: sign in again with \
                 ./aio-messenger --direct login --replace"
            ),
            Self::WouldReplace { path, same_account } => write!(
                f,
                "a session for {} account is already saved at {}; pass --replace to overwrite it",
                if *same_account { "this" } else { "another" },
                path.display()
            ),
            Self::Write(e) => write!(f, "saving the session failed: {e}"),
        }
    }
}

impl std::error::Error for SessionError {}

pub struct Session {
    pub path: PathBuf,
    pub jar: Jar,
    pub account: String,
}

/// `$AIO_MESSENGER_SESSION`, else `$XDG_CONFIG_HOME/aio/messenger/session.json`, else
/// `~/.config/aio/messenger/session.json`. The variable is a path, never a secret.
pub fn default_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("AIO_MESSENGER_SESSION") {
        return Some(p.into());
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("aio/messenger/session.json"))
}

pub fn account_of(jar: &Jar) -> Option<String> {
    jar.get("c_user")
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_owned)
}

pub fn load(path: &Path) -> Result<Session, SessionError> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(SessionError::Missing(path.to_owned()));
        }
        Err(e) => return Err(SessionError::Unreadable(e.kind().to_string())),
    };
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(SessionError::Exposed {
            path: path.to_owned(),
            mode,
        });
    }
    let raw =
        fs::read_to_string(path).map_err(|e| SessionError::Unreadable(e.kind().to_string()))?;
    // serde's message names a position, not the content.
    let jar = Jar::from_json(&raw)
        .map_err(|e| SessionError::Unreadable(format!("not a cookie list at line {}", e.line())))?;
    let account = account_of(&jar).ok_or(SessionError::NotSignedIn)?;
    Ok(Session {
        path: path.to_owned(),
        jar,
        account,
    })
}

/// Saves a fresh login. An existing file is replaced only with `replace`.
pub fn save_login(path: &Path, jar: &Jar, replace: bool) -> Result<String, SessionError> {
    let account = account_of(jar).ok_or(SessionError::NotSignedIn)?;
    if path.exists() && !replace {
        let same_account = fs::read_to_string(path)
            .ok()
            .and_then(|raw| Jar::from_json(&raw).ok())
            .and_then(|old| account_of(&old))
            .is_some_and(|old| old == account);
        return Err(SessionError::WouldReplace {
            path: path.to_owned(),
            same_account,
        });
    }
    atomic_write(path, jar.to_json().as_bytes())?;
    Ok(account)
}

/// Deletes the saved session. Meta still counts that browser login as active until it is
/// logged out in Facebook's or Messenger's own settings. `Ok(false)`: nothing was saved.
pub fn forget(path: &Path) -> Result<bool, SessionError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(SessionError::Unreadable(e.kind().to_string())),
    }
}

/// The saved cookies, when another process wrote newer ones for this same account since this
/// session was loaded: a second AIO that took a rotation, or `login --replace` while AIO ran.
/// Meta may already have retired the cookies held here.
pub fn newer_on_disk(session: &Session) -> Option<Jar> {
    let disk = load(&session.path).ok()?;
    (disk.account == session.account && disk.jar != session.jar).then_some(disk.jar)
}

/// Saves cookies Meta rotated during a connection, only over the same account.
pub fn save_rotation(session: &Session) -> Result<(), SessionError> {
    let on_disk = fs::read_to_string(&session.path)
        .ok()
        .and_then(|raw| Jar::from_json(&raw).ok())
        .and_then(|old| account_of(&old));
    if on_disk.as_deref() != Some(session.account.as_str())
        || account_of(&session.jar).as_deref() != Some(session.account.as_str())
    {
        return Err(SessionError::WouldReplace {
            path: session.path.clone(),
            same_account: false,
        });
    }
    atomic_write(&session.path, session.jar.to_json().as_bytes())
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), SessionError> {
    let w = |e: std::io::Error| SessionError::Write(e.kind().to_string());
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Only a folder made here is narrowed to 0700: a session kept in an existing folder
    // ($HOME, /tmp, a synced folder) must not change who can use that folder.
    if !dir.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(w)?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("session.json");
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        File::open(dir)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(w)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jar(user: &str, xs: &str) -> Jar {
        Jar::from_json(&format!(
            r#"[{{"name":"c_user","value":"{user}","domain":".messenger.com"}},
                {{"name":"xs","value":"{xs}","domain":".messenger.com","httpOnly":true}}]"#
        ))
        .unwrap()
    }

    fn tempdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aio-msgr-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn login_saves_0600_and_never_replaces_silently() {
        let dir = tempdir("login");
        let path = dir.join("s/session.json");
        assert_eq!(save_login(&path, &jar("100", "a"), false).unwrap(), "100");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        match save_login(&path, &jar("100", "b"), false) {
            Err(SessionError::WouldReplace { same_account, .. }) => assert!(same_account),
            other => panic!("{:?}", other.err()),
        }
        match save_login(&path, &jar("200", "c"), false) {
            Err(SessionError::WouldReplace { same_account, .. }) => assert!(!same_account),
            other => panic!("{:?}", other.err()),
        }
        assert_eq!(load(&path).unwrap().account, "100");
        save_login(&path, &jar("200", "c"), true).unwrap();
        assert_eq!(load(&path).unwrap().account, "200");
        // No temporary files left behind.
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn newer_cookies_on_disk_are_found_only_for_the_same_account() {
        let dir = tempdir("newer");
        let path = dir.join("session.json");
        save_login(&path, &jar("100", "a"), false).unwrap();
        let held = load(&path).unwrap();
        assert!(
            newer_on_disk(&held).is_none(),
            "same cookies: nothing newer"
        );
        save_login(&path, &jar("100", "b"), true).unwrap();
        assert_eq!(newer_on_disk(&held).unwrap().get("xs"), Some("b"));
        save_login(&path, &jar("200", "c"), true).unwrap();
        assert!(
            newer_on_disk(&held).is_none(),
            "another account is never taken"
        );
        forget(&path).unwrap();
        assert!(newer_on_disk(&held).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_folder_made_for_the_session_is_narrowed() {
        let dir = tempdir("dirmode");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        // An existing folder (like $HOME) keeps its mode.
        save_login(&dir.join("session.json"), &jar("100", "a"), false).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o755);
        // Folders made for the session are 0700, every level of them.
        save_login(&dir.join("a/b/session.json"), &jar("100", "a"), false).unwrap();
        assert_eq!(mode(&dir.join("a")), 0o700);
        assert_eq!(mode(&dir.join("a/b")), 0o700);
        assert_eq!(mode(&dir.join("a/b/session.json")), 0o600);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_exposed_and_unsigned_files() {
        let dir = tempdir("load");
        let path = dir.join("session.json");
        assert!(matches!(load(&path), Err(SessionError::Missing(_))));
        let said = load(&path).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(
            said.ends_with("sign in with ./aio-messenger --direct login"),
            "{said}"
        );

        fs::write(&path, jar("100", "a").to_json()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            load(&path),
            Err(SessionError::Exposed { mode: 0o644, .. })
        ));

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            &path,
            r#"[{"name":"xs","value":"a","domain":".messenger.com"}]"#,
        )
        .unwrap();
        let err = load(&path).err().unwrap();
        assert!(matches!(err, SessionError::NotSignedIn));
        assert!(err.to_string().ends_with("login --replace"), "{err}");

        fs::write(&path, "not json secret-value").unwrap();
        let err = load(&path).err().unwrap().to_string();
        assert!(!err.contains("secret-value"));
        assert!(
            err.starts_with("the saved session cannot be read (not a cookie list at line 1)")
                && err.ends_with("./aio-messenger --direct login --replace"),
            "{err}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotation_only_over_the_same_account() {
        let dir = tempdir("rot");
        let path = dir.join("session.json");
        save_login(&path, &jar("100", "a"), false).unwrap();
        let mut s = load(&path).unwrap();
        s.jar = jar("100", "rotated");
        save_rotation(&s).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("rotated"));

        save_login(&path, &jar("200", "x"), true).unwrap();
        s.jar = jar("100", "again");
        assert!(save_rotation(&s).is_err());
        assert_eq!(load(&path).unwrap().account, "200");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forget_removes_the_file_once() {
        let dir = tempdir("forget");
        let path = dir.join("s.json");
        save_login(&path, &jar("100", "x"), false).unwrap();
        assert!(forget(&path).unwrap());
        assert!(!path.exists());
        assert!(!forget(&path).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}
