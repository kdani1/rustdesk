//! Fork-only: saved peer passwords shared between the devices the owner trusts, through the feed
//! (src/fork_feed.rs, `/v1/access` of `fork_feed.py`).
//!
//! Every approved device sees the device list and the history. Passwords need a separate grant,
//! which only an already trusted device on the home network can give (the server checks the
//! address); the first trusted device is an `admin` device of the server.
//!
//! The server never sees a password. Each device has an X25519 key pair (`fork_access.key`). A
//! random group key is sealed to the public key of every trusted device, and each trusted device
//! uploads its own saved passwords encrypted with the group key. What is shared is the salted hash
//! RustDesk itself keeps in the peer's file, with the time it was saved; the newest one wins.
//! Forgetting a password on one device stays on that device.
//!
//! Whoever grants compares the code of the other device's public key (`code`), so the server
//! cannot put its own key in a device's place.

use hbb_common::{
    bail,
    config::{Config, PeerConfig},
    log,
    serde_derive::{Deserialize, Serialize},
    sha2::{Digest, Sha256},
    sodiumoxide::crypto::{
        box_::{self, PublicKey, SecretKey},
        sealedbox,
        secretbox::{self, Key, Nonce},
    },
    ResultType,
};
use std::{
    collections::HashMap,
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

/// Hex of 32 random bytes shared by the owner's builds and the server: lets a build enroll as
/// approved from anywhere.
const ENROLL_SECRET: Option<&str> = option_env!("FORK_ENROLL_SECRET");
const KEY_FILE: &str = "fork_access.key";
const STATE_FILE: &str = "fork_access.json";
/// JSON for the UI: `{"trusted","can_grant","code","devices":[{"id","trusted","box","code"}]}`.
pub const OPTION_ACCESS: &str = "fork-feed-access";
pub const EVENT_RESULT: &str = "fork_access_result";
const MAX_PEERS: usize = 1000;

static SYNC: Mutex<()> = Mutex::new(());

pub(crate) struct Feed<'a> {
    pub client: &'a reqwest::blocking::Client,
    pub base: &'a str,
    pub id: &'a str,
    pub key: &'a str,
}

