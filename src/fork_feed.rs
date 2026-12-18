//! Fork-only: the owner's own device list and update channel ("fork feed", served by
//! `fork_feed.py` on the self-hosted server's machine).
//!
//! Built in at compile time (all optional; without FORK_FEED_URL the feature is off):
//! - `FORK_FEED_URL`: e.g. `https://rustdesk.example.org:21443`
//! - `FORK_FEED_CERT_B64`: base64 of the feed's private CA certificate (PEM, `ca.pem` from
//!   `fork_feed.py init-cert`). It is the only trusted root for this connection (no public CA, no
//!   proxy), so a DNS or network attacker cannot answer in the feed's place.
//! - `FORK_BUILD`: this build's number (b40 = 40); a published build above it is offered.
//!   A build without it never offers updates.
//!
//! Each device keeps a random key (file `fork_feed.key` in the config folder) and enrolls with its
//! ID, host name and OS. The owner approves it on the server by the key's fingerprint, which the
//! "Accessible devices" tab shows while the device waits; until then the device gets nothing. The
//! device list holds IDs, names and OS only: passwords are still entered per connection.
//! The list is stored as JSON in the local option `fork-feed-devices`; `fork-feed-status` holds
//! `pending` / `approved` / an enroll error, `fork-feed-update-status` the last update error.
//!
//! After the first refresh a background loop keeps refreshing while the process lives: every
//! 30 s while the device waits for approval, every minute after an error, every 5 minutes once
//! approved. So a device approved later, a newly enrolled device and a newly published build show
//! up without restarting the app.
//!
//! Next to it, an approved device long-polls `/v1/wait` with the last `<history>.<devices>.<update>`
//! token and reacts to the changes the server names; while that works the periodic refresh is only
//! a 30-minute safety net. A server without `/v1/wait` (404) leaves the 5-minute refresh in charge.
//!
//! Desktop: one process per user runs that loop, the long poll and the history exchange: the one
//! holding the exclusive lock file `fork_feed.lock`. The always-running tray process
//! (`start_in_tray`) takes it, so a PC whose window is closed still syncs; a UI started without a
//! tray takes it itself. The tray keeps the feed options in memory (writing LocalConfig there would
//! store its stale copy of the whole local config over the UI's) and writes `fork_feed.signal`
//! (`<feed>.<recent>.<refused>`, each the time of its last change). A UI that does not hold the
//! lock checks that file every 15 s: on a feed change it runs its own one-shot refresh (enroll,
//! list, update offer; no history), on a Recent change it reloads Recent, and it takes the lock
//! over once the tray is gone.
//!
//! Android updates come from the `android` channel, or `android-latency` for the side-by-side
//! `.latency` package, so each package is offered its own APK.

use hbb_common::serde_derive::{Deserialize, Serialize};
use hbb_common::{
    bail,
    config::{Config, LocalConfig},
    log, ResultType,
};
use std::{
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Duration,
};

const FEED_URL: Option<&str> = option_env!("FORK_FEED_URL");
const FEED_CERT_B64: Option<&str> = option_env!("FORK_FEED_CERT_B64");
const FORK_BUILD: Option<&str> = option_env!("FORK_BUILD");

const KEY_FILE: &str = "fork_feed.key";
/// Before the key file existed the key lived in this local option; still read once.
const OPTION_KEY: &str = "fork-feed-key";
pub const OPTION_DEVICES: &str = "fork-feed-devices";
pub const OPTION_STATUS: &str = "fork-feed-status";
pub const OPTION_UPDATE_STATUS: &str = "fork-feed-update-status";
pub const OPTION_FINGERPRINT: &str = "fork-feed-fingerprint";
/// Marker the UI recognises in the update URL: `fork-build:<build>:<version>:<local file>`.
pub const UPDATE_URL_PREFIX: &str = "fork-build:";
/// Flutter global event sent after each refresh, so the device tab re-reads the options.
pub const EVENT_UPDATED: &str = "fork_feed_updated";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(900);

static RUNNING: AtomicBool = AtomicBool::new(false);
static LOOP_STARTED: AtomicBool = AtomicBool::new(false);
/// The build last offered to the UI (only for logging a new offer once).
static OFFERED_BUILD: AtomicU32 = AtomicU32::new(0);
/// Desktop: the verified download of the offered file (published SHA-256, size, local path), so the periodic refresh does
/// not hash it again while the file is still there, and the Install button knows what to verify.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
static DOWNLOADED: std::sync::Mutex<Option<(String, u64, std::path::PathBuf)>> = std::sync::Mutex::new(None);
/// Android: the offered build, downloaded only when the user taps the notice (a phone may be on
/// mobile data, so the refresh never downloads it).
#[cfg(target_os = "android")]
static ANDROID_OFFER: std::sync::Mutex<Option<Manifest>> = std::sync::Mutex::new(None);
#[cfg(target_os = "android")]
static APK_DOWNLOADING: AtomicBool = AtomicBool::new(false);
const PERIOD_PENDING: Duration = Duration::from_secs(30);
/// Pending polls at PERIOD_PENDING before slowing down to PERIOD_APPROVED (30 minutes), so a
/// revoked or forgotten device does not enroll every 30 s for as long as the process lives.
const FAST_PENDING_POLLS: u32 = 60;
const PERIOD_ERROR: Duration = Duration::from_secs(60);
const PERIOD_APPROVED: Duration = Duration::from_secs(300);
const PERIOD_LONG_POLL: Duration = Duration::from_secs(1800);
/// Above the server's 50 s hold, so a held wait is not cut off as a network error.
const WAIT_TIMEOUT: Duration = Duration::from_secs(70);
const WAIT_BACKOFF_MIN: Duration = Duration::from_secs(5);
const WAIT_BACKOFF_MAX: Duration = Duration::from_secs(300);
/// The last `/v1/wait` answered; the periodic refresh then slows down to PERIOD_LONG_POLL.
static LONG_POLL_OK: AtomicBool = AtomicBool::new(false);
/// A refresh asked for by `/v1/wait` is waiting for the running one to finish.
static REFRESH_QUEUED: AtomicBool = AtomicBool::new(false);

