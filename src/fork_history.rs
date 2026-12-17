//! Fork-only: the Recent sessions list shared between the owner's approved devices through the
//! fork feed (`/v1/history`, see src/fork_feed.rs).
//!
//! A device reports only its own connections (ID, host name, user name, OS, alias and the time),
//! never a password. The server keeps the newest connection per peer ID; each device adds the
//! peers it does not have yet to its Recent list (without a password) and moves the ones it has
//! to their newest time. A Recent entry deleted here is deleted for all devices when the server
//! allows it (admin device or home network); otherwise it stays deleted on this device only.
//!
//! The state lives in `fork_history.json` in the config folder: `own` (this device's
//! connections), `synced` (entries the sync created), `pending_deletes`, `known` (best known
//! connection time) and `local_deleted` (local deletions an older server entry must not undo).
//! All times are this device's unix seconds; server times are shifted by the offset between the
//! server's `now` and ours.

use hbb_common::{
    bail,
    config::{Config, LocalConfig, PeerConfig, PeerInfoSerde},
    log,
    serde_derive::{Deserialize, Serialize},
    ResultType,
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const STATE_FILE: &str = "fork_history.json";
const MAX_IDS: usize = 1000;
const MAX_REPORT: usize = 500;
const MAX_DELETE: usize = 100;
const MAX_PLATFORM: usize = 32;
const MAX_TEXT: usize = 64;
/// The server refuses history bodies over 256 KiB; stay below with some room.
const MAX_BODY: usize = 240 * 1024;
/// Our own report comes back with the server's clock offset applied; a file time this close is
/// the same connection, not a newer one.
const SAME_TIME_SLACK: i64 = 5;
pub const EVENT_DELETE_REFUSED: &str = "fork_recent_delete_refused";

static RUNNING: AtomicBool = AtomicBool::new(false);
static DIRTY: AtomicBool = AtomicBool::new(false);
static EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());

#[derive(Debug, Clone, PartialEq)]
enum Event {
    Connected(String, i64),
    Removed(String, i64),
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
struct State {
    #[serde(default)]
    own: HashMap<String, i64>,
    #[serde(default)]
    synced: Vec<String>,
    #[serde(default)]
    pending_deletes: Vec<String>,
    #[serde(default)]
    known: HashMap<String, i64>,
    #[serde(default)]
    local_deleted: HashMap<String, i64>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
struct Entry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    alias: String,
    #[serde(default)]
    last_connected: i64,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
struct Tombstone {
    #[serde(default)]
    id: String,
    #[serde(default)]
    at: i64,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
struct History {
    #[serde(default)]
    now: i64,
    #[serde(default)]
    entries: Vec<Entry>,
    #[serde(default)]
    deleted: Vec<Tombstone>,
}

/// What one server answer changes locally (times already in local seconds).
#[derive(Debug, Default, PartialEq)]
struct Plan {
    remove: Vec<String>,
    create: Vec<Entry>,
    touch: Vec<(String, i64)>,
    known: Vec<(String, i64)>,
}

#[derive(Clone, Copy)]
struct Feed<'a> {
    client: &'a reqwest::blocking::Client,
    base: &'a str,
    id: &'a str,
    key: &'a str,
}

/// After a new connection's peer info is saved to its Recent entry.
pub fn on_connected(id: &str) {
    queue(Event::Connected(id.to_owned(), unix_now()));
}

/// After the user deleted a Recent entry.
pub fn on_local_remove(id: &str) {
    queue(Event::Removed(id.to_owned(), unix_now()));
}

fn queue(ev: Event) {
    if !crate::fork_feed::enabled() {
        return;
    }
    if let Ok(mut q) = EVENTS.lock() {
        if q.len() < MAX_IDS {
            q.push(ev);
        }
    }
    push_now();
}

/// Starts a sync in the background; while one runs, it runs once more afterwards instead.
pub fn push_now() {
    if !crate::fork_feed::enabled() {
        return;
    }
    DIRTY.store(true, Ordering::SeqCst);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| run(None));
}

/// Called by the feed refresh once the device list succeeded, on the refresh thread.
pub(crate) fn sync_after_refresh(
    client: &reqwest::blocking::Client,
    base: &str,
    id: &str,
    key: &str,
) {
    DIRTY.store(true, Ordering::SeqCst);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    run(Some(Feed {
        client,
        base,
        id,
        key,
    }));
}

/// The caller has set RUNNING.
fn run(first: Option<Feed<'_>>) {
    let mut first = first;
    loop {
        DIRTY.store(false, Ordering::SeqCst);
        let feed = first.take();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sync_once(feed))) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::warn!("fork history: {e}"),
            Err(_) => log::warn!("fork history: sync panicked"),
        }
        RUNNING.store(false, Ordering::SeqCst);
        if !DIRTY.load(Ordering::SeqCst) || RUNNING.swap(true, Ordering::SeqCst) {
            break;
        }
    }
}