impl Feed<'_> {
    fn view(&self) -> ResultType<Option<View>> {
        let rsp = self
            .client
            .get(format!("{}/v1/access", self.base))
            .header("X-Device-Id", self.id)
            .header("Authorization", format!("Bearer {}", self.key))
            .send()?;
        if rsp.status().as_u16() == 404 {
            return Ok(None); // an older server
        }
        if !rsp.status().is_success() {
            bail!("access: HTTP {}", rsp.status());
        }
        Ok(Some(serde_json::from_slice(&rsp.bytes()?)?))
    }

    fn post(&self, what: &str, body: serde_json::Value) -> ResultType<()> {
        let rsp = self
            .client
            .post(format!("{}/v1/access/{what}", self.base))
            .header("X-Device-Id", self.id)
            .header("Authorization", format!("Bearer {}", self.key))
            .json(&body)
            .send()?;
        let status = rsp.status();
        if !status.is_success() {
            let v: serde_json::Value = rsp.json().unwrap_or_default();
            bail!("{}", v["error"].as_str().unwrap_or(status.as_str()));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
struct View {
    #[serde(default)]
    trusted: bool,
    #[serde(default)]
    can_init: bool,
    #[serde(default)]
    can_grant: bool,
    #[serde(default)]
    key_id: String,
    #[serde(default)]
    sealed: String,
    #[serde(default)]
    devices: Vec<AccessDevice>,
    #[serde(default)]
    bundles: HashMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
struct AccessDevice {
    #[serde(default)]
    id: String,
    #[serde(default)]
    trusted: bool,
    #[serde(default, rename = "box")]
    public: String,
}

/// A shared password: RustDesk's salted hash in base64, and when it was saved.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Shared {
    h: String,
    t: i64,
}

/// What this device knows about a peer's password. `digest` is the SHA-256 of the stored hash
/// (empty: there was one and the user removed it); `own`: saved here, not taken from another
/// device.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Known {
    digest: String,
    t: i64,
    own: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    peers: HashMap<String, Known>,
}

fn b64(v: &[u8]) -> String {
    crate::common::encode64(v)
}

fn digest(v: &[u8]) -> String {
    hex::encode(Sha256::digest(v))
}

fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn write_private(path: &Path, data: &[u8]) -> ResultType<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn read_secret() -> Option<SecretKey> {
    let text = std::fs::read_to_string(Config::path(KEY_FILE)).ok()?;
    SecretKey::from_slice(&hex::decode(text.trim()).ok()?)
}

fn key_pair() -> ResultType<(PublicKey, SecretKey)> {
    if let Some(sk) = read_secret() {
        return Ok((sk.public_key(), sk));
    }
    let (_, sk) = box_::gen_keypair();
    write_private(&Config::path(KEY_FILE), hex::encode(&sk[..]).as_bytes())?;
    // Another process may have written its own key at the same moment: use what is on disk.
    let Some(sk) = read_secret() else {
        bail!("cannot store the access key");
    };
    Ok((sk.public_key(), sk))
}

/// Shown on both devices and compared by whoever grants: 16 hex digits of SHA-256(public key).
fn code(public_b64: &str) -> String {
    let Ok(pk) = crate::common::decode64(public_b64) else {
        return String::new();
    };
    if pk.is_empty() {
        return String::new();
    }
    let h = digest(&pk)[..16].to_uppercase();
    format!("{}-{}-{}-{}", &h[..4], &h[4..8], &h[8..12], &h[12..])
}

/// HMAC-SHA256(secret, "<id>\n<key>") in hex, as fork_feed.py enroll_proof_ok computes it.
fn proof(secret_hex: &str, id: &str, key: &str) -> Option<String> {
    let secret = hex::decode(secret_hex.trim()).ok().filter(|s| s.len() == 32)?;
    let pad = |x: u8| {
        let mut p = [x; 64];
        p.iter_mut().zip(&secret).for_each(|(a, b)| *a ^= b);
        p
    };
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(format!("{id}\n{key}"))
        .finalize();
    let outer = Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize();
    Some(hex::encode(outer))
}

/// Adds this device's public key and the proof of an owner's build to the enroll request.
pub(crate) fn add_to_enroll(body: &mut serde_json::Value, id: &str, key: &str) {
    match key_pair() {
        Ok((pk, _)) => body["box"] = b64(&pk[..]).into(),
        Err(e) => log::warn!("fork access: {e}"),
    }
    if let Some(p) = ENROLL_SECRET.and_then(|s| proof(s, id, key)) {
        body["proof"] = p.into();
    }
}

fn open_group_key(view: &View) -> ResultType<Key> {
    let (pk, sk) = key_pair()?;
    let plain = sealedbox::open(&crate::common::decode64(&view.sealed)?, &pk, &sk);
    match plain.ok().filter(|k| digest(k) == view.key_id).and_then(|k| Key::from_slice(&k)) {
        Some(k) => Ok(k),
        None => bail!("cannot open the group key"),
    }
}

fn seal_bundle(peers: &HashMap<String, Shared>, key: &Key) -> ResultType<String> {
    let nonce = secretbox::gen_nonce();
    let mut out = nonce[..].to_vec();
    out.extend(secretbox::seal(&serde_json::to_vec(peers)?, &nonce, key));
    Ok(b64(&out))
}

fn open_bundle(blob: &str, key: &Key) -> ResultType<HashMap<String, Shared>> {
    let raw = crate::common::decode64(blob)?;
    if raw.len() <= secretbox::NONCEBYTES {
        bail!("bundle too short");
    }
    let (n, c) = raw.split_at(secretbox::NONCEBYTES);
    let plain = Nonce::from_slice(n).and_then(|n| secretbox::open(c, &n, key).ok());
    let Some(plain) = plain else {
        bail!("cannot open a bundle");
    };
    Ok(serde_json::from_slice(&plain)?)
}

/// Records what changed on this device since the last sync. `local`: every peer stored here with
/// its password (empty: none) and its file time.
fn note_local(state: &mut State, local: &HashMap<String, (Vec<u8>, i64)>, now: i64) {
    // A peer deleted here and listed again later starts anew.
    state.peers.retain(|id, _| local.contains_key(id));
    for (id, (pw, mtime)) in local {
        let d = if pw.is_empty() { String::new() } else { digest(pw) };
        match state.peers.get(id) {
            Some(k) if k.digest == d => {}
            None if d.is_empty() => {}
            known => {
                let t = if known.is_some() { now } else { (*mtime).min(now) };
                state.peers.insert(id.clone(), Known { digest: d, t, own: true });
            }
        }
    }
}

/// The passwords of the other devices that are newer than what this one has, for peers it lists.
fn newer(
    state: &State,
    local: &HashMap<String, (Vec<u8>, i64)>,
    bundles: &[HashMap<String, Shared>],
    now: i64,
) -> HashMap<String, (Vec<u8>, i64)> {
    let mut best: HashMap<String, (Vec<u8>, i64)> = HashMap::new();
    for (id, s) in bundles.iter().flatten() {
        let t = s.t.min(now); // a clock that runs ahead must not win forever
        let at_least = best.get(id).map(|b| b.1).max(state.peers.get(id).map(|k| k.t));
        if !local.contains_key(id) || at_least.map_or(false, |o| t <= o) {
            continue;
        }
        // RustDesk stores a SHA-256; anything else is not a saved password.
        if let Some(pw) = crate::common::decode64(&s.h).ok().filter(|p| p.len() == 32) {
            best.insert(id.clone(), (pw, t));
        }
    }
    best
}

/// The passwords saved on this device itself, the newest MAX_PEERS of them.
fn own_bundle(state: &State, local: &HashMap<String, (Vec<u8>, i64)>) -> HashMap<String, Shared> {
    let mut v: Vec<_> = state
        .peers
        .iter()
        .filter(|(_, k)| k.own && !k.digest.is_empty())
        .filter_map(|(id, k)| {
            let (pw, _) = local.get(id).filter(|(pw, _)| pw.len() == 32)?;
            Some((id.clone(), Shared { h: b64(pw), t: k.t }))
        })
        .collect();
    v.sort_by(|a, b| b.1.t.cmp(&a.1.t).then(a.0.cmp(&b.0)));
    v.truncate(MAX_PEERS);
    v.into_iter().collect()
}

fn local_peers() -> HashMap<String, (Vec<u8>, i64)> {
    PeerConfig::get_vec_id_modified_time_path(&None)
        .into_iter()
        .map(|(id, t, _)| {
            let pw = PeerConfig::load(&id).password;
            (id, (pw, unix_secs(t)))
        })
        .collect()
}

/// Stores the password without moving the peer in Recent (ordered by the file time).
fn store_password(id: &str, pw: &[u8]) {
    let path = PeerConfig::get_vec_id_modified_time_path(&Some(vec![id.to_owned()]))
        .into_iter()
        .next();
    let mut c = PeerConfig::load(id);
    c.password = pw.to_vec();
    c.store(id);
    if let Some((_, t, p)) = path {
        let kept = std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .and_then(|f| f.set_modified(t));
        if let Err(e) = kept {
            log::warn!("fork access: cannot keep the time of {id}: {e}");
        }
    }
}

/// Reads the state of this device's access for the UI; in the process that owns the feed it also
/// exchanges the passwords. Returns the JSON for OPTION_ACCESS.
pub(crate) fn sync(feed: &Feed<'_>) -> ResultType<String> {
    let _lock = SYNC.lock().unwrap();
    let owner = crate::fork_feed::is_owner();
    let Some(mut view) = feed.view()? else {
        return Ok(String::new());
    };
    if owner && view.can_init {
        let (pk, _) = key_pair()?;
        let group = secretbox::gen_key();
        feed.post(
            "init",
            serde_json::json!({
                "key_id": digest(&group[..]),
                "sealed": b64(&sealedbox::seal(&group[..], &pk)),
            }),
        )?;
        log::info!("fork access: group key created");
        view = feed.view()?.unwrap_or_default();
    }
    if owner && view.trusted {
        if let Err(e) = exchange(feed, &view) {
            log::warn!("fork access: {e}");
        }
    }
    let (pk, _) = key_pair()?;
    let devices: Vec<_> = view
        .devices
        .iter()
        .filter(|d| d.id != feed.id)
        .map(|d| {
            serde_json::json!({
                "id": d.id, "trusted": d.trusted, "box": d.public, "code": code(&d.public),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "trusted": view.trusted,
        "can_grant": view.can_grant,
        "code": code(&b64(&pk[..])),
        "devices": devices,
    })
    .to_string())
}

fn exchange(feed: &Feed<'_>, view: &View) -> ResultType<()> {
    let key = open_group_key(view)?;
    let now = unix_secs(SystemTime::now());
    let path = Config::path(STATE_FILE);
    let mut state: State = std::fs::read(&path)
        .ok()
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default();
    let mut local = local_peers();
    note_local(&mut state, &local, now);
    let mut others = Vec::new();
    let mut uploaded = None;
    for (id, blob) in &view.bundles {
        match open_bundle(blob, &key) {
            Ok(b) if id == feed.id => uploaded = Some(b),
            Ok(b) => others.push(b),
            Err(e) => log::warn!("fork access: {id}: {e}"),
        }
    }
    let news = newer(&state, &local, &others, now);
    if !news.is_empty() {
        log::info!("fork access: {} passwords taken over", news.len());
    }
    for (id, (pw, t)) in news {
        store_password(&id, &pw);
        state.peers.insert(id.clone(), Known { digest: digest(&pw), t, own: false });
        local.insert(id, (pw, t));
    }
    write_private(&path, &serde_json::to_vec(&state)?)?;
    let own = own_bundle(&state, &local);
    if uploaded.as_ref() != Some(&own) {
        feed.post(
            "bundle",
            serde_json::json!({ "key_id": view.key_id, "blob": seal_bundle(&own, &key)? }),
        )?;
        log::info!("fork access: {} own passwords shared", own.len());
    }
    Ok(())
}

/// The user's choice in the device list. `public` is the key whose code the user compared.
fn change(id: &str, public: &str, grant: bool) -> ResultType<()> {
    let (client, base, own, key) = crate::fork_feed::history_feed()?;
    let feed = Feed { client: &client, base: &base, id: &own, key: &key };
    if !grant {
        return feed.post("revoke", serde_json::json!({ "id": id }));
    }
    let Some(view) = feed.view()?.filter(|v| v.trusted) else {
        bail!("this device has no access itself");
    };
    let group = open_group_key(&view)?;
    let Some(pk) = PublicKey::from_slice(&crate::common::decode64(public)?) else {
        bail!("bad device key");
    };
    feed.post(
        "grant",
        serde_json::json!({
            "id": id, "box": public, "key_id": view.key_id,
            "sealed": b64(&sealedbox::seal(&group[..], &pk)),
        }),
    )
}

#[derive(Deserialize)]
struct Request {
    id: String,
    #[serde(default, rename = "box")]
    public: String,
    grant: bool,
}

/// `main_set_common("fork-access-change", {"id","box","grant"})`; answers with EVENT_RESULT.
pub fn change_in_background(request: String) {
    std::thread::spawn(move || {
        let result = serde_json::from_str::<Request>(&request)
            .map_err(Into::into)
            .and_then(|r| change(&r.id, &r.public, r.grant));
        let error = match &result {
            Ok(()) => String::new(),
            Err(e) => {
                log::warn!("fork access: change failed: {e}");
                e.to_string()
            }
        };
        crate::fork_feed::queue_refresh();
        #[cfg(feature = "flutter")]
        {
            let data = serde_json::json!({ "name": EVENT_RESULT, "error": error });
            let _ = crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, data.to_string());
        }
        #[cfg(not(feature = "flutter"))]
        let _ = error;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(v: &[(&str, &[u8], i64)]) -> HashMap<String, (Vec<u8>, i64)> {
        v.iter().map(|(i, p, t)| (i.to_string(), (p.to_vec(), *t))).collect()
    }

    #[test]
    fn enroll_proof_is_the_hmac_the_server_computes() {
        // python: hmac.new(b"s"*32, b"123456\nkey", sha256).hexdigest()
        assert_eq!(proof(&"73".repeat(32), "123456", "key").as_deref(), Some("7a1432ec2384b97b48dda576e90ca5969328bf5742336a1dc9fe51c53c43d952"));
        assert_eq!(proof("73", "123456", "key"), None);
    }

    #[test]
    fn bundles_open_only_with_the_group_key() {
        let key = secretbox::gen_key();
        let own = HashMap::from([("1".to_owned(), Shared { h: b64(&[7; 32]), t: 5 })]);
        let blob = seal_bundle(&own, &key).unwrap();
        assert_eq!(open_bundle(&blob, &key).unwrap(), own);
        assert!(open_bundle(&blob, &secretbox::gen_key()).is_err());
        assert!(open_bundle("AAAA", &key).is_err());
    }

    #[test]
    fn the_newest_password_wins_and_only_for_listed_peers() {
        let mut a = State::default();
        let la = local(&[("1", &[1; 32], 100), ("2", &[], 100), ("3", &[3; 32], 300)]);
        note_local(&mut a, &la, 1000);
        let other = HashMap::from([
            ("1".to_owned(), Shared { h: b64(&[9; 32]), t: 200 }),
            ("2".to_owned(), Shared { h: b64(&[8; 32]), t: 50 }),
            ("3".to_owned(), Shared { h: b64(&[9; 32]), t: 200 }),
            ("4".to_owned(), Shared { h: b64(&[9; 32]), t: 200 }),
        ]);
        let n = newer(&a, &la, &[other], 1000);
        assert_eq!(n, local(&[("1", &[9; 32], 200), ("2", &[8; 32], 50)]));
    }

    #[test]
    fn a_forgotten_password_stays_forgotten_here_and_is_not_shared() {
        let mut s = State::default();
        note_local(&mut s, &local(&[("1", &[1; 32], 100)]), 1000);
        let gone = local(&[("1", &[], 100)]);
        note_local(&mut s, &gone, 1000);
        let other = HashMap::from([("1".to_owned(), Shared { h: b64(&[1; 32]), t: 500 })]);
        assert!(newer(&s, &gone, &[other], 1100).is_empty());
        assert!(own_bundle(&s, &gone).is_empty());
    }

    #[test]
    fn only_passwords_saved_here_are_shared() {
        let mut s = State::default();
        let l = local(&[("1", &[1; 32], 100), ("2", &[2; 32], 100)]);
        s.peers.insert("2".to_owned(), Known { digest: digest(&[2; 32]), t: 100, own: false });
        note_local(&mut s, &l, 1000);
        let b = own_bundle(&s, &l);
        assert_eq!(b.keys().collect::<Vec<_>>(), ["1"]);
    }
}
