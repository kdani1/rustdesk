//! WLAN media streaming mode while video streams (host) or a remote session is open (viewer).
//! The Wi-Fi driver then defers background scans and power saving, which otherwise stall
//! packets for tens of milliseconds. Windows reverts the mode when our WLAN handle closes and
//! when the interface disconnects, so one worker thread keeps a single handle open while anyone
//! holds it and re-checks every few seconds. wlanapi.dll is loaded at run time: it is missing on
//! Windows Server without the Wireless LAN Service, where a static import would stop RustDesk
//! from starting.
//!
//! b30 (B30-SPEC 1.4), on the same handle while held:
//! - background scans off (`WlanSetInterface(background_scan_enabled = FALSE)`), option
//!   `enable-wlan-no-bgscan` (default on; host `Config`, viewer `LocalConfig`). Closing the
//!   handle reverts it, so an option turned off closes the handle and reopens it without;
//! - telemetry: one `LATENCY net wlan ...` line per connected interface every 60 s, and at once
//!   on a roam (BSSID change) or a 50% drop of the link rate. No option.

use crate::platform::windows_net_priority::OPTION_ENABLE_WLAN_NO_BGSCAN;
use crate::udp_video::opt;
use base::config::keys::OPTION_ENABLE_WLAN_STREAMING_MODE;
use hbb_common::{
    config::{Config, LocalConfig},
    log,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use winapi::um::libloaderapi::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::{
    core::GUID,
    Win32::{
        Foundation::HANDLE,
        NetworkManagement::WiFi::{
            wlan_interface_state_connected, wlan_intf_opcode_background_scan_enabled,
            wlan_intf_opcode_channel_number, wlan_intf_opcode_current_connection,
            wlan_intf_opcode_media_streaming_mode, wlan_intf_opcode_rssi, WLAN_API_VERSION_2_0,
            WLAN_INTERFACE_INFO, WLAN_INTERFACE_INFO_LIST, WLAN_INTF_OPCODE,
        },
    },
};

/// Re-check while held: a reconnect or roam drops the mode, and the options may change.
const RECHECK: Duration = Duration::from_secs(10);
const LOG_INTERVAL: Duration = Duration::from_secs(300);
/// b30: telemetry poll while held (one current-connection query per interface), and the
/// option check, so an option turned off takes effect within about a second.
const POLL: Duration = Duration::from_secs(1);
/// b30: periodic telemetry line.
const TELEMETRY_EVERY: Duration = Duration::from_secs(60);
/// b30: at most one rate-drop line per interface this often (a flapping link).
const RATE_DROP_GAP: Duration = Duration::from_secs(5);

// b30: background-scan state for the `netprio=` label: 0 nothing applied, 1 off on at least one
// interface, 2 asked for and refused everywhere.
static BGSCAN_STATE: AtomicU8 = AtomicU8::new(0);

/// b30: `Some(true)` while background scans are off on a connected WLAN interface,
/// `Some(false)` when that was asked for and refused, None otherwise (no WLAN, option off, not
/// held).
pub fn bgscan_state() -> Option<bool> {
    match BGSCAN_STATE.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

#[derive(Clone, Copy)]
pub enum Side {
    Host,
    Viewer,
}

enum Msg {
    Acquire(Side),
    Release(Side),
}

pub fn acquire(side: Side) {
    send(Msg::Acquire(side));
}

pub fn release(side: Side) {
    send(Msg::Release(side));
}

/// Holds the mode while alive (viewer session).
pub struct Hold(Side);

pub fn hold(side: Side) -> Hold {
    acquire(side);
    Hold(side)
}

impl Drop for Hold {
    fn drop(&mut self) {
        release(self.0);
    }
}

fn send(msg: Msg) {
    static TX: OnceLock<Mutex<mpsc::Sender<Msg>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        if let Err(e) = std::thread::Builder::new()
            .name("wlan-streaming".into())
            .spawn(move || worker(rx))
        {
            log::warn!("WLAN media streaming mode thread not started: {e}");
        }
        Mutex::new(tx)
    });
    tx.lock().unwrap().send(msg).ok();
}