fn path_ready() -> bool {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return !hbb_common::config::APP_DIR.read().unwrap().is_empty();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return true;
}

fn sync_once(feed: Option<Feed<'_>>) -> ResultType<()> {
    if !path_ready() {
        return Ok(());
    }
    let mut state = match load_state() {
        Some(s) => s,
        None => seed(&local_times(&local_files())),
    };
    drain_events(&mut state);
    save_state(&state)?;
    if let Some(feed) = feed {
        return exchange(feed, &mut state);
    }
    if LocalConfig::get_option(crate::fork_feed::OPTION_STATUS) != "approved" {
        return Ok(());
    }
    let (client, base, id, key) = crate::fork_feed::history_feed()?;
    exchange(
        Feed {
            client: &client,
            base: &base,
            id: &id,
            key: &key,
        },
        &mut state,
    )
}

fn exchange(feed: Feed<'_>, state: &mut State) -> ResultType<()> {
    let post = |path: &str| {
        feed.client
            .post(format!("{}{path}", feed.base))
            .header("X-Device-Id", feed.id)
            .header("Authorization", format!("Bearer {}", feed.key))
    };

    // 1) Report this device's own connections; the answer is the merged history.
    let files = local_files();
    let mut entries: Vec<Entry> = report(state)
        .into_iter()
        .map(|(id, t)| {
            let exists = files.contains_key(&id);
            entry_for(id, t, exists)
        })
        .collect();
    let mut body = serde_json::json!({ "now": unix_now(), "entries": entries });
    while body.to_string().len() > MAX_BODY && !entries.is_empty() {
        let keep = entries.len() * 3 / 4;
        entries.truncate(keep);
        body = serde_json::json!({ "now": unix_now(), "entries": entries });
    }
    let rsp = post("/v1/history").json(&body).send()?;
    let status = rsp.status();
    if !status.is_success() {
        bail!("history: HTTP {status}");
    }
    let history = parse_history(&rsp.bytes()?)?;

    // 2) A delete made while offline must not hide connections other devices made after it:
    // where the server already has a newer connection, the delete stays local only.
    let stale = stale_deletes(&history, state, unix_now());
    if !stale.is_empty() {
        state.pending_deletes.retain(|x| !stale.contains(x));
        save_state(state)?;
    }

    // 3) The remaining deletes.
    let mut refused = false;
    while !state.pending_deletes.is_empty() {
        let ids: Vec<String> = state
            .pending_deletes
            .iter()
            .take(MAX_DELETE)
            .cloned()
            .collect();
        let body = serde_json::json!({ "now": unix_now(), "ids": ids });
        let rsp = post("/v1/history/delete").json(&body).send()?;
        let status = rsp.status();
        if status.as_u16() == 403 {
            let v: serde_json::Value = rsp.json().unwrap_or_default();
            if v["local_only"].as_bool() != Some(true) {
                bail!("delete: not approved");
            }
            refused = true;
        } else if !status.is_success() {
            bail!("delete: HTTP {status}");
        }
        state.pending_deletes.retain(|x| !ids.contains(x));
        save_state(state)?;
    }
    if refused {
        notify_refused();
    }

    // 4) Apply the merged history. List the files before taking new events, so a delete that
    // lands in between is already in pending_deletes when the plan is made.
    let local_now = unix_now();
    let files = local_files();
    drain_events(state);
    let plan = plan(&history, state, &local_times(&files), feed.id, local_now);
    let changed = apply(&plan, state, &files);
    bound(state);
    save_state(state)?;
    if changed {
        #[cfg(feature = "flutter")]
        crate::flutter_ffi::main_load_recent_peers();
    }
    Ok(())
}