#[cfg(not(any(target_os = "android", target_os = "ios")))]
const OWNER_LOCK_FILE: &str = "fork_feed.lock";
const SIGNAL_FILE: &str = "fork_feed.signal";
pub(crate) const SIGNAL_FEED: usize = 0;
pub(crate) const SIGNAL_RECENT: usize = 1;
pub(crate) const SIGNAL_REFUSED: usize = 2;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const OWNER_RETRY: Duration = Duration::from_secs(30);
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const FOLLOW_PERIOD: Duration = Duration::from_secs(15);
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const EVENTS_POLL: Duration = Duration::from_secs(5);
/// Desktop: this process holds `fork_feed.lock` (Android and iOS have one process and always run
/// the feed).
static OWNER: AtomicBool = AtomicBool::new(false);
#[cfg(not(any(target_os = "android", target_os = "ios")))]
static OWNER_LOCK: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);
#[cfg(not(any(target_os = "android", target_os = "ios")))]
static FOLLOWING: AtomicBool = AtomicBool::new(false);
/// The tray process: feed options stay in BG_OPTIONS, changes go out through SIGNAL_FILE.
static BACKGROUND: AtomicBool = AtomicBool::new(false);
static BG_OPTIONS: std::sync::Mutex<Vec<(&'static str, String)>> = std::sync::Mutex::new(Vec::new());
/// A feed option or the offer changed in the tray since the last signal.
static FEED_CHANGED: AtomicBool = AtomicBool::new(false);
static SIGNAL: std::sync::Mutex<[u64; 3]> = std::sync::Mutex::new([0; 3]);

pub fn enabled() -> bool {
    FEED_URL.map_or(false, |u| u.starts_with("https://"))
        && FEED_CERT_B64.map_or(false, |c| !c.trim().is_empty())
}

/// `40` or `b40`; 0 when missing or malformed.
pub fn parse_build(b: &str) -> u32 {
    b.trim()
        .trim_start_matches(['b', 'B'])
        .parse()
        .unwrap_or(0)
}

pub fn fork_build() -> u32 {
    FORK_BUILD.map(parse_build).unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Device {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub last_seen: i64,
}

#[derive(Debug, Default, Deserialize, PartialEq)]
pub struct WaitAnswer {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub changed: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DeviceList {
    #[serde(default)]
    devices: Vec<Device>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
pub struct Manifest {
    #[serde(default)]
    pub build: u32,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

fn client() -> ResultType<reqwest::blocking::Client> {
    let Some(b64) = FEED_CERT_B64 else {
        bail!("no feed certificate built in");
    };
    let pem = crate::common::decode64(b64.trim())?;
    let cert = reqwest::Certificate::from_pem(&pem)?;
    Ok(reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .tls_built_in_root_certs(false)
        .add_root_certificate(cert)
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(20))
        .build()?)
}

fn valid_key(k: &str) -> bool {
    k.len() == 64 && k.chars().all(|c| c.is_ascii_hexdigit())
}

/// The device's enrollment secret, in its own file so that no process's LocalConfig snapshot can
/// write an older value over it.
fn device_key() -> ResultType<String> {
    let path = Config::path(KEY_FILE);
    if let Ok(k) = std::fs::read_to_string(&path) {
        let k = k.trim().to_owned();
        if valid_key(&k) {
            return Ok(k);
        }
    }
    let old = LocalConfig::get_option(OPTION_KEY);
    let k = if valid_key(&old) {
        old
    } else {
        let mut bytes = [0u8; 32];
        hbb_common::rand::RngCore::fill_bytes(&mut hbb_common::rand::thread_rng(), &mut bytes);
        hex::encode(bytes)
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, &k)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path)?;
    // Another process may have written its own key at the same moment: use what is on disk.
    let k = std::fs::read_to_string(&path)?.trim().to_owned();
    if !valid_key(&k) {
        bail!("cannot store the feed key");
    }
    Ok(k)
}

/// What `fork_feed.py list` shows and `approve` asks for: SHA-256(key), first 8 hex digits.
pub fn fingerprint(key: &str) -> String {
    sha256_hex(key.as_bytes())[..8].to_uppercase()
}

fn platform() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

/// The update channel; differs from platform() only for the `.latency` Android package, whose
/// enroll OS stays `android` (the device tab picks the icon by it).
fn update_channel() -> &'static str {
    #[cfg(target_os = "android")]
    return channel_for_cmdline(&std::fs::read("/proc/self/cmdline").unwrap_or_default());
    #[cfg(not(target_os = "android"))]
    return platform();
}

/// `/proc/self/cmdline` starts with the package name, NUL-terminated, with `:<name>` for a
/// secondary process.
#[cfg(any(target_os = "android", test))]
fn channel_for_cmdline(cmdline: &[u8]) -> &'static str {
    let first = cmdline.split(|&b| b == 0).next().unwrap_or_default();
    let package = first.split(|&b| b == b':').next().unwrap_or_default();
    if package.ends_with(b".latency") {
        "android-latency"
    } else {
        "android"
    }
}

/// Only plain file names (as the server publishes them) may become a local path.
fn safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 120
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

pub fn parse_devices(body: &[u8], own_id: &str) -> ResultType<Vec<Device>> {
    let list: DeviceList = serde_json::from_slice(body)?;
    Ok(list
        .devices
        .into_iter()
        .filter(|d| !d.id.is_empty() && d.id != own_id && d.id.len() <= 32)
        .collect())
}

/// Whether `m` is a newer, well-formed build for this client. A client that does not know its
/// own build number is never offered one.
pub fn offer(m: &Manifest, current: u32) -> bool {
    current > 0
        && m.build > current
        && safe_file_name(&m.file)
        && m.sha256.len() == 64
        && m.sha256.chars().all(|c| c.is_ascii_hexdigit())
        && m.size > 0
}

fn own_id() -> String {
    // Desktop: the service owns the ID; ask it (the UI's copy can be stale or not yet synced).
    #[cfg(all(feature = "flutter", not(any(target_os = "android", target_os = "ios"))))]
    return crate::ui_interface::get_id();
    #[cfg(not(all(feature = "flutter", not(any(target_os = "android", target_os = "ios")))))]
    return Config::get_id_or(String::new());
}

/// Starts one background refresh (enroll, device list, update check); a refresh already
/// running is not doubled. Called from the UI's update check. The first call also starts the
/// periodic refresh loop of this process.
pub fn refresh_in_background() {
    if !enabled() {
        return;
    }
    start_loop_or_follow();
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(refresh_now);
}

/// One refresh on the calling thread; the caller has set RUNNING.
fn refresh_now() {
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::SeqCst);
            notify_ui();
            if FEED_CHANGED.swap(false, Ordering::SeqCst) {
                bump_signal(SIGNAL_FEED);
            }
        }
    }
    let _done = Done;
    if let Err(e) = refresh() {
        log::warn!("fork feed: {e}");
        set_opt(OPTION_STATUS, format!("error: {e}"));
    }
}

