//! Remembered login.
//!
//! Once the login window has verified a session, its cookie records are saved
//! to an owner-only file in the app data directory so the next start can
//! restore the session without opening the login window again. The platform
//! re-checks the cookies before a remembered session is adopted; one the
//! platform rejects is deleted, and `disconnect` always deletes it.
//!
//! Cookie values stay in Rust: nothing here crosses the IPC boundary.

use crate::{
    login,
    state::{AppState, Platform, Session},
};
use anyhow::{Context, Result, bail};
use hust_course_hack::{can_connect, cookie::CookieRecord};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Emitter, Manager};
use url::Url;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const SESSION_FILE: &str = "remembered-session.json";
const STORED_SESSION_VERSION: u32 = 1;
/// A larger file is not one of ours; refuse to parse it.
const MAX_STORED_SESSION_BYTES: usize = 512 * 1024;

/// Give up on the platform check after this long so a start never hangs on a
/// dead network.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(20);
/// Reachability probe that tells "the platform refused the cookies" from
/// "this machine is offline" when the check itself fails.
const REACHABILITY_TIMEOUT: Duration = Duration::from_secs(4);

const SESSION_EXPIRED: &str = "上次保存的登录已失效，请重新登录";
const SESSION_UNCHECKED: &str = "暂时无法验证上次保存的登录（网络不可用），可以直接重新登录";

/// On-disk shape of a remembered session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredSession {
    version: u32,
    platform: Platform,
    /// Unix seconds.
    saved_at: i64,
    cookies: Vec<CookieRecord>,
}

impl StoredSession {
    fn new(platform: Platform, cookies: Vec<CookieRecord>, now: i64) -> Self {
        Self {
            version: STORED_SESSION_VERSION,
            platform,
            saved_at: now,
            cookies,
        }
    }

    fn encode(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).context("failed to encode the remembered session")
    }

    /// Decode stored bytes, dropping cookies that expired before `now`.
    fn decode(bytes: &[u8], now: i64) -> Result<Self> {
        if bytes.len() > MAX_STORED_SESSION_BYTES {
            bail!("remembered session file is {} bytes", bytes.len());
        }
        let mut stored: Self =
            serde_json::from_slice(bytes).context("remembered session is not valid JSON")?;
        if stored.version != STORED_SESSION_VERSION {
            bail!("remembered session has version {}", stored.version);
        }
        stored
            .cookies
            .retain(|cookie| cookie.expires == 0 || cookie.expires > now);
        if stored.cookies.is_empty() {
            bail!("remembered session has no unexpired cookies");
        }
        Ok(stored)
    }
}

/// The remembered session file.
struct SessionStore {
    path: PathBuf,
}

impl SessionStore {
    fn open(app: &AppHandle) -> Result<Self> {
        let directory = app
            .path()
            .app_data_dir()
            .context("app data directory is not available")?;
        Ok(Self::at(directory))
    }

    fn at(directory: PathBuf) -> Self {
        Self {
            path: directory.join(SESSION_FILE),
        }
    }

    fn exists(&self) -> bool {
        self.path.is_file()
    }

    fn save(&self, session: &StoredSession) -> Result<()> {
        write_private(&self.path, &session.encode()?)
    }

    /// The remembered session, or `None` when there is none.
    fn load(&self) -> Result<Option<StoredSession>> {
        match fs::read(&self.path) {
            Ok(bytes) => StoredSession::decode(&bytes, now_unix()).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => {
                Err(error).with_context(|| format!("failed to read {}", self.path.display()))
            }
        }
    }

    /// Delete the remembered session; having none to delete is fine.
    fn clear(&self) -> Result<()> {
        let temporary = self.path.with_extension("tmp");
        for path in [&self.path, &temporary] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to delete {}", path.display()));
                }
            }
        }
        Ok(())
    }
}

/// Replace `path` with `bytes` in one step, readable by the owner only.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    #[cfg(unix)]
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to restrict {}", directory.display()))?;

    let temporary = path.with_extension("tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&temporary)
        .with_context(|| format!("failed to create {}", temporary.display()))?;
    file.write_all(bytes)
        .context("failed to write the remembered session")?;
    drop(file);
    fs::rename(&temporary, path)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

/// Save the session a login window just verified, for the next start.
pub(crate) fn remember(app: &AppHandle, platform: Platform, cookies: &[CookieRecord]) {
    if cookies.is_empty() {
        return;
    }
    let saved = SessionStore::open(app)
        .and_then(|store| store.save(&StoredSession::new(platform, cookies.to_vec(), now_unix())));
    if let Err(error) = saved {
        log::warn!(
            "could not remember the {} session: {error:#}",
            platform.label()
        );
    }
}

/// Delete the remembered session (the user disconnected).
pub(crate) fn forget(app: &AppHandle) {
    let forgotten = SessionStore::open(app).and_then(|store| store.clear());
    if let Err(error) = forgotten {
        log::warn!("could not forget the remembered session: {error:#}");
    }
}

/// What the UI needs to know about a remembered login at startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreStatus {
    /// A remembered login is still being checked.
    pub restoring: bool,
    /// Why there is no session, when the check already ended without one.
    pub failure: Option<String>,
}