fn enabled(side: Side) -> bool {
    match side {
        Side::Host => Config::get_option(OPTION_ENABLE_WLAN_STREAMING_MODE) != "N",
        Side::Viewer => LocalConfig::get_option(OPTION_ENABLE_WLAN_STREAMING_MODE) != "N",
    }
}

/// b30: `enable-wlan-no-bgscan` (default on).
fn bgscan_off_enabled(side: Side) -> bool {
    match side {
        Side::Host => opt::get(OPTION_ENABLE_WLAN_NO_BGSCAN) != "N",
        Side::Viewer => opt::get_local(OPTION_ENABLE_WLAN_NO_BGSCAN) != "N",
    }
}

/// What the handle applies while held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Want {
    streaming: bool,
    bgscan_off: bool,
}

impl Want {
    /// Whether `self` stops something `applied` set (only closing the handle reverts it).
    fn drops_from(self, applied: Want) -> bool {
        (applied.streaming && !self.streaming) || (applied.bgscan_off && !self.bgscan_off)
    }
}

fn worker(rx: mpsc::Receiver<Msg>) {
    let (mut host, mut viewer) = (0usize, 0usize);
    let mut client: Option<Client> = None;
    let mut unavailable = false; // wlanapi.dll or its exports missing: never retried
    let mut next_apply = Instant::now();
    let mut links: HashMap<GUID, LinkLog> = HashMap::new();
    loop {
        let msg = if host + viewer > 0 {
            match rx.recv_timeout(POLL) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(_) => break,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        };
        match msg {
            Some(Msg::Acquire(Side::Host)) => host += 1,
            Some(Msg::Release(Side::Host)) => host = host.saturating_sub(1),
            Some(Msg::Acquire(Side::Viewer)) => viewer += 1,
            Some(Msg::Release(Side::Viewer)) => viewer = viewer.saturating_sub(1),
            None => {}
        }
        if host + viewer == 0 {
            if client.take().is_some() {
                log::info!("WLAN media streaming mode released");
            }
            unavailable = false;
            links.clear();
            BGSCAN_STATE.store(0, Ordering::Relaxed);
            continue;
        }
        let want = Want {
            streaming: (host > 0 && enabled(Side::Host)) || (viewer > 0 && enabled(Side::Viewer)),
            bgscan_off: (host > 0 && bgscan_off_enabled(Side::Host))
                || (viewer > 0 && bgscan_off_enabled(Side::Viewer)),
        };
        if client.as_ref().map_or(false, |c| want.drops_from(c.applied)) {
            // An option turned off: closing the handle reverts what it set; reopened below.
            client = None;
            BGSCAN_STATE.store(0, Ordering::Relaxed);
            log::info!(
                "WLAN settings released (streaming={} no_bgscan={})",
                want.streaming,
                want.bgscan_off
            );
            next_apply = Instant::now();
        }
        let now = Instant::now();
        let due = msg.is_some() || now >= next_apply;
        if !due && client.is_none() {
            continue;
        }
        if due {
            next_apply = now + RECHECK;
        }
        if client.is_none() && !unavailable {
            // The handle also serves the telemetry, so it is opened while held even with both
            // settings off (read-only queries then).
            client = Client::open();
            // A failed WlanOpenHandle (service stopped or restarting) is retried every round.
            unavailable = client.is_none() && api().is_none();
        }
        let Some(c) = client.as_mut() else {
            continue;
        };
        if due && !c.apply(want) {
            // Handle went stale (for example the WLAN service restarted): reopen next round.
            client = None;
            BGSCAN_STATE.store(0, Ordering::Relaxed);
            continue;
        }
        c.telemetry(&mut links, now, host > 0, viewer > 0);
    }
}