fn entry_for(id: String, t: i64, exists: bool) -> Entry {
    let mut e = Entry {
        last_connected: t,
        ..Default::default()
    };
    if exists {
        let c = PeerConfig::load(&id);
        e.hostname = clip(&c.info.hostname, MAX_TEXT);
        e.username = clip(&c.info.username, MAX_TEXT);
        e.platform = clip(&c.info.platform, MAX_PLATFORM);
        e.alias = clip(c.options.get("alias").map_or("", |s| s.as_str()), MAX_TEXT);
    }
    e.id = id;
    e
}

fn apply(plan: &Plan, state: &mut State, files: &HashMap<String, (i64, PathBuf)>) -> bool {
    let mut changed = false;
    for id in &plan.remove {
        if files.contains_key(id) {
            PeerConfig::remove(id);
            changed = true;
        }
        state.own.remove(id);
        state.known.remove(id);
        state.synced.retain(|x| x != id);
    }
    for e in &plan.create {
        if PeerConfig::exists(&e.id) {
            continue;
        }
        let mut c = PeerConfig::default();
        c.info = PeerInfoSerde {
            username: e.username.clone(),
            hostname: e.hostname.clone(),
            platform: e.platform.clone(),
        };
        if !e.alias.is_empty() {
            c.options.insert("alias".to_owned(), e.alias.clone());
        }
        c.store(&e.id);
        let path = PeerConfig::get_vec_id_modified_time_path(&Some(vec![e.id.clone()]))
            .into_iter()
            .next()
            .map(|(_, _, p)| p);
        if let Some(p) = path {
            if let Err(err) = set_mtime(&p, e.last_connected) {
                log::warn!("fork history: cannot set the time of {}: {err}", e.id);
            }
        }
        state.local_deleted.remove(&e.id);
        if !state.synced.contains(&e.id) {
            state.synced.push(e.id.clone());
        }
        changed = true;
    }
    for (id, t) in &plan.touch {
        if let Some((_, p)) = files.get(id) {
            match set_mtime(p, *t) {
                Ok(()) => changed = true,
                Err(err) => log::warn!("fork history: cannot set the time of {id}: {err}"),
            }
        }
    }
    for (id, t) in &plan.known {
        state.known.insert(id.clone(), *t);
    }
    changed
}

fn set_mtime(p: &std::path::Path, t: i64) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(p)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(t.max(0) as u64))
}

fn notify_refused() {
    #[cfg(feature = "flutter")]
    {
        let data = format!("{{\"name\":\"{EVENT_DELETE_REFUSED}\"}}");
        let _ = crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, data);
    }
}

fn drain_events(state: &mut State) {
    let events = match EVENTS.lock() {
        Ok(mut q) => std::mem::take(&mut *q),
        Err(_) => return,
    };
    for ev in events {
        apply_event(state, ev);
    }
    bound(state);
}

fn apply_event(state: &mut State, ev: Event) {
    match ev {
        Event::Connected(id, t) => {
            state.synced.retain(|x| x != &id);
            state.pending_deletes.retain(|x| x != &id);
            state.local_deleted.remove(&id);
            state.known.insert(id.clone(), t);
            state.own.insert(id, t);
        }
        Event::Removed(id, t) => {
            state.own.remove(&id);
            state.known.remove(&id);
            state.synced.retain(|x| x != &id);
            if !state.pending_deletes.contains(&id) {
                state.pending_deletes.push(id.clone());
            }
            state.local_deleted.insert(id, t);
        }
    }
}

/// The first sync takes every existing Recent entry as this device's own connection.
fn seed(local: &HashMap<String, i64>) -> State {
    let mut state = State {
        own: local.clone(),
        ..Default::default()
    };
    bound(&mut state);
    state
}

/// This device's own connections, newest first.
fn report(state: &State) -> Vec<(String, i64)> {
    let mut v: Vec<(String, i64)> = state
        .own
        .iter()
        .filter(|(id, _)| valid_id(id))
        .map(|(id, t)| (id.clone(), *t))
        .collect();
    v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(MAX_REPORT);
    v
}

/// Pending deletes the server has a newer connection for than the local delete.
fn stale_deletes(h: &History, state: &State, local_now: i64) -> Vec<String> {
    let offset = if h.now > 0 { h.now - local_now } else { 0 };
    h.entries
        .iter()
        .filter(|e| state.pending_deletes.contains(&e.id))
        .filter(|e| {
            state
                .local_deleted
                .get(&e.id)
                .map_or(false, |&d| e.last_connected - offset > d)
        })
        .map(|e| e.id.clone())
        .collect()
}