/// The remembered login's state for a UI that is starting up. A check that is
/// still running ends with an event; one that already ended is reported here,
/// because its event may have been sent before the UI listened. A finished
/// check that kept the file (the platform could not be reached) must not
/// leave the UI waiting.
pub(crate) fn restore_status(app: &AppHandle) -> RestoreStatus {
    let state = app.state::<AppState>();
    RestoreStatus {
        restoring: !state.restore_finished()
            && SessionStore::open(app).is_ok_and(|store| store.exists()),
        failure: state.restore_failure(),
    }
}

/// What to do with a remembered session once the platform was asked about it.
#[derive(Debug, PartialEq, Eq)]
enum Verdict<T> {
    /// The cookies still log in.
    Alive(T),
    /// The platform refused them: forget the session.
    Expired,
    /// The platform could not be asked; keep the file for a later start.
    Unchecked(String),
}

/// Decide what a platform check means. A platform that is reachable but
/// still cannot be asked refused the cookies; an unreachable one means this
/// machine is offline and the file may still be valid.
fn verdict<T>(checked: Result<Option<T>, String>, reachable: bool) -> Verdict<T> {
    match checked {
        Ok(Some(session)) => Verdict::Alive(session),
        Ok(None) => Verdict::Expired,
        Err(_) if reachable => Verdict::Expired,
        Err(reason) => Verdict::Unchecked(reason),
    }
}

/// Whether the platform's entry host accepts connections.
fn platform_reachable(platform: Platform) -> bool {
    Url::parse(login::login_entry(platform))
        .ok()
        .and_then(|entry| entry.host_str().map(str::to_string))
        .is_some_and(|host| can_connect(&host, 443, REACHABILITY_TIMEOUT))
}