/// Desktop: runs the loop when this process gets the per-user lock, else follows its holder.
fn start_loop_or_follow() {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if !try_own() {
        start_follow();
        return;
    }
    start_loop();
}

pub(crate) fn is_owner() -> bool {
    cfg!(any(target_os = "android", target_os = "ios")) || OWNER.load(Ordering::SeqCst)
}

/// LocalConfig, except in the tray (see BACKGROUND).
fn set_opt(k: &'static str, v: String) {
    if !BACKGROUND.load(Ordering::SeqCst) {
        LocalConfig::set_option(k.to_owned(), v);
        return;
    }
    let mut o = BG_OPTIONS.lock().unwrap();
    match o.iter_mut().find(|(n, _)| *n == k) {
        Some((_, old)) if *old == v => return,
        Some((_, old)) => *old = v,
        None => o.push((k, v)),
    }
    FEED_CHANGED.store(true, Ordering::SeqCst);
}

pub(crate) fn status() -> String {
    if !BACKGROUND.load(Ordering::SeqCst) {
        return LocalConfig::get_option(OPTION_STATUS);
    }
    BG_OPTIONS
        .lock()
        .unwrap()
        .iter()
        .find(|(n, _)| *n == OPTION_STATUS)
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// Called by the tray process (src/tray.rs): runs the feed for this user whenever no other
/// process holds the lock (a UI started before the tray keeps it until it exits).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn start_in_tray() {
    // A tray of root (Linux login screen, macOS login window) would enroll root's own key.
    if !enabled() || crate::platform::is_root() {
        return;
    }
    BACKGROUND.store(true, Ordering::SeqCst);
    std::thread::spawn(|| {
        while !try_own() {
            std::thread::sleep(OWNER_RETRY);
        }
        start_loop();
        queue_refresh();
    });
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn try_own() -> bool {
    if OWNER.load(Ordering::SeqCst) {
        return true;
    }
    let Ok(f) = open_locked(&Config::path(OWNER_LOCK_FILE), false) else {
        return false;
    };
    // Kept open for the life of the process; the OS releases it when the process ends.
    *OWNER_LOCK.lock().unwrap() = Some(f);
    OWNER.store(true, Ordering::SeqCst);
    log::info!("fork feed: this process runs the feed refresh");
    std::thread::spawn(|| loop {
        std::thread::sleep(EVENTS_POLL);
        if crate::fork_history::has_queued_events() {
            crate::fork_history::push_now();
        }
    });
    true
}

/// A UI while another process (the tray) holds the lock: takes the signalled changes over and
/// the lock once it is free.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn start_follow() {
    if FOLLOWING.swap(true, Ordering::SeqCst) {
        return;
    }
    log::info!("fork feed: another process runs the feed refresh");
    std::thread::spawn(|| {
        let mut seen = read_signal();
        loop {
            std::thread::sleep(FOLLOW_PERIOD);
            if try_own() {
                start_loop();
                queue_refresh();
                return;
            }
            let now = read_signal();
            let changed = signal_changes(&seen, &now);
            seen = now;
            if changed[SIGNAL_FEED] {
                queue_refresh();
            }
            #[cfg(feature = "flutter")]
            if changed[SIGNAL_RECENT] {
                crate::flutter_ffi::main_load_recent_peers();
            }
            if changed[SIGNAL_REFUSED] {
                crate::fork_history::notify_refused();
            }
        }
    });
}