/// b30: one link sample of a connected interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LinkSnap {
    bssid: [u8; 6],
    rx_kbps: u32,
    tx_kbps: u32,
    quality: u32,
    phy: i32,
}

/// b30: telemetry state of one interface.
#[derive(Clone, Copy, Debug)]
struct LinkLog {
    last: LinkSnap,
    logged_at: Instant,
    /// Highest rates since the last line: a drop to half of them is reported.
    peak_rx: u32,
    peak_tx: u32,
    last_drop_at: Option<Instant>,
}

/// b30: why a telemetry line is due now, updating `log` (None: first sample of the interface).
fn telemetry_reason(log: Option<&mut LinkLog>, cur: LinkSnap, now: Instant) -> Option<&'static str> {
    let Some(l) = log else {
        return Some("start");
    };
    let halved = |peak: u32, v: u32| peak > 0 && (v as u64) * 2 <= peak as u64;
    let reason = if l.last.bssid != cur.bssid {
        Some("roam")
    } else if (halved(l.peak_rx, cur.rx_kbps) || halved(l.peak_tx, cur.tx_kbps))
        && l
            .last_drop_at
            .map_or(true, |t| now.saturating_duration_since(t) >= RATE_DROP_GAP)
    {
        l.last_drop_at = Some(now);
        Some("rate_drop")
    } else if now.saturating_duration_since(l.logged_at) >= TELEMETRY_EVERY {
        Some("periodic")
    } else {
        None
    };
    l.last = cur;
    if reason.is_some() {
        l.logged_at = now;
        l.peak_rx = cur.rx_kbps;
        l.peak_tx = cur.tx_kbps;
    } else {
        l.peak_rx = l.peak_rx.max(cur.rx_kbps);
        l.peak_tx = l.peak_tx.max(cur.tx_kbps);
    }
    reason
}

/// WLAN_CONNECTION_ATTRIBUTES (wlanapi.h), declared here: the windows crate gates it on the
/// NDIS feature, which this build does not enable.
#[repr(C)]
#[derive(Clone, Copy)]
#[allow(dead_code)]
struct ConnectionAttributes {
    is_state: i32,
    connection_mode: i32,
    profile_name: [u16; 256],
    ssid_len: u32,
    ssid: [u8; 32],
    bss_type: i32,
    bssid: [u8; 6],
    phy_type: i32,
    phy_index: u32,
    signal_quality: u32,
    rx_rate_kbps: u32,
    tx_rate_kbps: u32,
    security_enabled: i32,
    one_x_enabled: i32,
    auth_algorithm: i32,
    cipher_algorithm: i32,
}

type OpenFn = unsafe extern "system" fn(u32, *const c_void, *mut u32, *mut HANDLE) -> u32;
type CloseFn = unsafe extern "system" fn(HANDLE, *const c_void) -> u32;
type EnumFn =
    unsafe extern "system" fn(HANDLE, *const c_void, *mut *mut WLAN_INTERFACE_INFO_LIST) -> u32;
type QueryFn = unsafe extern "system" fn(
    HANDLE,
    *const GUID,
    WLAN_INTF_OPCODE,
    *const c_void,
    *mut u32,
    *mut *mut c_void,
    *mut c_void,
) -> u32;
type SetFn = unsafe extern "system" fn(
    HANDLE,
    *const GUID,
    WLAN_INTF_OPCODE,
    u32,
    *const c_void,
    *const c_void,
) -> u32;
type FreeFn = unsafe extern "system" fn(*const c_void);

struct Api {
    open: OpenFn,
    close: CloseFn,
    enum_interfaces: EnumFn,
    query: QueryFn,
    set: SetFn,
    free: FreeFn,
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe { load() }).as_ref()
}