fn parse_history(body: &[u8]) -> ResultType<History> {
    Ok(serde_json::from_slice(body)?)
}

fn plan(
    h: &History,
    state: &State,
    local: &HashMap<String, i64>,
    own_id: &str,
    local_now: i64,
) -> Plan {
    let offset = if h.now > 0 { h.now - local_now } else { 0 };
    let mut p = Plan::default();
    let mut gone = HashSet::new();
    for t in &h.deleted {
        if !valid_id(&t.id) {
            continue;
        }
        let at = t.at - offset;
        let last = state
            .own
            .get(&t.id)
            .max(state.known.get(&t.id))
            .or_else(|| local.get(&t.id))
            .copied();
        if let Some(last) = last {
            if last <= at {
                p.remove.push(t.id.clone());
                gone.insert(t.id.as_str());
            }
        }
    }
    for e in &h.entries {
        if !valid_id(&e.id)
            || e.id == own_id
            || gone.contains(e.id.as_str())
            || state.pending_deletes.contains(&e.id)
        {
            continue;
        }
        let t = (e.last_connected - offset).min(local_now);
        if t <= 0 || state.local_deleted.get(&e.id).map_or(false, |&d| t <= d) {
            continue;
        }
        match local.get(&e.id) {
            None => {
                if !e.platform.is_empty() && e.platform.len() <= MAX_PLATFORM {
                    p.create.push(Entry {
                        last_connected: t,
                        ..e.clone()
                    });
                }
            }
            Some(&m) => {
                if t > m + SAME_TIME_SLACK {
                    p.touch.push((e.id.clone(), t));
                }
            }
        }
        if state.known.get(&e.id).map_or(true, |&k| t > k) {
            p.known.push((e.id.clone(), t));
        }
    }
    p
}

/// Peer IDs as RustDesk uses them (numeric IDs, `id@server`, host names or addresses).
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':'))
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn bound(state: &mut State) {
    for m in [&mut state.own, &mut state.known, &mut state.local_deleted] {
        if m.len() > MAX_IDS {
            let mut v: Vec<(i64, String)> = m.iter().map(|(k, t)| (*t, k.clone())).collect();
            v.sort_unstable_by(|a, b| b.cmp(a));
            let keep: HashSet<String> = v.into_iter().take(MAX_IDS).map(|x| x.1).collect();
            m.retain(|k, _| keep.contains(k));
        }
    }
    for v in [&mut state.synced, &mut state.pending_deletes] {
        if v.len() > MAX_IDS {
            let n = v.len() - MAX_IDS;
            v.drain(..n);
        }
    }
}

fn local_files() -> HashMap<String, (i64, PathBuf)> {
    PeerConfig::get_vec_id_modified_time_path(&None)
        .into_iter()
        .map(|(id, t, p)| (id, (unix_secs(t), p)))
        .collect()
}

fn local_times(files: &HashMap<String, (i64, PathBuf)>) -> HashMap<String, i64> {
    files.iter().map(|(id, (t, _))| (id.clone(), *t)).collect()
}

fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn unix_now() -> i64 {
    unix_secs(SystemTime::now())
}

fn load_state() -> Option<State> {
    let data = std::fs::read(Config::path(STATE_FILE)).ok()?;
    serde_json::from_slice(&data).ok()
}