/// Opens (creating) `path` for this process alone: Windows without sharing, elsewhere with an
/// exclusive `flock`. Either is released when the file is closed or the process ends. `wait`
/// waits for a short-lived holder; otherwise a held file fails at once.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn open_locked(path: &std::path::Path, wait: bool) -> std::io::Result<std::fs::File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0);
        let mut tries = 0;
        loop {
            match opts.open(path) {
                // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
                Err(e) if wait && tries < 40 && matches!(e.raw_os_error(), Some(32 | 33)) => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(50));
                }
                r => return r,
            }
        }
    }
    #[cfg(not(windows))]
    {
        use hbb_common::libc;
        use std::os::unix::io::AsRawFd;
        let f = opts.open(path)?;
        let op = if wait {
            libc::LOCK_EX
        } else {
            libc::LOCK_EX | libc::LOCK_NB
        };
        if unsafe { libc::flock(f.as_raw_fd(), op) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(f)
    }
}

/// Tray only: records a change for an open UI (SIGNAL_FEED, SIGNAL_RECENT or SIGNAL_REFUSED).
pub(crate) fn bump_signal(i: usize) {
    if !BACKGROUND.load(Ordering::SeqCst) {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut s = SIGNAL.lock().unwrap();
    let Some(v) = s.get_mut(i) else {
        return;
    };
    *v = next_signal(*v, now);
    let path = Config::path(SIGNAL_FILE);
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, format_signal(&s)).and_then(|_| std::fs::rename(&tmp, &path)) {
        log::warn!("fork feed: cannot write the signal file: {e}");
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn read_signal() -> [u64; 3] {
    std::fs::read_to_string(Config::path(SIGNAL_FILE))
        .map(|t| parse_signal(&t))
        .unwrap_or_default()
}

fn next_signal(prev: u64, now: u64) -> u64 {
    now.max(prev.saturating_add(1))
}

fn format_signal(s: &[u64; 3]) -> String {
    format!("{}.{}.{}", s[0], s[1], s[2])
}

#[cfg(any(not(any(target_os = "android", target_os = "ios")), test))]
fn parse_signal(t: &str) -> [u64; 3] {
    let mut s = [0; 3];
    for (v, p) in s.iter_mut().zip(t.trim().split('.')) {
        *v = p.parse().unwrap_or(0);
    }
    s
}

/// Which parts changed since `seen`; a part the tray has not set since it started (0) is no
/// change.
#[cfg(any(not(any(target_os = "android", target_os = "ios")), test))]
fn signal_changes(seen: &[u64; 3], now: &[u64; 3]) -> [bool; 3] {
    std::array::from_fn(|i| now[i] != 0 && now[i] != seen[i])
}

/// How long the periodic loop waits before the next refresh, by the last stored status and the
/// number of pending polls in a row so far.
pub fn next_period(status: &str, pending_polls: u32) -> Duration {
    if status == "pending" {
        if pending_polls < FAST_PENDING_POLLS {
            PERIOD_PENDING
        } else {
            PERIOD_APPROVED
        }
    } else if status == "approved" {
        PERIOD_APPROVED
    } else {
        PERIOD_ERROR
    }
}

fn start_loop() {
    if LOOP_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(wait_loop);
    std::thread::spawn(|| {
        let mut pending_polls = 0u32;
        loop {
            let status = status();
            pending_polls = if status == "pending" { pending_polls.saturating_add(1) } else { 0 };
            let mut period = next_period(&status, pending_polls);
            if status == "approved" && LONG_POLL_OK.load(Ordering::SeqCst) {
                period = PERIOD_LONG_POLL;
            }
            sleep_period(period);
            if !RUNNING.swap(true, Ordering::SeqCst) {
                // A panic in one refresh must not end the loop (RUNNING is reset by its guard).
                if std::panic::catch_unwind(refresh_now).is_err() {
                    log::warn!("fork feed: refresh panicked");
                }
            }
        }
    });
}

/// Sleeps `period`, in slices; a long-poll period ends early once the long poll has stopped
/// working and PERIOD_APPROVED has passed, so the periodic refresh takes over again.
fn sleep_period(period: Duration) {
    const SLICE: Duration = Duration::from_secs(30);
    let start = std::time::Instant::now();
    loop {
        let elapsed = start.elapsed();
        if elapsed >= period {
            return;
        }
        if period == PERIOD_LONG_POLL
            && elapsed >= PERIOD_APPROVED
            && !LONG_POLL_OK.load(Ordering::SeqCst)
        {
            return;
        }
        std::thread::sleep((period - elapsed).min(SLICE));
    }
}

enum Wait {
    Answer(WaitAnswer),
    /// The server has no `/v1/wait` (404).
    Unsupported,
    NotApproved,
}

/// `<history>.<devices>.<update>` revisions; anything else is never sent back.
fn valid_token(t: &str) -> bool {
    !t.is_empty() && t.len() <= 64 && t.chars().all(|c| c.is_ascii_digit() || c == '.')
}

pub fn parse_wait(body: &[u8]) -> ResultType<WaitAnswer> {
    let mut w: WaitAnswer = serde_json::from_slice(body)?;
    if !valid_token(&w.token) {
        bail!("wait: bad token");
    }
    w.changed.retain(|c| matches!(c.as_str(), "history" | "devices" | "update"));
    Ok(w)
}

fn next_backoff(d: Duration) -> Duration {
    (d * 2).min(WAIT_BACKOFF_MAX)
}

fn wait_once(
    feed: &(reqwest::blocking::Client, String, String, String),
    token: &str,
) -> ResultType<Wait> {
    let (client, base, id, key) = feed;
    let url = if valid_token(token) {
        format!("{base}/v1/wait?since={token}")
    } else {
        format!("{base}/v1/wait")
    };
    let rsp = client
        .get(url)
        .header("X-Device-Id", id.as_str())
        .header("Authorization", format!("Bearer {key}"))
        .timeout(WAIT_TIMEOUT)
        .send()?;
    match rsp.status().as_u16() {
        404 => return Ok(Wait::Unsupported),
        403 => return Ok(Wait::NotApproved),
        _ => {}
    }
    if !rsp.status().is_success() {
        bail!("wait: HTTP {}", rsp.status());
    }
    Ok(Wait::Answer(parse_wait(&rsp.bytes()?)?))
}

/// The long-poll thread of the process that runs the refresh loop.
fn wait_loop() {
    let mut token = String::new();
    // The token was dropped after a pause: changes in between are in no diff, so the first
    // answer afterwards triggers one full refresh.
    let mut resync = false;
    let mut backoff = WAIT_BACKOFF_MIN;
    let mut feed = None;
    loop {
        if status() != "approved" {
            LONG_POLL_OK.store(false, Ordering::SeqCst);
            resync |= !token.is_empty();
            token.clear();
            std::thread::sleep(PERIOD_PENDING);
            continue;
        }
        if feed.is_none() {
            match history_feed() {
                Ok(f) => feed = Some(f),
                Err(e) => {
                    hbb_common::throttled_log!(Duration::from_secs(600), warn, "fork feed wait: {e}");
                    std::thread::sleep(backoff);
                    backoff = next_backoff(backoff);
                    continue;
                }
            }
        }
        let Some(f) = feed.as_ref() else {
            continue;
        };
        match wait_once(f, &token) {
            Ok(Wait::Answer(w)) => {
                backoff = WAIT_BACKOFF_MIN;
                LONG_POLL_OK.store(true, Ordering::SeqCst);
                if std::mem::take(&mut resync) {
                    queue_refresh();
                } else {
                    on_wait_changes(&w.changed);
                }
                token = w.token;
            }
            Ok(Wait::Unsupported) => {
                LONG_POLL_OK.store(false, Ordering::SeqCst);
                resync |= !token.is_empty();
                token.clear();
                std::thread::sleep(PERIOD_LONG_POLL);
            }
            Ok(Wait::NotApproved) => {
                LONG_POLL_OK.store(false, Ordering::SeqCst);
                resync |= !token.is_empty();
                token.clear();
                std::thread::sleep(backoff);
                backoff = next_backoff(backoff);
            }
            Err(e) => {
                hbb_common::throttled_log!(Duration::from_secs(600), warn, "fork feed wait: {e}");
                LONG_POLL_OK.store(false, Ordering::SeqCst);
                feed = None;
                std::thread::sleep(backoff);
                backoff = next_backoff(backoff);
            }
        }
    }
}

fn on_wait_changes(changed: &[String]) {
    if changed.iter().any(|c| c == "devices" || c == "update") {
        // The refresh also exchanges the history.
        queue_refresh();
    } else if changed.iter().any(|c| c == "history") {
        crate::fork_history::push_now();
    }
}

/// A refresh after the running one: one that is already running may have read the old state.
fn queue_refresh() {
    if REFRESH_QUEUED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        while RUNNING.swap(true, Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(1));
        }
        REFRESH_QUEUED.store(false, Ordering::SeqCst);
        if std::panic::catch_unwind(refresh_now).is_err() {
            log::warn!("fork feed: refresh panicked");
        }
    });
}