unsafe fn load() -> Option<Api> {
    let name: Vec<u16> = "wlanapi.dll\0".encode_utf16().collect();
    let module = LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
    if module.is_null() {
        log::info!("wlanapi.dll not available, WLAN media streaming mode off");
        return None;
    }
    macro_rules! sym {
        ($n:literal) => {{
            let f = GetProcAddress(module, concat!($n, "\0").as_ptr() as _);
            if f.is_null() {
                log::warn!("wlanapi.dll lacks {}", $n);
                return None;
            }
            std::mem::transmute(f)
        }};
    }
    Some(Api {
        open: sym!("WlanOpenHandle"),
        close: sym!("WlanCloseHandle"),
        enum_interfaces: sym!("WlanEnumInterfaces"),
        query: sym!("WlanQueryInterface"),
        set: sym!("WlanSetInterface"),
        free: sym!("WlanFreeMemory"),
    })
}

/// One WLAN client handle; closing it lets Windows revert our media streaming mode (and, b30,
/// our background-scan setting).
struct Client {
    api: &'static Api,
    handle: HANDLE,
    /// Interfaces this handle has turned the mode on for.
    set: HashSet<GUID>,
    /// b30: interfaces this handle has turned background scans off for.
    bgscan_off: HashSet<GUID>,
    /// b30: what this handle was last asked to apply.
    applied: Want,
}

impl Client {
    fn open() -> Option<Self> {
        let api = api()?;
        let (mut version, mut handle) = (0u32, HANDLE::default());
        let r = unsafe { (api.open)(WLAN_API_VERSION_2_0, null(), &mut version, &mut handle) };
        if r != 0 {
            // Service stopped or not installed (Ethernet-only PCs): stay off quietly.
            hbb_common::throttled_log!(
                LOG_INTERVAL,
                info,
                "WLAN service not available ({r}), media streaming mode off"
            );
            return None;
        }
        Some(Self {
            api,
            handle,
            set: HashSet::new(),
            bgscan_off: HashSet::new(),
            applied: Want::default(),
        })
    }

    /// `WlanQueryInterface` into a copy of `T`, or None (error, or a smaller answer).
    fn query<T: Copy>(&self, guid: &GUID, opcode: WLAN_INTF_OPCODE) -> Option<T> {
        let (mut size, mut data) = (0u32, null_mut());
        let r = unsafe {
            (self.api.query)(
                self.handle,
                guid,
                opcode,
                null(),
                &mut size,
                &mut data,
                null_mut(),
            )
        };
        if r != 0 || data.is_null() {
            return None;
        }
        let v = (size as usize >= std::mem::size_of::<T>())
            .then(|| unsafe { std::ptr::read_unaligned(data as *const T) });
        unsafe { (self.api.free)(data) };
        v
    }

    fn is_on(&self, guid: &GUID) -> bool {
        self.query::<i32>(guid, wlan_intf_opcode_media_streaming_mode)
            .map_or(false, |v| v != 0)
    }

    /// b30: background scans are off on this interface (a reconnect turns them back on).
    fn is_bgscan_off(&self, guid: &GUID) -> bool {
        self.query::<i32>(guid, wlan_intf_opcode_background_scan_enabled)
            .map_or(false, |v| v == 0)
    }

    fn set_bool(&self, guid: &GUID, opcode: WLAN_INTF_OPCODE, value: bool) -> u32 {
        let v: i32 = value as i32;
        unsafe {
            (self.api.set)(
                self.handle,
                guid,
                opcode,
                4,
                &v as *const i32 as _,
                null(),
            )
        }
    }

    /// The connected WLAN interfaces (GUID and description), or None when the handle no
    /// longer works.
    fn connected(&self) -> Option<Vec<(GUID, String)>> {
        let mut list = null_mut();
        let r = unsafe { (self.api.enum_interfaces)(self.handle, null(), &mut list) };
        if r != 0 || list.is_null() {
            hbb_common::throttled_log!(LOG_INTERVAL, info, "WLAN interface list failed: {r}");
            return None;
        }
        let items: &[WLAN_INTERFACE_INFO] = unsafe {
            // Not through a reference to the declared one-element array.
            let first = std::ptr::addr_of!((*list).InterfaceInfo) as *const WLAN_INTERFACE_INFO;
            std::slice::from_raw_parts(first, (*list).dwNumberOfItems as usize)
        };
        let connected = items
            .iter()
            .filter(|i| i.isState == wlan_interface_state_connected)
            .map(|i| {
                let name = String::from_utf16_lossy(&i.strInterfaceDescription);
                (i.InterfaceGuid, name.trim_end_matches('\0').to_owned())
            })
            .collect();
        unsafe { (self.api.free)(list as _) };
        Some(connected)
    }