fn save_state(state: &State) -> ResultType<()> {
    let path = Config::path(STATE_FILE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(state)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, platform: &str, t: i64) -> Entry {
        Entry {
            id: id.into(),
            hostname: "host".into(),
            username: "user".into(),
            platform: platform.into(),
            alias: String::new(),
            last_connected: t,
        }
    }

    fn times(v: &[(&str, i64)]) -> HashMap<String, i64> {
        v.iter().map(|(k, t)| (k.to_string(), *t)).collect()
    }

    #[test]
    fn server_answer_is_parsed_with_extra_fields() {
        let body = br#"{"rev":3,"now":1000,"can_delete":false,
            "entries":[{"id":"123456789","hostname":"pc","username":"u","platform":"Windows",
            "alias":"","last_connected":900,"by":"111","by_name":"laptop"}],
            "deleted":[{"id":"987654321","at":950}]}"#;
        let h = parse_history(body).unwrap();
        assert_eq!(h.now, 1000);
        assert_eq!(
            h.entries,
            vec![Entry {
                hostname: "pc".into(),
                username: "u".into(),
                ..entry("123456789", "Windows", 900)
            }]
        );
        assert_eq!(
            h.deleted,
            vec![Tombstone {
                id: "987654321".into(),
                at: 950
            }]
        );
    }

    #[test]
    fn missing_entries_are_created_and_older_files_moved_up() {
        let h = History {
            now: 1100,
            entries: vec![
                entry("111111111", "Windows", 1000),
                entry("222222222", "", 1000),
                entry("333333333", "Linux", 1000),
                entry("444444444", "Mac OS", 1000),
                entry("555555555", "Android", 1000),
                entry("999999999", "Windows", 1000),
                entry("../x", "Windows", 1000),
            ],
            deleted: vec![],
        };
        let state = State {
            pending_deletes: vec!["555555555".into()],
            ..Default::default()
        };
        let local = times(&[("333333333", 500), ("444444444", 897)]);
        // The server's clock is 100 s ahead of ours.
        let p = plan(&h, &state, &local, "999999999", 1000);
        assert_eq!(p.create, vec![entry("111111111", "Windows", 900)]);
        assert_eq!(p.touch, vec![("333333333".to_owned(), 900)]);
        assert!(p.remove.is_empty());
    }

    #[test]
    fn tombstone_removes_only_entries_not_connected_since() {
        let h = History {
            now: 1000,
            entries: vec![],
            deleted: vec![
                Tombstone {
                    id: "111111111".into(),
                    at: 800,
                },
                Tombstone {
                    id: "222222222".into(),
                    at: 800,
                },
                Tombstone {
                    id: "333333333".into(),
                    at: 800,
                },
            ],
        };
        let state = State {
            own: times(&[("222222222", 900)]),
            known: times(&[("111111111", 700)]),
            ..Default::default()
        };
        let local = times(&[("111111111", 700), ("222222222", 900), ("333333333", 600)]);
        let p = plan(&h, &state, &local, "", 1000);
        assert_eq!(
            p.remove,
            vec!["111111111".to_owned(), "333333333".to_owned()]
        );
    }

    #[test]
    fn local_delete_is_not_undone_by_an_older_server_entry() {
        let mut state = State::default();
        apply_event(&mut state, Event::Connected("111111111".into(), 500));
        apply_event(&mut state, Event::Removed("111111111".into(), 600));
        assert_eq!(state.pending_deletes, vec!["111111111".to_owned()]);
        assert!(state.own.is_empty());
        // The server refused the delete (403): it stays local.
        state.pending_deletes.clear();
        let old = History {
            now: 1000,
            entries: vec![entry("111111111", "Windows", 500)],
            deleted: vec![],
        };
        assert!(plan(&old, &state, &HashMap::new(), "", 1000)
            .create
            .is_empty());
        let newer = History {
            now: 1000,
            entries: vec![entry("111111111", "Windows", 700)],
            deleted: vec![],
        };
        assert_eq!(
            plan(&newer, &state, &HashMap::new(), "", 1000).create.len(),
            1
        );
    }

    #[test]
    fn delete_older_than_a_server_connection_stays_local() {
        let mut state = State::default();
        state.pending_deletes = vec!["1".into(), "2".into()];
        state.local_deleted.insert("1".into(), 1_000);
        state.local_deleted.insert("2".into(), 1_000);
        let h = History {
            now: 5_000,
            entries: vec![entry("1", "Windows", 1_500), entry("2", "Windows", 900)],
            deleted: vec![],
        };
        // Same clocks: "1" was connected elsewhere after the delete, "2" before it.
        assert_eq!(stale_deletes(&h, &state, 5_000), vec!["1".to_owned()]);
    }

    #[test]
    fn report_holds_only_own_connections() {
        let mut state = seed(&times(&[("111111111", 300)]));
        apply_event(&mut state, Event::Connected("222222222".into(), 400));
        state.known.insert("333333333".into(), 500);
        state.synced.push("333333333".into());
        assert_eq!(
            report(&state),
            vec![("222222222".to_owned(), 400), ("111111111".to_owned(), 300)]
        );
    }
}