fn notify_ui() {
    #[cfg(feature = "flutter")]
    {
        let data = format!("{{\"name\":\"{EVENT_UPDATED}\"}}");
        let _ = crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, data);
    }
}

fn refresh() -> ResultType<()> {
    let base = FEED_URL.unwrap_or_default().trim_end_matches('/').to_owned();
    let id = own_id();
    if id.is_empty() {
        bail!("no ID yet");
    }
    let key = device_key()?;
    set_opt(OPTION_FINGERPRINT, fingerprint(&key));
    let client = client()?;
    let name = crate::common::hostname();
    let body = serde_json::json!({ "id": id, "name": name, "os": platform(), "key": key });
    let rsp = client.post(format!("{base}/v1/enroll")).json(&body).send()?;
    let status = rsp.status();
    if !status.is_success() {
        bail!("enroll: HTTP {status}");
    }
    let v: serde_json::Value = rsp.json().unwrap_or_default();
    let st = v["status"].as_str().unwrap_or_default().to_owned();
    if st != "approved" {
        // Pending, or revoked: the device sees no list until it is approved (again).
        set_opt(OPTION_DEVICES, String::new());
        set_opt(OPTION_STATUS, if st.is_empty() { "error: bad answer".to_owned() } else { st });
        withdraw_offer();
        return Ok(());
    }
    let get = |path: &str| {
        client
            .get(format!("{base}{path}"))
            .header("X-Device-Id", &id)
            .header("Authorization", format!("Bearer {key}"))
    };
    let rsp = get("/v1/devices").send()?;
    if rsp.status().as_u16() == 403 {
        set_opt(OPTION_DEVICES, String::new());
        set_opt(OPTION_STATUS, "pending".to_owned());
        withdraw_offer();
        return Ok(());
    }
    if !rsp.status().is_success() {
        bail!("devices: HTTP {}", rsp.status());
    }
    let devices = parse_devices(&rsp.bytes()?, &id)?;
    set_opt(OPTION_DEVICES, serde_json::to_string(&devices)?);
    set_opt(OPTION_STATUS, "approved".to_owned());
    crate::fork_history::sync_after_refresh(&client, &base, &id, &key);

    // The update check must not turn a working device list into an error banner.
    let update = check_update(&get);
    set_opt(
        OPTION_UPDATE_STATUS,
        match &update {
            Ok(()) => String::new(),
            Err(e) => {
                log::warn!("fork feed update: {e}");
                format!("error: {e}")
            }
        },
    );
    Ok(())
}