    /// Applies `want` to each connected WLAN interface where it is not in effect yet: media
    /// streaming mode on, and (b30) background scans off. Returns false when the handle no
    /// longer works.
    fn apply(&mut self, want: Want) -> bool {
        self.applied = want;
        let Some(connected) = self.connected() else {
            return false;
        };
        // Windows drops the settings on disconnect: forget interfaces that are gone.
        self.set.retain(|g| connected.iter().any(|(i, _)| i == g));
        self.bgscan_off.retain(|g| connected.iter().any(|(i, _)| i == g));
        let mut bgscan_failed = false;
        for (guid, name) in &connected {
            if want.streaming && !(self.set.contains(guid) && self.is_on(guid)) {
                let r = self.set_bool(guid, wlan_intf_opcode_media_streaming_mode, true);
                if r == 0 {
                    if self.set.insert(*guid) {
                        log::info!("WLAN media streaming mode on: {name}");
                    }
                } else {
                    hbb_common::throttled_log!(
                        LOG_INTERVAL,
                        warn,
                        "WLAN media streaming mode failed on {name}: {r}"
                    );
                }
            }
            if want.bgscan_off && !(self.bgscan_off.contains(guid) && self.is_bgscan_off(guid)) {
                let r = self.set_bool(guid, wlan_intf_opcode_background_scan_enabled, false);
                if r == 0 {
                    if self.bgscan_off.insert(*guid) {
                        log::info!("LATENCY net wlan background scan off: {name}");
                    }
                } else {
                    self.bgscan_off.remove(guid);
                    bgscan_failed = true;
                    hbb_common::throttled_log!(
                        LOG_INTERVAL,
                        warn,
                        "LATENCY net wlan background scan off failed on {name}: {r}"
                    );
                }
            }
        }
        let state = if !want.bgscan_off {
            0
        } else if !self.bgscan_off.is_empty() {
            1
        } else if bgscan_failed {
            2
        } else {
            0
        };
        BGSCAN_STATE.store(state, Ordering::Relaxed);
        true
    }

