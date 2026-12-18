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
//!
//! Aliases: a rename here (`on_local_alias`) is reported with its time (`alias_pending`, in the own
//! entry or in `aliases` for a peer this device never connected to); the server keeps the newest
//! per peer and a newer server alias replaces the local one. `alias_at` holds the time of the alias
//! last set or applied here. An own entry that is not a pending rename carries no `alias_at`, so it
//! never overrides the server's alias.
//!
//! Desktop: only the process that runs the feed (src/fork_feed.rs, `is_owner`) reads and writes
//! the state file. Other processes (a UI while the tray runs the feed) append their events to
//! `fork_history.events`, one JSON line each, under an exclusive file lock; the owner drains that
//! file into the state at its next sync and checks it every 5 s.

use hbb_common::{
    bail,
    config::{Config, PeerConfig, PeerInfoSerde},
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
const MAX_ID_LEN: usize = 100;
/// The server refuses history bodies over 256 KiB; stay below with some room.
const MAX_BODY: usize = 240 * 1024;
/// Our own report comes back with the server's clock offset applied; a file time this close is
/// the same connection, not a newer one.
const SAME_TIME_SLACK: i64 = 5;
pub const EVENT_DELETE_REFUSED: &str = "fork_recent_delete_refused";

static RUNNING: AtomicBool = AtomicBool::new(false);
static DIRTY: AtomicBool = AtomicBool::new(false);
static EVENTS: Mutex<Vec<Event>> = Mutex::new(Vec::new());
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const EVENTS_FILE: &str = "fork_history.events";
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const MAX_EVENTS_FILE: u64 = 256 * 1024;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
static FLUSHING: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Event {
    Connected(String, i64),
    Removed(String, i64),
    Alias(String, String, i64),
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
    #[serde(default)]
    alias_at: HashMap<String, i64>,
    #[serde(default)]
    alias_pending: HashMap<String, String>,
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
    #[serde(default, skip_serializing_if = "is_zero")]
    alias_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
struct AliasReport {
    id: String,
    alias: String,
    alias_at: i64,
}

fn is_zero(t: &i64) -> bool {
    *t == 0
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
    alias: Vec<(String, String, i64)>,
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

/// After the user renamed a peer (its PeerConfig alias is already stored).
pub fn on_local_alias(id: &str, alias: &str) {
    queue(Event::Alias(id.to_owned(), clip(alias, MAX_TEXT), unix_now()));
}

/// After the user deleted a Recent entry.
pub fn on_local_remove(id: &str) {
    queue(Event::Removed(id.to_owned(), unix_now()));
}

fn queue(ev: Event) {
    if !crate::fork_feed::enabled() {
        return;
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let removed = matches!(ev, Event::Removed(..));
    if let Ok(mut q) = EVENTS.lock() {
        if q.len() < MAX_IDS {
            q.push(ev);
        }
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if !crate::fork_feed::is_owner() {
        // The caller deletes the peer file right after this, and the owner lists the files before
        // it takes the events: a delete must be on disk first, or the owner recreates the entry.
        if removed {
            flush_now();
        }
        flush_to_owner();
        return;
    }
    push_now();
}

/// Writes the queued events on the calling thread (the FFI thread of a delete), unless a
/// background flush is running, which then takes them.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn flush_now() {
    if FLUSHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let events = match EVENTS.lock() {
        Ok(mut q) => std::mem::take(&mut *q),
        Err(_) => Vec::new(),
    };
    if !events.is_empty() {
        if let Err(e) = append_events(&events) {
            log::warn!("fork history: cannot queue {} events: {e}", events.len());
        }
    }
    FLUSHING.store(false, Ordering::SeqCst);
}

/// Moves the queued events to the events file in the background, in their order.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn flush_to_owner() {
    if FLUSHING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| loop {
        let events = match EVENTS.lock() {
            Ok(mut q) => std::mem::take(&mut *q),
            Err(_) => Vec::new(),
        };
        if !events.is_empty() {
            if let Err(e) = append_events(&events) {
                log::warn!("fork history: cannot queue {} events: {e}", events.len());
            }
        }
        FLUSHING.store(false, Ordering::SeqCst);
        let more = EVENTS.lock().map_or(false, |q| !q.is_empty());
        if !more || FLUSHING.swap(true, Ordering::SeqCst) {
            break;
        }
    });
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn append_events(events: &[Event]) -> ResultType<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = crate::fork_feed::open_locked(&Config::path(EVENTS_FILE), true)?;
    if f.seek(SeekFrom::End(0))? > MAX_EVENTS_FILE {
        bail!("the events file is full");
    }
    f.write_all(event_lines(events).as_bytes())?;
    Ok(())
}

/// Owner: the events other processes queued, oldest first; the file is emptied.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn take_file_events() -> Vec<Event> {
    use std::io::Read;
    if !has_queued_events() {
        return Vec::new();
    }
    let mut text = String::new();
    let taken = crate::fork_feed::open_locked(&Config::path(EVENTS_FILE), true).and_then(|mut f| {
        f.read_to_string(&mut text)?;
        // Not applied unless emptied: a delete applied twice could delete a newer connection.
        f.set_len(0)
    });
    if let Err(e) = taken {
        log::warn!("fork history: cannot read the events file: {e}");
        return Vec::new();
    }
    parse_event_lines(&text)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn has_queued_events() -> bool {
    std::fs::metadata(Config::path(EVENTS_FILE)).map_or(false, |m| m.len() > 0)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn event_lines(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|e| serde_json::to_string(e).ok())
        .map(|l| l + "\n")
        .collect()
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn parse_event_lines(text: &str) -> Vec<Event> {
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Starts a sync in the background; while one runs, it runs once more afterwards instead.
pub fn push_now() {
    if !crate::fork_feed::enabled() || !crate::fork_feed::is_owner() {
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
    if !crate::fork_feed::is_owner() {
        return;
    }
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
    if crate::fork_feed::status() != "approved" {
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
    add_aliases(&mut entries, state);
    let mut aliases = alias_report(state, &entries);
    let mut body = history_body(&entries, &aliases);
    while body.to_string().len() > MAX_BODY && !(entries.is_empty() && aliases.is_empty()) {
        if entries.is_empty() {
            aliases.truncate(aliases.len() * 3 / 4);
        } else {
            let keep = entries.len() * 3 / 4;
            entries.truncate(keep);
        }
        body = history_body(&entries, &aliases);
    }
    let rsp = post("/v1/history").json(&body).send()?;
    let status = rsp.status();
    if !status.is_success() {
        bail!("history: HTTP {status}");
    }
    let alias_sync = rsp
        .headers()
        .get(reqwest::header::SERVER)
        .and_then(|v| v.to_str().ok())
        .map_or(false, server_syncs_aliases);
    let history = parse_history(&rsp.bytes()?)?;
    let sent_aliases = entries
        .iter()
        .map(|e| &e.id)
        .chain(aliases.iter().map(|a| &a.id));
    for id in sent_aliases {
        // A v4 server answers 200 but drops renames: keep them pending until one is taken.
        if alias_sync || answer_has_alias_at(&history, id) {
            state.alias_pending.remove(id);
        }
    }
    save_state(state)?;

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
        crate::fork_feed::bump_signal(crate::fork_feed::SIGNAL_REFUSED);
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
        crate::fork_feed::bump_signal(crate::fork_feed::SIGNAL_RECENT);
        #[cfg(feature = "flutter")]
        crate::flutter_ffi::main_load_recent_peers();
    }
    Ok(())
}

/// `fork-feed/5` and later take the `aliases` and `alias_at` of a report.
fn server_syncs_aliases(server: &str) -> bool {
    server
        .strip_prefix("fork-feed/")
        .map(|v| v.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
        .and_then(|v| v.parse::<u32>().ok())
        .map_or(false, |v| v >= 5)
}

fn answer_has_alias_at(h: &History, id: &str) -> bool {
    h.entries.iter().any(|e| e.id == id && e.alias_at > 0)
}

fn history_body(entries: &[Entry], aliases: &[AliasReport]) -> serde_json::Value {
    let mut body = serde_json::json!({ "now": unix_now(), "entries": entries });
    if !aliases.is_empty() {
        body["aliases"] = serde_json::json!(aliases);
    }
    body
}

/// A pending rename rides in the own entry with its time.
fn add_aliases(entries: &mut [Entry], state: &State) {
    for e in entries.iter_mut() {
        if let Some(alias) = state.alias_pending.get(&e.id) {
            e.alias = alias.clone();
            e.alias_at = state.alias_at.get(&e.id).copied().unwrap_or(0);
        }
    }
}

/// Pending renames of peers not in the own entries, newest first.
fn alias_report(state: &State, entries: &[Entry]) -> Vec<AliasReport> {
    let own: HashSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    let mut v: Vec<AliasReport> = state
        .alias_pending
        .iter()
        .filter(|(id, _)| valid_id(id) && !own.contains(id.as_str()))
        .map(|(id, alias)| AliasReport {
            id: id.clone(),
            alias: alias.clone(),
            alias_at: state.alias_at.get(id).copied().unwrap_or(0),
        })
        .filter(|a| a.alias_at > 0)
        .collect();
    v.sort_unstable_by(|a, b| b.alias_at.cmp(&a.alias_at).then_with(|| a.id.cmp(&b.id)));
    v.truncate(MAX_REPORT);
    v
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
    for (id, alias, t) in &plan.alias {
        if PeerConfig::exists(id) && set_alias(id, alias) {
            changed = true;
        }
        let at = state.alias_at.entry(id.clone()).or_insert(*t);
        *at = (*at).max(*t);
    }
    changed
}

/// Stores the alias without moving the peer in Recent (ordered by the file time).
fn set_alias(id: &str, alias: &str) -> bool {
    let mut c = PeerConfig::load(id);
    if c.options.get("alias").map_or("", |s| s.as_str()) == alias {
        return false;
    }
    let path = PeerConfig::get_vec_id_modified_time_path(&Some(vec![id.to_owned()]))
        .into_iter()
        .next();
    if alias.is_empty() {
        c.options.remove("alias");
    } else {
        c.options.insert("alias".to_owned(), alias.to_owned());
    }
    c.store(id);
    if let Some((_, t, p)) = path {
        if let Err(err) = set_mtime(&p, unix_secs(t)) {
            log::warn!("fork history: cannot keep the time of {id}: {err}");
        }
    }
    true
}

fn set_mtime(p: &std::path::Path, t: i64) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(p)?
        .set_modified(UNIX_EPOCH + Duration::from_secs(t.max(0) as u64))
}

pub(crate) fn notify_refused() {
    #[cfg(feature = "flutter")]
    {
        let data = format!("{{\"name\":\"{EVENT_DELETE_REFUSED}\"}}");
        let _ = crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, data);
    }
}

fn drain_events(state: &mut State) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    for ev in take_file_events() {
        apply_event(state, ev);
    }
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
            state.alias_at.remove(&id);
            state.alias_pending.remove(&id);
            state.synced.retain(|x| x != &id);
            if !state.pending_deletes.contains(&id) {
                state.pending_deletes.push(id.clone());
            }
            state.local_deleted.insert(id, t);
        }
        Event::Alias(id, alias, t) => {
            state.alias_at.insert(id.clone(), t);
            state.alias_pending.insert(id, alias);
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
    for e in &h.entries {
        if e.alias_at <= 0
            || !valid_id(&e.id)
            || e.id == own_id
            || gone.contains(e.id.as_str())
            || state.pending_deletes.contains(&e.id)
            || state.alias_pending.contains_key(&e.id)
            || !(local.contains_key(&e.id) || p.create.iter().any(|c| c.id == e.id))
        {
            continue;
        }
        let at = (e.alias_at - offset).min(local_now);
        // The alias already applied is planned again (set_alias skips an unchanged file): an
        // open session may have stored its cached config with the old alias over it.
        if at + SAME_TIME_SLACK >= state.alias_at.get(&e.id).copied().unwrap_or(0) {
            p.alias.push((e.id.clone(), clip(&e.alias, MAX_TEXT), at));
        }
    }
    p
}

/// Peer IDs as RustDesk uses them (numeric IDs, `id@server`, host names or addresses, or a
/// bracketed IPv6 address with an optional zone and port). Brackets only as a whole bracketed
/// IPv6 literal. fork_feed.py valid_peer_id (PEER_ID_RE / IPV6_ID_RE) is the same rule.
fn valid_id(id: &str) -> bool {
    if id.len() > MAX_ID_LEN {
        return false;
    }
    if id.starts_with('[') {
        return valid_ipv6_id(id);
    }
    id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | ':'))
}

/// `[addr]`, `[addr%zone]`, optionally followed by `:port`.
fn valid_ipv6_id(id: &str) -> bool {
    let Some((inner, rest)) = id[1..].split_once(']') else {
        return false;
    };
    let (addr, zone) = match inner.split_once('%') {
        Some((a, z)) => (a, Some(z)),
        None => (inner, None),
    };
    let port_ok = rest.is_empty()
        || rest.strip_prefix(':').map_or(false, |p| {
            (1..=5).contains(&p.len()) && p.chars().all(|c| c.is_ascii_digit())
        });
    !addr.is_empty()
        && addr
            .chars()
            .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'))
        && zone.map_or(true, |z| {
            (1..=16).contains(&z.len())
                && z.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        })
        && port_ok
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn bound(state: &mut State) {
    for m in [
        &mut state.own,
        &mut state.known,
        &mut state.local_deleted,
        &mut state.alias_at,
    ] {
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
    let alias_at = &state.alias_at;
    state.alias_pending.retain(|id, _| alias_at.contains_key(id));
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
            alias_at: 0,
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

    fn aliased(id: &str, alias: &str, alias_at: i64) -> Entry {
        Entry {
            alias: alias.into(),
            alias_at,
            ..entry(id, "Windows", 900)
        }
    }

    #[test]
    fn newer_server_alias_applies_older_is_ignored_and_empty_clears() {
        let h = History {
            now: 1100,
            entries: vec![
                aliased("111111111", "Office", 1050),
                aliased("222222222", "Old", 1050),
                aliased("333333333", "", 1080),
                aliased("444444444", "Legacy", 0),
                aliased("555555555", "New", 1050),
                aliased("666666666", "Mine", 1090),
                aliased("888888888", "Again", 1050),
                Entry {
                    platform: String::new(),
                    ..aliased("777777777", "Not here", 1050)
                },
            ],
            deleted: vec![],
        };
        let mut state = State::default();
        state.alias_at.insert("222222222".into(), 960);
        state.alias_at.insert("333333333".into(), 900);
        state.alias_at.insert("888888888".into(), 952);
        apply_event(&mut state, Event::Alias("666666666".into(), "Local".into(), 990));
        let local = times(&[
            ("111111111", 800),
            ("222222222", 800),
            ("333333333", 800),
            ("444444444", 800),
            ("666666666", 800),
            ("888888888", 800),
        ]);
        // The server's clock is 100 s ahead of ours.
        let p = plan(&h, &state, &local, "", 1000);
        assert_eq!(
            p.alias,
            vec![
                ("111111111".to_owned(), "Office".to_owned(), 950),
                ("333333333".to_owned(), String::new(), 980),
                ("555555555".to_owned(), "New".to_owned(), 950),
                ("888888888".to_owned(), "Again".to_owned(), 950),
            ]
        );
        assert_eq!(p.create.len(), 1);
    }

    #[test]
    fn local_rename_is_reported_once_with_its_time() {
        let mut state = seed(&times(&[("111111111", 300)]));
        apply_event(&mut state, Event::Alias("111111111".into(), "Desk".into(), 400));
        apply_event(&mut state, Event::Alias("[fe80::1%wlan0]:21118".into(), "Phone".into(), 500));
        let mut entries: Vec<Entry> = report(&state)
            .into_iter()
            .map(|(id, t)| entry_for(id, t, false))
            .collect();
        add_aliases(&mut entries, &state);
        assert_eq!((entries[0].alias.as_str(), entries[0].alias_at), ("Desk", 400));
        assert_eq!(
            alias_report(&state, &entries),
            vec![AliasReport {
                id: "[fe80::1%wlan0]:21118".into(),
                alias: "Phone".into(),
                alias_at: 500,
            }]
        );
        let body = history_body(&entries, &[]).to_string();
        assert!(!body.contains("\"aliases\""));
        // Without a pending rename an own entry carries no alias_at.
        let body = history_body(&[entry("111111111", "Windows", 300)], &[]).to_string();
        assert!(!body.contains("alias_at"));
    }

    #[test]
    fn ipv6_peer_ids_are_valid() {
        for id in [
            "123456789",
            "pc.lan",
            "123@rs.example.org",
            "192.168.0.3:21118",
            "[::1]",
            "[fe80::1%wlan0]",
            "[2001:db8::7]:21118",
            "[::ffff:192.168.0.3]:5",
        ] {
            assert!(valid_id(id), "{id}");
        }
        let long = format!("[{}]", "a".repeat(99));
        for id in [
            "",
            ".x",
            "-x",
            "a/b",
            "a[b]",
            "1]",
            "x[::1]:5",
            "host]",
            "[]",
            "[::1",
            "[::g]",
            "[::1%]",
            "[::1%eth0/1]",
            "[::1%abcdefghijklmnopq]",
            "[::1]:",
            "[::1]:123456",
            "[::1]x",
            "[::1]:80:80",
            "[::1%a%b]",
            long.as_str(),
        ] {
            assert!(!valid_id(id), "{id}");
        }
        assert!(valid_id(&"1".repeat(100)));
        assert!(!valid_id(&"1".repeat(101)));
    }

    #[test]
    fn renames_stay_pending_until_the_server_takes_aliases() {
        assert!(server_syncs_aliases("fork-feed/5 Python/3.12.3"));
        assert!(server_syncs_aliases("fork-feed/12"));
        assert!(!server_syncs_aliases("fork-feed/4 Python/3.12.3"));
        assert!(!server_syncs_aliases("nginx"));
        assert!(!server_syncs_aliases(""));
        let h = History {
            now: 1000,
            entries: vec![aliased("111111111", "Office", 900), aliased("222222222", "Old", 0)],
            deleted: vec![],
        };
        assert!(answer_has_alias_at(&h, "111111111"));
        assert!(!answer_has_alias_at(&h, "222222222"));
        assert!(!answer_has_alias_at(&h, "333333333"));
    }

    #[test]
    fn base64_file_names_decode_to_the_peer_id() {
        // PeerConfig stores IDs with ':' etc. as `base64_<standard base64>`; a '/' or '+' in it
        // would make the file unreachable, so valid IDs must never produce one.
        use hbb_common::sodiumoxide::base64::{decode, encode, Variant};
        for id in ["[fe80::1%wlan0]:21118", "[::ffff:192.168.0.3]", "pc.lan:21118", "1@a:b"] {
            assert!(valid_id(id));
            let name = encode(id, Variant::Original);
            assert!(!name.contains('/') && !name.contains('+'), "{id}");
            assert_eq!(decode(&name, Variant::Original).unwrap(), id.as_bytes());
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn events_from_another_process_keep_their_order() {
        let events = vec![
            Event::Connected("111111111".into(), 400),
            Event::Alias("[fe80::1%wlan0]:21118".into(), "Phone \"2\"".into(), 410),
            Event::Removed("111111111".into(), 420),
        ];
        let mut text = event_lines(&events);
        // A torn or foreign line is skipped, the rest still applies.
        text.push_str("{\"Connected\":[\"x\"\n");
        text.push_str(&event_lines(&[Event::Connected("222222222".into(), 430)]));
        let parsed = parse_event_lines(&text);
        assert_eq!(parsed[..3], events[..]);
        assert_eq!(parsed[3], Event::Connected("222222222".into(), 430));
        let mut state = State::default();
        for ev in parsed {
            apply_event(&mut state, ev);
        }
        assert_eq!(state.pending_deletes, vec!["111111111".to_owned()]);
        assert_eq!(report(&state), vec![("222222222".to_owned(), 430)]);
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