/// The feed connection of an approved device for src/fork_history.rs: client, base URL, ID, key.
pub(crate) fn history_feed() -> ResultType<(reqwest::blocking::Client, String, String, String)> {
    let id = own_id();
    if id.is_empty() {
        bail!("no ID yet");
    }
    let base = FEED_URL.unwrap_or_default().trim_end_matches('/').to_owned();
    Ok((client()?, base, id, device_key()?))
}

fn check_update(get: &dyn Fn(&str) -> reqwest::blocking::RequestBuilder) -> ResultType<()> {
    if fork_build() == 0 {
        return Ok(());
    }
    let rsp = get(&format!("/v1/update/{}", update_channel())).send()?;
    if rsp.status().as_u16() == 404 {
        withdraw_offer();
        return Ok(()); // no channel for this platform
    }
    if !rsp.status().is_success() {
        bail!("update: HTTP {}", rsp.status());
    }
    let m: Manifest = serde_json::from_slice(&rsp.bytes()?).unwrap_or_default();
    if !offer(&m, fork_build()) {
        withdraw_offer();
        return Ok(());
    }
    // Desktop: download into Downloads/RustDesk-fork, verify size and SHA-256, then offer it.
    // Android: only the notice; the APK is downloaded when the user taps it (download_offered_apk).
    // Every refresh announces the build again (a new UI, or one that missed the first event, then
    // still shows it); only the download and its hash are not repeated while the file is there.
    let mut path = String::new();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let cached = DOWNLOADED
            .lock()
            .ok()
            .and_then(|d| d.clone())
            .filter(|(h, n, p)| h.eq_ignore_ascii_case(&m.sha256) && *n == m.size && p.is_file());
        let dst = match cached {
            Some((_, _, p)) => p,
            None => {
                let p = download(get, &m)?;
                if let Ok(mut d) = DOWNLOADED.lock() {
                    *d = Some((m.sha256.clone(), m.size, p.clone()));
                }
                p
            }
        };
        path = dst.to_string_lossy().to_string();
    }
    #[cfg(target_os = "android")]
    if let Ok(mut o) = ANDROID_OFFER.lock() {
        *o = Some(m.clone());
    }
    let url = format!("{UPDATE_URL_PREFIX}{}:{}:{}", m.build, m.version, path);
    *crate::common::SOFTWARE_UPDATE_URL.lock().unwrap() = url.clone();
    #[cfg(feature = "flutter")]
    {
        let mut ev = std::collections::HashMap::new();
        ev.insert("name", "check_software_update_finish");
        ev.insert("url", url.as_str());
        if let Ok(data) = serde_json::to_string(&ev) {
            let _ = crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, data);
        }
    }
    if OFFERED_BUILD.swap(m.build, Ordering::SeqCst) != m.build {
        FEED_CHANGED.store(true, Ordering::SeqCst);
        log::info!("fork feed: build {} ({}) offered", m.build, m.version);
    }
    Ok(())
}

