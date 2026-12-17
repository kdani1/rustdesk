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
    start_loop();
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
        }
    }
    let _done = Done;
    if let Err(e) = refresh() {
        log::warn!("fork feed: {e}");
        LocalConfig::set_option(OPTION_STATUS.to_owned(), format!("error: {e}"));
    }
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
    std::thread::spawn(|| {
        let mut pending_polls = 0u32;
        loop {
            let status = LocalConfig::get_option(OPTION_STATUS);
            pending_polls = if status == "pending" { pending_polls.saturating_add(1) } else { 0 };
            std::thread::sleep(next_period(&status, pending_polls));
            if !RUNNING.swap(true, Ordering::SeqCst) {
                // A panic in one refresh must not end the loop (RUNNING is reset by its guard).
                if std::panic::catch_unwind(refresh_now).is_err() {
                    log::warn!("fork feed: refresh panicked");
                }
            }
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
    LocalConfig::set_option(OPTION_FINGERPRINT.to_owned(), fingerprint(&key));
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
        LocalConfig::set_option(OPTION_DEVICES.to_owned(), String::new());
        LocalConfig::set_option(OPTION_STATUS.to_owned(), if st.is_empty() { "error: bad answer".to_owned() } else { st });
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
        LocalConfig::set_option(OPTION_DEVICES.to_owned(), String::new());
        LocalConfig::set_option(OPTION_STATUS.to_owned(), "pending".to_owned());
        withdraw_offer();
        return Ok(());
    }
    if !rsp.status().is_success() {
        bail!("devices: HTTP {}", rsp.status());
    }
    let devices = parse_devices(&rsp.bytes()?, &id)?;
    LocalConfig::set_option(OPTION_DEVICES.to_owned(), serde_json::to_string(&devices)?);
    LocalConfig::set_option(OPTION_STATUS.to_owned(), "approved".to_owned());
    crate::fork_history::sync_after_refresh(&client, &base, &id, &key);

    // The update check must not turn a working device list into an error banner.
    let update = check_update(&get);
    LocalConfig::set_option(
        OPTION_UPDATE_STATUS.to_owned(),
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
    let rsp = get(&format!("/v1/update/{}", platform())).send()?;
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
    fn fingerprint_matches_the_server() {
        // fork_feed.py: sha256(key)[:8].upper()
        assert_eq!(fingerprint(&"a".repeat(40)), "E33CDF9C");
        assert!(valid_key(&"0f".repeat(32)));
        assert!(!valid_key("short"));
    }
}