    /// b30: one current-connection query per connected interface; a `LATENCY net wlan` line
    /// when one is due (start, roam, rate drop, every 60 s).
    fn telemetry(
        &self,
        links: &mut HashMap<GUID, LinkLog>,
        now: Instant,
        host: bool,
        viewer: bool,
    ) {
        let Some(connected) = self.connected() else {
            return;
        };
        links.retain(|g, _| connected.iter().any(|(i, _)| i == g));
        for (guid, name) in &connected {
            let Some(c) =
                self.query::<ConnectionAttributes>(guid, wlan_intf_opcode_current_connection)
            else {
                continue;
            };
            let snap = LinkSnap {
                bssid: c.bssid,
                rx_kbps: c.rx_rate_kbps,
                tx_kbps: c.tx_rate_kbps,
                quality: c.signal_quality,
                phy: c.phy_type,
            };
            let reason = match links.get_mut(guid) {
                Some(l) => telemetry_reason(Some(l), snap, now),
                None => {
                    links.insert(
                        *guid,
                        LinkLog {
                            last: snap,
                            logged_at: now,
                            peak_rx: snap.rx_kbps,
                            peak_tx: snap.tx_kbps,
                            last_drop_at: None,
                        },
                    );
                    telemetry_reason(None, snap, now)
                }
            };
            let Some(reason) = reason else {
                continue;
            };
            let rssi = self
                .query::<i32>(guid, wlan_intf_opcode_rssi)
                .map_or("?".to_owned(), |v| v.to_string());
            let channel = self
                .query::<u32>(guid, wlan_intf_opcode_channel_number)
                .map_or("?".to_owned(), |v| v.to_string());
            let b = snap.bssid;
            log::info!(
                "LATENCY net wlan reason={reason} if=\"{name}\" bssid={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} phy={} ch={channel} rssi={rssi} quality={} rx_mbps={:.1} tx_mbps={:.1} streaming={} bgscan={} held={}",
                b[0], b[1], b[2], b[3], b[4], b[5],
                snap.phy,
                snap.quality,
                snap.rx_kbps as f64 / 1000.0,
                snap.tx_kbps as f64 / 1000.0,
                if self.set.contains(guid) { "on" } else { "-" },
                if self.bgscan_off.contains(guid) { "off" } else { "on" },
                match (host, viewer) {
                    (true, true) => "host+viewer",
                    (true, false) => "host",
                    _ => "viewer",
                },
            );
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe { (self.api.close)(self.handle, null()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b30_net_wlan_connection_attributes_layout() {
        // wlanapi.h: 4 + 4 + 512 (profile) + 68 (association) + 16 (security).
        assert_eq!(std::mem::size_of::<ConnectionAttributes>(), 604);
        let a: ConnectionAttributes = unsafe { std::mem::zeroed() };
        let base = &a as *const _ as usize;
        assert_eq!(std::ptr::addr_of!(a.bssid) as usize - base, 520 + 40);
        assert_eq!(std::ptr::addr_of!(a.phy_type) as usize - base, 520 + 48);
        assert_eq!(std::ptr::addr_of!(a.tx_rate_kbps) as usize - base, 520 + 64);
    }

    #[test]
    fn b30_net_wlan_option_off_closes_handle() {
        let all = Want {
            streaming: true,
            bgscan_off: true,
        };
        let no_bgscan = Want {
            streaming: true,
            bgscan_off: false,
        };
        assert!(no_bgscan.drops_from(all));
        assert!(!all.drops_from(no_bgscan));
        assert!(!all.drops_from(all));
        assert!(Want::default().drops_from(no_bgscan));
    }

    #[test]
    fn b30_net_wlan_telemetry_reasons() {
        let t0 = Instant::now();
        let snap = |bssid: u8, rate: u32| LinkSnap {
            bssid: [bssid; 6],
            rx_kbps: rate,
            tx_kbps: rate,
            quality: 80,
            phy: 10,
        };
        assert_eq!(telemetry_reason(None, snap(1, 400_000), t0), Some("start"));
        let mut l = LinkLog {
            last: snap(1, 400_000),
            logged_at: t0,
            peak_rx: 400_000,
            peak_tx: 400_000,
            last_drop_at: None,
        };
        let at = |s: u64| t0 + Duration::from_secs(s);
        assert_eq!(telemetry_reason(Some(&mut l), snap(1, 390_000), at(1)), None);
        // A slow slide past half of the peak since the last line counts as a drop.
        assert_eq!(telemetry_reason(Some(&mut l), snap(1, 300_000), at(2)), None);
        assert_eq!(
            telemetry_reason(Some(&mut l), snap(1, 200_000), at(3)),
            Some("rate_drop")
        );
        // Flapping: no second drop line within 5 s.
        assert_eq!(telemetry_reason(Some(&mut l), snap(1, 400_000), at(4)), None);
        assert_eq!(telemetry_reason(Some(&mut l), snap(1, 100_000), at(5)), None);
        // A roam always logs.
        assert_eq!(telemetry_reason(Some(&mut l), snap(2, 100_000), at(6)), Some("roam"));
        assert_eq!(telemetry_reason(Some(&mut l), snap(2, 100_000), at(30)), None);
        assert_eq!(
            telemetry_reason(Some(&mut l), snap(2, 100_000), at(66)),
            Some("periodic")
        );
    }
}