#[cfg(not(target_os = "ios"))]
fn download(
    get: &dyn Fn(&str) -> reqwest::blocking::RequestBuilder,
    m: &Manifest,
) -> ResultType<std::path::PathBuf> {
    use hbb_common::sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    #[cfg(target_os = "android")]
    let dir = android_update_dir()?;
    #[cfg(not(target_os = "android"))]
    let dir = hbb_common::directories_next::UserDirs::new()
        .and_then(|u| u.download_dir().map(|d| d.to_path_buf()))
        .unwrap_or_else(std::env::temp_dir)
        .join("RustDesk-fork");
    std::fs::create_dir_all(&dir)?;
    let dst = dir.join(&m.file);
    if file_matches(&dst, m) {
        return Ok(dst);
    }
    let tmp = dir.join(format!(".{}.{}.part", m.file, std::process::id()));
    let result = (|| -> ResultType<()> {
        let mut rsp = get(&format!("/v1/files/{}", m.file))
            .timeout(DOWNLOAD_TIMEOUT)
            .send()?;
        if !rsp.status().is_success() {
            bail!("download: HTTP {}", rsp.status());
        }
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let mut hasher = Sha256::new();
        let mut total: u64 = 0;
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = rsp.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > m.size {
                bail!("download: larger than published");
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])?;
        }
        out.sync_all()?;
        drop(out);
        if total != m.size || hex::encode(hasher.finalize()) != m.sha256.to_lowercase() {
            bail!("download: size or SHA-256 mismatch for {}", m.file);
        }
        // Replaces an older file under the same name (the build was published again) only now,
        // after the new one is verified.
        std::fs::rename(&tmp, &dst)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|_| dst)
}

/// Removes a fork offer the feed no longer makes (withdrawn, or this build is already as new).
fn withdraw_offer() {
    let mut url = crate::common::SOFTWARE_UPDATE_URL.lock().unwrap();
    if !url.starts_with(UPDATE_URL_PREFIX) {
        return;
    }
    url.clear();
    drop(url);
    OFFERED_BUILD.store(0, Ordering::SeqCst);
    FEED_CHANGED.store(true, Ordering::SeqCst);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if let Ok(mut d) = DOWNLOADED.lock() {
        *d = None;
    }
    #[cfg(target_os = "android")]
    if let Ok(mut o) = ANDROID_OFFER.lock() {
        *o = None;
    }
    #[cfg(feature = "flutter")]
    {
        let data = r#"{"name":"check_software_update_finish","url":""}"#.to_owned();
        let _ = crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, data);
    }
}

/// Windows Install button: updates in place from the verified download. The file is checked
/// again (SHA-256 and size) after it is copied to a protected folder, then started elevated
/// (one UAC prompt) with `--update`, which keeps the service, the settings and the shortcuts.
#[cfg(windows)]
pub fn install_offered() -> ResultType<()> {
    let Some((sha256, size, path)) = DOWNLOADED.lock().ok().and_then(|d| d.clone()) else {
        bail!("no verified download");
    };
    let Some(path) = path.to_str() else {
        bail!("invalid download path");
    };
    log::info!("fork feed: installing {path}");
    crate::platform::update_to_verified(path, &sha256, size)
}

/// `<app data>/files/fork-update`, the only folder res/xml/fork_update_paths.xml (`files-path`)
/// shares with the package installer. Config::path is under path_provider's documents folder,
/// `getDir("flutter")` = `<app data>/app_flutter`, which no FileProvider tag can name, so the
/// APK goes into its sibling `files` (Context.getFilesDir()).
#[cfg(target_os = "android")]
fn android_update_dir() -> ResultType<std::path::PathBuf> {
    let app_dir = Config::path("");
    let Some(data) = app_dir.parent().filter(|p| !p.as_os_str().is_empty()) else {
        bail!("no app data folder");
    };
    Ok(data.join("files").join("fork-update"))
}