/// Re-establish the remembered session at startup. Announces it on
/// `session-changed`, or explains on `session-restore-failed` why the user has
/// to log in again.
pub(crate) async fn restore(app: AppHandle) {
    let state = app.state::<AppState>();
    let stored = match SessionStore::open(&app).and_then(|store| store.load()) {
        Ok(Some(stored)) => stored,
        Ok(None) => return,
        Err(error) => {
            // Unreadable, truncated or from another version: it cannot be
            // used, so drop it instead of warning on every start.
            log::warn!("discarding the remembered session: {error:#}");
            forget(&app);
            return;
        }
    };
    let platform = stored.platform;
    log::info!(
        "restoring the remembered {} session ({} cookies)",
        platform.label(),
        stored.cookies.len()
    );

    let checked = tokio::time::timeout(
        RESTORE_TIMEOUT,
        login::session_from_cookies(platform, &stored.cookies),
    )
    .await;
    // `Err` says why the check could not be completed.
    let checked: Result<Option<Session>, String> = match checked {
        Ok(checked) => checked.map_err(|error| format!("{error:#}")),
        Err(elapsed) => Err(format!("timed out: {elapsed}")),
    };
    // Only a failed check needs to know whether the platform is reachable.
    let reachable = if checked.is_err() {
        tauri::async_runtime::spawn_blocking(move || platform_reachable(platform))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    match verdict(checked, reachable) {
        Verdict::Alive(session) => {
            // The user may have logged in while the check was running.
            if !state.has_session() {
                log::info!(
                    "remembered session restored: {}",
                    session.info.cookie_source
                );
                let info = session.info.clone();
                state.set_session(session);
                let _ = app.emit("session-changed", info);
            }
            state.finish_restore();
        }
        Verdict::Expired => reject(&app, SESSION_EXPIRED),
        Verdict::Unchecked(reason) => {
            log::warn!("could not check the remembered session: {reason}");
            announce_failure(&app, SESSION_UNCHECKED);
        }
    }
}

/// Forget the remembered session and tell the UI why.
fn reject(app: &AppHandle, message: &'static str) {
    forget(app);
    announce_failure(app, message);
}

/// Tell the UI why there is no session: by event, for a UI that is already
/// listening, and on request, for one that starts later.
fn announce_failure(app: &AppHandle, message: &'static str) {
    log::warn!("remembered session not restored: {message}");
    let state = app.state::<AppState>();
    state.set_restore_failure(message);
    state.finish_restore();
    let _ = app.emit("session-restore-failed", message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_session_the_platform_accepts_is_restored() {
        assert_eq!(verdict::<()>(Ok(Some(())), false), Verdict::Alive(()));
    }

    #[test]
    fn cookies_the_platform_refuses_expire_the_session() {
        assert_eq!(verdict::<()>(Ok(None), true), Verdict::Expired);
        // A reachable platform that still cannot be asked refused them too.
        assert_eq!(
            verdict::<()>(Err("login check failed".into()), true),
            Verdict::Expired
        );
    }

    #[test]
    fn an_unreachable_platform_keeps_the_session_for_later() {
        assert_eq!(
            verdict::<()>(Err("connection refused".into()), false),
            Verdict::Unchecked("connection refused".into())
        );
    }

    /// Permission bits of `path` (unix only).
    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;

        fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    fn cookie(name: &str, expires: i64) -> CookieRecord {
        CookieRecord {
            domain: "example.com".into(),
            include_subdomains: false,
            path: "/".into(),
            secure: true,
            expires,
            name: name.into(),
            value: format!("value-{name}"),
        }
    }

    /// A per-test directory under the system temp dir, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let unique = NEXT.fetch_add(1, Ordering::SeqCst);
            Self(std::env::temp_dir().join(format!(
                "hust-course-hack-session-{tag}-{}-{unique}",
                std::process::id()
            )))
        }

        fn store(&self) -> SessionStore {
            SessionStore::at(self.0.clone())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn stored(cookies: Vec<CookieRecord>) -> StoredSession {
        StoredSession::new(Platform::Zhihuishu, cookies, 1_700_000_000)
    }

    #[test]
    fn round_trips_through_the_file() {
        let scratch = Scratch::new("roundtrip");
        let store = scratch.store();
        let session = stored(vec![cookie("CASLOGC", 0), cookie("route", 2_000_000_000)]);

        store.save(&session).expect("save");

        assert!(store.exists());
        assert_eq!(store.load().expect("load"), Some(session));
    }

    #[test]
    fn nothing_to_load_without_a_file() {
        let scratch = Scratch::new("missing");
        let store = scratch.store();

        assert!(!store.exists());
        assert_eq!(store.load().expect("load"), None);
        // Nothing saved yet: forgetting must not complain.
        store.clear().expect("clear");
    }

    #[test]
    fn the_latest_login_wins() {
        let scratch = Scratch::new("replace");
        let store = scratch.store();
        store
            .save(&stored(vec![cookie("CASLOGC", 0)]))
            .expect("save");
        let latest = StoredSession::new(Platform::Hust, vec![cookie("_uid", 0)], 1_700_000_001);

        store.save(&latest).expect("save again");

        assert_eq!(store.load().expect("load"), Some(latest));
    }

    #[test]
    fn clear_removes_the_session() {
        let scratch = Scratch::new("clear");
        let store = scratch.store();
        store
            .save(&stored(vec![cookie("CASLOGC", 0)]))
            .expect("save");

        store.clear().expect("clear");

        assert!(!store.exists());
        assert_eq!(store.load().expect("load"), None);
    }

    #[test]
    fn rejects_files_that_are_not_a_session() {
        let session = stored(vec![cookie("CASLOGC", 0)]);
        let mut wrong_version = session.clone();
        wrong_version.version += 1;
        let mut no_cookies = session.clone();
        no_cookies.cookies.clear();
        let mut unknown_platform = serde_json::to_value(&session).expect("json");
        unknown_platform["platform"] = "canvas".into();

        let oversized = vec![b' '; MAX_STORED_SESSION_BYTES + 1];
        for (index, bytes) in [
            b"not json".to_vec(),
            oversized,
            serde_json::to_vec(&wrong_version).expect("json"),
            serde_json::to_vec(&no_cookies).expect("json"),
            serde_json::to_vec(&unknown_platform).expect("json"),
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                StoredSession::decode(&bytes, 1_800_000_000).is_err(),
                "case {index} must be refused"
            );
        }
    }

    #[test]
    fn drops_cookies_that_expired() {
        let session = stored(vec![
            cookie("session", 0),
            cookie("stale", 1_700_000_100),
            cookie("live", 1_900_000_000),
        ]);

        let decoded = StoredSession::decode(&session.encode().expect("encode"), 1_800_000_000)
            .expect("decode");

        let names: Vec<_> = decoded.cookies.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["session", "live"]);

        // Without any usable cookie there is no session to restore.
        let only_stale = stored(vec![cookie("stale", 1_700_000_100)]);
        assert!(
            StoredSession::decode(&only_stale.encode().expect("encode"), 1_800_000_000).is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_is_readable_by_the_owner_only() {
        let scratch = Scratch::new("private");
        let store = scratch.store();

        store
            .save(&stored(vec![cookie("CASLOGC", 0)]))
            .expect("save");

        assert_eq!(mode(&scratch.0), 0o700);
        assert_eq!(mode(&store.path), 0o600);
        // The replacement is atomic: no temporary file is left behind.
        assert!(!store.path.with_extension("tmp").exists());
    }
}