/// Android, on the user's tap: downloads the offered APK (size and SHA-256 verified) and returns
/// its path for the installer. `build` is the one the notice showed; a changed offer fails.
#[cfg(target_os = "android")]
pub fn download_offered_apk(build: &str) -> ResultType<std::path::PathBuf> {
    struct Busy;
    impl Drop for Busy {
        fn drop(&mut self) {
            APK_DOWNLOADING.store(false, Ordering::SeqCst);
        }
    }
    if APK_DOWNLOADING.swap(true, Ordering::SeqCst) {
        bail!("download already running");
    }
    let _busy = Busy;
    let Some(m) = ANDROID_OFFER.lock().ok().and_then(|o| o.clone()) else {
        bail!("no update offered");
    };
    if parse_build(build) != m.build {
        bail!("the offered build changed, try again");
    }
    let (client, base, id, key) = history_feed()?;
    let get = |path: &str| {
        client
            .get(format!("{base}{path}"))
            .header("X-Device-Id", &id)
            .header("Authorization", format!("Bearer {key}"))
    };
    let dst = download(&get, &m)?;
    // Older APKs are no longer needed once the offered one is verified.
    if let (Some(dir), Some(name)) = (dst.parent(), dst.file_name()) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                if e.file_name() != name {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
    log::info!("fork feed: APK of build {} ready", m.build);
    Ok(dst)
}

fn sha256_hex(data: &[u8]) -> String {
    use hbb_common::sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}

#[cfg(not(target_os = "ios"))]
fn file_matches(p: &std::path::Path, m: &Manifest) -> bool {
    use hbb_common::sha2::{Digest, Sha256};
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(p) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n as u64;
                hasher.update(&buf[..n]);
            }
            Err(_) => return false,
        }
    }
    total == m.size && hex::encode(hasher.finalize()) == m.sha256.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_list_drops_own_id_and_bad_entries() {
        let body = br#"{"devices":[{"id":"111111111","name":"A","os":"windows","last_seen":1},
            {"id":"222222222","name":"B"},{"id":"","name":"empty"},
            {"id":"0123456789012345678901234567890123","name":"too long"}]}"#;
        let d = parse_devices(body, "111111111").unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].id, "222222222");
        assert_eq!(d[0].os, "");
    }

    fn good() -> Manifest {
        Manifest {
            build: 41,
            version: "1.5.5".into(),
            file: "rustdesk-1.5.5-b41-install.exe".into(),
            sha256: "a".repeat(64),
            size: 10,
        }
    }

    #[test]
    fn update_offer_needs_newer_build_and_a_plain_file_name() {
        assert!(offer(&good(), 40));
        assert!(!offer(&good(), 41));
        // A build that does not know its own number is never offered an update.
        assert!(!offer(&good(), 0));
        for bad in ["../x.exe", "..\\x.exe", "C:x.exe", ".hidden", "a/b.exe", ""] {
            let m = Manifest { file: bad.into(), ..good() };
            assert!(!offer(&m, 40), "{bad}");
        }
        assert!(!offer(&Manifest { sha256: "abc".into(), ..good() }, 40));
        assert!(!offer(&Manifest { sha256: "z".repeat(64), ..good() }, 40));
        assert!(!offer(&Manifest::default(), 1));
    }

    #[test]
    fn refresh_period_follows_the_status() {
        assert_eq!(next_period("approved", 0), PERIOD_APPROVED);
        assert_eq!(next_period("pending", 1), PERIOD_PENDING);
        assert_eq!(next_period("pending", FAST_PENDING_POLLS - 1), PERIOD_PENDING);
        assert_eq!(next_period("pending", FAST_PENDING_POLLS), PERIOD_APPROVED);
        assert_eq!(next_period("error: enroll: HTTP 500", 0), PERIOD_ERROR);
        assert_eq!(next_period("", 0), PERIOD_ERROR);
        assert_eq!(next_period("revoked", 0), PERIOD_ERROR);
    }

    #[test]
    fn build_numbers_accept_a_leading_b() {
        assert_eq!(parse_build("40"), 40);
        assert_eq!(parse_build(" b40 "), 40);
        assert_eq!(parse_build("B7"), 7);
        assert_eq!(parse_build("b40a"), 0);
        assert_eq!(parse_build(""), 0);
    }

    #[test]
    fn android_channel_follows_the_package() {
        assert_eq!(channel_for_cmdline(b"com.example.app.latency\0"), "android-latency");
        assert_eq!(channel_for_cmdline(b"com.example.app.latency:service\0"), "android-latency");
        assert_eq!(channel_for_cmdline(b"com.example.app\0"), "android");
        assert_eq!(channel_for_cmdline(b"com.example.app:latency\0"), "android");
        assert_eq!(channel_for_cmdline(b"com.example.app\0x.latency\0"), "android");
        assert_eq!(channel_for_cmdline(b""), "android");
    }

    #[test]
    fn wait_answer_keeps_known_changes_and_needs_a_token() {
        let w = parse_wait(br#"{"token":"12.3.4","changed":["history","update","other"]}"#).unwrap();
        assert_eq!(w.token, "12.3.4");
        assert_eq!(w.changed, vec!["history".to_owned(), "update".to_owned()]);
        assert!(parse_wait(br#"{"token":"1.2.3"}"#).unwrap().changed.is_empty());
        assert!(parse_wait(br#"{"changed":[]}"#).is_err());
        assert!(parse_wait(br#"{"token":"1.2.3&x=1"}"#).is_err());
        assert_eq!(next_backoff(WAIT_BACKOFF_MIN), Duration::from_secs(10));
        assert_eq!(next_backoff(Duration::from_secs(200)), WAIT_BACKOFF_MAX);
    }

    #[test]
    fn signal_reports_only_parts_the_tray_changed() {
        let seen = parse_signal("100.200.300\n");
        assert_eq!(seen, [100, 200, 300]);
        assert_eq!(format_signal(&seen), "100.200.300");
        assert_eq!(signal_changes(&seen, &[150, 200, 300]), [true, false, false]);
        assert_eq!(signal_changes(&seen, &parse_signal("100.250.301")), [false, true, true]);
        // A restarted tray starts from 0: parts it has not set yet are no change.
        assert_eq!(signal_changes(&seen, &[400, 0, 0]), [true, false, false]);
        assert_eq!(parse_signal(""), [0, 0, 0]);
        assert_eq!(parse_signal("x.5"), [0, 5, 0]);
        // Two changes in the same millisecond still differ.
        assert_eq!(next_signal(1000, 1000), 1001);
        assert_eq!(next_signal(1000, 2000), 2000);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn feed_lock_has_one_holder_at_a_time() {
        let path = std::env::temp_dir().join(format!("fork_feed_lock_test_{}", std::process::id()));
        let first = open_locked(&path, false).unwrap();
        assert!(open_locked(&path, false).is_err());
        drop(first);
        assert!(open_locked(&path, false).is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fingerprint_matches_the_server() {
        // fork_feed.py: sha256(key)[:8].upper()
        assert_eq!(fingerprint(&"a".repeat(40)), "E33CDF9C");
        assert!(valid_key(&"0f".repeat(32)));
        assert!(!valid_key("short"));
    }
}
