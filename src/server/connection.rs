#[cfg(target_os = "windows")]
use super::login_failure_check::try_acquire_os_credential_login_gate;
use super::login_failure_check::{
    evaluate_os_credential_policy, record_os_credential_failure, FailureScope,
};
use super::{input_service::*, *};
#[cfg(feature = "unix-file-copy-paste")]
use crate::clipboard::try_empty_clipboard_files;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::{update_clipboard, ClipboardSide};
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use crate::clipboard_file::*;
#[cfg(target_os = "android")]
use crate::keyboard::client::map_key_to_control_key;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use crate::platform::WallPaperRemover;
#[cfg(windows)]
use crate::portable_service::client as portable_client;
use crate::{
    client::{
        new_voice_call_request, new_voice_call_response, start_audio_thread, MediaData, MediaSender,
    },
    display_service, ipc, privacy_mode, video_service, VERSION,
};
#[cfg(any(target_os = "android", target_os = "ios"))]
use crate::{common::DEVICE_NAME, flutter::connection_manager::start_channel};
use cidr_utils::cidr::IpCidr;
#[cfg(target_os = "android")]
use hbb_common::protobuf::EnumOrUnknown;
use hbb_common::{
    config::{
        self, decode_permanent_password_h1_from_storage, decode_preset_password_h1_from_storage,
        local_permanent_password_storage_is_usable_for_auth,
        preset_permanent_password_storage_is_usable_for_auth, Config,
    },
    futures::{SinkExt, StreamExt},
    get_time, get_version_number,
    password_security::{self as password, ApproveMode},
    sha2::{Digest, Sha256},
    sleep, timeout,
    tokio::{
        net::TcpStream,
        sync::mpsc,
        time::{self, Duration, Instant},
    },
    tokio_util::codec::{BytesCodec, Framed},
};
use base::{
    config::keys,
    fs::{self, can_enable_overwrite_detection, JobType},
    message_proto::{option_message::BoolOption, permission_info::Permission},
};
#[cfg(any(target_os = "android", target_os = "ios"))]
use scrap::android::{call_main_service_key_event, call_main_service_pointer_input};
use scrap::camera;
use serde_derive::Serialize;
use serde_json::{json, value::Value};
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv6Addr},
    num::NonZeroI64,
    path::PathBuf,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        mpsc as std_mpsc,
    },
};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use system_shutdown;
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{CloseHandle, HANDLE};

#[cfg(windows)]
use crate::virtual_display_manager;
pub type Sender = mpsc::UnboundedSender<(Instant, Arc<Message>)>;

#[cfg(target_os = "linux")]
mod linux_terminal;
mod trusted_devices;

const FAILURE_IDX_ID_WHITELIST: usize = 2;
// How long a rejection counts, so also how long a blocked address stays blocked. Longer
// throttles enumeration harder; shorter limits collateral on whitelisted neighbours.
const ID_WHITELIST_FAILURE_DECAY_MINUTES: i32 = 10;

/// A connection not authorized within this long of starting is closed, however alive it
/// keeps itself: a wrong password, a pending 2FA, an accept prompt or an admin-terminal
/// credential prompt still unanswered. The controller reconnects on its own and the prompt
/// comes back. A connection that says nothing at all goes at the 30 s idle timeout already.
const LOGIN_GRACE: Duration = Duration::from_secs(180);

/// Fork: a virtual display plug-in that comes this soon after authorization, or after the
/// first video frame queued for the connection, is taken for the viewer replaying its
/// remembered displays, not for a "+" (see toggle_virtual_display).
#[cfg(windows)]
const LOGIN_VIRTUAL_DISPLAY_REPLAY_WINDOW: Duration = Duration::from_secs(3);
/// Connections between accept and authorization, across every transport: the resource bound.
/// At this many a further arrival is refused and the oldest is told to go, one at a time.
const MAX_UNAUTHORIZED_CONNS: usize = 64;
/// Of those, how many one address may hold at once: a quarter of the room. A fairness cap
/// against the cheapest flood, one host with one address, not a security boundary: any pool
/// of addresses passes it, and the bound above is what holds. Meaningful only while the
/// address is the controller's own, which punch and relay messages carry today.
const MAX_UNAUTHORIZED_CONNS_PER_ADDR: usize = 16;
/// The largest message a connection may send before it authorizes. Until then a peer sends only
/// a public key, a login request, a test delay and a close reason, none of which carries an
/// unbounded field - a server hands the login request's avatar out as a URL, and only a custom
/// client that inlines an image into the avatar option instead reaches this. Sized to the read
/// buffer tungstenite allocates per WebSocket connection regardless, so there the cap costs
/// nothing beyond a floor already paid; with MAX_UNAUTHORIZED_CONNS it holds them to 8 MiB in
/// all, against the 1 GiB a single one could make us hold before.
pub const MAX_UNAUTHORIZED_MESSAGE: usize = 128 * 1024;

/// A place among the unauthorized connections, taken before the identity handshake and given
/// back on drop: at authorization, or when the connection ends first. The count of live
/// guards is the bound; an evicted one is told to go and keeps its place until it has.
pub struct UnauthorizedID {
    id: i32,
    shared: Arc<UnauthorizedShared>,
}

struct UnauthorizedShared {
    evicted: AtomicBool,
    notify: hbb_common::tokio::sync::Notify,
}

/// Admit a connection from `ip` among the unauthorized ones. `None` when that address already
/// holds its share, or when the global limit is reached: then the oldest connection is told to
/// go, unless one is on its way out already, and this one is refused rather than let in on a
/// place that is still occupied. At most one connection is ever on its way out, so a burst of
/// refused arrivals clears no more room than a single one. The controller retries on its own.
pub fn admit_unauthorized(id: i32, ip: IpAddr) -> Option<UnauthorizedID> {
    let mut conns = UNAUTHORIZED_CONNS.lock().unwrap();
    if conns.iter().filter(|(_, held, _)| *held == ip).count() >= MAX_UNAUTHORIZED_CONNS_PER_ADDR {
        return None;
    }
    if conns.len() >= MAX_UNAUTHORIZED_CONNS {
        if let Some((_, _, oldest)) = conns.first() {
            if !oldest.evicted.swap(true, Ordering::AcqRel) {
                oldest.notify.notify_one();
            }
        }
        return None;
    }
    let shared = Arc::new(UnauthorizedShared {
        evicted: AtomicBool::new(false),
        notify: hbb_common::tokio::sync::Notify::new(),
    });
    conns.push((id, ip, shared.clone()));
    Some(UnauthorizedID { id, shared })
}

impl UnauthorizedID {
    /// Whether this connection was told to go to make room for a newer one.
    pub fn is_evicted(&self) -> bool {
        self.shared.evicted.load(Ordering::Acquire)
    }

    /// Resolves once this connection is told to go; at once if it already was.
    pub async fn evicted(&self) {
        if self.is_evicted() {
            return;
        }
        self.shared.notify.notified().await;
    }
}

impl Drop for UnauthorizedID {
    fn drop(&mut self) {
        UNAUTHORIZED_CONNS
            .lock()
            .unwrap()
            .retain(|(id, _, _)| *id != self.id);
    }
}

/// Resolves when the connection holding `unauthorized` is evicted; never once it has
/// authorized and given its place back.
async fn unauthorized_evicted(unauthorized: &Option<UnauthorizedID>) {
    match unauthorized {
        Some(u) => u.evicted().await,
        None => std::future::pending().await,
    }
}

/// Resolves at the login deadline of a connection started at `started`; never once it has
/// authorized.
async fn login_deadline(authorized: bool, started: Instant) {
    if authorized {
        return std::future::pending().await;
    }
    time::sleep_until(started + LOGIN_GRACE).await
}

lazy_static::lazy_static! {
    // Connections between accept and authorization, oldest first; see admit_unauthorized.
    static ref UNAUTHORIZED_CONNS: Mutex<Vec<(i32, IpAddr, Arc<UnauthorizedShared>)>> = Default::default();
    // [0] password, [1] 2FA, [2] ID whitelist.
    // Bucket 2 is separate so its rejections do not touch the password / 2FA budgets. It is
    // decayed in `check_id_whitelist` and cleared on auth, never on a bare id match.
    static ref LOGIN_FAILURES: [Arc::<Mutex<HashMap<String, (i32, i32, i32)>>>; 3] = Default::default();
    static ref SESSIONS: Arc::<Mutex<HashMap<SessionKey, Session>>> = Default::default();
    static ref ALIVE_CONNS: Arc::<Mutex<Vec<i32>>> = Default::default();
    pub static ref AUTHED_CONNS: Arc::<Mutex<Vec<AuthedConn>>> = Default::default();
    pub static ref CONTROL_PERMISSIONS_ARRAY: Arc::<Mutex<Vec<(i32, ControlPermissions)>>> = Default::default();
    static ref WAKELOCK_SENDER: Arc::<Mutex<std::sync::mpsc::Sender<(usize, usize)>>> = Arc::new(Mutex::new(start_wakelock_thread()));
    static ref WAKELOCK_KEEP_AWAKE_OPTION: Arc::<Mutex<Option<bool>>> = Default::default();
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const SWITCH_SIDES_UUID_TTL: Duration = Duration::from_secs(10);

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref SWITCH_SIDES_UUID: Arc::<Mutex<HashMap<String, (Instant, uuid::Uuid)>>> = Default::default();
    static ref PENDING_SWITCH_SIDES_UUID: Arc::<Mutex<HashMap<String, (Instant, uuid::Uuid, bool)>>> = Default::default();
}

#[cfg(target_os = "windows")]
const TERMINAL_OS_LOGIN_FAILED_MSG: &str = "Incorrect username or password.";

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    // Avoid data-dependent early exits.
    let mut x: u8 = 0;
    for i in 0..a.len() {
        x |= a[i] ^ b[i];
    }
    x == 0
}

fn peer_close_timeout(
    stream: &Stream,
    is_kcp: bool,
    manual_disconnect: bool,
    authorized: bool,
) -> Option<Duration> {
    // KCP uses a loopback TCP stream and can wait until the timeout when its endpoint stops.
    if is_kcp || stream.is_webrtc() {
        return Some(Duration::from_secs(1));
    }
    if manual_disconnect && matches!(stream, Stream::Tcp(_) | Stream::WebSocket(_)) {
        return Some(Duration::from_secs(if authorized { 10 } else { 1 }));
    }
    None
}

async fn wait_for_peer_close(stream: &mut Stream, timeout: Duration) {
    let _ = time::timeout(timeout, async {
        while let Some(Ok(_)) = stream.next().await {}
    })
    .await;
}

/// Fork: `peer_close_timeout` for the session stream, which may be split. Only TCP (KCP's
/// loopback TCP included) is ever split, so a split stream follows the TCP rule.
fn session_peer_close_timeout(
    io: &crate::session_io::SessionIo,
    is_kcp: bool,
    manual_disconnect: bool,
    authorized: bool,
) -> Option<Duration> {
    match io {
        crate::session_io::SessionIo::Whole(stream) => {
            peer_close_timeout(stream, is_kcp, manual_disconnect, authorized)
        }
        crate::session_io::SessionIo::Split(_) => {
            if is_kcp {
                Some(Duration::from_secs(1))
            } else if manual_disconnect {
                Some(Duration::from_secs(if authorized { 10 } else { 1 }))
            } else {
                None
            }
        }
    }
}

/// Fork: `wait_for_peer_close` on the session stream. Split, the writer has ended by now
/// (`SessionIo::finish`) and the reader half still sees the peer's close.
async fn wait_for_session_close(io: &mut crate::session_io::SessionIo, timeout: Duration) {
    match io {
        crate::session_io::SessionIo::Whole(stream) => wait_for_peer_close(stream, timeout).await,
        split => {
            let _ = time::timeout(timeout, async {
                while let Some(Ok(_)) = split.next().await {}
            })
            .await;
        }
    }
}

/// Fork: the session stream as `Connection` holds it. Upstream borrows the bare `Stream`, so
/// `Connection::start` can wait for the peer's close on it after the session ends; the fork's
/// session stream (whole, or split into a reader and a writer task) is borrowed the same way.
/// The encryption state is kept from the start: a split stream does not expose it, and the key
/// exchange is over before `Connection::start`, so it never changes.
struct SessionStream<'a> {
    io: &'a mut crate::session_io::SessionIo,
    secured: bool,
}

impl SessionStream<'_> {
    #[inline]
    fn is_secured(&self) -> bool {
        self.secured
    }
}

impl std::ops::Deref for SessionStream<'_> {
    type Target = crate::session_io::SessionIo;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &*self.io
    }
}

impl std::ops::DerefMut for SessionStream<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut *self.io
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn should_use_terminal_os_login_scope(is_terminal: bool, os_login_username: &str) -> bool {
    cfg!(target_os = "windows") && is_terminal && !os_login_username.trim().is_empty()
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
lazy_static::lazy_static! {
    static ref WALLPAPER_REMOVER: Arc<Mutex<Option<WallPaperRemover>>> = Default::default();
}
pub static CLICK_TIME: AtomicI64 = AtomicI64::new(0);
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub static MOUSE_MOVE_TIME: AtomicI64 = AtomicI64::new(0);

#[derive(Clone, Default)]
pub struct ConnInner {
    id: i32,
    tx: Option<Sender>,
    tx_video: Option<Sender>,
    // Primary viewer rule (roadmap M18): the queue and input state the capture thread, the
    // video writer and the policy share; None for the viewer side's audio inner.
    video_gate: Option<Arc<super::video_qos::primary::VideoGate>>,
    // Fork: when the first video frame was queued for this connection. A viewer replays its
    // remembered virtual displays once that frame is shown (toggle_virtual_display).
    first_video_at: Arc<std::sync::OnceLock<Instant>>,
}

struct InputMouse {
    msg: MouseEvent,
    conn_id: i32,
    username: String,
    argb: u32,
    simulate: bool,
    show_cursor: bool,
}

enum MessageInput {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Mouse(InputMouse),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Key((KeyEvent, bool)),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Pointer((PointerDeviceEvent, i32)),
    BlockOn,
    BlockOff,
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
pub struct SessionKey {
    peer_id: String,
    name: String,
    session_id: u64,
}

#[derive(Clone, Debug)]
struct Session {
    last_recv_time: Arc<Mutex<Instant>>,
    random_password: String,
    tfa: bool,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct StartCmIpcPara {
    rx_to_cm: mpsc::UnboundedReceiver<ipc::Data>,
    tx_from_cm: mpsc::UnboundedSender<ipc::Data>,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum AuthConnType {
    Remote,
    FileTransfer,
    PortForward,
    ViewCamera,
    Terminal,
}

impl AuthConnType {
    fn as_str(self) -> &'static str {
        match self {
            AuthConnType::Remote => "remote",
            AuthConnType::FileTransfer => "file_transfer",
            AuthConnType::PortForward => "port_forward",
            AuthConnType::ViewCamera => "view_camera",
            AuthConnType::Terminal => "terminal",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
enum ConnAuditPrimaryAuth {
    None = 0,
    Click = 1,
    TemporaryPassword = 2,
    PermanentPassword = 3,
    SwitchSides = 4,
}

impl ConnAuditPrimaryAuth {
    fn as_i64(self) -> i64 {
        self as i64
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
enum ConnAuditTwoFactor {
    None = 0,
    Totp = 1,
    TrustedDevice = 2,
}

impl ConnAuditTwoFactor {
    fn as_i64(self) -> i64 {
        self as i64
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Clone, Debug)]
enum TerminalUserToken {
    SelfUser,
    #[cfg(target_os = "windows")]
    CurrentLogonUser(crate::terminal_service::UserToken),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl TerminalUserToken {
    fn to_terminal_service_token(&self) -> Option<crate::terminal_service::UserToken> {
        match self {
            TerminalUserToken::SelfUser => None,
            #[cfg(target_os = "windows")]
            TerminalUserToken::CurrentLogonUser(token) => Some(*token),
        }
    }
}
pub struct Connection<'a> {
    inner: ConnInner,
    display_idx: usize,
    /// b25: this connection already moved to the headless virtual display that stands in for a
    /// display without a DXGI image (once per plug-in: the viewer may switch back).
    #[cfg(windows)]
    headless_switched: bool,
    /// b25: where our virtual display is in the last display list this viewer was sent (login
    /// or a later PeerInfo).
    #[cfg(windows)]
    viewer_vd_idx: Option<usize>,
    // Whole, or split into a reader here and a writer task (enable-split-session-io).
    // Borrowed, as upstream borrows its bare stream: `start` still reads it after `_start`
    // returns, to wait for the peer's close.
    stream: SessionStream<'a>,
    server: super::ServerPtrWeak,
    hash: Hash,
    read_jobs: Vec<fs::TransferJob>,
    timer: crate::RustDeskInterval,
    file_timer: crate::RustDeskInterval,
    file_transfer: Option<(String, bool)>,
    view_camera: bool,
    terminal: bool,
    port_forward_socket: Option<Framed<TcpStream, BytesCodec>>,
    port_forward_mux: Option<super::port_forward_mux::PortForwardMux>,
    port_forward_address: String,
    tx_to_cm: mpsc::UnboundedSender<ipc::Data>,
    authorized: bool,
    // Fork: when this connection authorized; a viewer's stored virtual displays replayed right
    // after login are told apart from a "+" by it (toggle_virtual_display).
    #[cfg_attr(not(windows), allow(dead_code))]
    authorized_at: Option<Instant>,
    // The place among the unauthorized connections; given back at authorization.
    unauthorized_id: Option<UnauthorizedID>,
    require_2fa: Option<totp_rs::TOTP>,
    awaiting_2fa: bool,
    trusted_device: Option<crate::trusted_devices::host::Attempt>,
    keyboard: bool,
    clipboard: bool,
    audio: bool,
    file: bool,
    restart: bool,
    recording: bool,
    block_input: bool,
    privacy_mode: bool,
    // Dropping the receiver cancels the pending activation.
    #[cfg(windows)]
    privacy_preparation: Option<(
        String,
        hbb_common::tokio::sync::oneshot::Receiver<ResultType<Option<u32>>>,
    )>,
    control_permissions: Option<ControlPermissions>,
    last_test_delay: Option<Instant>,
    network_delay: u32,
    lock_after_session_end: bool,
    show_remote_cursor: bool,
    // by peer
    ip: String,
    // by peer
    disable_keyboard: bool,
    // by peer
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    show_my_cursor: bool,
    // Misc.text_input_focus was announced to this (Android) viewer; see text_focus.rs.
    #[cfg(windows)]
    text_focus_announced: bool,
    // by peer
    disable_clipboard: bool,
    // by peer
    disable_audio: bool,
    // by peer
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    enable_file_transfer: bool,
    // by peer
    audio_sender: Option<MediaSender>,
    // audio by the remote peer/client
    tx_input: std_mpsc::Sender<MessageInput>,
    // handle input messages
    video_ack_required: bool,
    server_audit_conn: String,
    server_audit_file: String,
    controlled_context: Option<ControlledContext>,
    lr: LoginRequest,
    // Authentication retries may update credentials, but not the requested session scope.
    // A digest, so no peer-controlled strings are retained.
    login_scope: Option<[u8; 32]>,
    peer_argb: u32,
    session_last_recv_time: Option<Arc<Mutex<Instant>>>,
    chat_unanswered: bool,
    file_transferred: bool,
    #[cfg(windows)]
    portable: PortableState,
    from_switch: bool,
    voice_call_request_timestamp: Option<NonZeroI64>,
    voice_calling: bool,
    microphone_route: Option<crate::microphone_forwarding::RouteLease>,
    microphone_id: Option<i64>,
    microphone_sender: Option<crate::client::MicrophoneAudioSender>,
    options_in_login: Option<OptionMessage>,
    #[cfg(not(any(target_os = "ios")))]
    pressed_modifiers: HashSet<rdev::Key>,
    closed: bool,
    sent_final_message: bool,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    start_cm_ipc_para: Option<StartCmIpcPara>,
    auto_disconnect_timer: Option<(Instant, u64)>,
    authed_conn_id: Option<self::raii::AuthedConnID>,
    file_remove_log_control: FileRemoveLogControl,
    last_supported_encoding: Option<SupportedEncoding>,
    services_subed: bool,
    delayed_read_dir: Option<(String, bool)>,
    #[cfg(target_os = "macos")]
    retina: Retina,
    follow_remote_cursor: bool,
    follow_remote_window: bool,
    multi_ui_session: bool,
    tx_from_authed: mpsc::UnboundedSender<ipc::Data>,
    printer_data: Vec<(Instant, String, Vec<u8>)>,
    // For post requests that need to be sent sequentially.
    // eg. post_conn_audit
    tx_post_seq: mpsc::UnboundedSender<(String, Value)>,
    conn_audit_primary_auth: ConnAuditPrimaryAuth,
    conn_audit_two_factor: ConnAuditTwoFactor,
    // Tracks read job IDs delegated to CM process.
    // When a read job is delegated to CM (via FS::ReadFile), the job id is added here.
    // Used to filter stale responses (FileBlockFromCM, FileReadDone, etc.) for
    // cancelled or unknown jobs.
    cm_read_job_ids: HashSet<i32>,
    terminal_service_id: String,
    terminal_persistent: bool,
    // Used to avoid too many repeated scope violation warnings.
    scope_violation_messages: HashSet<&'static str>,
    // The user token must be set when terminal is enabled.
    // 0 indicates SYSTEM user
    // other values indicate current user
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    terminal_user_token: Option<TerminalUserToken>,
    terminal_generic_service: Option<Box<GenericService>>,
    // The reason `on_close` was first called with (the split session's sticky fallback).
    close_reason: String,
    // Fork-only UDP video lane (docs/UDP-VIDEO.md): what the offer gate needs to know about
    // the transport, the hook in front of every TCP video send, and the lane.
    udp_gate: crate::udp_video::host::Gate,
    udp_tap: Arc<crate::udp_video::host::VideoTap>,
    udp_video: Option<crate::udp_video::host::UdpVideoHost>,
    // Live mode: after a fallback to TCP, the next offer and how many were made, and the
    // schedule of the lane that fell back last (LAN or internet).
    udp_retry_at: Option<Instant>,
    udp_retries: usize,
    udp_backoff: &'static [Duration],
    // b27: the stream's kbps while the fast ABR drove it when the last internet live lane
    // stopped; the next live lane starts there.
    udp_restart_kbps: Option<(u32, u32)>,
    // M22: held while this connection's lane takes recovery points, so HEVC on NVIDIA is
    // encoded by the NV SDK driver (reference frame invalidation).
    #[cfg(all(windows, feature = "vram"))]
    udp_rfi_encoder: Option<scrap::vram::RfiEncoderWanted>,
    // Fork-only per-frame video feedback (M23, docs/UDP-VIDEO.md): the send time of each video
    // frame (also written by the split writer) and the estimator, once advertised.
    video_feedback_log: Arc<crate::video_feedback::host::SendLog>,
    video_feedback: Option<crate::video_feedback::host::ConnFeedback>,
    // b23: shared by this connection's live UDP lanes and its fast ABR estimator.
    lane_signal: Arc<crate::udp_video::host::LaneSignal>,
    // Harness: the live lane's log window count when the `VFB host` line was last taken (the
    // line follows the lane's 5 s clock while one is active), and TestDelay replies since then.
    vfb_lane_tick: Option<u64>,
    /// b30 `h`: the lane was held or in its resume grace on the last feedback second, and its
    /// resume count then (`video_feedback_second` skips the frame-loss verdict).
    vfb_hold_quiet: (bool, u64),
    vfb_tdelay_n: u32,
    // When the feedback window last rolled over (printed or not), so `tdelay_n` counts the replies
    // of the printed window only.
    vfb_win_at: std::time::Instant,
    // b30 `i` and `u` (B30-SPEC 1.3): lane input put in order with the TCP input; the receivers
    // of this connection's `LiveHooksB30` (registered with its first lane that offers caps); the
    // pairing of lane and TCP repair requests; the caps the current lane offered; the viewer's
    // last `gdr_ok` (a lane repair does not carry it).
    lane_input: super::lane_input::LaneInputState,
    lane_rx: Option<LaneRx>,
    lane_repairs: super::lane_input::LaneRepairDedupe,
    udp_offered_caps: u32,
    udp_gdr_ok: bool,
}

/// The connection's part of a split session's video writes, run by the writer task.
struct SplitHooks {
    id: i32,
    video_ack_required: bool,
    sends: Arc<super::latency_stats::SplitSends>,
    // Fast bitrate estimator (enable-fast-abr-shadow / enable-fast-abr), fed by the writer's
    // video writes.
    fast_abr: Option<Arc<super::video_qos::fast::ConnFastAbr>>,
    // Primary viewer rule: the connection's video queue count.
    video_gate: Option<Arc<super::video_qos::primary::VideoGate>>,
    udp_tap: Arc<crate::udp_video::host::VideoTap>,
    video_feedback_log: Arc<crate::video_feedback::host::SendLog>,
}

impl crate::session_io::WriterHooks for SplitHooks {
    fn video_dequeued(
        &mut self,
        msg: &Arc<Message>,
        queued_at: Instant,
    ) -> crate::udp_video::host::Route {
        // The UDP lane decides before the TCP write (one atomic load while no lane): a shadow
        // copy starts here, a live lane takes video frames off TCP.
        let route = self.udp_tap.route(msg, queued_at.into_std());
        self.video_feedback_log
            .record(msg, std::time::Instant::now(), !route.tcp);
        if route.tcp {
            // The fast estimator measures TCP writes only; a frame a live lane took has no
            // TCP write (the lane's feedback reaches the estimator through the M23 seam).
            if let Some(f) = self.fast_abr.as_ref() {
                f.on_dequeue(msg, queued_at.into());
            }
        } else {
            // The lane's frames count in the estimator's rate and frame count (no queue sample).
            if let Some(f) = self.fast_abr.as_ref() {
                f.on_lane(msg);
            }
            // Primary viewer rule: the frame stays queued until the lane releases it (the
            // live hooks' `fetched`), so a LAGGING connection on a lane is dropped to a key frame.
        }
        // As the loop's video branch: "fetched" at dequeue, unless the viewer acks frames. A
        // frame that went to a live lane is reported by the lane's sender (send window).
        if !self.video_ack_required && route.tcp {
            if let Some(message::Union::VideoFrame(vf)) = &msg.union {
                video_service::notify_video_frame_fetched(
                    vf.display as usize,
                    self.id,
                    Some(queued_at.into()),
                );
            }
        }
        route
    }

    fn pace_ref_kbps(&self) -> u32 {
        super::video_qos::stream_kbps()
    }

    // b23, paced write: the estimator does not read the expected pacing time as a stall or a
    // queue, and the frame's send time is its last chunk's.
    fn video_pace(&mut self, expected: Duration) {
        if let Some(f) = self.fast_abr.as_ref() {
            f.on_pace(expected);
        }
    }

    fn video_paced(&mut self, msg: &Message, waited: Duration, last: std::time::Instant) {
        self.video_feedback_log.restamp(msg, last);
        if let Some(f) = self.fast_abr.as_ref() {
            f.on_paced(waited);
        }
    }

    fn video_sent(&mut self, msg: &Message, send: Duration) {
        on_video_written(self.video_gate.as_ref(), msg);
        if let Some(f) = self.fast_abr.as_ref() {
            f.on_sent(msg);
        }
        super::latency_stats::on_video_send(msg, send);
        self.sends.push(send);
    }

    fn writer_exited(&mut self) {
        // The capture loop waits for this connection's fetch of every frame; it must not wait
        // for a writer that is gone.
        video_service::notify_video_frame_fetched_by_conn_id(self.id, None);
    }
}

async fn recv_video(
    rx: &mut Option<crate::session_io::VideoRx>,
) -> Option<crate::session_io::VideoItem> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// b30: the receiving ends of a connection's `LiveHooksB30` (lane input and lane repairs, sent
/// by its lanes' receive threads).
struct LaneRx {
    input: mpsc::UnboundedReceiver<crate::udp_video::host::LaneInputBatch>,
    repair: mpsc::UnboundedReceiver<crate::udp_video::host::LaneRepair>,
}

enum LaneEvent {
    Input(crate::udp_video::host::LaneInputBatch),
    Repair(crate::udp_video::host::LaneRepair),
}

impl LaneRx {
    /// Drops what is queued (the lane stopped: the viewer replays unacked input on TCP, and a
    /// repair of the old lane's frames must not reach the next lane).
    fn drain(&mut self) -> (usize, usize) {
        let (mut inputs, mut repairs) = (0, 0);
        while self.input.try_recv().is_ok() {
            inputs += 1;
        }
        while self.repair.try_recv().is_ok() {
            repairs += 1;
        }
        (inputs, repairs)
    }
}

async fn recv_lane(rx: &mut Option<LaneRx>) -> LaneEvent {
    match rx {
        Some(rx) => tokio::select! {
            Some(b) = rx.input.recv() => LaneEvent::Input(b),
            Some(r) = rx.repair.recv() => LaneEvent::Repair(r),
            else => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

async fn wait_writer(
    writer: &mut Option<crate::session_io::WriterHandle>,
) -> Result<Result<(), String>, tokio::task::JoinError> {
    match writer {
        Some(w) => w.await,
        None => std::future::pending().await,
    }
}

async fn wait_room(shared: &Option<Arc<crate::session_io::Shared>>) {
    match shared {
        Some(s) => s.room().await,
        None => std::future::pending().await,
    }
}

// Closes that the user or the connection manager asked for: not held against split. Empty:
// `on_message` ended the session without `on_close` (the viewer picked another Windows
// session); transport and writer failures always set a reason.
fn is_user_close(reason: &str) -> bool {
    matches!(
        reason,
        ""
            | "Peer close"
            | "switch sides"
            | "connection manager"
            | "connection manager window closed"
            | "web console"
            | "auto disconnect"
            | "stop service"
    )
}

impl ConnInner {
    pub fn new(id: i32, tx: Option<Sender>, tx_video: Option<Sender>) -> Self {
        Self {
            id,
            tx,
            tx_video,
            video_gate: None,
            first_video_at: Default::default(),
        }
    }

    // Primary viewer rule: input the host takes from this connection's viewer.
    #[inline]
    fn on_input(&self) {
        if let Some(gate) = self.video_gate.as_ref() {
            gate.on_input();
        }
    }

    // A video frame left this connection's queue (written).
    #[inline]
    fn on_video_written(&self, msg: &Message) {
        on_video_written(self.video_gate.as_ref(), msg);
    }
}

/// A live UDP lane lost frames of `display`: a LAGGING connection is dropped to the primary
/// viewer rule's lag key (at most one per `LAG_KEY_INTERVAL`); otherwise the display's capture
/// loop gets `OPTION_LANE_KEY`, a forced key frame that never counts as a viewer's refresh.
fn request_lane_key(
    server: &super::ServerPtrWeak,
    source: VideoSource,
    gate: Option<&Arc<super::video_qos::primary::VideoGate>>,
    display: usize,
) {
    if gate.is_some_and(|g| g.drop_to_key(display)) {
        return;
    }
    if let Some(s) = server.upgrade() {
        if let Ok(s) = s.read() {
            s.set_video_service_opt(
                Some((source, display)),
                video_service::OPTION_LANE_KEY,
                super::service::SERVICE_OPTION_VALUE_TRUE,
            );
        }
    }
}

/// b23 GDR: as `request_lane_key`, with `wave` the capture loop gets `OPTION_LANE_WAVE` (an
/// intra-refresh wave, or a key frame where it cannot). The primary viewer rule's lag key stays
/// a key frame: a lagging connection drops the wave's frames.
fn request_lane_key_or_wave(
    server: &super::ServerPtrWeak,
    source: VideoSource,
    gate: Option<&Arc<super::video_qos::primary::VideoGate>>,
    display: usize,
    wave: bool,
) {
    if !wave {
        return request_lane_key(server, source, gate, display);
    }
    if gate.is_some_and(|g| g.drop_to_key(display)) {
        return;
    }
    if let Some(s) = server.upgrade() {
        if let Ok(s) = s.read() {
            s.set_video_service_opt(
                Some((source, display)),
                video_service::OPTION_LANE_WAVE,
                super::service::SERVICE_OPTION_VALUE_TRUE,
            );
        }
    }
}

#[inline]
fn on_video_written(
    gate: Option<&Arc<super::video_qos::primary::VideoGate>>,
    msg: &Message,
) {
    if let Some(gate) = gate {
        if let Some(display) = super::video_qos::primary::video_display(msg) {
            gate.on_written(display);
        }
    }
}

impl Subscriber for ConnInner {
    #[inline]
    fn id(&self) -> i32 {
        self.id
    }

    #[inline]
    fn send(&mut self, msg: Arc<Message>) {
        // Send SwitchDisplay on the same channel as VideoFrame to avoid send order problems.
        let tx_by_video = match &msg.union {
            Some(message::Union::VideoFrame(_)) => true,
            Some(message::Union::Misc(misc)) => match &misc.union {
                Some(misc::Union::SwitchDisplay(_)) => true,
                _ => false,
            },
            _ => false,
        };
        if tx_by_video {
            if let (Some(gate), Some(display)) = (
                self.video_gate.as_ref(),
                super::video_qos::primary::video_display(&msg),
            ) {
                // Primary viewer rule: a lagging connection's frames are dropped to a key frame.
                if !gate.on_enqueue(display, || super::video_qos::primary::is_key(&msg)) {
                    // Never queued: the capture loop must not wait for its fetch.
                    video_service::notify_video_frame_fetched(display, self.id, None);
                    return;
                }
            }
        }
        if tx_by_video
            && self.tx_video.is_some()
            && self.first_video_at.get().is_none()
            && matches!(&msg.union, Some(message::Union::VideoFrame(_)))
        {
            let _ = self.first_video_at.set(Instant::now());
        }
        let tx = if tx_by_video {
            self.tx_video.as_mut()
        } else {
            self.tx.as_mut()
        };
        tx.map(|tx| {
            allow_err!(tx.send((Instant::now(), msg)));
        });
    }
}

const TEST_DELAY_TIMEOUT: Duration = Duration::from_secs(1);
const SEC30: Duration = Duration::from_secs(30);
const H1: Duration = Duration::from_secs(3600);
const MILLI1: Duration = Duration::from_millis(1);
const SEND_TIMEOUT_VIDEO: u64 = 12_000;
const SEND_TIMEOUT_OTHER: u64 = SEND_TIMEOUT_VIDEO * 10;
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether the DRM backend can serve a Wayland login screen here.
///
/// A cold cache probes off-thread; admission still requires a definitive `Available` verdict.
#[cfg(all(target_os = "linux", feature = "drm"))]
fn drm_can_serve_login_screen() -> bool {
    super::drm_capturer::availability_cached() == super::drm_capturer::Availability::Available
}

/// Without the feature nothing can capture a Wayland greeter, so the refusal stands.
#[cfg(all(target_os = "linux", not(feature = "drm")))]
fn drm_can_serve_login_screen() -> bool {
    false
}

impl Connection<'_> {
    pub async fn start(
        addr: SocketAddr,
        stream: super::Stream,
        id: i32,
        server: super::ServerPtrWeak,
        meta: super::ConnectionMeta,
        unauthorized: UnauthorizedID,
        transport: super::TransportKind,
    ) {
        // Read off the bare stream before it becomes the session stream (which may be split).
        let udp_gate = udp_video_gate(transport, stream.is_secured(), stream.local_addr(), addr);
        let secured = stream.is_secured();
        let mut io = crate::session_io::SessionIo::new(stream);
        // The admission place stays held while the transport drains, unless a newer
        // connection needs it.
        let (close_timeout, unauthorized) = Self::_start(
            addr,
            SessionStream {
                io: &mut io,
                secured,
            },
            id,
            server,
            meta,
            unauthorized,
            transport,
            udp_gate,
        )
        .await;
        if let Some(timeout) = close_timeout {
            // Only the transport is needed here. Session cleanup must not wait for the peer.
            tokio::select! {
                _ = wait_for_session_close(&mut io, timeout) => {}
                _ = unauthorized_evicted(&unauthorized) => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn _start(
        addr: SocketAddr,
        stream: SessionStream<'_>,
        id: i32,
        server: super::ServerPtrWeak,
        meta: super::ConnectionMeta,
        unauthorized: UnauthorizedID,
        transport: super::TransportKind,
        udp_gate: crate::udp_video::host::Gate,
    ) -> (Option<Duration>, Option<UnauthorizedID>) {
        let super::ConnectionMeta {
            control_permissions,
            controlled_context,
            is_kcp,
        } = meta;
        // Android is not supported yet, so we always set control_permissions to None.
        #[cfg(target_os = "android")]
        let control_permissions = None;
        let _raii_id = raii::ConnectionID::new(id);
        let _raii_control_permissions_id =
            raii::ControlPermissionsID::new(id, &control_permissions);
        let salt = Config::get_effective_permanent_password_salt();
        let hash = Hash {
            salt,
            challenge: Config::get_auto_password(6),
            ..Default::default()
        };
        let (tx_from_cm_holder, mut rx_from_cm) = mpsc::unbounded_channel::<ipc::Data>();
        // holding tx_from_cm_holder to avoid cpu burning of rx_from_cm.recv when all sender closed
        let tx_from_cm = tx_from_cm_holder.clone();
        let (tx_to_cm, rx_to_cm) = mpsc::unbounded_channel::<ipc::Data>();
        let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Arc<Message>)>();
        let (tx_video, rx_video) = mpsc::unbounded_channel::<(Instant, Arc<Message>)>();
        // Moves into the writer task when the session stream is split.
        let mut rx_video = Some(rx_video);
        let (tx_input, _rx_input) = std_mpsc::channel();
        let (tx_from_authed, mut rx_from_authed) = mpsc::unbounded_channel::<ipc::Data>();
        let mut hbbs_rx = crate::hbbs_http::sync::signal_receiver();
        let (tx_post_seq, rx_post_seq) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            Self::post_seq_loop(rx_post_seq).await;
        });

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let tx_cloned = tx.clone();
        let mut conn = Connection {
            inner: ConnInner {
                id,
                tx: Some(tx),
                tx_video: Some(tx_video),
                video_gate: Some(super::video_qos::primary::register(id)),
                first_video_at: Default::default(),
            },
            require_2fa: crate::auth_2fa::get_2fa(None),
            awaiting_2fa: false,
            trusted_device: None,
            // Defer display enumeration until login succeeds. Monitor login replaces this
            // with the primary index returned with the refreshed display snapshot.
            display_idx: 0,
            #[cfg(windows)]
            headless_switched: false,
            #[cfg(windows)]
            viewer_vd_idx: None,
            stream,
            server,
            hash,
            read_jobs: Vec::new(),
            timer: crate::rustdesk_interval(time::interval(SEC30)),
            file_timer: crate::rustdesk_interval(time::interval(SEC30)),
            file_transfer: None,
            view_camera: false,
            terminal: false,
            port_forward_socket: None,
            port_forward_mux: None,
            port_forward_address: "".to_owned(),
            tx_to_cm,
            authorized: false,
            authorized_at: None,
            unauthorized_id: Some(unauthorized),
            keyboard: Self::permission(keys::OPTION_ENABLE_KEYBOARD, &control_permissions),
            clipboard: Self::permission(keys::OPTION_ENABLE_CLIPBOARD, &control_permissions),
            audio: Self::permission(keys::OPTION_ENABLE_AUDIO, &control_permissions),
            // to-do: make sure is the option correct here
            file: Self::permission(keys::OPTION_ENABLE_FILE_TRANSFER, &control_permissions),
            restart: Self::permission(keys::OPTION_ENABLE_REMOTE_RESTART, &control_permissions),
            recording: Self::permission(keys::OPTION_ENABLE_RECORD_SESSION, &control_permissions),
            block_input: Self::permission(keys::OPTION_ENABLE_BLOCK_INPUT, &control_permissions),
            privacy_mode: Self::permission(keys::OPTION_ENABLE_PRIVACY_MODE, &control_permissions),
            #[cfg(windows)]
            privacy_preparation: None,
            control_permissions,
            last_test_delay: None,
            network_delay: 0,
            lock_after_session_end: false,
            show_remote_cursor: false,
            follow_remote_cursor: false,
            follow_remote_window: false,
            multi_ui_session: false,
            ip: "".to_owned(),
            disable_audio: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            enable_file_transfer: false,
            disable_clipboard: false,
            disable_keyboard: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            show_my_cursor: false,
            #[cfg(windows)]
            text_focus_announced: false,
            tx_input,
            video_ack_required: false,
            server_audit_conn: "".to_owned(),
            server_audit_file: "".to_owned(),
            controlled_context,
            lr: Default::default(),
            login_scope: None,
            peer_argb: 0u32,
            session_last_recv_time: None,
            chat_unanswered: false,
            file_transferred: false,
            #[cfg(windows)]
            portable: Default::default(),
            from_switch: false,
            audio_sender: None,
            voice_call_request_timestamp: None,
            voice_calling: false,
            microphone_route: None,
            microphone_id: None,
            microphone_sender: None,
            options_in_login: None,
            #[cfg(not(any(target_os = "ios")))]
            pressed_modifiers: Default::default(),
            closed: false,
            sent_final_message: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            start_cm_ipc_para: Some(StartCmIpcPara {
                rx_to_cm,
                tx_from_cm,
            }),
            auto_disconnect_timer: None,
            authed_conn_id: None,
            file_remove_log_control: FileRemoveLogControl::new(id),
            last_supported_encoding: None,
            services_subed: false,
            delayed_read_dir: None,
            #[cfg(target_os = "macos")]
            retina: Retina::default(),
            tx_from_authed,
            printer_data: Vec::new(),
            tx_post_seq,
            cm_read_job_ids: HashSet::new(),
            terminal_service_id: "".to_owned(),
            terminal_persistent: false,
            scope_violation_messages: HashSet::new(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            terminal_user_token: None,
            terminal_generic_service: None,
            conn_audit_primary_auth: ConnAuditPrimaryAuth::None,
            conn_audit_two_factor: ConnAuditTwoFactor::None,
            close_reason: String::new(),
            udp_gate,
            udp_tap: Default::default(),
            udp_video: None,
            udp_retry_at: None,
            udp_retries: 0,
            udp_backoff: &crate::udp_video::host::RETRY_BACKOFF,
            udp_restart_kbps: None,
            #[cfg(all(windows, feature = "vram"))]
            udp_rfi_encoder: None,
            video_feedback_log: Default::default(),
            video_feedback: None,
            lane_signal: Default::default(),
            vfb_lane_tick: None,
            vfb_hold_quiet: (false, 0),
            vfb_tdelay_n: 0,
            vfb_win_at: std::time::Instant::now(),
            lane_input: super::lane_input::LaneInputState::new(),
            lane_rx: None,
            lane_repairs: Default::default(),
            udp_offered_caps: 0,
            udp_gdr_ok: false,
        };
        // Game mode: check for the virtual pad driver now, so Features.gamepad is known by the
        // time the PeerInfo is built (see gamepad.rs).
        #[cfg(windows)]
        super::gamepad::prime();
        let addr = hbb_common::try_into_v4(addr);
        if !conn.on_open(addr).await {
            conn.closed = true;
            // sleep to ensure msg got received.
            sleep(1.).await;
            return (None, None);
        }
        #[cfg(target_os = "android")]
        start_channel(rx_to_cm, tx_from_cm);
        #[cfg(target_os = "android")]
        conn.send_permission(Permission::Keyboard, conn.keyboard)
            .await;
        #[cfg(not(target_os = "android"))]
        if !conn.keyboard {
            conn.send_permission(Permission::Keyboard, false).await;
        }
        if !conn.clipboard {
            conn.send_permission(Permission::Clipboard, false).await;
        }
        if !conn.audio {
            conn.send_permission(Permission::Audio, false).await;
        }
        if !conn.file {
            conn.send_permission(Permission::File, false).await;
        }
        if !conn.restart {
            conn.send_permission(Permission::Restart, false).await;
        }
        if !conn.recording {
            conn.send_permission(Permission::Recording, false).await;
        }
        if !conn.block_input {
            conn.send_permission(Permission::BlockInput, false).await;
        }
        if !conn.privacy_mode {
            conn.send_permission(Permission::PrivacyMode, false).await;
        }
        let mut test_delay_timer =
            crate::rustdesk_interval(time::interval_at(Instant::now(), TEST_DELAY_TIMEOUT));
        let mut last_recv_time = Instant::now();
        let started = Instant::now();

        // The connection type is not known until the login request arrives;
        // `on_message` picks the type-specific timeout then.
        conn.stream.set_send_timeout(SEND_TIMEOUT_VIDEO);

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        std::thread::spawn(move || Self::handle_input(_rx_input, tx_cloned));
        let mut second_timer = crate::rustdesk_interval(time::interval(Duration::from_secs(1)));
        let mut conn_stats = super::latency_stats::ConnStats::new(id, transport.label());
        // The session socket handle (TCP meter, SO_SNDBUF), when an accepted path made one.
        #[cfg(windows)]
        let host_socket = {
            let taken = crate::platform::windows_qos::take_host_socket(addr);
            if crate::platform::windows_qos::socket_options_on() {
                match &taken {
                    Ok(s) => log::info!(
                        "TCPMETER host conn={} meter={} ver={} lan={}",
                        id,
                        if s.is_metered() { "yes" } else { "no" },
                        s.version()
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "-".to_owned()),
                        s.is_lan()
                    ),
                    Err(why) => log::info!(
                        "TCPMETER host conn={} meter=no why={} via={}",
                        id,
                        why,
                        transport.label()
                    ),
                }
            }
            taken.ok()
        };
        #[cfg(windows)]
        if let Some(s) = host_socket.as_ref().filter(|s| s.is_metered()) {
            conn_stats.set_tcp(s.clone());
        }
        // Split session stream: the writer task, what the loop shares with it, and whether it
        // failed in a way that always counts against split (panic, hang).
        let mut writer: Option<crate::session_io::WriterHandle> = None;
        let mut writer_shared: Option<Arc<crate::session_io::Shared>> = None;
        let mut split_failure = false;
        let mut post_auth_done = false;
        // Fast bitrate estimator: shadow mode logs only (roadmap M15); live, with
        // enable-fast-abr=Y, it sets the bitrate (roadmap M16).
        let mut fast_abr: Option<Arc<super::video_qos::fast::ConnFastAbr>> = None;

        #[cfg(feature = "unix-file-copy-paste")]
        let rx_clip_holder;
        let mut rx_clip;
        let _tx_clip: mpsc::UnboundedSender<i32>;
        #[cfg(feature = "unix-file-copy-paste")]
        {
            rx_clip_holder = (
                clipboard::get_rx_cliprdr_server(id),
                crate::SimpleCallOnReturn {
                    b: true,
                    f: Box::new(move || {
                        clipboard::remove_channel_by_conn_id(id);
                    }),
                },
            );
            rx_clip = rx_clip_holder.0.lock().await;
        }
        #[cfg(not(feature = "unix-file-copy-paste"))]
        {
            (_tx_clip, rx_clip) = mpsc::unbounded_channel::<i32>();
        }

        let mut manual_disconnect = false;
        loop {
            // Ends the busy time of the branch that ran last (also after its `continue`).
            conn_stats.end();
            // Once, when the connection has just been authorized: the per-session socket
            // settings and the split, for remote control and camera view only.
            if !post_auth_done && conn.authorized {
                post_auth_done = true;
                if conn.is_authed_remote_conn() || conn.is_authed_view_camera_conn() {
                    #[cfg(windows)]
                    Self::apply_video_sndbuf(id, host_socket.as_ref());
                    if super::video_qos::fast::enabled() {
                        let f = super::video_qos::fast::ConnFastAbr::new(id, conn.video_ack_required);
                        f.set_lane_signal(conn.lane_signal.clone());
                        #[cfg(windows)]
                        if let Some(s) = host_socket.as_ref().filter(|s| s.is_metered()) {
                            f.set_tcp(s.clone());
                        }
                        // The seam from per-frame feedback (M23): the viewer's batches also
                        // feed this estimator (queueing delay, delivered rate, UDP loss).
                        if let Some(fb) = conn.video_feedback.as_mut() {
                            fb.sinks
                                .push(Box::new(super::video_qos::fast::FastAbrSink(f.clone())));
                        }
                        fast_abr = Some(f);
                    }
                    if conn.port_forward_socket.is_none() && crate::session_io::split_allowed() {
                        if let Some(video) = rx_video.take() {
                            let sends = Arc::new(super::latency_stats::SplitSends::default());
                            let hooks = Box::new(SplitHooks {
                                id,
                                video_ack_required: conn.video_ack_required,
                                sends: sends.clone(),
                                fast_abr: fast_abr.clone(),
                                video_gate: conn.inner.video_gate.clone(),
                                udp_tap: conn.udp_tap.clone(),
                                video_feedback_log: conn.video_feedback_log.clone(),
                            });
                            match conn.stream.split(video, hooks) {
                                Ok(handle) => {
                                    writer = Some(handle);
                                    writer_shared = conn.stream.shared();
                                    // b23 (`tcp-video-pace`): an internet viewer over TCP (KCP
                                    // has its own send window).
                                    let kcp = matches!(
                                        transport,
                                        super::TransportKind::KcpUdp
                                            | super::TransportKind::KcpIpv6
                                    );
                                    if !kcp
                                        && conn.authed_conn_id.as_ref().is_some_and(|a| a.is_wan())
                                    {
                                        conn.stream.allow_video_pace(id);
                                    }
                                    if let Some(shared) = writer_shared.clone() {
                                        conn_stats.set_split(sends, shared);
                                    }
                                    log::info!(
                                        "SPLIT host conn={} via={} carried={}",
                                        id,
                                        transport.label(),
                                        conn.stream.carried_frames()
                                    );
                                }
                                Err((video, why)) => {
                                    rx_video = Some(video);
                                    log::info!("SPLIT host conn={} stays whole: {}", id, why);
                                }
                            }
                        }
                    }
                }
                if conn.is_authed_remote_conn() {
                    conn.udp_video_offer().await;
                }
            }
            tokio::select! {
                // biased; // video has higher priority // causing test_delay_timer failed while transferring big file

                // Both end an unauthorized connection at once, not on the next timer tick:
                // told to go to make room, or past the grace for its authorization. Neither
                // fires once the connection has authorized.
                _ = unauthorized_evicted(&conn.unauthorized_id) => {
                    conn.on_close("Timeout", true).await;
                    break;
                }
                _ = login_deadline(conn.authorized, started) => {
                    conn.on_close("Timeout", true).await;
                    break;
                }
                // Split: the writer ended (write error, send timeout, panic). It never ends on
                // its own otherwise, so the session ends with it.
                res = wait_writer(&mut writer), if writer.is_some() => {
                    conn_stats.begin("writer");
                    writer = None;
                    let why = match res {
                        Ok(Ok(())) => "ended".to_owned(),
                        Ok(Err(e)) => e,
                        Err(e) => {
                            split_failure |= e.is_panic();
                            e.to_string()
                        }
                    };
                    conn.on_close(&why, false).await;
                    break;
                }
                // Split: reading or file reads are paused until the writer drains its queues.
                _ = wait_room(&writer_shared), if conn.stream.is_split()
                    && (!conn.stream.read_allowed()
                        || (!conn.stream.bulk_has_room() && !conn.read_jobs.is_empty())) => {}
                Some(data) = rx_from_cm.recv() => {
                    conn_stats.begin("cm");
                    match data {
                        ipc::Data::Authorize => {
                            conn.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::Click);
                            conn.trusted_device = None;
                            conn.require_2fa.take();
                            if !conn.send_logon_response_and_keep_alive().await {
                                break;
                            }
                            if conn.port_forward_socket.is_some() {
                                break;
                            }
                        }
                        ipc::Data::Close => {
                            conn.chat_unanswered = false; // seen
                            conn.file_transferred = false; //seen
                            manual_disconnect = true;
                            conn.send_close_reason_no_retry("").await;
                            conn.on_close("connection manager", true).await;
                            break;
                        }
                        // The connection manager's window went away rather than a person
                        // disconnecting this peer. End the session exactly as above, but do not
                        // send the manual close reason: it is the one thing that stops the peer
                        // from retrying, and on a logout the retry is the whole point - it is
                        // what puts the peer back on the login screen a moment later.
                        #[cfg(target_os = "linux")]
                        ipc::Data::CmWindowClosed => {
                            conn.chat_unanswered = false; // seen
                            conn.file_transferred = false; //seen
                            conn.on_close("connection manager window closed", true).await;
                            break;
                        }
                        ipc::Data::CmErr(e) => {
                            if e != "expected" {
                                // cm closed before connection
                                conn.on_close(&format!("connection manager error: {}", e), false).await;
                                break;
                            }
                        }
                        ipc::Data::ChatMessage{text} => {
                            let mut misc = Misc::new();
                            misc.set_chat_message(ChatMessage {
                                text,
                                ..Default::default()
                            });
                            let mut msg_out = Message::new();
                            msg_out.set_misc(misc);
                            conn.send(msg_out).await;
                            conn.chat_unanswered = false;
                        }
                        ipc::Data::SwitchPermission{name, enabled} => {
                            log::info!("Change permission {} -> {}", name, enabled);
                            // Android broadcasts these to every connection; only remote sessions use them.
                            if (&name == "keyboard" || &name == "clipboard") && !conn.is_remote() {
                                continue;
                            }
                            if &name == "keyboard" {
                                conn.keyboard = enabled;
                                #[cfg(windows)]
                                if !conn.peer_keyboard_enabled() {
                                    // No longer in control of the mouse (see cursor_hider.rs).
                                    super::cursor_hider::release(conn.inner.id());
                                    // Nor of its virtual pad (see gamepad.rs).
                                    super::gamepad::release(conn.inner.id(), "permission");
                                }
                                conn.send_permission(Permission::Keyboard, enabled).await;
                                // Until authorized, only record the value; try_sub_monitor_services subscribes from it.
                                if let Some(s) = conn.server.upgrade().filter(|_| conn.authorized) {
                                    s.write().unwrap().subscribe(
                                        super::clipboard_service::NAME,
                                        conn.inner.clone(), conn.can_sub_clipboard_service());
                                    #[cfg(feature = "unix-file-copy-paste")]
                                    s.write().unwrap().subscribe(
                                        super::clipboard_service::FILE_NAME,
                                        conn.inner.clone(),
                                        conn.can_sub_file_clipboard_service(),
                                    );
                                    s.write().unwrap().subscribe(
                                        NAME_CURSOR,
                                        conn.inner.clone(), enabled || conn.show_remote_cursor);
                                }
                            } else if &name == "clipboard" {
                                conn.clipboard = enabled;
                                conn.send_permission(Permission::Clipboard, enabled).await;
                                if let Some(s) = conn.server.upgrade().filter(|_| conn.authorized) {
                                    s.write().unwrap().subscribe(
                                        super::clipboard_service::NAME,
                                        conn.inner.clone(), conn.can_sub_clipboard_service());
                                }
                            } else if &name == "audio" {
                                conn.audio = enabled;
                                if !enabled && conn.microphone_route.is_some() {
                                    conn.stop_microphone_forwarding("Audio permission revoked").await;
                                }
                                conn.send_permission(Permission::Audio, enabled).await;
                                if conn.authorized {
                                    if let Some(s) = conn.server.upgrade() {
                                        if conn.is_authed_view_camera_conn() {
                                            if conn.voice_calling || !conn.audio_enabled() {
                                                s.write().unwrap().subscribe(
                                                    super::audio_service::NAME,
                                                    conn.inner.clone(), conn.audio_enabled());
                                            }
                                        } else {
                                            s.write().unwrap().subscribe(
                                                super::audio_service::NAME,
                                                conn.inner.clone(), conn.audio_enabled());
                                        }
                                    }
                                }
                            } else if &name == "file" {
                                conn.file = enabled;
                                conn.send_permission(Permission::File, enabled).await;
                                #[cfg(feature = "unix-file-copy-paste")]
                                if !enabled {
                                    conn.try_empty_file_clipboard();
                                }
                                #[cfg(feature = "unix-file-copy-paste")]
                                if let Some(s) = conn.server.upgrade().filter(|_| conn.authorized) {
                                    s.write().unwrap().subscribe(
                                        super::clipboard_service::FILE_NAME,
                                        conn.inner.clone(),
                                        conn.can_sub_file_clipboard_service(),
                                    );
                                }
                            } else if &name == "restart" {
                                conn.restart = enabled;
                                conn.send_permission(Permission::Restart, enabled).await;
                            } else if &name == "recording" {
                                conn.recording = enabled;
                                conn.send_permission(Permission::Recording, enabled).await;
                            } else if &name == "block_input" {
                                conn.block_input = enabled;
                                conn.send_permission(Permission::BlockInput, enabled).await;
                            } else if &name == "privacy_mode" {
                                #[cfg(windows)]
                                if !enabled {
                                    conn.privacy_preparation = None;
                                }
                                // Keep permission state and runtime state consistent:
                                // when revoking the permission, try to leave privacy mode first.
                                // Otherwise we could end up in an inconsistent state where
                                // permission looks disabled while privacy mode is still active.
                                if !enabled && privacy_mode::is_in_privacy_mode() {
                                    if let Some(conn_id) = privacy_mode::get_privacy_mode_conn_id() {
                                        if conn_id == conn.inner.id() {
                                            let impl_key =
                                                privacy_mode::get_cur_impl_key().unwrap_or_default();
                                            let turn_off_res =
                                                privacy_mode::turn_off_privacy(conn_id, None);
                                            match turn_off_res {
                                                Some(Ok(_)) => {
                                                    let msg_out = crate::common::make_privacy_mode_msg(
                                                        back_notification::PrivacyModeState::PrvOffByPeer,
                                                        impl_key.clone(),
                                                    );
                                                    conn.send(msg_out).await;
                                                }
                                                _ => {
                                                    let msg_out = Self::turn_off_privacy_result_to_msg(
                                                        turn_off_res,
                                                        impl_key,
                                                    );
                                                    conn.send(msg_out).await;
                                                    // Turn-off failed, so revert CM's optimistic toggle
                                                    // and keep the previous permission value.
                                                    conn.send_to_cm(ipc::Data::SwitchPermission {
                                                        name: "privacy_mode".to_owned(),
                                                        enabled: conn.privacy_mode,
                                                    });
                                                    continue;
                                                }
                                            }
                                        }
                                    }
                                }
                                conn.privacy_mode = enabled;
                                conn.send_permission(Permission::PrivacyMode, enabled).await;
                            }
                        }
                        ipc::Data::RawMessage(bytes) => {
                            // Bulk when split.
                            allow_err!(conn.stream.send_raw(bytes).await);
                        }
                        #[cfg(target_os = "windows")]
                        ipc::Data::ClipboardFile(clip) => {
                            if !conn.is_remote() {
                                continue;
                            }
                            // The CM can send MonitorReady before this connection is authorized.
                            if !conn.authorized {
                                log::debug!("Discarding file clipboard message before authorization");
                                continue;
                            }
                            match clip {
                                clipboard::ClipboardFile::Files { files } => {
                                    let files = files.into_iter().map(|(f, s)| {
                                        (f, s as i64)
                                    }).collect::<Vec<_>>();
                                    conn.post_file_audit(
                                        FileAuditType::RemoteSend,
                                        "",
                                        files,
                                        json!({}),
                                    );
                                }
                                _ => {
                                    let clip = crate::clipboard_file::clear_file_size_flags_for_old_peer(
                                        clip,
                                        hbb_common::get_version_number(&conn.lr.version),
                                    );
                                    allow_err!(conn.stream.send_bulk(&clip_2_msg(clip)).await);
                                }
                            }
                        }
                        ipc::Data::PrivacyModeState((_, state, impl_key)) => {
                            #[cfg(windows)]
                            conn.privacy_preparation.take();
                            let msg_out = match state {
                                privacy_mode::PrivacyModeState::OffSucceeded => {
                                    crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffSucceeded,
                                        impl_key,
                                    )
                                }
                                privacy_mode::PrivacyModeState::OffByPeer => {
                                    crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffByPeer,
                                        impl_key,
                                    )
                                }
                                privacy_mode::PrivacyModeState::OffUnknown => {
                                     crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffUnknown,
                                        impl_key,
                                    )
                                }
                            };
                            conn.send(msg_out).await;
                        }
                        #[cfg(windows)]
                        ipc::Data::DataPortableService(ipc::DataPortableService::RequestStart) => {
                            if let Err(e) = portable_client::start_portable_service(portable_client::StartPara::Direct) {
                                log::error!("Failed to start portable service from cm: {:?}", e);
                            }
                        }
                        #[cfg(feature = "flutter")]
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        ipc::Data::SwitchSidesBack => {
                            let mut misc = Misc::new();
                            misc.set_switch_back(SwitchBack::default());
                            let mut msg = Message::new();
                            msg.set_misc(misc);
                            conn.send(msg).await;
                        }
                        ipc::Data::VoiceCallResponse(accepted) => {
                            conn.handle_voice_call(accepted).await;
                        }
                        ipc::Data::CloseVoiceCall(_reason) => {
                            log::debug!("Close the voice call from the ipc.");
                            conn.close_voice_call().await;
                            // Notify the peer that we closed the voice call.
                            let msg = new_voice_call_request(false);
                            conn.send(msg).await;
                        }
                        ipc::Data::ReadJobInitResult { id, file_num, include_hidden, conn_id, result } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_read_job_init_result(id, file_num, include_hidden, result).await;
                            }
                        }
                        ipc::Data::FileBlockFromCM { id, file_num, data, compressed, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_block_from_cm(id, file_num, data, compressed).await;
                                // Cancelled jobs also release their outstanding slots.
                                conn.send_to_cm(ipc::Data::FileBlockConsumed);
                            }
                        }
                        ipc::Data::FileReadDone { id, file_num, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_read_done(id, file_num).await;
                            }
                        }
                        ipc::Data::FileReadError { id, file_num, err, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_read_error(id, file_num, err).await;
                            }
                        }
                        ipc::Data::FileDigestFromCM { id, file_num, last_modified, file_size, is_resume, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_digest_from_cm(id, file_num, last_modified, file_size, is_resume).await;
                            }
                        }
                        ipc::Data::AllFilesResult { id, conn_id, path, result } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_all_files_result(id, path, result).await;
                            }
                        }
                        _ => {}
                    }
                },
                res = conn.stream.next(), if conn.stream.read_allowed() => {
                    conn_stats.begin("read");
                    if let Some(res) = res {
                        match res {
                            Err(err) => {
                                conn.on_close(&err.to_string(), true).await;
                                break;
                            },
                            Ok(bytes) => {
                                last_recv_time = Instant::now();
                                conn.session_last_recv_time.as_mut().map(|t| *t.lock().unwrap() = Instant::now());
                                if let Ok(msg_in) = Message::parse_from_bytes(&bytes) {
                                    conn_stats.on_message(&msg_in);
                                    // b25: the TestDelay echo the delay indicator shows.
                                    let td_echo = conn.last_test_delay.is_some()
                                        && matches!(&msg_in.union, Some(message::Union::TestDelay(t)) if !t.from_client);
                                    if !conn.on_message(msg_in).await {
                                        break;
                                    }
                                    if td_echo && conn.last_test_delay.is_none() {
                                        conn_stats.on_test_delay(conn.network_delay);
                                    }
                                    if conn.port_forward_socket.is_some() && conn.authorized {
                                        log::info!("Port forward, last_test_delay is none: {}", conn.last_test_delay.is_none());
                                        // Avoid TestDelay reply injection into rdp data stream
                                        if conn.last_test_delay.is_none() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        conn.on_close("Reset by the peer", true).await;
                        break;
                    }
                },
                _ = conn.file_timer.tick(), if conn.stream.bulk_has_room() => {
                    conn_stats.begin("file");
                    if !conn.read_jobs.is_empty() {
                        conn.send_to_cm(ipc::Data::FileTransferLog(("transfer".to_string(), fs::serialize_transfer_jobs(&conn.read_jobs))));
                        match conn.handle_read_jobs().await {
                            Ok(log) => {
                                if !log.is_empty() {
                                    conn.send_to_cm(ipc::Data::FileTransferLog(("transfer".to_string(), log)));
                                }
                            }
                            Err(err) =>  {
                                conn.on_close(&err.to_string(), false).await;
                                break;
                            }
                        }
                    } else {
                        conn.file_timer = crate::rustdesk_interval(time::interval_at(Instant::now() + SEC30, SEC30));
                    }
                }
                Ok(conns) = hbbs_rx.recv() => {
                    conn_stats.begin("hbbs");
                    if conns.contains(&id) {
                        manual_disconnect = true;
                        conn.send_close_reason_no_retry("Closed manually by web console").await;
                        conn.on_close("web console", true).await;
                        break;
                    }
                }
                Some((instant, value)) = recv_video(&mut rx_video) => {
                    conn_stats.begin("video");
                    // The UDP lane decides before the TCP send (one atomic load while no lane):
                    // a shadow copy starts here, a live lane takes video frames off TCP and
                    // reports them fetched itself (send window).
                    let route = conn.udp_tap.route(&value, instant.into_std());
                    conn.video_feedback_log.record(&value, std::time::Instant::now(), !route.tcp);
                    if !conn.video_ack_required && route.tcp {
                        if let Some(message::Union::VideoFrame(vf)) = &value.union {
                            video_service::notify_video_frame_fetched(vf.display as usize, id, Some(instant.into()));
                        }
                    }
                    let mut marker_err = None;
                    for marker in route.before {
                        if let Err(err) = conn.stream.send(&marker).await {
                            marker_err = Some(err);
                            break;
                        }
                    }
                    if let Some(err) = marker_err {
                        conn.on_close(&err.to_string(), false).await;
                        break;
                    }
                    if !route.tcp {
                        if let Some(f) = fast_abr.as_ref() {
                            f.on_lane(&value);
                        }
                        // Primary viewer rule: the frame stays queued until the lane releases
                        // it (the live hooks' `fetched`).
                        continue;
                    }
                    if let Some(f) = fast_abr.as_ref() {
                        f.on_dequeue(&value, instant.into());
                    }
                    let send_begin = Instant::now();
                    if let Err(err) = conn.stream.send(&value as &Message).await {
                        conn.on_close(&err.to_string(), false).await;
                        break;
                    }
                    conn.inner.on_video_written(&value);
                    let send = send_begin.elapsed();
                    if let Some(f) = fast_abr.as_ref() {
                        f.on_sent(&value);
                    }
                    super::latency_stats::on_video_send(&value, send);
                    conn_stats.on_video_send(send);
                },
                Some((instant, value)) = rx.recv() => {
                    conn_stats.begin("rx");
                    let latency = instant.elapsed().as_millis() as i64;
                    #[allow(unused_mut)]
                    let mut msg = value;

                    if latency > 1000 {
                        match &msg.union {
                            Some(message::Union::AudioFrame(_)) => {
                                // log::info!("audio frame latency {}", instant.elapsed().as_secs_f32());
                                continue;
                            }
                            _ => {}
                        }
                    }
                    match &msg.union {
                        Some(message::Union::Misc(m)) => {
                            match &m.union {
                                Some(misc::Union::StopService(_)) => {
                                    conn.send_close_reason_no_retry("").await;
                                    conn.on_close("stop service", false).await;
                                    break;
                                }
                                _ => {},
                            }
                        }
                        Some(message::Union::PeerInfo(_pi)) => {
                            #[cfg(windows)]
                            {
                                conn.viewer_vd_idx = display_service::virtual_display_idx(&_pi.displays);
                            }
                            conn.refresh_video_display(None);
                            #[cfg(target_os = "macos")]
                            conn.retina.set_displays(&_pi.displays);
                        }
                        Some(message::Union::CursorPosition(pos)) => {
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            {
                                if conn.follow_remote_cursor {
                                    conn.handle_cursor_switch_display(pos.clone()).await;
                                }
                            }
                            // Host stream resolution: real -> reported, after the display
                            // switch above (it needs real coordinates).
                            let stream_msg = super::stream_size::on_cursor_pos(pos);
                            #[cfg(target_os = "macos")]
                            if let Some(new_msg) = conn.retina.on_cursor_pos(&pos, conn.display_idx) {
                                msg = Arc::new(new_msg);
                            }
                            if let Some(new_msg) = stream_msg {
                                msg = Arc::new(new_msg);
                            }
                        }
                        Some(message::Union::MultiClipboards(_multi_clipboards)) => {
                            #[cfg(not(target_os = "ios"))]
                            if let Some(msg_out) = crate::clipboard::get_msg_if_not_support_multi_clip(&conn.lr.version, &conn.lr.my_platform, _multi_clipboards) {
                                if let Err(err) = conn.stream.send(&msg_out).await {
                                    conn.on_close(&err.to_string(), false).await;
                                    break;
                                }
                                continue;
                            }
                        }
                        _ => {}
                    }

                    // Split: queued for the writer, which drops audio older than 1 s by `instant`.
                    if let Err(err) = conn.stream.send_shared(instant, msg).await {
                        conn.on_close(&err.to_string(), false).await;
                        break;
                    }
                },
                // b30: lane input and lane repair requests from the lane's receive thread.
                ev = recv_lane(&mut conn.lane_rx) => {
                    conn_stats.begin("lane");
                    match ev {
                        LaneEvent::Input(b) => {
                            if !conn.on_lane_input(b).await {
                                break;
                            }
                        }
                        LaneEvent::Repair(r) => conn.on_lane_repair(r).await,
                    }
                }
                Some(data) = rx_from_authed.recv() => {
                    conn_stats.begin("authed");
                    match data {
                        ipc::Data::Close => {
                            conn.send_before_close(crate::common::make_privacy_mode_msg(
                                back_notification::PrivacyModeState::PrvOnByOther,
                                String::new(),
                            )).await;
                            conn.on_close("privacy mode", false).await;
                            break;
                        }
                        #[cfg(windows)]
                        ipc::Data::PrivacyModeState((_, privacy_mode::PrivacyModeState::OffUnknown, impl_key)) => {
                            if privacy_mode::get_cur_impl_key().as_deref() == Some(impl_key.as_str()) {
                                conn.privacy_preparation = None;
                                conn.send(crate::common::make_privacy_mode_msg(
                                    back_notification::PrivacyModeState::PrvOffUnknown,
                                    impl_key,
                                )).await;
                            }
                        }
                        #[cfg(all(target_os = "windows", feature = "flutter"))]
                        ipc::Data::PrinterData(data) => {
                            if Self::permission(keys::OPTION_ENABLE_REMOTE_PRINTER, &conn.control_permissions) {
                                conn.send_printer_request(data).await;
                            } else {
                                conn.send_remote_printing_disallowed().await;
                            }
                        }
                        _ => {}
                    }
                }
                _ = second_timer.tick() => {
                    conn_stats.begin("second");
                    if let Some(idle) = conn.stream.writer_stalled() {
                        log::error!("SPLIT host conn={} writer made no progress for {:?}", id, idle);
                        split_failure = true;
                        conn.on_close("Session writer hung", false).await;
                        break;
                    }
                    conn_stats.tick(conn.authorized);
                    if let Some(f) = fast_abr.as_ref() {
                        f.set_auto_gate(conn.fast_auto_gate());
                        f.on_second();
                    }
                    // Primary viewer rule: control is keyboard permission on a remote-control
                    // session (not view-only, not camera).
                    if let Some(gate) = conn.inner.video_gate.as_ref() {
                        gate.set_control(conn.is_authed_remote_conn() && conn.peer_keyboard_enabled());
                    }
                    conn.udp_video_check().await;
                    conn.video_feedback_second().await;
                    if conn.microphone_route.is_some() && Config::get_option(crate::microphone_forwarding::ALLOW) != "Y" {
                        conn.stop_microphone_forwarding("Receiving microphone permission revoked").await;
                    } else if conn.microphone_route.as_ref().map_or(false, |r| !r.is_current()) {
                        // Fork: another connection took the microphone over (this one may send
                        // nothing, e.g. a sleeping headset): tell this viewer and let go.
                        conn.stop_microphone_forwarding(crate::microphone_forwarding::TAKEN_OVER).await;
                    }
                    #[cfg(windows)]
                    conn.portable_check();
                    #[cfg(windows)]
                    conn.headless_switch_check().await;
                    #[cfg(windows)]
                    if let Some((impl_key, _)) = conn.privacy_preparation.as_ref() {
                        let impl_key = impl_key.clone();
                        conn.turn_on_privacy(impl_key).await;
                    }
                    raii::AuthedConnID::check_wake_lock_on_setting_changed();
                    if let Some((instant, minute)) = conn.auto_disconnect_timer.as_ref() {
                        if instant.elapsed().as_secs() > minute * 60 {
                            conn.send_close_reason_no_retry("Connection failed due to inactivity").await;
                            conn.on_close("auto disconnect", true).await;
                            break;
                        }
                    }
                    conn.file_remove_log_control.on_timer().drain(..).map(|x| conn.send_to_cm(x)).count();
                    #[cfg(feature = "hwcodec")]
                    conn.update_supported_encoding();
                }
                _ = test_delay_timer.tick() => {
                    conn_stats.begin("test_delay");
                    if last_recv_time.elapsed() >= SEC30 {
                        conn.on_close("Timeout", true).await;
                        break;
                    }
                    // The control end will jump out of the loop after receiving LoginResponse and will not reply to the TestDelay
                    if conn.last_test_delay.is_none() && !(conn.port_forward_socket.is_some() && conn.authorized) {
                        conn.last_test_delay = Some(Instant::now());
                        let mut msg_out = Message::new();
                        msg_out.set_test_delay(TestDelay{
                            last_delay: conn.network_delay,
                            target_bitrate: video_service::VIDEO_QOS.lock().unwrap().bitrate(),
                            ..Default::default()
                        });
                        conn.send(msg_out.into()).await;
                    }
                    if conn.is_authed_remote_conn() || conn.view_camera {
                        if let Some(last_test_delay) = conn.last_test_delay {
                            video_service::VIDEO_QOS.lock().unwrap().user_delay_response_elapsed(id, last_test_delay.elapsed().as_millis());
                        }
                    }
                }
                clip_file = rx_clip.recv() => {
                    conn_stats.begin("clip");
                    match clip_file {
                        Some(_clip) => {
                            #[cfg(feature = "unix-file-copy-paste")]
                            if crate::is_support_file_copy_paste(&conn.lr.version)
                            {
                                conn.handle_file_clip(_clip).await;
                            }
                        }
                        None => {
                            //
                        }
                    }
                },
            }
        }

        // Split: the writer writes what control holds (a close reason) and ends; then the
        // sticky fallback learns how the split session went.
        if let Some(end) = conn
            .stream
            .finish(writer.take(), crate::session_io::FINISH_TIMEOUT)
            .await
        {
            let user_close = is_user_close(&conn.close_reason);
            let failure = split_failure || end.panicked;
            let counted = crate::session_io::on_split_end(end.lived, user_close, failure);
            log::info!(
                "SPLIT host conn={} ended lived={:.1}s reason={} failure={} aborted={} counted={}",
                id,
                end.lived.as_secs_f64(),
                conn.close_reason,
                failure,
                end.aborted,
                counted
            );
        }

        #[cfg(feature = "unix-file-copy-paste")]
        {
            conn.try_empty_file_clipboard();
        }

        if let Some(video_privacy_conn_id) = privacy_mode::get_privacy_mode_conn_id() {
            if video_privacy_conn_id == id {
                let _ = Self::turn_off_privacy_to_msg(id, String::new());
            }
        }
        video_service::notify_video_frame_fetched_by_conn_id(id, None);
        // b30: the lane registry's caps and hooks of this connection.
        crate::udp_video::host::forget_conn(id);
        conn.lane_rx = None;
        if let Err(err) = conn.try_port_forward_loop(&mut rx_from_cm).await {
            conn.on_close(&err.to_string(), false).await;
            raii::AuthedConnID::check_remove_session(conn.inner.id(), conn.session_key());
        }

        conn.post_conn_audit(json!({
            "action": "close",
        }));
        if let Some(s) = conn.server.upgrade() {
            let mut s = s.write().unwrap();
            s.remove_connection(&conn.inner);
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            try_stop_record_cursor_pos();
        }
        conn.on_close("End", true).await;
        log::info!("#{} connection loop exited", id);
        let close_timeout = if conn.sent_final_message {
            session_peer_close_timeout(&conn.stream, is_kcp, manual_disconnect, conn.authorized)
        } else {
            None
        };
        (close_timeout, conn.unauthorized_id.take())
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn handle_input(receiver: std_mpsc::Receiver<MessageInput>, tx: Sender) {
        let mut block_input_mode = false;
        let mut held_buttons = HeldMouseButtons::default();
        let mut mouse_conn_id = 0;
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            rdev::set_mouse_extra_info(enigo::ENIGO_INPUT_EXTRA_VALUE);
            rdev::set_keyboard_extra_info(enigo::ENIGO_INPUT_EXTRA_VALUE);
        }
        #[cfg(target_os = "macos")]
        reset_input_ondisconn();
        loop {
            match receiver.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(v) => match v {
                    MessageInput::Mouse(mouse_input) => {
                        if mouse_input.simulate {
                            held_buttons.note(mouse_input.msg.mask);
                            mouse_conn_id = mouse_input.conn_id;
                        }
                        handle_mouse(
                            &mouse_input.msg,
                            mouse_input.conn_id,
                            mouse_input.username,
                            mouse_input.argb,
                            mouse_input.simulate,
                            mouse_input.show_cursor,
                        );
                    }
                    MessageInput::Key((mut msg, press)) => {
                        // Set the press state to false, use `down` only in `handle_key()`.
                        msg.press = false;
                        if press {
                            msg.down = true;
                        }
                        CLICK_TIME.store(get_time(), Ordering::SeqCst);
                        handle_key(&msg);
                        if press {
                            msg.down = false;
                            handle_key(&msg);
                        }
                    }
                    MessageInput::Pointer((msg, id)) => {
                        handle_pointer(&msg, id);
                    }
                    MessageInput::BlockOn => {
                        let (ok, msg) = crate::platform::block_input(true);
                        if ok {
                            block_input_mode = true;
                        } else {
                            Self::send_block_input_error(
                                &tx,
                                back_notification::BlockInputState::BlkOnFailed,
                                msg,
                            );
                        }
                    }
                    MessageInput::BlockOff => {
                        let (ok, msg) = crate::platform::block_input(false);
                        if ok {
                            block_input_mode = false;
                        } else {
                            Self::send_block_input_error(
                                &tx,
                                back_notification::BlockInputState::BlkOffFailed,
                                msg,
                            );
                        }
                    }
                },
                Err(err) => {
                    if block_input_mode {
                        let _ = crate::platform::block_input(true);
                    }
                    if std_mpsc::RecvTimeoutError::Disconnected == err {
                        break;
                    }
                }
            }
        }
        // The connection is gone, so no release can come from it any more.
        for release in held_buttons.take_releases() {
            log::info!(
                "conn {} ended with a mouse button down, released (mask {})",
                mouse_conn_id,
                release.mask
            );
            handle_mouse(&release, mouse_conn_id, String::new(), 0, true, false);
        }
        #[cfg(target_os = "linux")]
        clear_remapped_keycode();
        log::debug!("Input thread exited");
    }

    async fn post_seq_loop(mut rx: mpsc::UnboundedReceiver<(String, Value)>) {
        while let Some((url, v)) = rx.recv().await {
            allow_err!(Self::post_audit_async(url, v).await);
        }
        log::debug!("post_seq_loop exited");
    }

    async fn try_port_forward_loop(
        &mut self,
        rx_from_cm: &mut mpsc::UnboundedReceiver<Data>,
    ) -> ResultType<()> {
        let mut last_recv_time = Instant::now();
        if let Some(mut forward) = self.port_forward_socket.take() {
            log::info!("Running port forwarding loop");
            self.stream.set_raw();
            let mut hbbs_rx = crate::hbbs_http::sync::signal_receiver();
            loop {
                tokio::select! {
                    Some(data) = rx_from_cm.recv() => {
                        match data {
                            ipc::Data::Close => {
                                bail!("Close requested from connection manager");
                            }
                            // Same end as above: a tunnel must not outlive the window either.
                            // Only the reason differs, and a port forward carries none - the
                            // peer sees the tunnel drop and decides for itself.
                            #[cfg(target_os = "linux")]
                            ipc::Data::CmWindowClosed => {
                                bail!("Connection manager window closed");
                            }
                            ipc::Data::CmErr(e) => {
                                log::error!("Connection manager error: {e}");
                                bail!("{e}");
                            }
                            _ => {}
                        }
                    }
                    res = forward.next() => {
                        if let Some(res) = res {
                            last_recv_time = Instant::now();
                            self.stream.send_bytes(res?.into()).await?;
                        } else {
                            bail!("Forward reset by the peer");
                        }
                    },
                    res = self.stream.next() => {
                        if let Some(res) = res {
                            last_recv_time = Instant::now();
                            timeout(SEND_TIMEOUT_OTHER, forward.send(res?)).await??;
                        } else {
                            bail!("Stream reset by the peer");
                        }
                    },
                    _ = self.timer.tick() => {
                        if last_recv_time.elapsed() >= H1 {
                            bail!("Timeout");
                        }
                    }
                    Ok(conns) = hbbs_rx.recv() => {
                        if conns.contains(&self.inner.id) {
                            // todo: check reconnect
                            bail!("Closed manually by the web console");
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn send_permission(&mut self, permission: Permission, enabled: bool) {
        let mut misc = Misc::new();
        misc.set_permission_info(PermissionInfo {
            permission: permission.into(),
            enabled,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(msg_out).await;
    }

    async fn check_privacy_mode_on(&mut self) -> bool {
        if privacy_mode::is_in_privacy_mode() {
            self.send_login_error_before_close("Someone turns on privacy mode, exit")
                .await;
            false
        } else {
            true
        }
    }

    async fn check_whitelist(&mut self, addr: &SocketAddr) -> bool {
        let whitelist = ip_whitelist_entries(&Config::get_option("whitelist"));
        if !whitelist.is_empty()
            && whitelist
                .iter()
                .filter(|x| x == &"0.0.0.0")
                .next()
                .is_none()
            && whitelist
                .iter()
                .filter(|x| IpCidr::from_str(x).map_or(false, |y| y.contains(addr.ip())))
                .next()
                .is_none()
        {
            self.send_login_error("Your ip is blocked by the peer")
                .await;
            self.post_alarm_audit(
                AlarmAuditType::IpWhitelist, //"ip whitelist",
                json!({ "ip":addr.ip() }),
            );
            return false;
        }
        true
    }

    async fn check_id_whitelist(&mut self) -> bool {
        let id_whitelist: Vec<String> = Config::get_option(keys::OPTION_ID_WHITELIST)
            .split(',')
            .map(|x| x.trim().to_owned())
            .filter(|x| !x.is_empty())
            .collect();
        if id_whitelist.is_empty() {
            return true;
        }
        // Limit before matching, or a match returning early would never touch the counter and
        // leave enumeration unthrottled. Not cleared here: `my_id` is self-reported, so that
        // would let anyone holding one allowed id reset the budget between probes.
        self.decay_id_whitelist_failures();
        let (failure, res) = self.check_failure(FAILURE_IDX_ID_WHITELIST).await;
        if !res {
            // check_failure sent the error; its other callers keep the connection open.
            self.sent_final_message = true;
            return false;
        }
        if id_whitelist_allows(&id_whitelist, &self.lr.my_id) {
            return true;
        }
        self.update_failure(failure, false, FAILURE_IDX_ID_WHITELIST);
        self.send_login_error_before_close("Your ID is blocked by the peer")
            .await;
        self.post_alarm_audit(
            AlarmAuditType::IdWhitelist,
            json!({ "id": self.lr.my_id.clone(), "ip": self.ip.clone(), "name": self.lr.my_name.clone() }),
        );
        false
    }

    // What `check_failure` consults: the source address, plus shared IPv6 prefixes.
    fn failure_keys(&self) -> Vec<String> {
        let mut keys = vec![self.ip.clone()];
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            keys.extend([p64, p56, p48]);
        }
        keys
    }

    // Only this connection's own keys, so it stays O(1) instead of scanning the map.
    fn decay_id_whitelist_failures(&self) {
        decay_stale_failures(
            &mut LOGIN_FAILURES[FAILURE_IDX_ID_WHITELIST].lock().unwrap(),
            &self.failure_keys(),
            (get_time() / 60_000) as i32,
            ID_WHITELIST_FAILURE_DECAY_MINUTES,
        );
    }

    // Not `update_failure(.., true, ..)`: it no-ops when the peer's own address has no entry,
    // normal on IPv6, leaving the shared prefixes that are what actually block it.
    fn clear_id_whitelist_failures(&self) {
        clear_failures(
            &mut LOGIN_FAILURES[FAILURE_IDX_ID_WHITELIST].lock().unwrap(),
            &self.failure_keys(),
        );
    }

    async fn on_open(&mut self, addr: SocketAddr) -> bool {
        log::debug!("#{} Connection opened from {}.", self.inner.id, addr);
        if !self.check_whitelist(&addr).await {
            return false;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if crate::is_server() && Config::get_option("allow-only-conn-window-open") == "Y" {
            if !crate::check_process("", !crate::platform::is_root()) {
                self.send_login_error("The main window is not open").await;
                return false;
            }
        }
        self.ip = addr.ip().to_string();
        let mut msg_out = Message::new();
        msg_out.set_hash(self.hash.clone());
        self.send(msg_out).await;
        self.get_api_server();
        let mut audit = json!({
            "ip": addr.ip(),
            "action": "new",
        });
        if let Some(audit_ref) = self.conn_audit_ref() {
            audit["conn_audit_ref"] = json!(audit_ref);
        }
        self.post_conn_audit(audit);
        true
    }

    fn get_api_server(&mut self) {
        self.server_audit_conn = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "conn".to_owned(),
        );
        self.server_audit_file = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "file".to_owned(),
        );
    }

    fn conn_audit_ref(&self) -> Option<&str> {
        let audit_ref = self
            .controlled_context
            .as_ref()
            .map(|c| c.conn_audit_ref.as_str())?;
        if audit_ref.is_empty() {
            None
        } else {
            Some(audit_ref)
        }
    }

    fn post_conn_audit(&self, v: Value) {
        if self.server_audit_conn.is_empty() {
            return;
        }
        let url = self.server_audit_conn.clone();
        let mut v = v;
        v["id"] = json!(Config::get_id());
        v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
        v["conn_id"] = json!(self.inner.id);
        v["session_id"] = json!(self.lr.session_id);
        // Unique per record; the api server dedups retried posts by it.
        v["nonce"] = json!(uuid::Uuid::new_v4().to_string());
        allow_err!(self.tx_post_seq.send((url, v)));
    }

    fn get_files_for_audit(job_type: fs::JobType, mut files: Vec<FileEntry>) -> Vec<(String, i64)> {
        files
            .drain(..)
            .map(|f| {
                (
                    if job_type == fs::JobType::Printer {
                        "Remote print".to_owned()
                    } else {
                        f.name
                    },
                    f.size as _,
                )
            })
            .collect()
    }

    fn post_file_audit(
        &self,
        r#type: FileAuditType,
        path: &str,
        files: Vec<(String, i64)>,
        info: Value,
    ) {
        if self.server_audit_file.is_empty() {
            return;
        }
        let url = self.server_audit_file.clone();
        let file_num = files.len();
        let mut files = files;
        files.sort_by(|a, b| b.1.cmp(&a.1));
        files.truncate(10);
        let is_file = files.len() == 1 && files[0].0.is_empty();
        let mut info = info;
        info["ip"] = json!(self.ip.clone());
        info["name"] = json!(self.lr.my_name.clone());
        info["num"] = json!(file_num);
        info["files"] = json!(files);
        let v = json!({
            "id":json!(Config::get_id()),
            "uuid":json!(crate::encode64(hbb_common::get_uuid())),
            "peer_id":json!(self.lr.my_id),
            "conn_id":json!(self.inner.id()),
            "type": r#type as i8,
            "path":path,
            "is_file":is_file,
            "info":json!(info).to_string(),
            "nonce": uuid::Uuid::new_v4().to_string(),
        });
        tokio::spawn(async move {
            allow_err!(Self::post_audit_async(url, v).await);
        });
    }

    fn post_alarm_audit(&self, typ: AlarmAuditType, info: Value) {
        let url = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "alarm".to_owned(),
        );
        if url.is_empty() {
            return;
        }
        let mut v = Value::default();
        v["id"] = json!(Config::get_id());
        v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
        v["typ"] = json!(typ as i8);
        v["info"] = serde_json::Value::String(info.to_string());
        v["conn_id"] = json!(self.inner.id());
        v["nonce"] = json!(uuid::Uuid::new_v4().to_string());
        if typ == AlarmAuditType::IpWhitelist || typ == AlarmAuditType::IdWhitelist {
            if let Some(audit_ref) = self.conn_audit_ref() {
                v["conn_audit_ref"] = json!(audit_ref);
            }
        }
        tokio::spawn(async move {
            allow_err!(Self::post_audit_async(url, v).await);
        });
    }

    fn post_session_scope_violation_alarm(&self, message: &'static str) {
        let conn_type = self
            .authed_conn_type()
            .map(AuthConnType::as_str)
            .unwrap_or("unknown");
        self.post_alarm_audit(
            AlarmAuditType::SessionScopeViolation,
            json!({
                "id": self.lr.my_id.clone(),
                "name": self.lr.my_name.clone(),
                "ip": &self.ip,
                "conn_type": conn_type,
                "message": message,
            }),
        );
    }

    async fn post_audit_async(url: String, v: Value) -> ResultType<String> {
        // Audit records are compliance evidence; retry transport errors and
        // 5xx (e.g. a reverse proxy answering while the api server restarts)
        // so transient failures don't silently drop them. A 4xx is a
        // deterministic rejection and fails immediately.
        //
        // The delays, not the attempt count, are what cover the case this exists
        // for: a proxy answering 502 during a restart fails fast, so without them
        // every attempt lands within a few seconds and none outlives the restart.
        //
        // The window is bounded on the other side: the api server only remembers a
        // record's nonce for five minutes, so a retry arriving after that expired
        // would be stored a second time. Counting attempts cannot bound it - one
        // attempt is already up to 84s (post_request_ retries the TLS handshake up
        // to four times at 12s each, then the TCP-proxy fallback adds 36s), and a
        // suspend between attempts stretches the wall clock without limit. So stop
        // by elapsed time instead, early enough that the last attempt still lands
        // inside the server's window.
        const RETRY_DEADLINE: Duration = Duration::from_secs(120);
        // One delay per retry, so the attempt count follows from the table and the
        // two cannot drift apart.
        const RETRY_BACKOFF_SECS: [u64; 2] = [10, 30];
        const ATTEMPTS: usize = RETRY_BACKOFF_SECS.len() + 1;
        let body = v.to_string();
        let started = Instant::now();
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            let (retryable, err) =
                match crate::post_request_with_status(url.clone(), body.clone(), "").await {
                    Ok((status, text)) => {
                        if (200..300).contains(&status) {
                            // Success is an empty body. hbbs reports handler
                            // failures (e.g. a db write error) as 200 with an
                            // {"error": ...} body - retryable: the server
                            // releases the record's nonce when its write fails,
                            // so trying again is what stores the record. Any
                            // other nonempty body did not come from the audit
                            // handler (a proxy interposing a 2xx maintenance
                            // page, a malformed error) and must not be mistaken
                            // for storage, so it is retried rather than dropped.
                            if text.trim().is_empty() {
                                return Ok(text);
                            }
                            let server_err = serde_json::from_str::<Value>(&text)
                                .ok()
                                .and_then(|v| v.get("error")?.as_str().map(|s| s.to_owned()))
                                .filter(|e| !e.is_empty());
                            let (label, detail) = match &server_err {
                                Some(e) => ("server error", e.as_str()),
                                None => ("unexpected response body", text.as_str()),
                            };
                            let brief: String = detail.chars().take(128).collect();
                            (true, format!("{}: {}", label, brief))
                        } else {
                            let brief: String = text.chars().take(128).collect();
                            // 408 and 429 are the transient 4xx: the request timed
                            // out upstream, or a proxy is shedding load. Every other
                            // 4xx is a deterministic rejection and retrying it would
                            // only delay the log line.
                            let transient = status >= 500 || status == 408 || status == 429;
                            (transient, format!("status {}: {}", status, brief))
                        }
                    }
                    Err(e) => (true, e.to_string()),
                };
            let elapsed = started.elapsed();
            if !retryable || attempt >= ATTEMPTS || elapsed >= RETRY_DEADLINE {
                log::error!(
                    "Audit post dropped (attempt {}/{}, {:?} elapsed): {}",
                    attempt,
                    ATTEMPTS,
                    elapsed,
                    err
                );
                bail!("{}", err);
            }
            log::warn!(
                "Audit post failed (attempt {}/{}): {}",
                attempt,
                ATTEMPTS,
                err
            );
            // In range by construction: the guard above returns at ATTEMPTS.
            time::sleep(Duration::from_secs(RETRY_BACKOFF_SECS[attempt - 1])).await;
            // Re-checked after the delay so no attempt starts past the deadline;
            // the check above alone would let one begin up to a backoff later.
            if started.elapsed() >= RETRY_DEADLINE {
                log::error!(
                    "Audit post dropped (attempt {}/{}, deadline passed during backoff): {}",
                    attempt,
                    ATTEMPTS,
                    err
                );
                bail!("{}", err);
            }
        }
    }

    fn set_conn_audit_primary_auth(&mut self, method: ConnAuditPrimaryAuth) {
        self.conn_audit_primary_auth = method;
    }

    fn set_conn_audit_two_factor(&mut self, two_factor: ConnAuditTwoFactor) {
        self.conn_audit_two_factor = two_factor;
    }

    fn normalize_conn_audit_auth_fields(&mut self) {
        if matches!(
            self.conn_audit_primary_auth,
            ConnAuditPrimaryAuth::Click | ConnAuditPrimaryAuth::SwitchSides
        ) {
            self.conn_audit_two_factor = ConnAuditTwoFactor::None;
        }
    }

    pub(super) fn normalize_port_forward_target(pf: &mut PortForward) -> (String, bool) {
        let mut is_rdp = false;
        if pf.host == "RDP" && pf.port == 0 {
            pf.host = "localhost".to_owned();
            pf.port = 3389;
            is_rdp = true;
        }
        if pf.host.is_empty() {
            pf.host = "localhost".to_owned();
        }
        (format!("{}:{}", pf.host, pf.port), is_rdp)
    }

    async fn connect_port_forward_if_needed(&mut self) -> bool {
        if self.is_port_forward() {
            return true;
        }
        let Some(login_request::Union::PortForward(pf)) = self.lr.union.as_ref() else {
            return true;
        };
        if pf.multiplex {
            // A port-forward session is never split.
            if let Some(stream) = self.stream.as_whole_mut() {
                crate::port_forward_mux::cap_packet_size(stream);
            }
            // `inner.tx` is set for the connection's whole life; `None` here is
            // unreachable, and refusing the login is the only honest answer.
            self.port_forward_mux = self.inner.tx.clone().map(|tx| {
                super::port_forward_mux::PortForwardMux::new(tx, self.port_forward_address.clone())
            });
            return self.port_forward_mux.is_some();
        }
        let mut pf = pf.clone();
        let (mut addr, is_rdp) = Self::normalize_port_forward_target(&mut pf);
        self.port_forward_address = addr.clone();
        match timeout(3000, TcpStream::connect(&addr)).await {
            Ok(Ok(sock)) => {
                self.port_forward_socket = Some(Framed::new(sock, BytesCodec::new()));
                true
            }
            Ok(Err(e)) => {
                log::warn!("Port forward connect failed for {}: {}", addr, e);
                if is_rdp {
                    addr = "RDP".to_owned();
                }
                self.send_login_error_before_close(format!(
                    "Failed to access remote {}. Please make sure it is reachable/open.",
                    addr
                ))
                .await;
                false
            }
            Err(e) => {
                log::warn!("Port forward connect timed out for {}: {}", addr, e);
                if is_rdp {
                    addr = "RDP".to_owned();
                }
                self.send_login_error_before_close(format!(
                    "Failed to access remote {}. Please make sure it is reachable/open.",
                    addr
                ))
                .await;
                false
            }
        }
    }

    // Returns whether this connection should be kept alive.
    // `true` does not necessarily mean authorization succeeded (e.g. REQUIRE_2FA case).
    async fn send_logon_response_and_keep_alive(&mut self) -> bool {
        if self.authorized {
            return true;
        }
        if self.require_2fa.is_some() && !self.is_recent_session(true) && !self.from_switch {
            self.require_2fa.as_ref().map(|totp| {
                let bot = crate::auth_2fa::TelegramBot::get();
                let bot = match bot {
                    Ok(Some(bot)) => bot,
                    Err(err) => {
                        log::error!("Failed to get telegram bot: {}", err);
                        return;
                    }
                    _ => return,
                };
                let code = totp.generate_current();
                if let Ok(code) = code {
                    let text = format!(
                        "2FA code: {}\n\nA new connection has been established to your device with ID {}. The source IP address is {}.",
                        code,
                        Config::get_id(),
                        self.ip,
                    );
                    tokio::spawn(async move {
                        if let Err(err) =
                            crate::auth_2fa::send_2fa_code_to_telegram(&text, bot).await
                        {
                            log::error!("Failed to send 2fa code to telegram bot: {}", err);
                        }
                    });
                }
            });
            self.awaiting_2fa = true;
            self.send_login_error(crate::client::REQUIRE_2FA).await;
            // Keep the connection alive so the client can continue with 2FA.
            return true;
        }
        self.awaiting_2fa = false;
        // The later check also covers revocation while connection setup awaits.
        if !self.check_trusted_device().await {
            return false;
        }
        if let Some(keep_alive) = self.prepare_terminal_login_for_authorization().await {
            return keep_alive;
        }
        // Lifted here rather than below with the rest of authorization: a multiplexed tunnel
        // narrows it again for its own framing (`port_forward_mux::cap_packet_size`), so that
        // call has to come after this one, not before.
        self.stream.set_max_packet_length(usize::MAX);
        if !self.connect_port_forward_if_needed().await {
            return false;
        }
        if !self.check_trusted_device().await {
            return false;
        }
        self.lr.trusted_device_v2_token.clear();
        self.authorized = true;
        self.authorized_at = Some(Instant::now());
        self.unauthorized_id = None;
        // One-time means gone once it has let a peer in, not once that peer
        // leaves. This session's later logins come in on the password the
        // session remembers, so they are not affected.
        password::update_temporary_password();
        // Releases the budget `check_id_whitelist` charges against this address: only a peer
        // that got this far proved more than a self-reported id.
        self.clear_id_whitelist_failures();
        let (conn_type, auth_conn_type) = if self.file_transfer.is_some() {
            (1, AuthConnType::FileTransfer)
        } else if self.is_port_forward() {
            (2, AuthConnType::PortForward)
        } else if self.view_camera {
            (3, AuthConnType::ViewCamera)
        } else if self.terminal {
            (4, AuthConnType::Terminal)
        } else {
            (0, AuthConnType::Remote)
        };
        if auth_conn_type == AuthConnType::ViewCamera {
            // Primary viewer rule (M18): monitor streams only; camera frames carry the camera
            // index in `display`, which the gate would mix up with the monitor of that index.
            self.inner.video_gate = None;
        }
        // An internet peer (relayed sessions carry the peer's own address): the internet
        // encoder profile and quality cap (`wan-encoder-profile`, `wan-max-image-quality`).
        let wan = self
            .ip
            .parse::<std::net::IpAddr>()
            .map_or(false, |ip| crate::udp_video::net::wan_ip(ip).is_ok());
        self.authed_conn_id = Some(self::raii::AuthedConnID::new(
            self.inner.id(),
            auth_conn_type,
            self.session_key(),
            self.tx_from_authed.clone(),
            self.lr.clone(),
            wan,
        ));
        self.session_last_recv_time = SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.last_recv_time.clone());
        self.normalize_conn_audit_auth_fields();
        let mut audit = json!({"peer": ((&self.lr.my_id, &self.lr.my_name)), "type": conn_type});
        if self.conn_audit_primary_auth != ConnAuditPrimaryAuth::None {
            audit["primary_auth"] = json!(self.conn_audit_primary_auth.as_i64());
        }
        if self.conn_audit_two_factor != ConnAuditTwoFactor::None {
            audit["two_factor"] = json!(self.conn_audit_two_factor.as_i64());
        }
        self.post_conn_audit(audit);
        #[allow(unused_mut)]
        let mut username = crate::platform::get_active_username();
        let mut res = LoginResponse::new();
        let mut pi = PeerInfo {
            username: username.clone(),
            version: VERSION.to_owned(),
            ..Default::default()
        };

        #[cfg(not(target_os = "android"))]
        {
            pi.hostname = crate::whoami_hostname();
            pi.platform = hbb_common::whoami::platform().to_string();
        }
        #[cfg(target_os = "android")]
        {
            pi.hostname = DEVICE_NAME.lock().unwrap().clone();
            pi.platform = "Android".into();
        }
        #[cfg(all(target_os = "macos", not(feature = "unix-file-copy-paste")))]
        let mut platform_additions = serde_json::Map::new();
        #[cfg(any(
            target_os = "windows",
            target_os = "linux",
            all(target_os = "macos", feature = "unix-file-copy-paste")
        ))]
        let mut platform_additions = serde_json::Map::new();
        #[cfg(target_os = "linux")]
        {
            if crate::platform::current_is_wayland() {
                platform_additions.insert("is_wayland".into(), json!(true));
            }
        }
        #[cfg(target_os = "windows")]
        {
            platform_additions.insert(
                "is_installed".into(),
                json!(crate::platform::is_installed()),
            );
            // Fork: ToggleVirtualDisplay values from 9000 on arrange the displays in a row
            // (toggle_virtual_display). A viewer sends them only to a host that says this.
            platform_additions.insert("display_row_layout".into(), json!(true));
            // ... and values with bit 30 set place each display (same function).
            platform_additions.insert("display_xy_layout".into(), json!(true));
            // b32: Resolution.refresh_hz / auto_match are handled here (auto_match changes only
            // RustDesk IDD displays, never a physical one), and the custom_fps of a viewer with
            // LoginRequest.vdisplay_follow is taken as its user's setting. Viewers send those,
            // and keep their fps controllers off custom_fps, only to a host that says this.
            platform_additions.insert("vdisplay_follow".into(), json!(1));
            if crate::platform::is_installed() {
                platform_additions.extend(virtual_display_manager::get_platform_additions());
            }
            platform_additions.insert(
                "supported_privacy_mode_impl".into(),
                json!(privacy_mode::get_supported_privacy_mode_impl()),
            );
        }
        #[cfg(target_os = "macos")]
        {
            platform_additions.insert(
                "supported_privacy_mode_impl".into(),
                json!(privacy_mode::get_supported_privacy_mode_impl()),
            );
        }

        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        {
            let is_both_windows = cfg!(target_os = "windows")
                && self.lr.my_platform == hbb_common::whoami::Platform::Windows.to_string();
            #[cfg(feature = "unix-file-copy-paste")]
            let is_unix_and_peer_supported = crate::is_support_file_copy_paste(&self.lr.version);
            #[cfg(not(feature = "unix-file-copy-paste"))]
            let is_unix_and_peer_supported = false;
            let is_both_macos = cfg!(target_os = "macos")
                && self.lr.my_platform == hbb_common::whoami::Platform::MacOS.to_string();
            let is_peer_support_paste_if_macos =
                crate::is_support_file_paste_if_macos(&self.lr.version);
            let has_file_clipboard = is_both_windows
                || (is_unix_and_peer_supported
                    && (!is_both_macos || is_peer_support_paste_if_macos));
            platform_additions.insert("has_file_clipboard".into(), json!(has_file_clipboard));
        }

        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            platform_additions.insert("support_view_camera".into(), json!(true));
        }
        #[cfg(target_os = "macos")]
        if camera::is_camera_supported() {
            platform_additions.insert("support_view_camera".into(), json!(true));
        }

        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        if !platform_additions.is_empty() {
            pi.platform_additions = serde_json::to_string(&platform_additions).unwrap_or("".into());
        }

        if self.is_port_forward() {
            pi.features = Some(Features {
                port_forward_mux: self.port_forward_mux.is_some(),
                ..Default::default()
            })
            .into();
            let mut msg_out = Message::new();
            res.set_peer_info(pi);
            if !self.enroll_trusted_device(&mut res).await {
                return false;
            }
            msg_out.set_login_response(res);
            self.send(msg_out).await;
            return true;
        }
        #[cfg(target_os = "linux")]
        if self.is_remote() {
            let mut msg = "".to_string();
            #[cfg(feature = "drm")]
            if crate::platform::linux::drm_capture_enabled()
                && !crate::platform::linux::is_x11_for_drm()
            {
                super::drm_capturer::settle_unknown_availability().await;
            }
            // Refuse only while nothing can capture a Wayland greeter: the DRM path can.
            if crate::platform::linux::is_login_screen_wayland() && !drm_can_serve_login_screen() {
                msg = crate::client::LOGIN_SCREEN_WAYLAND.to_owned()
            } else {
                let dtype = crate::platform::linux::get_display_server();
                if dtype != crate::platform::linux::DISPLAY_SERVER_X11
                    && dtype != crate::platform::linux::DISPLAY_SERVER_WAYLAND
                {
                    msg = format!(
                        "Unsupported display server type \"{}\", x11 or wayland expected",
                        dtype
                    );
                }
            }
            if !msg.is_empty() {
                res.set_error(msg);
                let mut msg_out = Message::new();
                msg_out.set_login_response(res);
                self.send(msg_out).await;
                return true;
            }
        }
        #[allow(unused_mut)]
        let mut sas_enabled = false;
        #[cfg(windows)]
        if crate::platform::is_root() {
            sas_enabled = true;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if self.file_transfer.is_some() {
            if crate::platform::is_prelogin() {
                // }|| self.tx_to_cm.send(ipc::Data::Test).is_err() {
                username = "".to_owned();
            }
        }
        // Terminal feature is supported on desktop only
        #[allow(unused_mut)]
        let mut terminal = cfg!(not(any(target_os = "android", target_os = "ios")));
        #[cfg(target_os = "windows")]
        {
            terminal = terminal && portable_pty::win::check_support().is_ok();
        }
        pi.username = username;
        pi.sas_enabled = sas_enabled;
        // Per-frame video feedback (M23): remote control only, with enable-video-feedback=Y.
        let video_feedback = if self.file_transfer.is_none() && !self.terminal && !self.view_camera
        {
            crate::video_feedback::host::advertised_version()
        } else {
            0
        };
        if video_feedback > 0 {
            self.video_feedback_log.enable();
            self.video_feedback = Some(crate::video_feedback::host::ConnFeedback::new(
                std::time::Instant::now(),
            ));
            log::info!(
                "VFB host conn={} advertised version={} qos={} fec_adaptive={}",
                self.inner.id,
                video_feedback,
                crate::video_feedback::host::qos_option(),
                crate::video_feedback::host::fec_adaptive_option()
            );
        }
        // Game mode (gamepad.rs): remote control only. 1 = ViGEmBus usable, 2 = no driver; the
        // check is cached and primed when the connection opened, so this does not hold the login.
        #[cfg(windows)]
        let gamepad = if self.file_transfer.is_none() && !self.terminal && !self.view_camera {
            super::gamepad::availability()
        } else {
            0
        };
        #[cfg(not(windows))]
        let gamepad = 0;
        if gamepad > 0 {
            log::info!("LATENCY gamepad conn={} Features.gamepad={}", self.inner.id, gamepad);
        }
        pi.features = Some(Features {
            privacy_mode: privacy_mode::is_privacy_mode_supported(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            terminal,
            video_feedback,
            gamepad,
            // b23 GDR: remote control only, enable-nvenc-gdr=Y.
            gdr: if self.file_transfer.is_none() && !self.terminal && !self.view_camera {
                crate::udp_video::gdr::advertised_frames()
            } else {
                0
            },
            ..Default::default()
        })
        .into();

        let mut sub_service = false;
        #[allow(unused_mut)]
        let mut wait_session_id_confirm = false;
        #[cfg(windows)]
        if !self.terminal {
            self.handle_windows_specific_session(&mut pi, &mut wait_session_id_confirm);
        }
        if self.file_transfer.is_some() || self.terminal {
            res.set_peer_info(pi);
        } else if self.view_camera {
            let supported_encoding = scrap::codec::Encoder::supported_encoding();
            self.last_supported_encoding = Some(supported_encoding.clone());
            log::info!("peer info supported_encoding: {:?}", supported_encoding);
            pi.encoding = Some(supported_encoding).into();

            // On macOS this can block for up to 30s waiting on the camera permission prompt, so
            // keep it off the Tokio worker.
            #[cfg(target_os = "macos")]
            {
                pi.displays = tokio::task::spawn_blocking(camera::Cameras::all_info)
                    .await
                    .unwrap_or_else(|e| {
                        log::error!("camera all_info task panicked: {}", e);
                        Ok(Vec::new())
                    })
                    .unwrap_or_else(|e| {
                        log::error!("camera all_info error: {}", e);
                        Vec::new()
                    });
            }
            #[cfg(not(target_os = "macos"))]
            {
                pi.displays = camera::Cameras::all_info().unwrap_or(Vec::new());
            }
            pi.current_display = camera::PRIMARY_CAMERA_IDX as _;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                pi.resolutions = Some(SupportedResolutions {
                    resolutions: camera::Cameras::get_camera_resolution(
                        pi.current_display as usize,
                    )
                    .ok()
                    .into_iter()
                    .collect(),
                    ..Default::default()
                })
                .into();
            }
            res.set_peer_info(pi);
            self.update_codec_on_login();
        } else {
            let supported_encoding = scrap::codec::Encoder::supported_encoding();
            self.last_supported_encoding = Some(supported_encoding.clone());
            log::info!("peer info supported_encoding: {:?}", supported_encoding);
            pi.encoding = Some(supported_encoding).into();
            let select_screen_msg = super::display_service::is_inited_msg();

            try_activate_screen();

            let displays_on_login = match select_screen_msg {
                Some(msg_out) => {
                    super::display_service::update_get_sync_displays_on_login_with_msg(
                        self.send(msg_out),
                    )
                    .await
                }
                None => super::display_service::update_get_sync_displays_on_login().await,
            };
            match displays_on_login {
                Err(err) => {
                    res.set_error(format!("{}", err));
                }
                Ok((displays, primary_display_idx)) => {
                    // For compatibility with old versions, we need to send the displays to the peer.
                    // But the displays may be updated later, before creating the video capturer.
                    #[cfg(target_os = "macos")]
                    {
                        self.retina.set_displays(&displays);
                    }
                    // A separate primary lookup here could race with display hot-plug.
                    self.display_idx = primary_display_idx;
                    // Host stream resolution: the viewer's screen first, then the displays at
                    // the size they will be streamed at.
                    if let Some(o) = self.options_in_login.as_ref() {
                        super::stream_size::on_viewer_options(self.inner.id(), o);
                    }
                    let mut displays = displays;
                    super::stream_size::report_displays(&mut displays);
                    pi.displays = displays;
                    #[cfg(windows)]
                    {
                        self.viewer_vd_idx = display_service::virtual_display_idx(&pi.displays);
                    }
                    pi.current_display = self.display_idx as _;
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        pi.resolutions = Some(SupportedResolutions {
                            resolutions: pi
                                .displays
                                .get(self.display_idx)
                                .map(|d| crate::platform::resolutions(&d.name))
                                .unwrap_or(vec![]),
                            ..Default::default()
                        })
                        .into();
                    }
                    res.set_peer_info(pi);
                    sub_service = true;

                    #[cfg(target_os = "linux")]
                    {
                        // use rdp_input when uinput is not available in wayland. Ex: flatpak
                        if input_service::wayland_use_rdp_input() {
                            let _ = setup_rdp_input().await;
                        }
                    }
                }
            }
            self.on_remote_authorized();
        }
        if !self.enroll_trusted_device(&mut res).await {
            return false;
        }
        let mut msg_out = Message::new();
        msg_out.set_login_response(res);
        self.send(msg_out).await;
        self.update_scoped_login_options().await;
        if let Some((dir, show_hidden)) = self.file_transfer.clone() {
            self.keyboard = false;
            let is_existing_dir = !dir.is_empty() && std::path::Path::new(&dir).is_dir();
            #[cfg(target_os = "android")]
            let is_existing_dir = is_existing_dir || fs::android::is_path(std::path::Path::new(&dir));
            #[cfg(target_os = "android")]
            let is_allowed_dir =
                is_existing_dir && crate::common::is_peer_path_allowed_async(&dir, false).await;
            #[cfg(not(target_os = "android"))]
            let is_allowed_dir =
                is_existing_dir && crate::common::is_peer_path_allowed(&dir, false);
            #[cfg(target_os = "android")]
            if is_existing_dir && !is_allowed_dir {
                log::warn!(
                    "Use the default file-transfer location because access to the initial directory was denied: {}",
                    dir
                );
            }
            let dir = if is_allowed_dir { &dir } else { "" };
            if !wait_session_id_confirm {
                self.read_dir(dir, show_hidden);
            } else {
                self.delayed_read_dir = Some((dir.to_owned(), show_hidden));
            }
        } else if self.terminal {
            self.keyboard = false;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            self.init_terminal_service().await;
        } else if self.view_camera {
            if !wait_session_id_confirm {
                self.try_sub_camera_displays();
            }
            self.keyboard = false;
            self.send_permission(Permission::Keyboard, false).await;
        } else if sub_service {
            if !wait_session_id_confirm {
                self.try_sub_monitor_services();
            }
        }
        true
    }

    fn try_sub_camera_displays(&mut self) {
        if let Some(s) = self.server.upgrade() {
            let mut s = s.write().unwrap();

            s.try_add_primary_camera_service();
            s.add_camera_connection(self.inner.clone());
        }
    }

    #[inline]
    fn is_remote(&self) -> bool {
        self.file_transfer.is_none()
            && !self.is_port_forward()
            && !self.view_camera
            && !self.terminal
    }

    #[inline]
    fn is_port_forward(&self) -> bool {
        self.port_forward_socket.is_some() || self.port_forward_mux.is_some()
    }

    fn try_sub_monitor_services(&mut self) {
        let is_remote = self.is_remote();
        if is_remote && !self.services_subed {
            self.services_subed = true;
            if let Some(s) = self.server.upgrade() {
                let mut noperms = Vec::new();
                if !self.peer_keyboard_enabled() && !self.show_remote_cursor {
                    noperms.push(NAME_CURSOR);
                }
                if !self.show_remote_cursor {
                    noperms.push(NAME_POS);
                }
                if !self.follow_remote_window {
                    noperms.push(NAME_WINDOW_FOCUS);
                }
                if !self.can_sub_clipboard_service() {
                    noperms.push(super::clipboard_service::NAME);
                }
                #[cfg(feature = "unix-file-copy-paste")]
                if !self.can_sub_file_clipboard_service() {
                    noperms.push(super::clipboard_service::FILE_NAME);
                }
                if !self.audio_enabled() {
                    noperms.push(super::audio_service::NAME);
                }
                let mut s = s.write().unwrap();
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                let _h = try_start_record_cursor_pos();
                self.auto_disconnect_timer = Self::get_auto_disconenct_timer();
                s.try_add_monitor_service(self.display_idx);
                s.add_monitor_connection(self.inner.clone(), &noperms, self.display_idx);
            }
        }
    }

    #[cfg(windows)]
    fn handle_windows_specific_session(
        &mut self,
        pi: &mut PeerInfo,
        wait_session_id_confirm: &mut bool,
    ) {
        let sessions = crate::platform::get_available_sessions(true);
        if let Some(current_sid) = crate::platform::get_current_process_session_id() {
            if crate::platform::is_installed()
                && crate::platform::is_share_rdp()
                && raii::AuthedConnID::non_port_forward_conn_count() == 1
                && sessions.len() > 1
                && sessions.iter().any(|e| e.sid == current_sid)
                && get_version_number(&self.lr.version) >= get_version_number("1.2.4")
            {
                pi.windows_sessions = Some(WindowsSessions {
                    sessions,
                    current_sid,
                    ..Default::default()
                })
                .into();
                *wait_session_id_confirm = true;
            }
        }
    }

    fn on_remote_authorized(&self) {
        self.update_codec_on_login();
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if config::option2bool(
            "allow-remove-wallpaper",
            &Config::get_option("allow-remove-wallpaper"),
        ) {
            // multi connections set once
            let mut wallpaper = WALLPAPER_REMOVER.lock().unwrap();
            if wallpaper.is_none() {
                match crate::platform::WallPaperRemover::new() {
                    Ok(remover) => {
                        *wallpaper = Some(remover);
                    }
                    Err(e) => {
                        log::info!("create wallpaper remover failed: {:?}", e);
                    }
                }
            }
        }
    }

    fn peer_keyboard_enabled(&self) -> bool {
        self.keyboard && !self.disable_keyboard
    }

    fn clipboard_enabled(&self) -> bool {
        self.clipboard && !self.disable_clipboard
    }

    #[inline]
    fn can_sub_clipboard_service(&self) -> bool {
        self.clipboard_enabled()
            && self.peer_keyboard_enabled()
            && crate::get_builtin_option(keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION) != "Y"
    }

    fn audio_enabled(&self) -> bool {
        self.audio && !self.disable_audio
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    fn file_transfer_enabled(&self) -> bool {
        self.file && self.enable_file_transfer
    }

    #[cfg(feature = "unix-file-copy-paste")]
    fn can_sub_file_clipboard_service(&self) -> bool {
        self.clipboard_enabled()
            && self.file_transfer_enabled()
            && crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) != "Y"
    }

    fn try_start_cm(&mut self, peer_id: String, name: String, authorized: bool) {
        self.send_to_cm(ipc::Data::Login {
            id: self.inner.id(),
            is_file_transfer: self.file_transfer.is_some(),
            is_view_camera: self.view_camera,
            is_terminal: self.terminal,
            port_forward: self.port_forward_address.clone(),
            peer_id,
            name,
            avatar: self.lr.avatar.clone(),
            authorized,
            keyboard: self.keyboard,
            clipboard: self.clipboard,
            audio: self.audio,
            file: self.file,
            file_transfer_enabled: self.file,
            restart: self.restart,
            recording: self.recording,
            block_input: self.block_input,
            privacy_mode: self.privacy_mode,
            from_switch: self.from_switch,
        });
    }

    #[inline]
    fn send_to_cm(&mut self, data: ipc::Data) {
        self.tx_to_cm.send(data).ok();
    }

    fn handle_port_forward_channel(&mut self, ch: PortForwardChannel) {
        let Some(mux) = self.port_forward_mux.as_mut() else {
            log::debug!("port forward channel frame on a non-multiplexed connection");
            return;
        };
        mux.handle(ch, || {
            Self::permission(keys::OPTION_ENABLE_TUNNEL, &self.control_permissions)
        });
    }

    #[inline]
    fn send_fs(&mut self, data: ipc::FS) {
        self.send_to_cm(ipc::Data::FS(data));
    }

    async fn send_login_error<T: std::string::ToString>(&mut self, err: T) {
        let mut msg_out = Message::new();
        let mut res = LoginResponse::new();
        res.set_error(err.to_string());
        res.trusted_device_v2_supported =
            self.lr.trusted_device_v2_supported && self.trusted_device.is_some();
        msg_out.set_login_response(res);
        self.send(msg_out).await;
    }

    async fn send_login_error_before_close<T: std::string::ToString>(&mut self, err: T) {
        let mut msg_out = Message::new();
        let mut res = LoginResponse::new();
        res.set_error(err.to_string());
        res.trusted_device_v2_supported =
            self.lr.trusted_device_v2_supported && self.trusted_device.is_some();
        msg_out.set_login_response(res);
        self.send_before_close(msg_out).await;
    }

    /// For the last message before the connection closes, so WebRTC and KCP get to deliver it.
    async fn send_before_close(&mut self, msg: Message) {
        match self.stream.send(&msg).await {
            Ok(()) => self.sent_final_message = true,
            Err(err) => log::debug!("Failed to send the last message before closing: {err}"),
        }
    }

    #[inline]
    pub fn send_block_input_error(
        s: &Sender,
        state: back_notification::BlockInputState,
        details: String,
    ) {
        let mut misc = Misc::new();
        let mut back_notification = BackNotification {
            details,
            ..Default::default()
        };
        back_notification.set_block_input_state(state);
        misc.set_back_notification(back_notification);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        s.send((Instant::now(), Arc::new(msg_out))).ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_mouse(
        &self,
        msg: MouseEvent,
        conn_id: i32,
        username: String,
        argb: u32,
        simulate: bool,
        show_cursor: bool,
    ) {
        self.tx_input
            .send(MessageInput::Mouse(InputMouse {
                msg,
                conn_id,
                username,
                argb,
                simulate,
                show_cursor,
            }))
            .ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_pointer(&self, msg: PointerDeviceEvent, conn_id: i32) {
        self.tx_input
            .send(MessageInput::Pointer((msg, conn_id)))
            .ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_key(&self, msg: KeyEvent, press: bool) {
        // to-do: if is the legacy mode, and the key is function key "LockScreen".
        // Switch to the primary display.
        self.tx_input.send(MessageInput::Key((msg, press))).ok();
    }

    // Auto Login: the password and Return the client would otherwise type itself, typed only if a
    // check right before finds the logon or lock screen.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    async fn type_auto_login_password(tx_input: std_mpsc::Sender<MessageInput>, password: String) {
        // Fork: takes the input channel, not `&self`. The fork's Connection holds feedback sinks that
        // are Send but not Sync, so a borrowed Connection in this future would make the session
        // future non-Send.
        // A peer can send this at any rate, hence the throttled logs.
        let at_logon_screen = tokio::task::spawn_blocking(crate::platform::is_logon_screen)
            .await
            .unwrap_or_else(|e| {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    error,
                    "Failed to check the logon screen: {}",
                    e
                );
                false
            });
        if !at_logon_screen {
            hbb_common::throttled_log!(
                Duration::from_secs(60),
                info,
                "Auto login dropped, not at the logon or lock screen"
            );
            return;
        }
        let mut key_event = KeyEvent::new();
        key_event.mode = KeyboardMode::Legacy.into();
        key_event.press = true;
        key_event.set_seq(password);
        // Same as `input_key`.
        tx_input.send(MessageInput::Key((key_event.clone(), false))).ok();
        key_event.set_control_key(ControlKey::Return);
        CLICK_TIME.store(get_time(), Ordering::SeqCst);
        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
        tx_input.send(MessageInput::Key((key_event, true))).ok();
    }

    fn verify_h1(&self, h1: &[u8]) -> bool {
        let mut hasher2 = Sha256::new();
        hasher2.update(h1);
        hasher2.update(self.hash.challenge.as_bytes());
        // A normal `==` on slices may short-circuit on the first mismatch, which can leak how many leading
        // bytes matched via timing. In typical remote scenarios this is difficult to exploit due to network
        // jitter, changing challenges, and login attempt throttling, but a constant-time comparison here is
        // low-cost defensive programming.
        constant_time_eq(&hasher2.finalize()[..], &self.lr.password[..])
    }

    fn validate_password_plain(&self, password: &str) -> bool {
        if password.is_empty() {
            return false;
        }

        let mut hasher = Sha256::new();
        hasher.update(password.as_bytes());
        hasher.update(self.hash.salt.as_bytes());
        let h1_plain = hasher.finalize();
        self.verify_h1(&h1_plain[..])
    }

    fn validate_password_storage(&self, storage: &str) -> bool {
        if storage.is_empty() {
            return false;
        }

        // Use strict decode success to detect hashed storage.
        // If decode fails, treat as legacy plaintext storage for compatibility.
        if let Some(h1) = decode_permanent_password_h1_from_storage(storage) {
            return self.verify_h1(&h1[..]);
        }

        // Legacy plaintext storage path.
        self.validate_password_plain(storage)
    }

    fn validate_preset_password_storage(&self, storage: &str, salt: &str) -> bool {
        if salt.is_empty() {
            return self.validate_password_plain(storage);
        }
        let Some(h1) = decode_preset_password_h1_from_storage(storage) else {
            return false;
        };
        self.verify_h1(&h1[..])
    }

    // This is coarse brute-force protection for the current temporary password value.
    // We only care whether the active temporary password itself was presented correctly,
    // not whether later authorization steps succeed. A successful temporary-password
    // match clears this state immediately, and the counter also resets whenever the
    // temporary password changes or is rotated.
    fn check_update_temporary_password(&self, temporary_password_success: bool) {
        const MAX_CONSECUTIVE_FAILURES: i32 = 10;
        #[derive(Default)]
        struct State {
            password: String,
            failures: i32,
        }
        lazy_static::lazy_static! {
            static ref TEMPORARY_PASSWORD_FAILURES: Mutex<State> =
                Mutex::new(State::default());
        }

        if !password::temporary_enabled() {
            return;
        }

        let mut state = TEMPORARY_PASSWORD_FAILURES.lock().unwrap();
        let current_password = password::temporary_password();
        if current_password.is_empty() {
            return;
        }
        if state.password != current_password {
            state.password = current_password;
            state.failures = 0;
        }

        if temporary_password_success {
            state.failures = 0;
            return;
        }
        state.failures += 1;

        if state.failures < MAX_CONSECUTIVE_FAILURES {
            return;
        }

        password::update_temporary_password();
        let new_password = password::temporary_password();
        log::warn!(
            "Temporary password rotated after too many consecutive wrong attempts: failures={}, ip={}",
            state.failures,
            self.ip,
        );
        state.password = new_password;
        state.failures = 0;
    }

    fn validate_password(&mut self, allow_permanent_password: bool) -> bool {
        if password::temporary_enabled() {
            let password = password::temporary_password();
            if self.validate_password_plain(&password) {
                self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::TemporaryPassword);
                raii::AuthedConnID::update_or_insert_session(
                    self.session_key(),
                    Some(password),
                    Some(false),
                );
                self.check_update_temporary_password(true);
                return true;
            }
        }
        if password::permanent_enabled() || allow_permanent_password {
            let print_fallback = || {
                if allow_permanent_password && !password::permanent_enabled() {
                    log::info!("Permanent password accepted via logon-screen fallback");
                }
            };
            // Strictly check storage usability before auth so malformed encrypted/hash storage
            // cannot fall back to being accepted as legacy plaintext.
            let (local_storage, local_salt) =
                Config::get_local_permanent_password_storage_and_salt();
            if !local_storage.is_empty() {
                if local_permanent_password_storage_is_usable_for_auth(&local_storage, &local_salt)
                    && self.validate_password_storage(&local_storage)
                {
                    self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::PermanentPassword);
                    print_fallback();
                    return true;
                }
            } else {
                let (hard, salt) = Config::get_preset_password_storage_and_salt();
                if preset_permanent_password_storage_is_usable_for_auth(&hard, &salt)
                    && self.validate_preset_password_storage(&hard, &salt)
                {
                    self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::PermanentPassword);
                    print_fallback();
                    return true;
                }
            }
        }
        false
    }

    fn is_recent_session(&mut self, tfa: bool) -> bool {
        SESSIONS
            .lock()
            .unwrap()
            .retain(|_, s| s.last_recv_time.lock().unwrap().elapsed() < SESSION_TIMEOUT);
        let session = SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.to_owned());
        // last_recv_time is a mutex variable shared with connection, can be updated lively.
        if let Some(session) = session {
            if !self.lr.password.is_empty()
                && (tfa && session.tfa
                    || !tfa && self.validate_password_plain(&session.random_password))
            {
                if tfa {
                    self.set_conn_audit_two_factor(ConnAuditTwoFactor::Totp);
                } else {
                    self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::TemporaryPassword);
                }
                log::info!("is recent session");
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn is_permission_enabled_locally(enable_prefix_option: &str) -> bool {
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let access_mode = Config::get_option("access-mode");
            if access_mode == "full" {
                return true;
            } else if access_mode == "view" {
                return false;
            }
        }
        config::option2bool(
            enable_prefix_option,
            &Config::get_option(enable_prefix_option),
        )
    }

    fn permission(
        enable_prefix_option: &str,
        control_permissions: &Option<ControlPermissions>,
    ) -> bool {
        use hbb_common::rendezvous_proto::control_permissions::Permission;
        if let Some(control_permissions) = control_permissions {
            let permission = match enable_prefix_option {
                keys::OPTION_ENABLE_KEYBOARD => Some(Permission::keyboard),
                keys::OPTION_ENABLE_REMOTE_PRINTER => Some(Permission::remote_printer),
                keys::OPTION_ENABLE_CLIPBOARD => Some(Permission::clipboard),
                keys::OPTION_ENABLE_FILE_TRANSFER => Some(Permission::file),
                keys::OPTION_ENABLE_AUDIO => Some(Permission::audio),
                keys::OPTION_ENABLE_CAMERA => Some(Permission::camera),
                keys::OPTION_ENABLE_TERMINAL => Some(Permission::terminal),
                keys::OPTION_ENABLE_TUNNEL => Some(Permission::tunnel),
                keys::OPTION_ENABLE_REMOTE_RESTART => Some(Permission::restart),
                keys::OPTION_ENABLE_RECORD_SESSION => Some(Permission::recording),
                keys::OPTION_ENABLE_BLOCK_INPUT => Some(Permission::block_input),
                keys::OPTION_ENABLE_PRIVACY_MODE => Some(Permission::privacy_mode),
                _ => None,
            };
            if let Some(permission) = permission {
                if let Some(enabled) =
                    crate::get_control_permission(control_permissions.permissions, permission)
                {
                    return enabled;
                }
            }
        }
        Self::is_permission_enabled_locally(enable_prefix_option)
    }

    fn update_codec_on_login(&self) {
        use scrap::codec::{Encoder, EncodingUpdate::*};
        if let Some(o) = self.lr.clone().option.as_ref() {
            if let Some(q) = o.supported_decoding.clone().take() {
                Encoder::update(Update(self.inner.id(), q));
            } else {
                Encoder::update(NewOnlyVP9(self.inner.id()));
            }
        } else {
            Encoder::update(NewOnlyVP9(self.inner.id()));
        }
    }

    fn reset_session_scope_for_login(&mut self) {
        self.file_transfer = None;
        self.view_camera = false;
        self.terminal = false;
        self.port_forward_address.clear();
        self.terminal_persistent = false;
    }

    // Approval and whitelist decisions must stay bound to the same controller identity and
    // session scope across authentication retries.
    fn login_scope_digest(lr: &LoginRequest) -> [u8; 32] {
        let mut hasher = Sha256::new();
        // Length-prefixed so adjacent fields cannot alias.
        let mut push = |bytes: &[u8]| {
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        };
        push(lr.my_id.as_bytes());
        // Payloads are destructured exhaustively: a new field fails to compile until it is
        // either latched here or deliberately ignored.
        match lr.union.as_ref() {
            Some(login_request::Union::FileTransfer(ft)) => {
                let FileTransfer {
                    dir,
                    show_hidden,
                    special_fields: _,
                } = ft;
                push(b"file_transfer");
                push(dir.as_bytes());
                push(&[*show_hidden as u8]);
            }
            Some(login_request::Union::ViewCamera(vc)) => {
                let ViewCamera { special_fields: _ } = vc;
                push(b"view_camera");
            }
            Some(login_request::Union::Terminal(t)) => {
                let Terminal {
                    service_id,
                    special_fields: _,
                } = t;
                push(b"terminal");
                push(service_id.as_bytes());
            }
            Some(login_request::Union::PortForward(pf)) => {
                let PortForward {
                    host,
                    port,
                    multiplex,
                    special_fields: _,
                } = pf;
                push(b"port_forward");
                push(host.as_bytes());
                push(&port.to_le_bytes());
                push(&[*multiplex as u8]);
            }
            // Variants this build does not know execute as remote, so they latch as remote.
            None | Some(_) => push(b"remote"),
        }
        hasher.finalize().into()
    }

    // Logging only; security decisions compare digests.
    fn login_scope_kind(lr: &LoginRequest) -> &'static str {
        match lr.union.as_ref() {
            Some(login_request::Union::FileTransfer(_)) => "file_transfer",
            Some(login_request::Union::ViewCamera(_)) => "view_camera",
            Some(login_request::Union::Terminal(_)) => "terminal",
            Some(login_request::Union::PortForward(_)) => "port_forward",
            _ => "remote",
        }
    }

    async fn check_login_scope(&mut self, lr: &LoginRequest) -> bool {
        let requested = Self::login_scope_digest(lr);
        match self.login_scope {
            Some(initial) if initial != requested => {
                // self.lr still holds the first accepted request, whose scope is the latched one.
                log::warn!(
                    "Rejected login scope change: conn_id={}, initial={}, requested={}",
                    self.inner.id(),
                    Self::login_scope_kind(&self.lr),
                    Self::login_scope_kind(lr),
                );
                self.send_login_error_before_close("Connection not allowed")
                    .await;
                false
            }
            Some(_) => true,
            None => {
                self.login_scope = Some(requested);
                true
            }
        }
    }

    async fn handle_login_request_without_validation(&mut self, lr: &LoginRequest) {
        self.lr = lr.clone();
        self.peer_argb = crate::str2color(&format!("{}{}", &lr.my_id, &lr.my_platform), 0xff);
        if let Some(o) = lr.option.as_ref() {
            self.options_in_login = Some(o.clone());
        }
        self.video_ack_required = lr.video_ack_required;
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn try_start_cm_ipc(&mut self) {
        if let Some(p) = self.start_cm_ipc_para.take() {
            tokio::spawn(async move {
                #[cfg(windows)]
                let tx_from_cm_clone = p.tx_from_cm.clone();
                if let Err(err) = start_ipc(p.rx_to_cm, p.tx_from_cm).await {
                    log::warn!("ipc to connection manager exit: {}", err);
                    // https://github.com/rustdesk/rustdesk-server-pro/discussions/382#discussioncomment-10525725, cm may start failed
                    #[cfg(windows)]
                    if !crate::platform::is_prelogin()
                        && !err.to_string().contains(crate::platform::EXPLORER_EXE)
                        && !crate::hbbs_http::sync::is_pro()
                    {
                        allow_err!(tx_from_cm_clone.send(Data::CmErr(err.to_string())));
                    }
                }
            });
            #[cfg(all(windows, feature = "flutter"))]
            std::thread::spawn(move || {
                if crate::is_server() && !crate::check_process("--tray", false) {
                    crate::platform::run_as_user(vec!["--tray"]).ok();
                }
            });
        }
    }

    /// b30: every input message (`udp_video::input::is_lane_input`: mouse, key, pointer device,
    /// gamepad), from TCP (`on_message`, after its session-scope check) and from the lane
    /// (`on_lane_input`, after the same check): permission, primary-viewer and auto-disconnect
    /// rules in one place.
    async fn on_input_message(&mut self, msg: Message) {
        if !self.authorized || self.port_forward_socket.is_some() {
            return;
        }
        // Drives this host's input (mouse, keys, touch, pad): the same rule on every route.
        #[allow(unused_variables)]
        let permitted = Self::input_permitted(
            &msg,
            self.is_authed_remote_conn(),
            self.is_authed_view_camera_conn(),
            self.peer_keyboard_enabled(),
        );
        // Primary viewer rule: input from a viewer with control marks it primary.
        if matches!(
            msg.union,
            Some(message::Union::MouseEvent(_))
                | Some(message::Union::PointerDeviceEvent(_))
                | Some(message::Union::KeyEvent(_))
        ) && self.peer_keyboard_enabled()
        {
            self.inner.on_input();
        }
        match msg.union {
            #[allow(unused_mut)]
            Some(message::Union::MouseEvent(mut me)) => {
                if self.is_authed_view_camera_conn() {
                    return;
                }
                #[cfg(target_os = "android")]
                if !self.peer_keyboard_enabled() {
                    self.update_auto_disconnect_timer();
                    return;
                }
                #[cfg(any(target_os = "android", target_os = "ios"))]
                if let Err(e) = call_main_service_pointer_input("mouse", me.mask, me.x, me.y) {
                    log::debug!("call_main_service_pointer_input fail:{}", e);
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if permitted {
                    // A touch viewer asks what its click put the keyboard focus on
                    // (see text_focus.rs). The first mouse event announces that this
                    // host answers, so the viewer waits for it from its first click on.
                    #[cfg(windows)]
                    if self.lr.my_platform == hbb_common::whoami::Platform::Android.to_string() {
                        // Its own pointer shows where the mouse is: keep the cursor out
                        // of the picture of a virtual display (see cursor_hider.rs).
                        super::cursor_hider::hold(self.inner.id());
                        if let Some(tx) = self.inner.tx.as_ref() {
                            if !self.text_focus_announced {
                                self.text_focus_announced = true;
                                tx.send((
                                    Instant::now(),
                                    Arc::new(super::text_focus::message(
                                        super::text_focus::UNKNOWN,
                                    )),
                                ))
                                .ok();
                            }
                            if is_left_up(&me) {
                                super::text_focus::on_left_up(tx.clone());
                            }
                        }
                    }
                    if is_left_up(&me) {
                        CLICK_TIME.store(get_time(), Ordering::SeqCst);
                    } else {
                        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                    }
                    #[cfg(target_os = "macos")]
                    self.retina.on_mouse_event(&mut me, self.display_idx);
                    super::stream_size::on_mouse_event(&mut me);
                    self.input_mouse(
                        me,
                        self.inner.id(),
                        self.lr.my_name.clone(),
                        self.peer_argb,
                        true,
                        self.show_my_cursor,
                    );
                } else if self.show_my_cursor {
                    #[cfg(target_os = "macos")]
                    self.retina.on_mouse_event(&mut me, self.display_idx);
                    super::stream_size::on_mouse_event(&mut me);
                    self.input_mouse(
                        me,
                        self.inner.id(),
                        self.lr.my_name.clone(),
                        self.peer_argb,
                        false,
                        true,
                    );
                }
                self.update_auto_disconnect_timer();
            }
            Some(message::Union::PointerDeviceEvent(pde)) => {
                if self.is_authed_view_camera_conn() {
                    return;
                }
                #[cfg(target_os = "android")]
                if !self.peer_keyboard_enabled() {
                    self.update_auto_disconnect_timer();
                    return;
                }
                #[cfg(any(target_os = "android", target_os = "ios"))]
                if let Err(e) = match pde.union {
                    Some(pointer_device_event::Union::TouchEvent(touch)) => match touch.union {
                        Some(touch_event::Union::PanStart(pan_start)) => {
                            call_main_service_pointer_input("touch", 4, pan_start.x, pan_start.y)
                        }
                        Some(touch_event::Union::PanUpdate(pan_update)) => {
                            call_main_service_pointer_input("touch", 5, pan_update.x, pan_update.y)
                        }
                        Some(touch_event::Union::PanEnd(pan_end)) => {
                            call_main_service_pointer_input("touch", 6, pan_end.x, pan_end.y)
                        }
                        _ => Ok(()),
                    },
                    _ => Ok(()),
                } {
                    log::debug!("call_main_service_pointer_input fail:{}", e);
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if permitted {
                    MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                    self.input_pointer(pde, self.inner.id());
                }
                self.update_auto_disconnect_timer();
            }
            #[cfg(any(target_os = "ios"))]
            Some(message::Union::KeyEvent(..)) => {}
            #[cfg(any(target_os = "android"))]
            Some(message::Union::KeyEvent(mut me)) => {
                if self.is_authed_view_camera_conn() {
                    return;
                }
                if !self.peer_keyboard_enabled() {
                    return;
                }
                let key = match me.mode.enum_value() {
                    Ok(KeyboardMode::Map) => Some(crate::keyboard::keycode_to_rdev_key(me.chr())),
                    Ok(KeyboardMode::Translate) => {
                        if let Some(key_event::Union::Chr(code)) = me.union {
                            Some(crate::keyboard::keycode_to_rdev_key(code & 0x0000FFFF))
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
                .filter(crate::keyboard::is_modifier);

                let is_press = (me.press || me.down) && !(crate::is_modifier(&me) || key.is_some());

                if let Some(key) = key {
                    if is_press {
                        self.pressed_modifiers.insert(key);
                    } else {
                        self.pressed_modifiers.remove(&key);
                    }
                }

                let mut modifiers = vec![];

                for key in self.pressed_modifiers.iter() {
                    if let Some(control_key) = map_key_to_control_key(key) {
                        modifiers.push(EnumOrUnknown::new(control_key));
                    }
                }

                me.modifiers = modifiers;

                let encode_result = me.write_to_bytes();

                match encode_result {
                    Ok(data) => {
                        let result = call_main_service_key_event(&data);
                        if let Err(e) = result {
                            log::debug!("call_main_service_key_event fail: {}", e);
                        }
                    }
                    Err(e) => {
                        log::debug!("encode key event fail: {}", e);
                    }
                }
            }
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            Some(message::Union::KeyEvent(me)) => {
                if self.is_authed_view_camera_conn() {
                    return;
                }
                if permitted {
                    // https://github.com/rustdesk/rustdesk/issues/8633
                    MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);

                    let key = match me.mode.enum_value() {
                        Ok(KeyboardMode::Map) => {
                            Some(crate::keyboard::keycode_to_rdev_key(me.chr()))
                        }
                        Ok(KeyboardMode::Translate) => {
                            if let Some(key_event::Union::Chr(code)) = me.union {
                                Some(crate::keyboard::keycode_to_rdev_key(code & 0x0000FFFF))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                    .filter(crate::keyboard::is_modifier);

                    // handle all down as press
                    // fix unexpected repeating key on remote linux, seems also fix abnormal alt/shift, which
                    // make sure all key are released
                    // https://github.com/rustdesk/rustdesk/issues/6793
                    let is_press = if cfg!(target_os = "linux") {
                        (me.press || me.down) && !(crate::is_modifier(&me) || key.is_some())
                    } else {
                        me.press
                    };

                    if let Some(key) = key {
                        if is_press {
                            self.pressed_modifiers.insert(key);
                        } else {
                            self.pressed_modifiers.remove(&key);
                        }
                    }

                    if is_press {
                        match me.union {
                            Some(key_event::Union::Unicode(_)) | Some(key_event::Union::Seq(_)) => {
                                self.input_key(me, false);
                            }
                            _ => {
                                self.input_key(me, true);
                            }
                        }
                    } else {
                        self.input_key(me, false);
                    }
                }
                self.update_auto_disconnect_timer();
            }
            Some(message::Union::Misc(misc)) => match misc.union {
                // Game mode: the viewer's virtual Xbox 360 pad (gamepad.rs). Input like the
                // keyboard and mouse: remote control with the keyboard permission only.
                #[allow(unused_variables)]
                Some(misc::Union::GamepadState(g)) => {
                    if permitted {
                        self.inner.on_input();
                        self.update_auto_disconnect_timer();
                        #[cfg(windows)]
                        super::gamepad::apply(self.inner.id(), g);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// b30 `h`: the frame-loss verdict waits (its window starts again) while the lane is held
    /// or in its resume grace (`now.0`), on the second after that, and when a hold ended since
    /// the last second (`now.1`, the lane's resume count). `prev` keeps the last second's state.
    fn verdict_hold_quiet(prev: &mut (bool, u64), now: (bool, u64)) -> bool {
        let was = std::mem::replace(prev, now);
        now.0 || was.0 || was.1 != now.1
    }

    /// b30: whether an input message may drive this host's input, on every route: mouse, key
    /// and pointer device events with the keyboard permission outside a camera session, the
    /// gamepad on remote control with the keyboard permission (a mouse event without it may
    /// still move the viewer's cursor picture, which is no input). Anything else is no input.
    fn input_permitted(msg: &Message, remote: bool, camera: bool, keyboard: bool) -> bool {
        match &msg.union {
            Some(message::Union::MouseEvent(_))
            | Some(message::Union::PointerDeviceEvent(_))
            | Some(message::Union::KeyEvent(_)) => keyboard && !camera,
            Some(message::Union::Misc(m)) => {
                matches!(m.union, Some(misc::Union::GamepadState(_))) && remote && keyboard
            }
            _ => false,
        }
    }

    async fn on_message(&mut self, msg: Message) -> bool {
        if let Some(message::Union::Misc(misc)) = &msg.union {
            // Move the CloseReason forward, as this message needs to be received when unauthorized, especially for kcp.
            if let Some(misc::Union::CloseReason(s)) = &misc.union {
                log::info!("receive close reason: {}", s);
                self.on_close("Peer close", true).await;
                raii::AuthedConnID::check_remove_session(self.inner.id(), self.session_key());
                return false;
            }
        }
        if self.authorized {
            if matches!(msg.union.as_ref(), Some(message::Union::LoginRequest(_))) {
                return true;
            }
            if let Some(message) = self.authorized_scope_violation(&msg) {
                return self.handle_authorized_scope_violation(message).await;
            }
        }
        // After handling CloseReason messages, proceed to process other message types
        if let Some(message::Union::LoginRequest(lr)) = msg.union {
            if !self.check_login_scope(&lr).await {
                return false;
            }
            self.awaiting_2fa = false;
            self.trusted_device = None;
            if !self.authorized {
                self.require_2fa = crate::auth_2fa::get_2fa(None);
            }
            self.handle_login_request_without_validation(&lr).await;
            if self.authorized {
                return true;
            }
            self.reset_session_scope_for_login();
            if !self.check_id_whitelist().await {
                return false;
            }
            match lr.union {
                Some(login_request::Union::FileTransfer(ft)) => {
                    if !Self::permission(
                        keys::OPTION_ENABLE_FILE_TRANSFER,
                        &self.control_permissions,
                    ) {
                        self.send_login_error("No permission of file transfer")
                            .await;
                        sleep(1.).await;
                        return false;
                    }
                    self.file_transfer = Some((ft.dir, ft.show_hidden));
                }
                Some(login_request::Union::ViewCamera(_vc)) => {
                    if !Self::permission(keys::OPTION_ENABLE_CAMERA, &self.control_permissions) {
                        self.send_login_error("No permission of viewing camera")
                            .await;
                        sleep(1.).await;
                        return false;
                    }
                    self.view_camera = true;
                }
                Some(login_request::Union::Terminal(terminal)) => {
                    if !Self::permission(keys::OPTION_ENABLE_TERMINAL, &self.control_permissions) {
                        self.send_login_error("No permission of terminal").await;
                        sleep(1.).await;
                        return false;
                    }
                    #[cfg(target_os = "windows")]
                    if !lr.os_login.username.is_empty() && !crate::platform::is_installed() {
                        self.send_login_error("Supported only in the installed version.")
                            .await;
                        sleep(1.).await;
                        return false;
                    }

                    self.terminal = true;
                    if let Some(o) = self.options_in_login.as_ref() {
                        self.terminal_persistent =
                            o.terminal_persistent.enum_value() == Ok(BoolOption::Yes);
                    }
                    self.terminal_service_id = terminal.service_id;
                }
                Some(login_request::Union::PortForward(mut pf)) => {
                    if !Self::permission(keys::OPTION_ENABLE_TUNNEL, &self.control_permissions) {
                        self.send_login_error("No permission of IP tunneling").await;
                        sleep(1.).await;
                        return false;
                    }
                    let (addr, _is_rdp) = Self::normalize_port_forward_target(&mut pf);
                    self.port_forward_address = addr;
                }
                _ => {
                    if !self.check_privacy_mode_on().await {
                        return false;
                    }
                }
            }

            self.stream.set_send_timeout(
                if self.file_transfer.is_some()
                    || self.terminal
                    || matches!(self.lr.union, Some(login_request::Union::PortForward(_)))
                {
                    SEND_TIMEOUT_OTHER
                } else {
                    SEND_TIMEOUT_VIDEO
                },
            );

            if !crate::common::is_direct_ip_access(&lr.username) && lr.username != Config::get_id()
            {
                self.send_login_error_before_close(crate::client::LOGIN_MSG_OFFLINE)
                    .await;
                return false;
            }

            #[cfg(target_os = "windows")]
            if self.terminal
                && lr.os_login.username.trim().is_empty()
                && crate::platform::is_prelogin()
            {
                self.send_login_error(
                    "No active console user logged on, please connect and logon first.",
                )
                .await;
                sleep(1.).await;
                return false;
            }

            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if !should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                self.try_start_cm_ipc();
            }

            // https://github.com/rustdesk/rustdesk-server-pro/discussions/646
            // `is_logon` is used to check login with `OPTION_ALLOW_LOGON_SCREEN_PASSWORD` == "Y".
            // `is_logon_ui()` is a fallback for logon UI detection on Windows.
            #[cfg(target_os = "windows")]
            let is_logon = || {
                crate::platform::is_prelogin() || crate::platform::is_locked() || {
                    match crate::platform::is_logon_ui() {
                        Ok(result) => result,
                        Err(e) => {
                            log::error!("Failed to detect logon UI: {:?}", e);
                            false
                        }
                    }
                }
            };
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let is_logon = || crate::platform::is_prelogin() || crate::platform::is_locked();
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let is_logon = || crate::platform::is_prelogin();

            let allow_logon_screen_password =
                crate::get_builtin_option(keys::OPTION_ALLOW_LOGON_SCREEN_PASSWORD) == "Y"
                    && is_logon();

            if (password::approve_mode() == ApproveMode::Click && !allow_logon_screen_password)
                || password::approve_mode() == ApproveMode::Both && !password::has_valid_password()
            {
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                    if let Some(keep_alive) = self.prepare_terminal_login_for_authorization().await
                    {
                        return keep_alive;
                    }
                }
                self.try_start_cm(lr.my_id, lr.my_name, false);
                if hbb_common::get_version_number(&lr.version)
                    >= hbb_common::get_version_number("1.2.0")
                {
                    self.send_login_error(crate::client::LOGIN_MSG_NO_PASSWORD_ACCESS)
                        .await;
                }
                return true;
            } else if self.is_recent_session(false) {
                if !self.send_logon_response_and_keep_alive().await {
                    return false;
                }
                self.try_start_cm(lr.my_id.clone(), lr.my_name.clone(), self.authorized);
            } else if lr.password.is_empty() {
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                    if let Some(keep_alive) = self.prepare_terminal_login_for_authorization().await
                    {
                        return keep_alive;
                    }
                }
                self.try_start_cm(lr.my_id, lr.my_name, false);
            } else {
                let (failure, res) = self.check_failure(0).await;
                if !res {
                    return true;
                }
                if !self.validate_password(allow_logon_screen_password) {
                    self.update_failure_with_scope(failure, false, 0, FailureScope::Default);
                    self.check_update_temporary_password(false);
                    self.send_login_error(crate::client::LOGIN_MSG_PASSWORD_WRONG)
                        .await;
                    self.try_start_cm(lr.my_id, lr.my_name, false);
                } else {
                    self.update_failure_with_scope(failure, true, 0, FailureScope::Default);
                    if !self.begin_trusted_device().await {
                        return false;
                    }
                    if !self.send_logon_response_and_keep_alive().await {
                        return false;
                    }
                    self.try_start_cm(lr.my_id, lr.my_name, self.authorized);
                }
            }
        } else if let Some(message::Union::Auth2fa(tfa)) = msg.union {
            // A 2FA response may arrive after click authorization has completed.
            // Ignore it unless this connection is still waiting for the response.
            if !self.awaiting_2fa {
                return true;
            }
            let (failure, res) = self.check_failure(1).await;
            if !res {
                return true;
            }
            if let Some(totp) = self.require_2fa.as_ref() {
                if let Ok(res) = totp.check_current(&tfa.code) {
                    if res {
                        self.update_failure(failure, true, 1);
                        self.require_2fa.take();
                        self.set_conn_audit_two_factor(ConnAuditTwoFactor::Totp);
                        if let Some(attempt) = self.trusted_device.as_mut() {
                            attempt.enroll = tfa.trust_this_device;
                        }
                        raii::AuthedConnID::set_session_2fa(self.session_key());
                        if !self.send_logon_response_and_keep_alive().await {
                            return false;
                        }
                        self.try_start_cm(
                            self.lr.my_id.to_owned(),
                            self.lr.my_name.to_owned(),
                            self.authorized,
                        );
                    } else {
                        self.update_failure(failure, false, 1);
                        self.send_login_error(crate::client::LOGIN_MSG_2FA_WRONG)
                            .await;
                    }
                }
            }
        } else if let Some(message::Union::TestDelay(t)) = msg.union {
            if t.from_client {
                let mut msg_out = Message::new();
                msg_out.set_test_delay(t);
                self.inner.send(msg_out.into());
            } else {
                if let Some(tm) = self.last_test_delay {
                    self.last_test_delay = None;
                    self.vfb_tdelay_n = self.vfb_tdelay_n.saturating_add(1);
                    let new_delay = tm.elapsed().as_millis() as u32;
                    // A live UDP lane carries the video: TestDelay on the near-idle TCP stream
                    // no longer sees the video queue, so QoS gets the lane's signal instead.
                    let (qos_delay, penalised) = self
                        .udp_video
                        .as_ref()
                        .and_then(|l| l.qos_delay(new_delay))
                        .unwrap_or((new_delay, false));
                    // video-feedback-qos=Y: the viewer's queueing delay and UDP loss (M23),
                    // one loss penalty per sample at most.
                    let qos_delay = match self.video_feedback.as_mut() {
                        Some(fb) => fb.qos_delay(qos_delay, penalised),
                        None => qos_delay,
                    };
                    video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_network_delay(self.inner.id(), qos_delay);
                    self.network_delay = new_delay;
                }
            }
        } else if let Some(message::Union::SwitchSidesResponse(_s)) = msg.union {
            #[cfg(feature = "flutter")]
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if let Some(lr) = _s.lr.clone().take() {
                SWITCH_SIDES_UUID
                    .lock()
                    .unwrap()
                    .retain(|_, v| v.0.elapsed() < SWITCH_SIDES_UUID_TTL);
                let uuid_old = SWITCH_SIDES_UUID.lock().unwrap().remove(&lr.my_id);
                if let Ok(uuid) = uuid::Uuid::from_slice(_s.uuid.to_vec().as_ref()) {
                    if let Some((_instant, uuid_old)) = uuid_old {
                        if uuid == uuid_old {
                            if lr.union.is_some() {
                                log::warn!(
                                    "Rejected switch sides response for non-remote-desktop session; closing connection"
                                );
                                self.send_login_error_before_close("Connection not allowed")
                                    .await;
                                return false;
                            }
                            self.reset_session_scope_for_login();
                            self.handle_login_request_without_validation(&lr).await;
                            // Switching sides authorizes without a password, so it must not bypass
                            // the whitelist, which can be a locked policy pushed by the server.
                            if !self.check_id_whitelist().await {
                                return false;
                            }
                            self.from_switch = true;
                            self.trusted_device = None;
                            self.set_conn_audit_primary_auth(ConnAuditPrimaryAuth::SwitchSides);
                            if !self.send_logon_response_and_keep_alive().await {
                                return false;
                            }
                            self.try_start_cm(
                                lr.my_id.clone(),
                                lr.my_name.clone(),
                                self.authorized,
                            );
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            self.try_start_cm_ipc();
                        }
                    }
                }
            }
        } else if self.authorized {
            if self.port_forward_socket.is_some() {
                return true;
            }
            // b30 `i`: input goes through `on_input_message`, as lane input does; after a
            // KindInputTcp the TCP copies of input the lane already delivered are skipped.
            if crate::udp_video::input::is_lane_input(&msg) {
                if !self.lane_input.skip_tcp() {
                    self.on_input_message(msg).await;
                }
                return true;
            }
            match msg.union {
                // Upstream's OS-password auto-login (#16520, #17536). Not lane input: mouse, key and
                // pointer events go through `on_input_message` above.
                #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
                Some(message::Union::OsLogin(login)) => {
                    if self.peer_keyboard_enabled() {
                        Self::type_auto_login_password(self.tx_input.clone(), login.password).await;
                    }
                    self.update_auto_disconnect_timer();
                }
                Some(message::Union::Clipboard(cb)) => {
                    if self.should_handle_text_clipboard_message() && self.clipboard_enabled() {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(vec![cb], ClipboardSide::Host);
                        // ios as the controlled side is actually not supported for now.
                        // The following code is only used to preserve the logic of handling text clipboard on mobile.
                        #[cfg(target_os = "ios")]
                        {
                            let content = if cb.compress {
                                hbb_common::compress::decompress(&cb.content)
                            } else {
                                cb.content.into()
                            };
                            if let Ok(content) = String::from_utf8(content) {
                                let data =
                                    HashMap::from([("name", "clipboard"), ("content", &content)]);
                                if let Ok(data) = serde_json::to_string(&data) {
                                    let _ = crate::flutter::push_global_event(
                                        crate::flutter::APP_TYPE_MAIN,
                                        data,
                                    );
                                }
                            }
                        }
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_clipboard(cb);
                    }
                }
                Some(message::Union::MultiClipboards(_mcb)) => {
                    if self.should_handle_text_clipboard_message() && self.clipboard_enabled() {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(_mcb.clipboards, ClipboardSide::Host);
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_multi_clipboards(_mcb);
                    }
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                Some(message::Union::Cliprdr(clip)) => {
                    if let Some(cliprdr::Union::Files(files)) = &clip.union {
                        self.post_file_audit(
                            FileAuditType::RemoteReceive,
                            "",
                            files
                                .files
                                .iter()
                                .map(|f| (f.name.clone(), f.size as i64))
                                .collect::<Vec<(String, i64)>>(),
                            json!({}),
                        );
                    } else if is_file_data_request(&clip)
                        && crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) == "Y"
                    {
                        // One-way file transfer: never serve this side's clipboard files to the peer.
                    } else if let Some(clip) = msg_2_clip(clip) {
                        #[cfg(target_os = "windows")]
                        {
                            self.send_to_cm(ipc::Data::ClipboardFile(clip));
                        }
                        #[cfg(feature = "unix-file-copy-paste")]
                        if crate::is_support_file_copy_paste(&self.lr.version)
                            && self.file_transfer_enabled()
                        {
                            let mut out_msgs = vec![];

                            #[cfg(target_os = "macos")]
                            if clipboard::platform::unix::macos::should_handle_msg(&clip) {
                                if let Err(e) = clipboard::ContextSend::make_sure_enabled() {
                                    log::error!("failed to restart clipboard context: {}", e);
                                } else {
                                    let _ =
                                        clipboard::ContextSend::proc(|context| -> ResultType<()> {
                                            context
                                                .server_clip_file(self.inner.id(), clip)
                                                .map_err(|e| e.into())
                                        });
                                }
                            } else {
                                out_msgs = unix_file_clip::serve_clip_messages(
                                    ClipboardSide::Host,
                                    clip,
                                    self.inner.id(),
                                );
                            }

                            #[cfg(not(target_os = "macos"))]
                            {
                                out_msgs = unix_file_clip::serve_clip_messages(
                                    ClipboardSide::Host,
                                    clip,
                                    self.inner.id(),
                                );
                            }

                            for msg in out_msgs.into_iter() {
                                if let Some(message::Union::Cliprdr(cliprdr)) = msg.union.as_ref() {
                                    if let Some(cliprdr::Union::Files(files)) =
                                        cliprdr.union.as_ref()
                                    {
                                        self.post_file_audit(
                                            FileAuditType::RemoteSend,
                                            "",
                                            files
                                                .files
                                                .iter()
                                                .map(|f| (f.name.clone(), f.size as i64))
                                                .collect::<Vec<(String, i64)>>(),
                                            json!({}),
                                        );
                                        continue;
                                    }
                                }
                                self.send(msg).await;
                            }
                        }
                    }
                }
                Some(message::Union::FileAction(fa)) => {
                    let mut handle_fa = self.file_transfer.is_some();
                    if !handle_fa {
                        if let Some(file_action::Union::Send(s)) = fa.union.as_ref() {
                            if JobType::from_proto(s.file_type) == JobType::Printer {
                                handle_fa = true;
                            }
                        }
                    }
                    if handle_fa {
                        if self.delayed_read_dir.is_some() {
                            if let Some(file_action::Union::ReadDir(rd)) = fa.union {
                                self.delayed_read_dir = Some((rd.path, rd.include_hidden));
                            }
                            return true;
                        }
                        if crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) == "Y" {
                            let mut job_id = None;
                            match &fa.union {
                                Some(file_action::Union::Send(s)) => {
                                    job_id = Some(s.id);
                                }
                                Some(file_action::Union::RemoveFile(rf)) => {
                                    job_id = Some(rf.id);
                                }
                                Some(file_action::Union::Rename(r)) => {
                                    job_id = Some(r.id);
                                }
                                Some(file_action::Union::Create(c)) => {
                                    job_id = Some(c.id);
                                }
                                Some(file_action::Union::RemoveDir(rd)) => {
                                    job_id = Some(rd.id);
                                }
                                _ => {}
                            }
                            if let Some(job_id) = job_id {
                                self.send(fs::new_error(job_id, "one-way-file-transfer-tip", 0))
                                    .await;
                                return true;
                            }
                        }
                        // Android is scoped-storage only: reject any peer supplied path that
                        // escapes the app workspace before it reaches the filesystem.
                        #[cfg(target_os = "android")]
                        {
                            // (path, job id, allow empty) of the peer supplied path this action
                            // operates on.
                            let checked: Option<(&str, i32, bool)> = match &fa.union {
                                Some(file_action::Union::ReadEmptyDirs(rd)) => {
                                    Some((rd.path.as_str(), -1, false))
                                }
                                Some(file_action::Union::ReadDir(rd)) => {
                                    Some((rd.path.as_str(), 0, true))
                                }
                                Some(file_action::Union::AllFiles(f)) => {
                                    Some((f.path.as_str(), f.id, false))
                                }
                                Some(file_action::Union::Send(s)) => {
                                    // Printer jobs read from memory, `path` is only a lookup key.
                                    if JobType::from_proto(s.file_type) == JobType::Generic {
                                        Some((s.path.as_str(), s.id, false))
                                    } else {
                                        None
                                    }
                                }
                                Some(file_action::Union::Receive(r)) => {
                                    Some((r.path.as_str(), r.id, false))
                                }
                                Some(file_action::Union::RemoveDir(d)) => {
                                    Some((d.path.as_str(), d.id, false))
                                }
                                Some(file_action::Union::RemoveFile(f)) => {
                                    Some((f.path.as_str(), f.id, false))
                                }
                                Some(file_action::Union::Create(c)) => {
                                    Some((c.path.as_str(), c.id, false))
                                }
                                Some(file_action::Union::Rename(r)) => {
                                    Some((r.path.as_str(), r.id, false))
                                }
                                _ => None,
                            };
                            if let Some((path, job_id, allow_empty)) = checked {
                                if !crate::common::is_peer_path_allowed_async(path, allow_empty)
                                    .await
                                {
                                    log::warn!(
                                        "Reject file action outside the app workspace: {}",
                                        path
                                    );
                                    if job_id >= 0 {
                                        self.send(fs::new_error(job_id, "Permission denied", -1))
                                            .await;
                                    }
                                    return true;
                                }
                            }
                            if let Some(file_action::Union::Rename(r)) = &fa.union {
                                let destination = std::path::Path::new(&r.path)
                                    .parent()
                                    .map(|parent| parent.join(&r.new_name));
                                let allowed = match destination
                                    .as_deref()
                                    .and_then(std::path::Path::to_str)
                                {
                                    Some(path) => {
                                        crate::common::is_peer_path_allowed_async(path, false).await
                                    }
                                    None => false,
                                };
                                if !allowed {
                                    log::warn!(
                                        "Reject rename destination outside the app workspace: {:?}",
                                        destination
                                    );
                                    self.send(fs::new_error(r.id, "Permission denied", -1))
                                        .await;
                                    return true;
                                }
                            }
                        }
                        match fa.union {
                            Some(file_action::Union::ReadEmptyDirs(rd)) => {
                                self.read_empty_dirs(&rd.path, rd.include_hidden);
                            }
                            Some(file_action::Union::ReadDir(rd)) => {
                                self.read_dir(&rd.path, rd.include_hidden);
                            }
                            Some(file_action::Union::AllFiles(f)) => {
                                #[cfg(target_os = "android")]
                                if fs::android::is_path(std::path::Path::new(&f.path)) {
                                    self.send_fs(ipc::FS::ReadAllFiles {
                                        path: f.path,
                                        id: f.id,
                                        include_hidden: f.include_hidden,
                                        conn_id: self.inner.id(),
                                    });
                                    return true;
                                }
                                if crate::common::need_fs_cm_send_files() {
                                    self.send_fs(ipc::FS::ReadAllFiles {
                                        path: f.path,
                                        id: f.id,
                                        include_hidden: f.include_hidden,
                                        conn_id: self.inner.id(),
                                    });
                                } else {
                                    match fs::get_recursive_files(&f.path, f.include_hidden) {
                                        Err(err) => {
                                            log::error!(
                                                "Failed to get recursive files for {}: {}",
                                                f.path,
                                                err
                                            );
                                            self.send(fs::new_error(f.id, err, -1)).await;
                                        }
                                        Ok(files) => {
                                            if let Err(msg) =
                                                crate::ui_cm_interface::check_file_count_limit(
                                                    files.len(),
                                                )
                                            {
                                                self.send(fs::new_error(f.id, msg, -1)).await;
                                            } else {
                                                self.send(fs::new_dir(f.id, f.path, files)).await;
                                            }
                                        }
                                    }
                                }
                            }
                            Some(file_action::Union::Send(s)) => {
                                // server to client
                                let id = s.id;
                                let path = s.path.clone();
                                let job_type = JobType::from_proto(s.file_type);
                                match job_type {
                                    JobType::Generic => {
                                        let od = can_enable_overwrite_detection(
                                            get_version_number(&self.lr.version),
                                        );
                                        if crate::common::need_fs_cm_send_files() {
                                            // Delegate file reading to CM on Windows
                                            self.cm_read_job_ids.insert(id);
                                            self.send_fs(ipc::FS::ReadFile {
                                                path,
                                                id,
                                                file_num: s.file_num,
                                                include_hidden: s.include_hidden,
                                                conn_id: self.inner.id(),
                                                overwrite_detection: od,
                                                pipelined: true,
                                            });
                                        } else {
                                            // Handle file reading in Connection on non-Windows
                                            let data_source =
                                                fs::DataSource::FilePath(PathBuf::from(&path));
                                            self.create_and_start_read_job(
                                                id,
                                                job_type,
                                                data_source,
                                                s.file_num,
                                                s.include_hidden,
                                                od,
                                                path,
                                                true, // check file count limit
                                            )
                                            .await;
                                        }
                                    }
                                    JobType::Printer => {
                                        if let Some((_, _, data)) = self
                                            .printer_data
                                            .iter()
                                            .position(|(_, p, _)| *p == path)
                                            .map(|index| self.printer_data.remove(index))
                                        {
                                            let data_source = fs::DataSource::MemoryCursor(
                                                std::io::Cursor::new(data),
                                            );
                                            // Printer jobs don't need file count limit check
                                            self.create_and_start_read_job(
                                                id,
                                                job_type,
                                                data_source,
                                                s.file_num,
                                                s.include_hidden,
                                                true, // always enable overwrite detection for printer
                                                path,
                                                false, // no file count limit for printer
                                            )
                                            .await;
                                        } else {
                                            // Ignore this message if the printer data is not found
                                            return true;
                                        }
                                    }
                                }
                                self.file_transferred = true;
                            }
                            Some(file_action::Union::Receive(r)) => {
                                // client to server
                                // note: 1.1.10 introduced identical file detection, which breaks original logic of send/recv files
                                // whenever got send/recv request, check peer version to ensure old version of rustdesk
                                let od = can_enable_overwrite_detection(get_version_number(
                                    &self.lr.version,
                                ));
                                self.send_fs(ipc::FS::NewWrite {
                                    path: r.path.clone(),
                                    id: r.id,
                                    file_num: r.file_num,
                                    files: r
                                        .files
                                        .to_vec()
                                        .drain(..)
                                        .map(|f| (f.name, f.modified_time))
                                        .collect(),
                                    overwrite_detection: od,
                                    total_size: r.total_size,
                                    conn_id: self.inner.id(),
                                });
                                self.post_file_audit(
                                    FileAuditType::RemoteReceive,
                                    &r.path,
                                    Self::get_files_for_audit(fs::JobType::Generic, r.files),
                                    json!({}),
                                );
                                self.file_transferred = true;
                            }
                            Some(file_action::Union::RemoveDir(d)) => {
                                self.send_fs(ipc::FS::RemoveDir {
                                    path: d.path.clone(),
                                    id: d.id,
                                    recursive: d.recursive,
                                });
                                self.file_remove_log_control.on_remove_dir(d);
                            }
                            Some(file_action::Union::RemoveFile(f)) => {
                                self.send_fs(ipc::FS::RemoveFile {
                                    path: f.path.clone(),
                                    id: f.id,
                                    file_num: f.file_num,
                                });
                                self.file_remove_log_control.on_remove_file(f);
                            }
                            Some(file_action::Union::Create(c)) => {
                                self.send_fs(ipc::FS::CreateDir {
                                    path: c.path.clone(),
                                    id: c.id,
                                });
                                self.send_to_cm(ipc::Data::FileTransferLog((
                                    "create_dir".to_string(),
                                    serde_json::to_string(&FileActionLog {
                                        id: c.id,
                                        conn_id: self.inner.id(),
                                        path: c.path,
                                        dir: true,
                                    })
                                    .unwrap_or_default(),
                                )));
                            }
                            Some(file_action::Union::Cancel(c)) => {
                                self.send_fs(ipc::FS::CancelWrite { id: c.id });
                                let _ = self.cm_read_job_ids.remove(&c.id);
                                self.send_fs(ipc::FS::CancelRead {
                                    id: c.id,
                                    conn_id: self.inner.id(),
                                });
                                if let Some(job) = fs::remove_job(c.id, &mut self.read_jobs) {
                                    self.send_to_cm(ipc::Data::FileTransferLog((
                                        "transfer".to_string(),
                                        fs::serialize_transfer_job(&job, false, true, ""),
                                    )));
                                }
                            }
                            Some(file_action::Union::SendConfirm(r)) => {
                                if let Some(job) = fs::get_job(r.id, &mut self.read_jobs) {
                                    job.confirm(&r).await;
                                } else if self.cm_read_job_ids.contains(&r.id) {
                                    // Forward to CM for CM-read jobs
                                    self.send_fs(ipc::FS::SendConfirmForRead {
                                        id: r.id,
                                        file_num: r.file_num,
                                        skip: r.skip(),
                                        offset_blk: r.offset_blk(),
                                        conn_id: self.inner.id(),
                                    });
                                } else {
                                    if let Ok(sc) = r.write_to_bytes() {
                                        self.send_fs(ipc::FS::SendConfirm(sc));
                                    }
                                }
                            }
                            Some(file_action::Union::Rename(r)) => {
                                self.send_fs(ipc::FS::Rename {
                                    id: r.id,
                                    path: r.path.clone(),
                                    new_name: r.new_name.clone(),
                                });
                                self.send_to_cm(ipc::Data::FileTransferLog((
                                    "rename".to_string(),
                                    serde_json::to_string(&FileRenameLog {
                                        conn_id: self.inner.id(),
                                        path: r.path,
                                        new_name: r.new_name,
                                    })
                                    .unwrap_or_default(),
                                )));
                            }
                            _ => {}
                        }
                    }
                }
                Some(message::Union::FileResponse(fr)) => match fr.union {
                    Some(file_response::Union::Block(block)) => {
                        self.send_fs(ipc::FS::WriteBlock {
                            id: block.id,
                            file_num: block.file_num,
                            data: block.data,
                            compressed: block.compressed,
                        });
                    }
                    Some(file_response::Union::Done(d)) => {
                        self.send_fs(ipc::FS::WriteDone {
                            id: d.id,
                            file_num: d.file_num,
                        });
                    }
                    Some(file_response::Union::Digest(d)) => self.send_fs(ipc::FS::CheckDigest {
                        id: d.id,
                        file_num: d.file_num,
                        file_size: d.file_size,
                        last_modified: d.last_modified,
                        is_upload: true,
                        is_resume: d.is_resume,
                    }),
                    Some(file_response::Union::Error(e)) => {
                        self.send_fs(ipc::FS::WriteError {
                            id: e.id,
                            file_num: e.file_num,
                            err: e.error,
                        });
                    }
                    _ => {}
                },
                Some(message::Union::Misc(misc)) => match misc.union {
                    Some(misc::Union::SwitchDisplay(s)) => {
                        self.handle_switch_display(s).await;
                    }
                    Some(misc::Union::CaptureDisplays(displays)) => {
                        let add = displays.add.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        let sub = displays.sub.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        let set = displays.set.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        self.capture_displays(&add, &sub, &set).await;
                    }
                    #[cfg(windows)]
                    Some(misc::Union::ToggleVirtualDisplay(t)) => {
                        if !self.view_camera {
                            self.toggle_virtual_display(t).await;
                        }
                    }
                    Some(misc::Union::TogglePrivacyMode(t)) => {
                        if !self.view_camera {
                            self.toggle_privacy_mode(t).await;
                        }
                    }
                    Some(misc::Union::ChatMessage(c)) => {
                        self.send_to_cm(ipc::Data::ChatMessage { text: c.text });
                        self.chat_unanswered = true;
                        self.update_auto_disconnect_timer();
                    }
                    Some(misc::Union::Option(o)) => {
                        if self.authed_conn_type() == Some(AuthConnType::Remote) {
                            self.update_options(&o).await;
                            // b32: a custom_fps after login; the virtual display rate may follow.
                            #[cfg(windows)]
                            if o.custom_fps > 0 {
                                self.vdisplay_follow_fps(o.custom_fps);
                            }
                        } else if let Some(option) = self.scoped_update_option_message(&o) {
                            self.update_options(&option).await;
                        }
                    }
                    Some(misc::Union::RefreshVideo(r)) => {
                        if self.should_handle_render_broadcast_message() {
                            if r {
                                // Refresh all videos.
                                // Compatibility with old versions and sciter(remote).
                                self.refresh_video_display(None);
                            }
                            self.update_auto_disconnect_timer();
                        }
                    }
                    Some(misc::Union::RefreshVideoDisplay(display)) => {
                        if self.should_handle_render_broadcast_message() {
                            self.refresh_video_display(Some(display as usize));
                            self.update_auto_disconnect_timer();
                        }
                    }
                    Some(misc::Union::UdpVideoControl(c)) => {
                        self.on_udp_video_control(&c).await;
                    }
                    Some(misc::Union::UdpVideoFeedback(f)) => {
                        self.on_udp_video_feedback(&f).await;
                    }
                    Some(misc::Union::VideoFeedback(f)) => {
                        self.on_video_feedback(&f);
                    }
                    Some(misc::Union::VideoReceived(_)) => {
                        video_service::notify_video_frame_fetched_by_conn_id(
                            self.inner.id,
                            Some(Instant::now().into()),
                        );
                    }
                    Some(misc::Union::RestartRemoteDevice(_)) => {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        if self.restart {
                            // force_reboot, not work on linux vm and macos 14
                            #[cfg(any(target_os = "linux", target_os = "windows"))]
                            match system_shutdown::force_reboot() {
                                Ok(_) => log::info!("Restart by the peer"),
                                Err(e) => log::error!("Failed to restart: {}", e),
                            }
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            match system_shutdown::reboot() {
                                Ok(_) => log::info!("Restart by the peer"),
                                Err(e) => log::error!("Failed to restart: {}", e),
                            }
                        }
                    }
                    #[cfg(windows)]
                    Some(misc::Union::ElevationRequest(r)) => match r.union {
                        Some(elevation_request::Union::Direct(_)) => {
                            self.handle_elevation_request(portable_client::StartPara::Direct)
                                .await;
                        }
                        Some(elevation_request::Union::Logon(r)) => {
                            self.handle_elevation_request(portable_client::StartPara::Logon(
                                r.username, r.password,
                            ))
                            .await;
                        }
                        _ => {}
                    },
                    Some(misc::Union::MicrophoneForwarding(request)) => {
                        if !request.response {
                            self.handle_microphone_forwarding(request).await;
                        }
                    }
                    Some(misc::Union::AudioFormat(format)) => {
                        if !self.disable_audio {
                            // Drop the audio sender previously.
                            drop(std::mem::replace(&mut self.audio_sender, None));
                            self.audio_sender = Some(start_audio_thread());
                            self.audio_sender
                                .as_ref()
                                .map(|a| allow_err!(a.send(MediaData::AudioFormat(format))));
                        }
                    }
                    #[cfg(feature = "flutter")]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::SwitchSidesRequest(s)) => {
                        if let Ok(uuid) = uuid::Uuid::from_slice(&s.uuid.to_vec()[..]) {
                            if crate::server::insert_pending_switch_sides_uuid(
                                self.lr.my_id.clone(),
                                uuid.clone(),
                            ) {
                                crate::run_me(vec![
                                    "--connect",
                                    &self.lr.my_id,
                                    "--switch_uuid",
                                    uuid.to_string().as_ref(),
                                ])
                                .ok();
                            }
                            self.on_close("switch sides", false).await;
                            return false;
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::ChangeResolution(r)) => {
                        if !self.view_camera {
                            self.change_resolution(None, &r);
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::ChangeDisplayResolution(dr)) => {
                        if !self.view_camera {
                            self.change_resolution(Some(dr.display as _), &dr.resolution);
                        }
                    }
                    Some(misc::Union::AutoAdjustFps(fps)) => video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_auto_adjust_fps(self.inner.id(), fps),
                    Some(misc::Union::ClientRecordStatus(status)) => video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_record(self.inner.id(), status),
                    #[cfg(windows)]
                    Some(misc::Union::SelectedSid(sid)) => {
                        if let Some(current_process_sid) =
                            crate::platform::get_current_process_session_id()
                        {
                            let sessions = crate::platform::get_available_sessions(false);
                            if crate::platform::is_installed()
                                && crate::platform::is_share_rdp()
                                && raii::AuthedConnID::non_port_forward_conn_count() == 1
                                && sessions.len() > 1
                                && current_process_sid != sid
                                && sessions.iter().any(|e| e.sid == sid)
                            {
                                std::thread::spawn(move || {
                                    let _ = ipc::connect_to_user_session(Some(sid));
                                });
                                return false;
                            }
                            if self.file_transfer.is_some() {
                                if let Some((dir, show_hidden)) = self.delayed_read_dir.take() {
                                    self.read_dir(&dir, show_hidden);
                                }
                            } else if self.view_camera {
                                self.try_sub_camera_displays();
                            } else if !self.terminal {
                                self.try_sub_monitor_services();
                            }
                        }
                    }
                    Some(misc::Union::MessageQuery(mq)) => {
                        if let Some(msg_out) = video_service::make_display_changed_msg(
                            mq.switch_display as _,
                            None,
                            self.video_source(),
                        ) {
                            self.send(msg_out).await;
                        }
                    }
                    // Only to a connection the cursor service would send the shape to.
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::RequestCursorData(id)) => {
                        if self.is_remote()
                            && (self.peer_keyboard_enabled() || self.show_remote_cursor)
                        {
                            if let Some(msg) = input_service::cursor_data_message(id) {
                                self.send((*msg).clone()).await;
                            }
                        }
                    }
                    _ => {}
                },
                Some(message::Union::MicrophonePacket(packet)) => {
                    self.handle_microphone_packet(packet).await;
                }
                Some(message::Union::AudioFrame(frame)) => {
                    if !self.disable_audio {
                        if let Some(sender) = &self.audio_sender {
                            allow_err!(sender.send(MediaData::AudioFrame(Box::new(frame))));
                        } else {
                            log::warn!(
                                "Processing audio frame without the voice call audio sender."
                            );
                        }
                    }
                }
                Some(message::Union::VoiceCallRequest(request)) => {
                    if request.is_connect {
                        self.voice_call_request_timestamp = Some(
                            NonZeroI64::new(request.req_timestamp)
                                .unwrap_or(NonZeroI64::new(get_time()).unwrap()),
                        );
                        // Notify the connection manager.
                        self.send_to_cm(Data::VoiceCallIncoming);
                    } else {
                        self.close_voice_call().await;
                    }
                }
                Some(message::Union::VoiceCallResponse(_response)) => {
                    // TODO: Maybe we can do a voice call from cm directly.
                }
                Some(message::Union::ScreenshotRequest(request)) => {
                    if let Some(tx) = self.inner.tx.clone() {
                        crate::video_service::set_take_screenshot(
                            self.video_source(),
                            request.display as _,
                            request.sid.clone(),
                            tx,
                        );
                        self.refresh_video_display(Some(request.display as usize));
                    }
                }
                Some(message::Union::PortForwardChannel(ch)) => self.handle_port_forward_channel(ch),
                Some(message::Union::TerminalAction(action)) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    allow_err!(self.handle_terminal_action(action).await);
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    log::warn!("Terminal action received but not supported on this platform");
                }
                _ => {}
            }
        }
        true
    }

    #[cfg(target_os = "macos")]
    fn fill_terminal_user_token(
        &mut self,
        _username: &str,
        _password: &str,
    ) -> Option<&'static str> {
        self.terminal_user_token = Some(TerminalUserToken::SelfUser);
        None
    }

    // Try to fill user token for terminal connection.
    // If username is empty, use the user token of the current session.
    // If username is not empty, try to logon and check if the user is an administrator.
    //    If the user is an administrator, use the user token of current process (SYSTEM).
    //    If the user is not an administrator, return an error message.
    // Note: Only local and domain users are supported, Microsoft account (online account) not supported for now.
    #[cfg(target_os = "windows")]
    fn fill_terminal_user_token(&mut self, username: &str, password: &str) -> Option<&'static str> {
        // No need to check if the password is empty.
        if !username.is_empty() {
            return self.handle_administrator_check(username, password);
        }

        if crate::platform::is_prelogin() {
            self.terminal_user_token = None;
            return Some("No active console user logged on, please connect and logon first.");
        }

        if crate::platform::is_installed() {
            return self.handle_installed_user();
        }

        self.terminal_user_token = Some(TerminalUserToken::SelfUser);
        None
    }

    #[cfg(target_os = "windows")]
    fn handle_administrator_check(
        &mut self,
        username: &str,
        password: &str,
    ) -> Option<&'static str> {
        let check_admin_res =
            crate::platform::get_logon_user_token(username, password).map(|token| {
                let is_token_admin = crate::platform::is_user_token_admin(token);
                unsafe {
                    hbb_common::allow_err!(CloseHandle(HANDLE(token as _)));
                };
                is_token_admin
            });
        match check_admin_res {
            Ok(Ok(b)) => {
                if b {
                    self.terminal_user_token = Some(TerminalUserToken::SelfUser);
                    None
                } else {
                    Some(TERMINAL_OS_LOGIN_FAILED_MSG)
                }
            }
            Ok(Err(e)) => {
                log::error!("Failed to check if the user is an administrator: {}", e);
                Some(TERMINAL_OS_LOGIN_FAILED_MSG)
            }
            Err(e) => {
                log::error!("Failed to get logon user token: {}", e);
                Some(TERMINAL_OS_LOGIN_FAILED_MSG)
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn handle_installed_user(&mut self) -> Option<&'static str> {
        let session_id = crate::platform::get_current_session_id(true);
        if session_id == 0xFFFFFFFF {
            return Some("Failed to get current session id.");
        }
        let token = crate::platform::get_user_token(session_id, true);
        if !token.is_null() {
            match crate::platform::ensure_primary_token(token) {
                Ok(t) => {
                    self.terminal_user_token = Some(TerminalUserToken::CurrentLogonUser(
                        crate::terminal_service::UserToken::new(t as usize),
                    ));
                }
                Err(e) => {
                    log::error!("Failed to ensure primary token: {}", e);
                    self.terminal_user_token = Some(TerminalUserToken::CurrentLogonUser(
                        crate::terminal_service::UserToken::new(token as usize),
                    ));
                }
            }
            None
        } else {
            log::error!(
                "Failed to get user token for terminal action, {}",
                std::io::Error::last_os_error()
            );
            Some("Failed to get user token.")
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn prepare_terminal_login_for_authorization(&mut self) -> Option<bool> {
        if !self.terminal || self.terminal_user_token.is_some() {
            return None;
        }

        #[derive(Copy, Clone)]
        enum TerminalAuthorizationMode {
            OsLogin {
                failure: ((i32, i32, i32), i32),
                scope: FailureScope,
            },
            SessionUser,
        }

        let normalized_username = self.lr.os_login.username.trim().to_owned();
        let auth_mode = if should_use_terminal_os_login_scope(self.terminal, &normalized_username) {
            // Check failure state
            let failure_scope = FailureScope::TerminalOsLogin;
            let (failure, res) = self.check_failure_with_scope(0, failure_scope).await;
            if !res {
                log::warn!(
                    "OS credential login blocked by failure policy: ip={} conn_id={} scope={:?}",
                    self.ip,
                    self.inner.id(),
                    failure_scope
                );
                // Terminal OS login is sensitive. Close this connection instead of keeping it
                // alive for retries on the same socket after a rate-limit block.
                self.sent_final_message = true;
                return Some(false);
            }
            TerminalAuthorizationMode::OsLogin {
                failure,
                scope: failure_scope,
            }
        } else {
            TerminalAuthorizationMode::SessionUser
        };

        let is_terminal_os_login = matches!(auth_mode, TerminalAuthorizationMode::OsLogin { .. });
        let failure_scope = match auth_mode {
            TerminalAuthorizationMode::OsLogin { scope, .. } => scope,
            TerminalAuthorizationMode::SessionUser => FailureScope::Default,
        };

        #[cfg(target_os = "linux")]
        let terminal_login_error = linux_terminal::fill_token(&mut self.terminal_user_token).await;
        #[cfg(not(target_os = "linux"))]
        let terminal_login_error = {
            let username = normalized_username;
            let password = self.lr.os_login.password.clone();
            #[cfg(target_os = "windows")]
            {
                // Concurrency gate for terminal OS login with credentials, to prevent brute-force attacks.
                let _os_login_concurrency_guard = if is_terminal_os_login {
                    let guard = try_acquire_os_credential_login_gate();
                    if guard.is_err() {
                        log::warn!(
                            "OS credential login blocked by concurrency gate: ip={} conn_id={} scope={:?}",
                            self.ip,
                            self.inner.id(),
                            failure_scope
                        );
                        self.send_login_error("Please try 1 minute later").await;
                        sleep(1.).await;
                        self.post_alarm_audit(
                            AlarmAuditType::TerminalOsLoginConcurrency,
                            json!({
                                "ip": self.ip,
                                "id": self.lr.my_id.clone(),
                                "name": self.lr.my_name.clone(),
                            }),
                        );
                        return Some(false);
                    }
                    guard.ok()
                } else {
                    None
                };
                self.fill_terminal_user_token(&username, &password)
            }
            #[cfg(not(target_os = "windows"))]
            {
                self.fill_terminal_user_token(&username, &password)
            }
        };
        if let Some(msg) = terminal_login_error {
            if let TerminalAuthorizationMode::OsLogin { failure, scope } = auth_mode {
                self.update_failure_with_scope(failure, false, 0, scope);
            }
            let auth_context = if is_terminal_os_login {
                "OS credential login verification"
            } else {
                "Terminal session-user authorization"
            };
            #[cfg(target_os = "linux")]
            hbb_common::throttled_log!(
                linux_terminal::LOG_INTERVAL,
                warn,
                "{auth_context} failed: ip={} conn_id={} scope={failure_scope:?} msg='{msg}'",
                self.ip,
                self.inner.id()
            );
            #[cfg(not(target_os = "linux"))]
            log::warn!(
                "{} failed: ip={} conn_id={} scope={:?} msg='{}'",
                auth_context,
                self.ip,
                self.inner.id(),
                failure_scope,
                msg
            );
            self.send_login_error(msg).await;
            sleep(1.).await;
            return Some(false);
        }
        if let TerminalAuthorizationMode::OsLogin { failure, scope } = auth_mode {
            self.update_failure_with_scope(failure, true, 0, scope);
        }

        if let Some(is_user) =
            terminal_service::is_service_specified_user(&self.terminal_service_id)
        {
            if let Some(user_token) = &self.terminal_user_token {
                let has_service_token = user_token.to_terminal_service_token().is_some();
                if is_user != has_service_token {
                    log::error!(
                        "Terminal service user mismatch: ip={} conn_id={} service_is_user={} has_service_token={}. The service ID may have been manually changed in the configuration, causing validation to fail.",
                        self.ip,
                        self.inner.id(),
                        is_user,
                        has_service_token
                    );
                    // No need to translate the following message, because it is in an abnormal case.
                    self.send_login_error("Terminal service user mismatch detected.")
                        .await;
                    sleep(1.).await;
                    return Some(false);
                }
            }
        }
        if is_terminal_os_login {
            self.try_start_cm_ipc();
        }
        None
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    async fn prepare_terminal_login_for_authorization(&mut self) -> Option<bool> {
        None
    }

    // Try to parse connection IP as IPv6 address, returning /64, /56, and /48 prefixes.
    // Parsing an IPv4 address just returns None.
    // note: we specifically don't use hbb_common::is_ipv6_str to avoid divergence issues
    // between its regex and the system std::net::Ipv6Addr implementation.
    fn get_ipv6_prefixes(&self) -> Option<(String, String, String)> {
        fn mask_u128(addr: u128, prefix: u8) -> u128 {
            let mask = if prefix == 0 || prefix > 128 {
                0
            } else {
                (!0u128) << (128 - prefix)
            };
            addr & mask
        }
        // eliminate zone-ids like "fe80::1%eth0"
        let ip_only = self.ip.split('%').next().unwrap_or(&self.ip).trim();
        let ip = Ipv6Addr::from_str(ip_only).ok()?;

        let as_u128 = u128::from_be_bytes(ip.octets());

        let p64 = Ipv6Addr::from(mask_u128(as_u128, 64).to_be_bytes()).to_string() + "/64";
        let p56 = Ipv6Addr::from(mask_u128(as_u128, 56).to_be_bytes()).to_string() + "/56";
        let p48 = Ipv6Addr::from(mask_u128(as_u128, 48).to_be_bytes()).to_string() + "/48";

        Some((p64, p56, p48))
    }

    fn bump_failure_entry(mut cur: (i32, i32, i32), time: i32) -> (i32, i32, i32) {
        if cur.0 == time {
            cur.1 += 1;
            cur.2 += 1;
        } else {
            cur.0 = time;
            cur.1 = 1;
            cur.2 += 1;
        }
        cur
    }

    fn update_failure(&self, failure: ((i32, i32, i32), i32), remove: bool, i: usize) {
        self.update_failure_with_scope(failure, remove, i, FailureScope::Default);
    }

    fn update_failure_with_scope(
        &self,
        (failure, time): ((i32, i32, i32), i32),
        remove: bool,
        i: usize,
        scope: FailureScope,
    ) {
        let os_credential_scope = matches!(scope, FailureScope::TerminalOsLogin);
        if os_credential_scope {
            if !remove {
                record_os_credential_failure(scope);
            }
            return;
        }

        let map_mutex = &LOGIN_FAILURES[i];
        if remove {
            if failure.0 != 0 {
                if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
                    let mut m = map_mutex.lock().unwrap();
                    m.remove(&p64);
                    m.remove(&p56);
                    m.remove(&p48);
                    m.remove(&self.ip);
                } else {
                    map_mutex.lock().unwrap().remove(&self.ip);
                }
            }
            return;
        }
        // Bump the prefixes, fetching existing values
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            let mut m = map_mutex.lock().unwrap();
            for key in [p64, p56, p48] {
                let cur = m.get(&key).copied().unwrap_or((0, 0, 0));
                m.insert(key, Self::bump_failure_entry(cur, time));
            }
            let current_ip = m.get(&self.ip).copied().unwrap_or((0, 0, 0));
            m.insert(self.ip.clone(), Self::bump_failure_entry(current_ip, time));
        } else {
            // Re-read the full IP bucket in case another failed attempt updated it.
            let mut m = map_mutex.lock().unwrap();
            let current_ip = m.get(&self.ip).copied().unwrap_or((0, 0, 0));
            m.insert(self.ip.clone(), Self::bump_failure_entry(current_ip, time));
        }
    }

    async fn check_failure_ipv6_prefix(
        &mut self,
        i: usize,
        time: i32,
        prefix: &str,
        prefix_num: i8,
        thresh: i32,
    ) -> Option<(((i32, i32, i32), i32), bool)> {
        let failure_prefix = LOGIN_FAILURES[i]
            .lock()
            .unwrap()
            .get(prefix)
            .copied()
            .unwrap_or((0, 0, 0));

        if failure_prefix.2 > thresh {
            self.send_login_error(format!(
                "Too many wrong attempts for IPv6 prefix /{}",
                prefix_num
            ))
            .await;
            self.post_alarm_audit(
                AlarmAuditType::ExceedIPv6PrefixAttempts,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            Some(((failure_prefix, time), false))
        } else {
            None
        }
    }

    async fn check_failure(&mut self, i: usize) -> (((i32, i32, i32), i32), bool) {
        self.check_failure_with_scope(i, FailureScope::Default)
            .await
    }

    async fn check_failure_with_scope(
        &mut self,
        i: usize,
        scope: FailureScope,
    ) -> (((i32, i32, i32), i32), bool) {
        let time = (get_time() / 60_000) as i32;

        if matches!(scope, FailureScope::TerminalOsLogin) {
            let decision = evaluate_os_credential_policy(scope, get_time());
            let res = if decision.allowed {
                true
            } else {
                log::warn!(
                    "OS credential login blocked by policy: ip={} conn_id={} i={} msg='{}'",
                    self.ip,
                    self.inner.id(),
                    i,
                    decision.login_error.as_deref().unwrap_or("")
                );
                if let Some(login_error) = decision.login_error {
                    // Rare branch and currently temporary response copy; translation can be added later if needed.
                    self.send_login_error(login_error).await;
                }
                if let Some(audit) = decision.audit {
                    // For OS blocked/backoff events, we currently emit one alarm report per blocked attempt.
                    // TODO: Add unified cumulative/aggregation fields across alarm producers.
                    self.post_alarm_audit(
                        audit,
                        json!({
                                    "ip": self.ip,
                                    "id": self.lr.my_id.clone(),
                                    "name": self.lr.my_name.clone(),
                        }),
                    );
                }
                false
            };
            return (((0, 0, 0), time), res);
        }

        // IPv6 addresses are cheap to make so we check prefix/netblock as well
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p64, 64, 60).await {
                return res;
            }
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p56, 56, 80).await {
                return res;
            }
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p48, 48, 100).await {
                return res;
            }
        }

        // checks IPv6 and IPv4 direct addresses
        let failure = LOGIN_FAILURES[i]
            .lock()
            .unwrap()
            .get(&self.ip)
            .copied()
            .unwrap_or((0, 0, 0));

        let res = if failure.2 > 30 {
            self.send_login_error("Too many wrong attempts").await;
            self.post_alarm_audit(
                AlarmAuditType::ExceedThirtyAttempts,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            false
        } else if time == failure.0 && failure.1 > 6 {
            self.send_login_error("Please try 1 minute later").await;
            self.post_alarm_audit(
                AlarmAuditType::SixAttemptsWithinOneMinute,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            false
        } else {
            true
        };
        ((failure, time), res)
    }

    /// A live UDP lane's loss repair for `display` (`request_lane_key`).
    fn lane_key_display(&self, display: usize) {
        request_lane_key(
            &self.server,
            self.video_source(),
            self.inner.video_gate.as_ref(),
            display,
        );
    }

    fn refresh_video_display(&self, display: Option<usize>) {
        if let Some(display) = display {
            super::latency_stats::on_refresh_request(self.video_source(), display);
        }
        video_service::refresh();
        self.server.upgrade().map(|s| {
            s.read().unwrap().set_video_service_opt(
                display.map(|d| (self.video_source(), d)),
                video_service::OPTION_REFRESH,
                super::service::SERVICE_OPTION_VALUE_TRUE,
            );
        });
    }

    async fn handle_switch_display(&mut self, s: SwitchDisplay) {
        let display_idx = s.display as usize;
        if self.display_idx != display_idx {
            if let Some(server) = self.server.upgrade() {
                if !self.switch_display_to(display_idx, server.clone()) {
                    return;
                }

                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if !self.view_camera && s.width != 0 && s.height != 0 {
                    self.change_resolution(
                        None,
                        &Resolution {
                            width: s.width,
                            height: s.height,
                            ..Default::default()
                        },
                    );
                }
            }

            // Send display changed message.
            // 1. For compatibility with old versions ( < 1.2.4 ).
            // 2. Sciter version.
            // 3. Update `SupportedResolutions`.
            if let Some(msg_out) =
                video_service::make_display_changed_msg(self.display_idx, None, self.video_source())
            {
                self.send(msg_out).await;
            }
        }
    }

    /// b25: the headless virtual display was plugged in for a display without a DXGI image (a
    /// sleeping monitor Windows still lists): a remote-control connection capturing another
    /// display moves to it once, like a viewer's own SwitchDisplay, and stops capturing the old
    /// one (the viewer may switch back by hand).
    #[cfg(windows)]
    async fn headless_switch_check(&mut self) {
        if self.view_camera || !self.is_authed_remote_conn() {
            return;
        }
        if !display_service::headless_switch_pending() {
            self.headless_switched = false;
            return;
        }
        if self.headless_switched {
            return;
        }
        let Some(idx) = display_service::headless_display_idx() else {
            // Not in the synced list yet.
            return;
        };
        if self.viewer_vd_idx != Some(idx) || self.stream.rx_in_bulk() > 0 {
            // The viewer has not been sent the list with it yet (or it may still be queued
            // behind bulk, which this control message would overtake): next tick.
            return;
        }
        self.headless_switched = true;
        if idx == self.display_idx {
            return;
        }
        log::info!(
            "LATENCY vdisplay headless: conn={} capture moves from display {} to the virtual display {}",
            self.inner.id(),
            self.display_idx,
            idx
        );
        if crate::common::is_support_multi_ui_session(&self.lr.version) {
            // Such a viewer does not take its current display from a host SwitchDisplay: ask it
            // to follow, so it switches and sends its own CaptureDisplays (as for the cursor).
            let mut misc = Misc::new();
            misc.set_follow_current_display(idx as i32);
            let mut msg_out = Message::new();
            msg_out.set_misc(misc);
            self.send(msg_out).await;
        } else {
            // Old viewers take it from SwitchDisplay; switch_display_to unsubscribes the old one.
            self.handle_switch_display(SwitchDisplay {
                display: idx as _,
                ..Default::default()
            })
            .await;
        }
    }

    fn video_source_count(video_source: VideoSource) -> usize {
        match video_source {
            VideoSource::Monitor => display_service::get_sync_displays().len(),
            VideoSource::Camera => camera::Cameras::get_sync_cameras().len(),
        }
    }

    fn video_source(&self) -> VideoSource {
        if self.view_camera {
            VideoSource::Camera
        } else {
            VideoSource::Monitor
        }
    }

    fn switch_display_to(&mut self, display_idx: usize, server: Arc<RwLock<Server>>) -> bool {
        let source_count = Self::video_source_count(self.video_source());
        if display_idx >= source_count {
            // Do not remap an explicit switch: its resolution belongs to the requested source.
            log::warn!(
                "Ignore switch to invalid {:?} index {}, available source count: {}",
                self.video_source(),
                display_idx,
                source_count
            );
            return false;
        }

        let new_service_name = video_service::get_service_name(self.video_source(), display_idx);
        let old_service_name =
            video_service::get_service_name(self.video_source(), self.display_idx);
        let mut lock = server.write().unwrap();
        if !lock.contains(&new_service_name) {
            lock.add_service(Box::new(video_service::new(
                self.video_source(),
                display_idx,
            )));
        }
        // For versions greater than 1.2.4, a `CaptureDisplays` message will be sent immediately.
        // Unnecessary capturers will be removed then.
        if !crate::common::is_support_multi_ui_session(&self.lr.version) {
            lock.subscribe(&old_service_name, self.inner.clone(), false);
        }
        lock.subscribe(&new_service_name, self.inner.clone(), true);
        self.display_idx = display_idx;
        true
    }

    #[cfg(windows)]
    async fn handle_elevation_request(&mut self, para: portable_client::StartPara) {
        let mut err;
        if !self.keyboard {
            err = "No permission".to_string();
        } else {
            err = "No need to elevate".to_string();
            if !crate::platform::is_installed() && !portable_client::running() {
                err = portable_client::start_portable_service(para)
                    .err()
                    .map_or("".to_string(), |e| e.to_string());
            }
        }

        let mut misc = Misc::new();
        misc.set_elevation_response(err);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(msg).await;
        self.update_auto_disconnect_timer();
    }

    async fn capture_displays(&mut self, add: &[usize], sub: &[usize], set: &[usize]) {
        let video_source = self.video_source();
        let source_count = Self::video_source_count(video_source);
        // Only add/set can create services; sub only narrows existing subscriptions.
        let valid_add = add
            .iter()
            .copied()
            .filter(|display| *display < source_count)
            .collect::<Vec<_>>();
        let valid_sub = sub
            .iter()
            .copied()
            .filter(|display| *display < source_count)
            .collect::<Vec<_>>();
        let valid_set = set
            .iter()
            .copied()
            .filter(|display| *display < source_count)
            .collect::<Vec<_>>();
        let invalid_count =
            add.len() + sub.len() + set.len() - valid_add.len() - valid_sub.len() - valid_set.len();
        if invalid_count != 0 {
            log::warn!(
                "Ignore {} invalid {:?} indices, available source count: {}",
                invalid_count,
                video_source,
                source_count
            );
        }
        // Passing an invalid sub request as an empty exclude list would unsubscribe all services.
        if (!add.is_empty() && valid_add.is_empty())
            || (add.is_empty() && !sub.is_empty() && valid_sub.is_empty())
            || (add.is_empty() && sub.is_empty() && !set.is_empty() && valid_set.is_empty())
        {
            return;
        }

        if let Some(server) = self.server.upgrade() {
            let mut lock = server.write().unwrap();
            for display in valid_add.iter() {
                let service_name = video_service::get_service_name(video_source, *display);
                if !lock.contains(&service_name) {
                    lock.add_service(Box::new(video_service::new(video_source, *display)));
                }
            }
            for display in valid_set.iter() {
                let service_name = video_service::get_service_name(video_source, *display);
                if !lock.contains(&service_name) {
                    lock.add_service(Box::new(video_service::new(video_source, *display)));
                }
            }
            if !add.is_empty() {
                lock.capture_displays(self.inner.clone(), video_source, &valid_add, true, false);
            } else if !sub.is_empty() {
                lock.capture_displays(self.inner.clone(), video_source, &valid_sub, false, true);
            } else {
                lock.capture_displays(self.inner.clone(), video_source, &valid_set, true, true);
            }
            self.multi_ui_session = lock.get_subbed_displays_count(self.inner.id()) > 1;
            if self.follow_remote_window {
                lock.subscribe(
                    NAME_WINDOW_FOCUS,
                    self.inner.clone(),
                    !self.multi_ui_session,
                );
            }
            drop(lock);
        }
    }

    #[cfg(windows)]
    async fn toggle_virtual_display(&mut self, t: ToggleVirtualDisplay) {
        let make_msg = |text: String| {
            let mut msg_out = Message::new();
            let res = MessageBox {
                msgtype: "nook-nocancel-hasclose".to_owned(),
                title: "Virtual display".to_owned(),
                text,
                link: "".to_owned(),
                ..Default::default()
            };
            msg_out.set_message_box(res);
            msg_out
        };

        // Fork: values with bit 30 set carry one display's wanted position each (bits 27-29
        // the display index, 14 bits x + 8192, 13 bits y + 4096); index 7 means "apply". A
        // viewer whose windows stand in space sends them so that Windows has the displays
        // where the windows are.
        #[cfg(windows)]
        if t.on && t.display >= 0x4000_0000 {
            lazy_static::lazy_static! {
                static ref PENDING: std::sync::Mutex<std::collections::HashMap<i32, Vec<(usize, i32, i32)>>> =
                    Default::default();
            }
            let v = t.display as u32;
            let idx = ((v >> 27) & 7) as usize;
            let conn_id = self.inner.id();
            let list = {
                let mut pending = PENDING.lock().unwrap();
                if idx < 7 {
                    let x = ((v >> 13) & 0x3FFF) as i32 - 8192;
                    let y = (v & 0x1FFF) as i32 - 4096;
                    let list = pending.entry(conn_id).or_default();
                    list.retain(|e| e.0 != idx);
                    list.push((idx, x, y));
                    return;
                }
                pending.remove(&conn_id).unwrap_or_default()
            };
            match super::display_service::try_get_displays() {
                Ok(displays)
                    if !list.is_empty()
                        && list.len() == displays.len()
                        && list.iter().all(|e| e.0 < displays.len()) =>
                {
                    let wanted: Vec<(String, i32, i32)> = list
                        .iter()
                        .map(|&(i, x, y)| (displays[i].name(), x, y))
                        .collect();
                    match crate::platform::windows::arrange_displays(&wanted) {
                        Ok(()) => log::info!("LATENCY layout: positions {:?}", list),
                        Err(e) => log::error!("LATENCY layout {:?} failed: {}", list, e),
                    }
                }
                Ok(displays) => log::warn!(
                    "LATENCY layout ignored: {} displays here, {} positions",
                    displays.len(),
                    list.len()
                ),
                Err(e) => log::warn!("LATENCY layout ignored: {}", e),
            }
            return;
        }

        // Fork: display values from 9000 on do not plug anything in. They carry a left-to-right
        // order for the displays (9000 + count * 256 + two bits of display index per place),
        // sent by a viewer that shows every display in a window of its own, so that Windows
        // has them in the order the windows stand in.
        #[cfg(windows)]
        if t.on && t.display >= 9000 {
            let v = (t.display - 9000) as usize;
            let (n, code) = (v / 256, v % 256);
            match super::display_service::try_get_displays() {
                Ok(displays) if (2..=4).contains(&n) && displays.len() == n => {
                    let order: Vec<usize> = (0..n).map(|i| (code >> (2 * i)) & 3).collect();
                    let mut seen = [false; 4];
                    let valid = order
                        .iter()
                        .all(|&d| d < n && !std::mem::replace(&mut seen[d], true));
                    if valid {
                        let names: Vec<String> =
                            order.iter().map(|&d| displays[d].name()).collect();
                        match crate::platform::windows::arrange_displays_in_row(&names) {
                            Ok(()) => log::info!("LATENCY layout: row {:?} {:?}", order, names),
                            Err(e) => log::error!("LATENCY layout {:?} failed: {}", order, e),
                        }
                    } else {
                        log::warn!("LATENCY layout ignored: bad order {:?}", order);
                    }
                }
                Ok(displays) => log::warn!(
                    "LATENCY layout ignored: {} displays here, the viewer counts {}",
                    displays.len(),
                    n
                ),
                Err(e) => log::warn!("LATENCY layout ignored: {}", e),
            }
            return;
        }

        // Fork: with the RustDesk IDD backend ("virtual-display-impl" = "rustdesk") the display
        // value is an index: on: 1..=4 plugs that one in, 0 the lowest free one; off: 1..=4
        // plugs out exactly that one, 0 the newest, -1 all. Driver calls can take seconds (a
        // cold device), so they run on a worker and only an error comes back here.
        #[cfg(windows)]
        if virtual_display_manager::is_rustdesk_idd() {
            // Fork: a viewer replays the virtual displays it remembers for this peer (its
            // "virtual-display" option) once the first frame of a session is shown. Next to a
            // real display that plugs in a display nobody asked for this time, so such a
            // replay is dropped: one that comes within the window after authorization or after
            // the first video frame queued here (a slow capture start delays the replay). A
            // "+" later in the session, and a PC without a real display, still plug in; the
            // Quest viewer holds an early "+" or restore until the window has passed.
            let in_window = |at: Option<Instant>| {
                at.map_or(false, |at| at.elapsed() < LOGIN_VIRTUAL_DISPLAY_REPLAY_WINDOW)
            };
            if t.on
                && (in_window(self.authorized_at)
                    || in_window(self.inner.first_video_at.get().copied()))
                && display_service::physical_display_back_now()
            {
                log::info!(
                    "LATENCY vdisplay: ignored login replay of virtual display {} (a real display exists)",
                    t.display
                );
                return;
            }
            if t.on && !virtual_display_manager::is_virtual_display_supported() {
                self.send(make_msg("idd_not_support_under_win10_2004_tip".to_string()))
                    .await;
                return;
            }
            let mut inner = self.inner.clone();
            let on = t.on;
            virtual_display_manager::rustdesk_idd::toggle_queued(on, t.display, move |e| {
                let mut msg_out = Message::new();
                msg_out.set_message_box(MessageBox {
                    msgtype: "nook-nocancel-hasclose".to_owned(),
                    title: "Virtual display".to_owned(),
                    text: if on {
                        format!("Failed to plug in virtual display: {}", e)
                    } else {
                        format!("Failed to plug out virtual displays: {}", e)
                    },
                    link: "".to_owned(),
                    ..Default::default()
                });
                inner.send(Arc::new(msg_out));
            });
            return;
        }

        if t.on {
            if !virtual_display_manager::is_virtual_display_supported() {
                self.send(make_msg("idd_not_support_under_win10_2004_tip".to_string()))
                    .await;
            } else {
                if let Err(e) = virtual_display_manager::plug_in_monitor(t.display as _, Vec::new())
                {
                    log::error!("Failed to plug in virtual display: {}", e);
                    self.send(make_msg(format!(
                        "Failed to plug in virtual display: {}",
                        e
                    )))
                    .await;
                }
            }
        } else {
            if let Err(e) = virtual_display_manager::plug_out_monitor(t.display, false, true) {
                log::error!("Failed to plug out virtual display {}: {}", t.display, e);
                self.send(make_msg(format!(
                    "Failed to plug out virtual displays: {}",
                    e
                )))
                .await;
            }
        }
    }

    async fn toggle_privacy_mode(&mut self, t: TogglePrivacyMode) {
        if t.on {
            self.turn_on_privacy(t.impl_key).await;
        } else {
            self.turn_off_privacy(t.impl_key).await;
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn change_resolution(&mut self, d: Option<usize>, r: &Resolution) {
        if self.keyboard {
            #[cfg(windows)]
            if !self.vdisplay_follow_resolution(d.unwrap_or(self.display_idx), r) {
                return;
            }
            super::stream_size::on_resolution_request(d.unwrap_or(self.display_idx));
            if let Ok(displays) = display_service::try_get_displays() {
                let display_idx = d.unwrap_or(self.display_idx);
                if let Some(display) = displays.get(display_idx) {
                    let name = display.name();
                    #[cfg(windows)]
                    if let Some(_ok) =
                        virtual_display_manager::rustdesk_idd::change_resolution_if_is_virtual_display(
                            &name,
                            r.width as _,
                            r.height as _,
                        )
                    {
                        return;
                    }
                    #[allow(unused_mut)]
                    let mut record_changed = true;
                    #[cfg(windows)]
                    if virtual_display_manager::amyuni_idd::is_my_display(&name) {
                        record_changed = false;
                    }
                    #[cfg(not(target_os = "macos"))]
                    let scale = 1.0;
                    #[cfg(target_os = "macos")]
                    let scale = display.scale();
                    let original = (
                        ((display.width() as f64) / scale).round() as _,
                        (display.height() as f64 / scale).round() as _,
                    );
                    if record_changed {
                        display_service::set_last_changed_resolution(
                            &name,
                            original,
                            (r.width, r.height),
                        );
                    }
                    if let Err(e) =
                        crate::platform::change_resolution(&name, r.width as _, r.height as _)
                    {
                        log::error!(
                            "Failed to change resolution '{}' to ({},{}): {:?}",
                            &name,
                            r.width,
                            r.height,
                            e
                        );
                    }
                }
            }
        }
    }

    /// b32 (H2, H3): a resolution request with Resolution.refresh_hz or auto_match (only a fork
    /// viewer sends them, to a "vdisplay_follow" host) goes to the virtual display follow:
    /// auto_match changes our RustDesk IDD displays only (nothing at all elsewhere, not even the
    /// size). A plain size request (the toolbar, any viewer) for one of our RustDesk IDD displays
    /// goes there too while the follow is on, with the rate kept: it is then applied in order
    /// with the follow changes and the latest request wins. True when today's path below still
    /// handles it: a plain request elsewhere, or the size alone (a physical display, or the
    /// follow option off).
    #[cfg(windows)]
    fn vdisplay_follow_resolution(&mut self, display_idx: usize, r: &Resolution) -> bool {
        use crate::virtual_display_manager::follow::{self, Decision, Kind, Wanted};
        if !r.auto_match && r.refresh_hz <= 0 {
            if r.width <= 0
                || r.height <= 0
                || !virtual_display_manager::virtual_display_hz_follow()
            {
                return true;
            }
            let Some(name) = display_service::try_get_displays()
                .ok()
                .and_then(|displays| displays.get(display_idx).map(|d| d.name()))
            else {
                return true;
            };
            if !virtual_display_manager::rustdesk_idd::is_follow_display(&name) {
                return true;
            }
            log::info!(
                "LATENCY vdisplay follow request: conn {} display {} ({}) resolution {}x{}@keep (plain request)",
                self.inner.id(),
                display_idx,
                name,
                r.width,
                r.height
            );
            super::stream_size::on_resolution_request(display_idx);
            virtual_display_manager::rustdesk_idd::follow_request(
                &name,
                Wanted {
                    conn_id: self.inner.id(),
                    kind: Kind::Resolution,
                    size: Some((r.width as u32, r.height as u32)),
                    hz: None,
                    fps: 0,
                },
            );
            return false;
        }
        let kind = if r.auto_match {
            Kind::Auto
        } else {
            Kind::Resolution
        };
        let size = (r.width > 0 && r.height > 0).then(|| (r.width as u32, r.height as u32));
        let hz = virtual_display_manager::follow_hz_for_fps(r.refresh_hz);
        let name = display_service::try_get_displays()
            .ok()
            .and_then(|displays| displays.get(display_idx).map(|d| d.name()));
        let decision = match &name {
            Some(name) => follow::decide(
                kind,
                true,
                virtual_display_manager::rustdesk_idd::is_follow_display(name),
                virtual_display_manager::virtual_display_hz_follow(),
            ),
            None => Decision::Ignore("no such display"),
        };
        log::info!(
            "LATENCY vdisplay follow request: conn {} display {} ({}) {} {}@{} (hz {}) -> {:?}",
            self.inner.id(),
            display_idx,
            name.as_deref().unwrap_or("-"),
            kind.as_str(),
            size.map_or("keep".to_owned(), |(w, h)| format!("{}x{}", w, h)),
            r.refresh_hz,
            hz.map_or("keep".to_owned(), |hz| hz.to_string()),
            decision
        );
        match (decision, name) {
            (Decision::Follow, Some(name)) => {
                if size.is_some() {
                    super::stream_size::on_resolution_request(display_idx);
                }
                virtual_display_manager::rustdesk_idd::follow_request(
                    &name,
                    Wanted {
                        conn_id: self.inner.id(),
                        kind,
                        size,
                        hz,
                        fps: r.refresh_hz,
                    },
                );
                false
            }
            // The size alone, as today (the display keeps its rate).
            (Decision::Legacy, _) => size.is_some(),
            _ => false,
        }
    }

    /// b32 (H2): a custom_fps after login. From a viewer whose custom_fps are its user's settings
    /// (LoginRequest.vdisplay_follow) the rate of the RustDesk IDD displays this connection
    /// watches follows it, the latest setting of any viewer winning; another viewer's custom_fps
    /// (maybe its adaptive fps control) never changes the rate.
    #[cfg(windows)]
    fn vdisplay_follow_fps(&mut self, fps: i32) {
        use crate::virtual_display_manager::follow::{self, Decision, Kind, Wanted};
        // The capability gate (`follow::decide`, unit tested), before any display lookup: an old
        // viewer's adaptive custom_fps comes every few seconds and is dropped here, unlogged.
        let capable = self.lr.vdisplay_follow != 0;
        if let Decision::Ignore(_) = follow::decide(Kind::Fps, capable, true, true) {
            return;
        }
        let hz = virtual_display_manager::follow_hz_for_fps(fps);
        if !self.keyboard {
            log::info!(
                "LATENCY vdisplay follow request: conn {} fps {}: ignored, no keyboard permission",
                self.inner.id(),
                fps
            );
            return;
        }
        let mut indices = self
            .server
            .upgrade()
            .map(|s| s.read().unwrap().subbed_monitor_displays(self.inner.id()))
            .unwrap_or_default();
        if indices.is_empty() {
            indices.push(self.display_idx);
        }
        indices.sort_unstable();
        let displays = match display_service::try_get_displays() {
            Ok(displays) => displays,
            Err(e) => {
                log::warn!("LATENCY vdisplay follow request: no displays: {}", e);
                return;
            }
        };
        let follow_on = virtual_display_manager::virtual_display_hz_follow();
        for idx in indices {
            let Some(name) = displays.get(idx).map(|d| d.name()) else {
                continue;
            };
            let is_idd = virtual_display_manager::rustdesk_idd::is_follow_display(&name);
            let decision = follow::decide(Kind::Fps, capable, is_idd, follow_on);
            log::info!(
                "LATENCY vdisplay follow request: conn {} display {} ({}) fps {} (hz {}) -> {:?}",
                self.inner.id(),
                idx,
                name,
                fps,
                hz.map_or("keep".to_owned(), |hz| hz.to_string()),
                decision
            );
            if decision == Decision::Follow {
                virtual_display_manager::rustdesk_idd::follow_request(
                    &name,
                    Wanted {
                        conn_id: self.inner.id(),
                        kind: Kind::Fps,
                        size: None,
                        hz,
                        fps,
                    },
                );
            }
        }
    }

    async fn stop_microphone_forwarding(&mut self, reason: &str) {
        self.microphone_sender = None;
        if let Some(route) = self.microphone_route.take() {
            log::info!(
                "MIC conn={} request={:?} stop reason={:?} owner={}",
                self.inner.id(),
                self.microphone_id,
                reason,
                route.is_current()
            );
            if let Err(error) = tokio::task::spawn_blocking(move || drop(route)).await {
                log::warn!("Microphone route cleanup failed: {error}");
            }
        }
        if let Some(id) = self.microphone_id.take() {
            self.send(crate::microphone_forwarding::message(id, false, true, reason)).await;
        }
    }

    async fn handle_microphone_packet(&mut self, packet: MicrophonePacket) {
        if self.microphone_id != Some(packet.request_id) || self.microphone_route.is_none() { return; }
        // Fork: another connection took the microphone over; drop this one's audio at once.
        if !self.microphone_route.as_ref().map_or(false, |r| r.is_current()) {
            self.stop_microphone_forwarding(crate::microphone_forwarding::TAKEN_OVER).await;
            return;
        }
        if !self.audio_enabled() || Config::get_option(crate::microphone_forwarding::ALLOW) != "Y" {
            self.stop_microphone_forwarding("Microphone permission revoked").await;
            return;
        }
        match packet.union {
            Some(microphone_packet::Union::Format(format)) => {
                let output = match self.microphone_route.as_ref() { Some(route) => route.output().to_owned(), None => return };
                self.microphone_sender = None;
                let (sender, ready) = crate::client::start_microphone_audio_thread(output, format);
                match tokio::time::timeout(Duration::from_secs(3), ready).await {
                    Ok(Ok(Ok(()))) => {
                        self.microphone_sender = Some(sender);
                        let mut message = crate::microphone_forwarding::message(packet.request_id, true, true, "");
                        if let Some(message::Union::Misc(misc)) = message.union.as_mut() {
                            if let Some(misc::Union::MicrophoneForwarding(response)) = misc.union.as_mut() { response.ready = true; }
                        }
                        self.send(message).await;
                    }
                    result => {
                        drop(sender);
                        self.stop_microphone_forwarding(&format!("Virtual microphone output failed: {result:?}")).await;
                    }
                }
            }
            Some(microphone_packet::Union::Frame(frame)) => {
                if let Some(sender) = self.microphone_sender.as_ref() {
                    if !sender.send(frame) {
                        self.stop_microphone_forwarding("Virtual microphone audio worker stopped").await;
                    }
                }
            }
            _ => {}
        }
    }

    async fn handle_microphone_forwarding(&mut self, request: MicrophoneForwarding) {
        if !request.enabled {
            self.stop_microphone_forwarding("").await;
            return;
        }
        let conn_id = self.inner.id();
        let error = if !self.is_authed_remote_conn() || Config::get_option(crate::microphone_forwarding::ALLOW) != "Y" {
            "Enable receiving a forwarded microphone in this computer's settings".to_owned()
        } else if !self.audio_enabled() || self.voice_calling {
            "Audio is disabled or a voice/microphone session is already active".to_owned()
        } else if self.microphone_route.as_ref().map_or(false, |r| r.is_current()) {
            // Fork: a new request from the connection that owns the route keeps the route; its
            // audio restarts with the next format packet.
            self.microphone_sender = None;
            self.microphone_id = Some(request.request_id);
            log::info!("MIC conn={} request={} ok (already the owner)", conn_id, request.request_id);
            String::new()
        } else {
            // Fork: the newest connection that turns forwarding on takes the route over (one
            // owner, no mixing); the previous owner is told TAKEN_OVER by its own second timer
            // or next packet. A stale lease of this connection is dropped first (no restore).
            if self.microphone_route.is_some() {
                self.microphone_sender = None;
                self.microphone_id = None;
                if let Some(stale) = self.microphone_route.take() {
                    let _ = tokio::task::spawn_blocking(move || drop(stale)).await;
                }
            }
            match tokio::task::spawn_blocking(move || crate::microphone_forwarding::RouteLease::open_or_take_over(conn_id)).await {
                Ok(Ok((route, previous))) => {
                    log::info!("MIC conn={} request={} ok took_over_from={:?}", conn_id, request.request_id, previous);
                    self.microphone_route = Some(route);
                    self.microphone_id = Some(request.request_id);
                    String::new()
                }
                Ok(Err(error)) => error.to_string(),
                Err(error) => error.to_string(),
            }
        };
        if !error.is_empty() {
            log::info!("MIC conn={} request={} refused: {}", conn_id, request.request_id, error);
        }
        self.send(crate::microphone_forwarding::message(request.request_id, error.is_empty(), true, &error)).await;
    }

    pub async fn handle_voice_call(&mut self, accepted: bool) {
        let accepted = accepted && self.microphone_route.is_none();
        if let Some(ts) = self.voice_call_request_timestamp.take() {
            let msg = new_voice_call_response(ts.get(), accepted);
            if accepted {
                crate::audio_service::set_voice_call_input_device(
                    crate::get_default_sound_input(),
                    false,
                );
                self.send_to_cm(Data::StartVoiceCall);
            } else {
                self.send_to_cm(Data::CloseVoiceCall("".to_owned()));
            }
            self.send(msg).await;
            self.voice_calling = accepted;
            if self.is_authed_view_camera_conn() {
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::audio_service::NAME,
                        self.inner.clone(),
                        self.audio_enabled() && accepted,
                    );
                }
            }
        } else {
            log::warn!("Possible a voice call attack.");
        }
    }

    pub async fn close_voice_call(&mut self) {
        crate::audio_service::set_voice_call_input_device(None, true);
        // Notify the connection manager that the voice call has been closed.
        self.send_to_cm(Data::CloseVoiceCall("".to_owned()));
        self.voice_calling = false;
        if self.is_authed_view_camera_conn() {
            if let Some(s) = self.server.upgrade() {
                s.write()
                    .unwrap()
                    .subscribe(super::audio_service::NAME, self.inner.clone(), false);
            }
        }
    }

    async fn update_options(&mut self, o: &OptionMessage) {
        log::info!("Option update: {:?}", o);
        if let Ok(q) = o.image_quality.enum_value() {
            let image_quality;
            if let ImageQuality::NotSet = q {
                if o.custom_image_quality > 0 {
                    image_quality = o.custom_image_quality;
                } else {
                    image_quality = -1;
                }
            } else {
                image_quality = q.value();
            }
            if image_quality > 0 {
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .user_image_quality(self.inner.id(), image_quality);
            }
        }
        if o.custom_fps > 0 {
            video_service::VIDEO_QOS
                .lock()
                .unwrap()
                .user_custom_fps(self.inner.id(), o.custom_fps as _);
        }
        super::stream_size::on_viewer_options(self.inner.id(), o);
        if let Some(q) = o.supported_decoding.clone().take() {
            scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Update(self.inner.id(), q));
        }
        if let Ok(q) = o.lock_after_session_end.enum_value() {
            if q != BoolOption::NotSet {
                self.lock_after_session_end = q == BoolOption::Yes;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.show_remote_cursor.enum_value() {
            if q != BoolOption::NotSet {
                self.show_remote_cursor = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        NAME_CURSOR,
                        self.inner.clone(),
                        self.peer_keyboard_enabled() || self.show_remote_cursor,
                    );
                    s.write().unwrap().subscribe(
                        NAME_POS,
                        self.inner.clone(),
                        self.show_remote_cursor,
                    );
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.follow_remote_cursor.enum_value() {
            if q != BoolOption::NotSet {
                self.follow_remote_cursor = q == BoolOption::Yes;
            }
        }
        if let Ok(q) = o.follow_remote_window.enum_value() {
            if q != BoolOption::NotSet {
                self.follow_remote_window = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        NAME_WINDOW_FOCUS,
                        self.inner.clone(),
                        self.follow_remote_window,
                    );
                }
            }
        }
        if let Ok(q) = o.disable_audio.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_audio = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    if self.is_authed_view_camera_conn() {
                        if self.voice_calling || !self.audio_enabled() {
                            s.write().unwrap().subscribe(
                                super::audio_service::NAME,
                                self.inner.clone(),
                                self.audio_enabled(),
                            );
                        }
                    } else {
                        s.write().unwrap().subscribe(
                            super::audio_service::NAME,
                            self.inner.clone(),
                            self.audio_enabled(),
                        );
                    }
                }
            }
        }
        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        if let Ok(q) = o.enable_file_transfer.enum_value() {
            if q != BoolOption::NotSet {
                self.enable_file_transfer = q == BoolOption::Yes;
                #[cfg(target_os = "windows")]
                self.send_to_cm(ipc::Data::ClipboardFileEnabled(
                    self.file_transfer_enabled(),
                ));
                #[cfg(feature = "unix-file-copy-paste")]
                if !self.enable_file_transfer {
                    self.try_empty_file_clipboard();
                }
                #[cfg(feature = "unix-file-copy-paste")]
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::FILE_NAME,
                        self.inner.clone(),
                        self.can_sub_file_clipboard_service(),
                    );
                }
            }
        }
        if let Ok(q) = o.disable_clipboard.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_clipboard = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::NAME,
                        self.inner.clone(),
                        self.can_sub_clipboard_service(),
                    );
                }
            }
        }
        if let Ok(q) = o.disable_keyboard.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_keyboard = q == BoolOption::Yes;
                #[cfg(windows)]
                if !self.peer_keyboard_enabled() {
                    super::cursor_hider::release(self.inner.id());
                    super::gamepad::release(self.inner.id(), "keyboard disabled");
                }
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::NAME,
                        self.inner.clone(),
                        self.can_sub_clipboard_service(),
                    );
                    #[cfg(feature = "unix-file-copy-paste")]
                    s.write().unwrap().subscribe(
                        super::clipboard_service::FILE_NAME,
                        self.inner.clone(),
                        self.can_sub_file_clipboard_service(),
                    );
                    s.write().unwrap().subscribe(
                        NAME_CURSOR,
                        self.inner.clone(),
                        self.peer_keyboard_enabled() || self.show_remote_cursor,
                    );
                }
            }
        }
        // For compatibility with old versions ( < 1.2.4 ).
        if hbb_common::get_version_number(&self.lr.version)
            < hbb_common::get_version_number("1.2.4")
        {
            if let Ok(q) = o.privacy_mode.enum_value() {
                if self.keyboard {
                    match q {
                        BoolOption::Yes => {
                            self.turn_on_privacy("".to_owned()).await;
                        }
                        BoolOption::No => {
                            self.turn_off_privacy("".to_owned()).await;
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Ok(q) = o.block_input.enum_value() {
            if self.keyboard && self.block_input {
                match q {
                    BoolOption::Yes => {
                        self.tx_input.send(MessageInput::BlockOn).ok();
                    }
                    BoolOption::No => {
                        self.tx_input.send(MessageInput::BlockOff).ok();
                    }
                    _ => {}
                }
            } else {
                if q != BoolOption::NotSet {
                    let state = if q == BoolOption::Yes {
                        back_notification::BlockInputState::BlkOnFailed
                    } else {
                        back_notification::BlockInputState::BlkOffFailed
                    };
                    if let Some(tx) = &self.inner.tx {
                        Self::send_block_input_error(tx, state, "No permission".to_string());
                    }
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.terminal_persistent.enum_value() {
            if q != BoolOption::NotSet {
                self.update_terminal_persistence(q == BoolOption::Yes).await;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.show_my_cursor.enum_value() {
            if q != BoolOption::NotSet {
                use crate::whiteboard;
                self.show_my_cursor = q == BoolOption::Yes;
                #[cfg(target_os = "windows")]
                let is_lower_win10 = !crate::platform::windows::is_win_10_or_greater();
                #[cfg(not(target_os = "windows"))]
                let is_lower_win10 = false;
                #[cfg(target_os = "linux")]
                let is_linux_supported = crate::whiteboard::is_supported();
                #[cfg(not(target_os = "linux"))]
                let is_linux_supported = false;
                let not_support_msg = if is_lower_win10 {
                    "Windows 10 or greater is required."
                } else if cfg!(target_os = "linux") && !is_linux_supported {
                    "This feature is not supported on native Wayland, please install XWayland or switch to X11."
                } else {
                    ""
                };
                if q == BoolOption::Yes {
                    if not_support_msg.is_empty() {
                        whiteboard::register_whiteboard(whiteboard::get_key_cursor(self.inner.id));
                    } else {
                        let mut msg_out = Message::new();
                        let res = MessageBox {
                            msgtype: "nook-nocancel-hasclose".to_owned(),
                            title: "Show my cursor".to_owned(),
                            text: not_support_msg.to_owned(),
                            link: "".to_owned(),
                            ..Default::default()
                        };
                        msg_out.set_message_box(res);
                        self.send(msg_out).await;
                    }
                } else {
                    if not_support_msg.is_empty() {
                        whiteboard::unregister_whiteboard(whiteboard::get_key_cursor(
                            self.inner.id,
                        ));
                    }
                }
            }
        }
    }

    // Return while pending instead of awaiting here: the connection must keep
    // processing remote input and video while its timer polls for completion.
    #[cfg(windows)]
    fn poll_privacy_preparation(
        &mut self,
        impl_key: &str,
    ) -> ResultType<std::task::Poll<Option<u32>>> {
        use hbb_common::tokio::sync::oneshot::error::TryRecvError;
        use std::task::Poll;
        if matches!(&self.privacy_preparation, Some((key, _)) if key != impl_key) {
            self.privacy_preparation = None;
        }
        if let Some((_, receiver)) = self.privacy_preparation.as_mut() {
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return Ok(Poll::Pending),
                Err(error) => Err(error.into()),
            };
            self.privacy_preparation = None;
            return result.map(Poll::Ready);
        }
        self.privacy_preparation = privacy_mode::prepare_virtual_display(impl_key, self.inner.id)?
            .map(|receiver| (impl_key.to_owned(), receiver));
        Ok(if self.privacy_preparation.is_some() {
            Poll::Pending
        } else {
            Poll::Ready(None)
        })
    }

    async fn turn_on_privacy(&mut self, impl_key: String) {
        if !self.is_authed_remote_conn() || !self.privacy_mode {
            #[cfg(windows)]
            self.privacy_preparation.take();
            let msg_out = crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOnFailedDenied,
                impl_key,
            );
            self.send(msg_out).await;
            return;
        }

        #[cfg(windows)]
        let prepared_display = match self.poll_privacy_preparation(&impl_key) {
            Ok(std::task::Poll::Pending) => return,
            Ok(std::task::Poll::Ready(display)) => display,
            Err(error) => {
                const LOG_INTERVAL: Duration = Duration::from_secs(1);
                hbb_common::throttled_log!(
                    LOG_INTERVAL,
                    error,
                    "Failed to prepare privacy mode: {}",
                    error
                );
                self.send(crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOnFailed,
                    error.to_string(),
                    impl_key,
                ))
                .await;
                return;
            }
        };

        let msg_out = if !privacy_mode::is_privacy_mode_supported() {
            crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvNotSupported,
                "Unsupported. 1 Multi-screen is not supported. 2 Please confirm the license is activated.".to_string(),
                impl_key,
            )
        } else {
            let is_pre_privacy_on = privacy_mode::is_in_privacy_mode();
            let pre_impl_key = privacy_mode::get_cur_impl_key();

            if is_pre_privacy_on {
                if let Some(pre_impl_key) = pre_impl_key {
                    if !privacy_mode::is_current_privacy_mode_impl(&pre_impl_key) {
                        let off_msg = crate::common::make_privacy_mode_msg(
                            back_notification::PrivacyModeState::PrvOffSucceeded,
                            pre_impl_key,
                        );
                        self.send(off_msg).await;
                    }
                }
            }

            let turn_on_res = privacy_mode::turn_on_privacy(
                &impl_key,
                self.inner.id,
                #[cfg(windows)]
                prepared_display,
            )
            .await;
            match turn_on_res {
                Some(Ok(res)) => {
                    if res {
                        let err_msg = privacy_mode::check_privacy_mode_err(
                            self.inner.id,
                            self.display_idx,
                            5_000,
                        );
                        if err_msg.is_empty() {
                            privacy_mode::close_other_remote_connections_for_privacy(self.inner.id);
                            crate::common::make_privacy_mode_msg(
                                back_notification::PrivacyModeState::PrvOnSucceeded,
                                impl_key,
                            )
                        } else {
                            log::error!(
                                "Check privacy mode failed: {}, turn off privacy mode.",
                                &err_msg
                            );
                            let _ = Self::turn_off_privacy_to_msg(self.inner.id, String::new());
                            crate::common::make_privacy_mode_msg_with_details(
                                back_notification::PrivacyModeState::PrvOnFailed,
                                err_msg,
                                impl_key,
                            )
                        }
                    } else {
                        crate::common::make_privacy_mode_msg(
                            back_notification::PrivacyModeState::PrvOnFailed,
                            impl_key,
                        )
                    }
                }
                Some(Err(e)) => {
                    log::error!("Failed to turn on privacy mode. {}", e);
                    if privacy_mode::is_in_privacy_mode() {
                        // Use this connection's ID so a failed request cannot disable another
                        // connection's privacy mode: INVALID_PRIVACY_MODE_CONN_ID would bypass
                        // the ownership check (see `check_off_conn_id`).
                        let _ = Self::turn_off_privacy_to_msg(self.inner.id, String::new());
                    }
                    crate::common::make_privacy_mode_msg_with_details(
                        back_notification::PrivacyModeState::PrvOnFailed,
                        e.to_string(),
                        impl_key,
                    )
                }
                None => crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOffFailed,
                    "Not supported".to_string(),
                    impl_key,
                ),
            }
        };
        self.send(msg_out).await;
    }

    async fn turn_off_privacy(&mut self, impl_key: String) {
        #[cfg(windows)]
        if self.privacy_preparation.take().is_some() && !privacy_mode::is_in_privacy_mode() {
            // The worker cleans up preparation. Restoring an inactive Mode 2 here
            // would unplug all virtual displays and race that cleanup.
            self.send(crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOffSucceeded,
                impl_key,
            ))
            .await;
            return;
        }
        let msg_out = if !privacy_mode::is_privacy_mode_supported() {
            crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvNotSupported,
                // This error message is used for magnifier. It is ok to use it here.
                "Unsupported. 1 Multi-screen is not supported. 2 Please confirm the license is activated.".to_string(),
                impl_key,
            )
        } else {
            Self::turn_off_privacy_to_msg(self.inner.id, impl_key)
        };
        self.send(msg_out).await;
    }

    pub fn turn_off_privacy_to_msg(_conn_id: i32, impl_key: String) -> Message {
        Self::turn_off_privacy_result_to_msg(
            privacy_mode::turn_off_privacy(_conn_id, None),
            impl_key,
        )
    }

    fn turn_off_privacy_result_to_msg(
        turn_off_res: Option<hbb_common::ResultType<()>>,
        impl_key: String,
    ) -> Message {
        match turn_off_res {
            Some(Ok(_)) => crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOffSucceeded,
                impl_key,
            ),
            Some(Err(e)) => {
                log::error!("Failed to turn off privacy mode {}", e);
                crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOffFailed,
                    e.to_string(),
                    impl_key,
                )
            }
            None => crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvOffFailed,
                "Not supported".to_string(),
                impl_key,
            ),
        }
    }

    async fn on_close(&mut self, reason: &str, lock: bool) {
        self.stop_microphone_forwarding("").await;
        // The UDP lane's threads and socket end with it.
        self.udp_video = None;
        if self.closed {
            return;
        }
        self.closed = true;
        self.close_reason = reason.to_owned();
        #[cfg(windows)]
        self.privacy_preparation.take();
        // If voice A,B -> C, and A,B has voice call
        // B disconnects, C will reset the voice call input.
        //
        // It may be acceptable, because it's not a common case,
        // and it's immediately known when the input device changes.
        // C can change the input device manually in cm interface.
        //
        // We can add a (Vec<conn_id>, input device) to avoid this.
        // But it's not necessary now and we have to consider two audio services(client, server).
        crate::audio_service::set_voice_call_input_device(None, true);
        log::info!("#{} Connection closed: {}", self.inner.id(), reason);
        if lock
            && self.lock_after_session_end
            && self.keyboard
            && !raii::AuthedConnID::session_reconnected(self.inner.id(), &self.session_key())
        {
            #[cfg(target_os = "macos")]
            privacy_mode::macos::turn_off_before_lock(self.inner.id());
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            lock_screen().await;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let data = if self.chat_unanswered || self.file_transferred && cfg!(feature = "flutter") {
            ipc::Data::Disconnected
        } else {
            ipc::Data::Close
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let data = ipc::Data::Close;
        self.tx_to_cm.send(data).ok();
        self.port_forward_socket.take();
        if let Some(mut mux) = self.port_forward_mux.take() {
            mux.close_all();
        }
    }

    // The `reason` should be consistent with `check_if_retry` if not empty
    async fn send_close_reason_no_retry(&mut self, reason: &str) {
        let mut misc = Misc::new();
        if reason.is_empty() {
            misc.set_close_reason("Closed manually by the peer".to_string());
        } else {
            misc.set_close_reason(reason.to_string());
        }
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        match self.stream.send_msg(msg_out).await {
            Ok(()) => self.sent_final_message = true,
            Err(err) => log::debug!("Failed to send CloseReason: {err}"),
        }
        // Split: on the wire before `on_close` (which may lock the screen), as it was inline:
        // bounded by the send timeout, not cut short behind a slow frame write.
        let flush_timeout = self.stream.close_flush_timeout();
        self.stream.flush(flush_timeout).await;
        raii::AuthedConnID::check_remove_session(self.inner.id(), self.session_key());
    }

    async fn handle_read_job_init_result(
        &mut self,
        id: i32,
        _file_num: i32,
        _include_hidden: bool,
        result: Result<Vec<u8>, String>,
    ) {
        // Check if this response is still expected (not stale/cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::warn!(
                "Received ReadJobInitResult for unknown or stale job id={}, ignoring",
                id
            );
            return;
        }

        match result {
            Err(error) => {
                self.cm_read_job_ids.remove(&id);
                self.send(fs::new_error(id, error, 0)).await;
            }
            Ok(dir_bytes) => {
                // Deserialize FileDirectory from protobuf bytes
                let dir = match FileDirectory::parse_from_bytes(&dir_bytes) {
                    Ok(d) => d,
                    Err(e) => {
                        log::error!("Failed to parse FileDirectory: {}", e);
                        self.cm_read_job_ids.remove(&id);
                        self.send(fs::new_error(id, "internal error".to_string(), 0))
                            .await;
                        return;
                    }
                };

                let path_str = dir.path.clone();
                let file_entries: Vec<FileEntry> = dir.entries.into();

                // Send file directory to client
                self.send(fs::new_dir(id, path_str.clone(), file_entries.clone()))
                    .await;

                // Post audit for file transfer
                self.post_file_audit(
                    FileAuditType::RemoteSend,
                    &path_str,
                    Self::get_files_for_audit(fs::JobType::Generic, file_entries),
                    json!({}),
                );

                // CM will handle the actual file reading and send blocks via IPC
                self.file_transferred = true;
            }
        }
    }

    async fn handle_file_block_from_cm(
        &mut self,
        id: i32,
        file_num: i32,
        data: bytes::Bytes,
        compressed: bool,
    ) {
        // Check if the job is still valid (not cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::debug!(
                "Dropping file block for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        // Forward file block to client
        let mut block = FileTransferBlock::new();
        block.id = id;
        block.file_num = file_num;
        block.data = data;
        block.compressed = compressed;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_block(block);
        msg.set_file_response(fr);
        self.send(msg).await;
    }

    async fn handle_file_read_done(&mut self, id: i32, file_num: i32) {
        // Drop stale completions for cancelled/unknown jobs
        if !self.cm_read_job_ids.remove(&id) {
            log::debug!(
                "Dropping FileReadDone for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        // Forward done message to client
        let mut done = FileTransferDone::new();
        done.id = id;
        done.file_num = file_num;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_done(done);
        msg.set_file_response(fr);
        self.send(msg).await;
    }

    async fn handle_file_read_error(&mut self, id: i32, file_num: i32, err: String) {
        // Drop stale errors for cancelled/unknown jobs
        if !self.cm_read_job_ids.remove(&id) {
            log::debug!(
                "Dropping FileReadError for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        // Forward error to client
        self.send(fs::new_error(id, err, file_num)).await;
    }

    async fn handle_file_digest_from_cm(
        &mut self,
        id: i32,
        file_num: i32,
        last_modified: u64,
        file_size: u64,
        is_resume: bool,
    ) {
        // Check if the job is still valid (not cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::debug!(
                "Dropping digest for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        // Forward digest to client for overwrite detection
        let mut digest = FileTransferDigest::new();
        digest.id = id;
        digest.file_num = file_num;
        digest.last_modified = last_modified;
        digest.file_size = file_size;
        digest.is_upload = false; // Server sending to client
        digest.is_resume = is_resume;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_digest(digest);
        msg.set_file_response(fr);
        self.send(msg).await;
    }

    async fn process_new_read_job(&mut self, mut job: fs::TransferJob, path: String) {
        let files = job.files().to_owned();
        let job_type = job.r#type;
        self.send(fs::new_dir(job.id, path.clone(), files.clone()))
            .await;
        job.is_remote = true;
        job.conn_id = self.inner.id();
        self.read_jobs.push(job);
        self.file_timer = crate::rustdesk_interval(time::interval(MILLI1));
        let audit_path = if job_type == fs::JobType::Printer {
            "Remote print".to_owned()
        } else {
            path
        };
        self.post_file_audit(
            FileAuditType::RemoteSend,
            &audit_path,
            Self::get_files_for_audit(job_type, files),
            json!({}),
        );
    }

    async fn handle_all_files_result(
        &mut self,
        id: i32,
        path: String,
        result: Result<Vec<u8>, String>,
    ) {
        match result {
            Err(err) => {
                self.send(fs::new_error(id, err, -1)).await;
            }
            Ok(bytes) => {
                // Deserialize FileDirectory from protobuf bytes and send as FileResponse
                match FileDirectory::parse_from_bytes(&bytes) {
                    Ok(fd) => {
                        let mut msg = Message::new();
                        let mut fr = FileResponse::new();
                        fr.set_dir(fd);
                        msg.set_file_response(fr);
                        self.send(msg).await;
                    }
                    Err(e) => {
                        self.send(fs::new_error(
                            id,
                            format!("deserialize failed for {}: {}", path, e),
                            -1,
                        ))
                        .await;
                    }
                }
            }
        }
    }

    fn read_empty_dirs(&mut self, dir: &str, include_hidden: bool) {
        let dir = dir.to_string();
        self.send_fs(ipc::FS::ReadEmptyDirs {
            dir,
            include_hidden,
        });
    }

    fn read_dir(&mut self, dir: &str, include_hidden: bool) {
        let dir = dir.to_string();
        self.send_fs(ipc::FS::ReadDir {
            dir,
            include_hidden,
        });
    }

    /// Create a new read job and start processing it (Connection-side).
    ///
    /// This is a generic Connection-side read job creation helper used for:
    /// - Generic file transfers on non-Windows platforms
    /// - Printer jobs on all platforms (including Windows)
    ///
    /// On Windows, generic file reads are delegated to CM via `start_read_job()` in
    /// `src/ui_cm_interface.rs` for elevated access. Printer jobs bypass this delegation
    /// since they read from in-memory data (`MemoryCursor`), not the filesystem.
    ///
    /// Both Connection-side and CM-side implementations use `TransferJob::new_read()`
    /// with similar parameters. When modifying job creation logic, ensure both paths
    /// stay in sync.
    async fn create_and_start_read_job(
        &mut self,
        id: i32,
        job_type: fs::JobType,
        data_source: fs::DataSource,
        file_num: i32,
        include_hidden: bool,
        overwrite_detection: bool,
        path: String,
        check_file_limit: bool,
    ) {
        #[cfg(target_os = "android")]
        let result = {
            let is_document = matches!(&data_source, fs::DataSource::FilePath(path) if fs::android::is_path(path));
            let read = move || {
                fs::TransferJob::new_read(
                    id,
                    job_type,
                    "".to_string(),
                    data_source,
                    file_num,
                    include_hidden,
                    false,
                    overwrite_detection,
                )
            };
            if is_document {
                tokio::task::spawn_blocking(read)
                    .await
                    .map_err(hbb_common::anyhow::Error::from)
                    .and_then(|result| result)
            } else {
                read()
            }
        };
        #[cfg(not(target_os = "android"))]
        let result = fs::TransferJob::new_read(
            id,
            job_type,
            "".to_string(),
            data_source,
            file_num,
            include_hidden,
            false,
            overwrite_detection,
        );
        match result {
            Err(err) => {
                self.send(fs::new_error(id, err, 0)).await;
            }
            Ok(job) => {
                if check_file_limit {
                    if let Err(msg) =
                        crate::ui_cm_interface::check_file_count_limit(job.files().len())
                    {
                        self.send(fs::new_error(id, msg, -1)).await;
                        return;
                    }
                }
                self.process_new_read_job(job, path).await;
            }
        }
    }

    #[inline]
    async fn send(&mut self, msg: Message) {
        allow_err!(self.stream.send_msg(msg).await);
    }

    /// After a remote-control login (and on a retry after a fallback): offers a UDP video
    /// lane when the viewer advertised one and every gate passes; otherwise logs why not, once
    /// (docs/UDP-VIDEO.md).
    async fn udp_video_offer(&mut self) {
        use crate::udp_video::{
            host::{self as udp, Mode},
            opt,
        };
        let version = self.lr.udp_video_version;
        if version == 0 || self.udp_video.is_some() {
            // A stock viewer, or one with enable-udp-video=N: nothing to say.
            return;
        }
        let id = self.inner.id;
        let option = opt::get(keys::OPTION_ENABLE_UDP_VIDEO);
        // Harness (Tier R): udp-video-sim-wan=Y skips the LAN lane, so a LAN viewer gets the
        // forwarded or internet lane. Unset: as without it.
        let sim_wan = opt::sim_wan();
        let gate = match udp::mode_from_option(&option) {
            _ if !cfg!(windows) => Err("host is not Windows".to_owned()),
            None => Err(format!(
                "host option enable-udp-video is \"{option}\" (live: live, shadow or Y: shadow)"
            )),
            Some(Mode::Live) if version < udp::VIEWER_LIVE_VERSION => Err(
                "the viewer's lane has no live mode with EPOCH markers (an older build; enable-udp-video=shadow for a probe)"
                    .to_owned(),
            ),
            _ if self.video_ack_required => {
                Err("the viewer acknowledges frames (web client)".to_owned())
            }
            // The LAN lane first, unchanged; where it refuses, a forwarded lane when the host
            // options ask for one, else an internet lane (M24).
            Some(mode) => match if sim_wan {
                Err("host option udp-video-sim-wan is Y".to_owned())
            } else {
                udp::offer_gate(&self.udp_gate)
            } {
                Ok((l, v)) => Ok((Some(l), v, mode, None)),
                Err(lan) => match self.udp_fwd_gate(version) {
                    Ok(fwd) => Ok((None, self.udp_fwd_viewer(), mode, Some(fwd))),
                    Err(fwd) => self
                        .udp_wan_gate(version)
                        .map(|v| (None, v, mode, None))
                        .map_err(|wan| match fwd {
                            Some(fwd) => {
                                format!("{lan}; forwarded lane: {fwd}; internet lane: {wan}")
                            }
                            None => format!("{lan}; internet lane: {wan}"),
                        }),
                },
            },
        };
        let (local, viewer, mode, fwd) = match gate {
            Ok(v) => v,
            Err(why) => {
                log::info!("UDPVIDEO host conn={id} not offered (viewer v{version}): {why}");
                return;
            }
        };
        let mut params = udp::Params::from_options(
            mode,
            &opt::get(keys::OPTION_UDP_VIDEO_SHADOW_EVERY),
            &opt::get(keys::OPTION_UDP_VIDEO_BURST),
            &opt::get(keys::OPTION_UDP_VIDEO_TIMEOUT_MS),
            &opt::get(keys::OPTION_UDP_VIDEO_FEC_PERCENT),
        )
        .with_wan_pacing(
            &opt::get(keys::OPTION_UDP_VIDEO_PACE_WAN),
            &opt::get(keys::OPTION_UDP_VIDEO_PACE_KMAX),
        )
        .with_tune(udp::LaneTune::from_option());
        if params.tune != udp::LaneTune::default() {
            log::info!("UDPVIDEO host conn={id} lane tune {:?}", params.tune);
        }
        if version < udp::VIEWER_FEC_VERSION {
            // An M19/M20 viewer drops parity datagrams as an unknown type: send none.
            params.fec_percent = 0;
        }
        // M22: only a viewer that resumes at a RECOVERY_POINT frame; HEVC on NVIDIA only (the
        // capture loop falls back to a key frame for any other encoder).
        params.rfi = mode == Mode::Live
            && version >= udp::VIEWER_RFI_VERSION
            && scrap::codec::enable_nvenc_rfi();
        // b30 (B30-SPEC 2.2): lane caps only for a viewer of lane v8 or later and a live
        // internet or forwarded lane; a LAN lane's offer stays as it was.
        params = lane_offer_params(params, version, local.is_some());
        let offered_caps = if mode == Mode::Live {
            params.offer_caps & crate::udp_video::caps::CAP_ALL
        } else {
            0
        };
        if offered_caps != 0 {
            self.lane_hooks_b30();
        }
        let hooks = (mode == Mode::Live).then(|| {
            // A tail loss key frame, as `lane_key_display`, from the lane's sender thread.
            let server = self.server.clone();
            let source = self.video_source();
            let gate = self.inner.video_gate.clone();
            let key_gate = gate.clone();
            Arc::new(udp::LiveHooks {
                fetched: Box::new(move |display, queued| {
                    // Primary viewer rule: the frame left this connection's queue only now.
                    if let Some(g) = gate.as_ref() {
                        g.on_written(display);
                    }
                    video_service::notify_video_frame_fetched(display, id, Some(queued))
                }),
                sent: Box::new(|msg, send| super::latency_stats::on_video_send(msg, send)),
                keyframe: Box::new(move |display| {
                    request_lane_key(&server, source, key_gate.as_ref(), display)
                }),
                target_kbps: Box::new(super::video_qos::stream_kbps),
                signal: self.lane_signal.clone(),
            })
        });
        // A forwarded lane binds a fixed port: a bind failure (the port still held by an older
        // connection's lane after a reconnect) is retried after the internet backoff.
        let fwd_lane = fwd.is_some();
        let started = match local {
            Some(local) => {
                udp::UdpVideoHost::start(id, self.udp_tap.clone(), local, viewer, params, hooks)
                    .map(|(lane, offer)| (lane, Some(offer)))
            }
            None => {
                // The lane's receive thread sends the offer after its NAT query, through the
                // connection's message channel (the session writer, as every service does).
                let tx = self.inner.tx.clone();
                let deliver: udp::DeliverOffer = Box::new(move |offer| {
                    let mut misc = Misc::new();
                    misc.set_udp_video_offer(offer);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    if let Some(tx) = tx {
                        let _ = tx.send((Instant::now(), Arc::new(msg)));
                    }
                });
                match fwd {
                    Some((port, public)) => udp::UdpVideoHost::start_fwd(
                        id,
                        self.udp_tap.clone(),
                        viewer,
                        params,
                        hooks,
                        port,
                        public,
                        deliver,
                    ),
                    None => udp::UdpVideoHost::start_wan(
                        id,
                        self.udp_tap.clone(),
                        viewer,
                        params,
                        hooks,
                        Config::get_rendezvous_server(),
                        deliver,
                    ),
                }
                .map(|lane| (lane, None))
            }
        };
        match started {
            Ok((lane, offer)) => {
                if let Some(fb) = self.video_feedback.as_mut() {
                    fb.lane_started();
                }
                if mode == Mode::Live {
                    let forced = video_service::refresh_keyframe_enabled();
                    log::info!(
                        "UDPVIDEO host conn={id} live: a loss is repaired by {}{}",
                        if lane.rfi() {
                            "reference frame invalidation where the encoder can (enable-nvenc-rfi=Y), else "
                        } else {
                            ""
                        },
                        if forced {
                            "a forced key frame (enable-refresh-keyframe=Y)"
                        } else {
                            "a capture restart (enable-refresh-keyframe is not Y, or the internet encoder profile is on)"
                        }
                    );
                }
                #[cfg(all(windows, feature = "vram"))]
                if lane.rfi() {
                    self.udp_rfi_encoder
                        .get_or_insert_with(scrap::vram::RfiEncoderWanted::new);
                }
                self.udp_offered_caps = offered_caps;
                self.lane_repairs.clear();
                self.udp_video = Some(lane);
                if let Some(offer) = offer {
                    let mut misc = Misc::new();
                    misc.set_udp_video_offer(offer);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.send(msg).await;
                }
            }
            Err(why) => {
                log::warn!("UDPVIDEO host conn={id} not offered: {why}");
                if fwd_lane {
                    self.udp_backoff = &udp::RETRY_BACKOFF_WAN;
                    // b24: like a fallback, every last backoff value once the steps are used up
                    // (the port may be held by another connection's lane for a while).
                    if let Some(after) =
                        udp::next_retry(self.udp_backoff, &mut self.udp_retries, false)
                    {
                        self.udp_retry_at = Some(Instant::now() + after);
                        log::info!(
                            "UDPVIDEO host conn={id} forwarded lane: next offer in {} s",
                            after.as_secs()
                        );
                    }
                }
            }
        }
    }

    /// The viewer IP of an internet lane (M24), or why there is none: host option
    /// enable-udp-video-wan=Y, a viewer of lane v6, no proxy, and `wan_gate` (a direct path,
    /// encrypted, the viewer off the LAN).
    fn udp_wan_gate(&self, version: u32) -> Result<IpAddr, String> {
        use crate::udp_video::{host as udp, opt};
        let option = opt::get(keys::OPTION_ENABLE_UDP_VIDEO_WAN);
        if option != "Y" {
            return Err(format!("host option enable-udp-video-wan is \"{option}\""));
        }
        if version < udp::VIEWER_WAN_VERSION {
            return Err(format!(
                "the viewer's lane v{version} has none (v{} needs a newer viewer with \
                 enable-udp-video-wan not N on a direct session)",
                udp::VIEWER_WAN_VERSION
            ));
        }
        if Config::get_socks().is_some() || hbb_common::config::use_ws() {
            return Err("a proxy or WebSocket is set (no UDP to the rendezvous server)".to_owned());
        }
        udp::wan_gate_with(&self.udp_gate, opt::sim_wan())
    }

    /// The fixed port and public host of a forwarded lane, or why there is none: Err(None) when
    /// udp-video-port is empty (not configured: the M24 gate's log line stays as it was).
    /// Needs udp-video-public-host, enable-udp-video-wan=Y, a viewer of lane v7, no proxy, and
    /// `fwd_gate` (relay or a direct path, encrypted).
    fn udp_fwd_gate(&self, version: u32) -> Result<(u16, String), Option<String>> {
        use crate::udp_video::{host as udp, opt};
        let port = opt::get(keys::OPTION_UDP_VIDEO_PORT);
        if port.is_empty() {
            return Err(None);
        }
        let reserved = udp::reserved_ports(&Config::get_option(keys::OPTION_DIRECT_ACCESS_PORT));
        let port = udp::fwd_port(&port, &reserved)?;
        let public = opt::get(keys::OPTION_UDP_VIDEO_PUBLIC_HOST)
            .trim()
            .to_owned();
        if public.is_empty() {
            return Err(Some("host option udp-video-public-host is empty".to_owned()));
        }
        let option = opt::get(keys::OPTION_ENABLE_UDP_VIDEO_WAN);
        if option != "Y" {
            return Err(Some(format!(
                "host option enable-udp-video-wan is \"{option}\""
            )));
        }
        if version < udp::VIEWER_FWD_VERSION {
            return Err(Some(format!(
                "the viewer's lane v{version} has none (v{} needs a newer viewer with \
                 enable-udp-video-wan not N)",
                udp::VIEWER_FWD_VERSION
            )));
        }
        if Config::get_socks().is_some() || hbb_common::config::use_ws() {
            return Err(Some(
                "a proxy or WebSocket is set (the lane's UDP would bypass it)".to_owned(),
            ));
        }
        udp::fwd_gate(&self.udp_gate)?;
        Ok((port, public))
    }

    /// The viewer's address for a forwarded lane's log lines: the connection's peer address (on
    /// relay, the viewer's address as hbbs saw it), else the gate's copy of it.
    fn udp_fwd_viewer(&self) -> IpAddr {
        self.ip.parse().unwrap_or(self.udp_gate.peer.ip())
    }

    async fn on_udp_video_control(&mut self, c: &UdpVideoControl) {
        // b30 `i`: the input route switches; they also come after the lane stopped (the
        // viewer's fallback), so they are not tied to a lane.
        match c.kind.enum_value() {
            Ok(
                kind @ (udp_video_control::Kind::KindInputTcp
                | udp_video_control::Kind::KindInputUdp),
            ) => {
                self.on_input_switch(kind, c.input_seq).await;
                return;
            }
            _ => {}
        }
        let offered_caps = self.udp_offered_caps;
        let Some(lane) = self.udp_video.as_mut() else {
            return;
        };
        if c.lane_id != lane.lane_id() {
            return;
        }
        match c.kind.enum_value() {
            Ok(udp_video_control::Kind::KindReady) => {
                // b30 (B30-SPEC 2.2): the viewer's echo, within what this lane offered, is the
                // negotiated set. A lane that offered none stays at none.
                if offered_caps != 0 {
                    lane.set_negotiated_caps(c.caps & offered_caps);
                }
                if let Err(why) = lane.on_ready(c.lane_id) {
                    self.udp_video_stop(&why, true).await;
                } else if lane.is_live_active() {
                    self.udp_restart_rate();
                }
            }
            Ok(udp_video_control::Kind::KindRequestStop) => {
                let why = format!("viewer asked: {}", c.reason);
                self.udp_video_stop(&why, false).await;
            }
            Ok(udp_video_control::Kind::KindCandidate) => {
                if let Err(why) = lane.on_candidate(c.lane_id, c.port) {
                    self.udp_video_stop(&why, true).await;
                }
            }
            _ => {}
        }
    }

    /// b30: registers this connection's `LiveHooksB30` once (B30-SPEC 3): lane input and lane
    /// repairs come back through `lane_rx`; `first_tx` restamps the per-frame send log.
    fn lane_hooks_b30(&mut self) {
        if self.lane_rx.is_some() {
            return;
        }
        let (input, input_rx) = mpsc::unbounded_channel();
        let (repair, repair_rx) = mpsc::unbounded_channel();
        let send_log = self.video_feedback_log.clone();
        crate::udp_video::host::set_live_hooks_b30(
            self.inner.id,
            crate::udp_video::host::LiveHooksB30 {
                input,
                repair: Box::new(move |r| {
                    let _ = repair.send(r);
                }),
                first_tx: Box::new(move |display, pts, at| send_log.restamp_udp(display, pts, at)),
            },
        );
        self.lane_rx = Some(LaneRx {
            input: input_rx,
            repair: repair_rx,
        });
    }

    /// b30 `i`: one lane `Input` datagram. Its new events, in order, go through the session
    /// scope check and `on_input_message` like TCP input; then the `InputAck`. False: the
    /// connection ends (a scope violation with close).
    async fn on_lane_input(&mut self, b: crate::udp_video::host::LaneInputBatch) -> bool {
        let msgs = self.lane_input.on_batch(b);
        if !self.apply_lane_input(msgs).await {
            return false;
        }
        if let Some(ack) = self.lane_input.take_ack(std::time::Instant::now()) {
            crate::udp_video::host::send_input_ack(self.inner.id, ack);
        }
        true
    }

    async fn apply_lane_input(&mut self, msgs: Vec<Message>) -> bool {
        for msg in msgs {
            if !self.authorized {
                continue;
            }
            if let Some(message) = self.authorized_scope_violation(&msg) {
                if !self.handle_authorized_scope_violation(message).await {
                    return false;
                }
                continue;
            }
            self.on_input_message(msg).await;
        }
        true
    }

    /// b30 `i`: `KindInputTcp` / `KindInputUdp` (B30-SPEC 2.4).
    async fn on_input_switch(&mut self, kind: udp_video_control::Kind, input_seq: u32) {
        let next_seq = self.lane_input.next_seq();
        let msgs = self.lane_input.on_control(kind, input_seq);
        let s = self.lane_input.stats();
        log::info!(
            "UDPVIDEO host conn={} input to {} input_seq={} next_seq={}->{} released={} lane_applied={} dup={} dropped={} refused={} skipped_tcp={}",
            self.inner.id,
            if self.lane_input.on_lane() { "lane" } else { "tcp" },
            input_seq,
            next_seq,
            self.lane_input.next_seq(),
            msgs.len(),
            s.applied,
            s.dup,
            s.dropped,
            s.refused,
            s.skipped_tcp
        );
        // Lanes exist on remote-control sessions only, where input is in scope; a violation
        // closes the connection through the check itself (the loop sees it on its next pass).
        let _ = self.apply_lane_input(msgs).await;
        if let Some(ack) = self.lane_input.take_ack(std::time::Instant::now()) {
            crate::udp_video::host::send_input_ack(self.inner.id, ack);
        }
    }

    /// Live: the viewer lost frames of a display. With RFI (M22) the display's capture loop
    /// invalidates the lost frames (or falls back to a key frame itself); otherwise a key frame
    /// through the refresh path (M13 forced key frame with enable-refresh-keyframe=Y, else a
    /// capture restart). Sustained loss falls back to TCP.
    async fn on_udp_video_feedback(&mut self, f: &UdpVideoFeedback) {
        // b30 `u`: with lane repairs negotiated, the TCP copy of a request the lane already
        // brought is dropped (and the other way round, `on_lane_repair`).
        if f.request_keyframe {
            self.udp_gdr_ok = f.gdr_ok;
            if self.lane_repair_live(f.lane_id).is_some()
                && !self.lane_repairs.admit(
                    super::lane_input::RepairFrom::Tcp,
                    f.display,
                    f.lost_from,
                    f.lost_to,
                    f.req_id,
                    std::time::Instant::now(),
                )
            {
                return;
            }
        }
        self.apply_udp_video_feedback(f).await;
    }

    /// b30 `u`: the live lane's id when it carries video and negotiated lane repairs (and is the
    /// lane `lane_id` names, when given).
    fn lane_repair_live(&self, lane_id: u64) -> Option<u64> {
        self.udp_video
            .as_ref()
            .filter(|l| {
                l.is_live_active()
                    && l.negotiated_caps() & crate::udp_video::caps::CAP_REPAIR != 0
                    && (lane_id == 0 || l.lane_id() == lane_id)
            })
            .map(|l| l.lane_id())
    }

    /// b30 `u`: a lane `Repair` (one per `req_id` on the lane; none in the resume grace), unless
    /// its TCP copy came first: the same path as the TCP request.
    async fn on_lane_repair(&mut self, r: crate::udp_video::host::LaneRepair) {
        let Some(lane_id) = self.lane_repair_live(0) else {
            return;
        };
        if !self.lane_repairs.admit(
            super::lane_input::RepairFrom::Lane,
            r.display as i32,
            r.first_frame,
            r.last_frame,
            r.req_id,
            std::time::Instant::now(),
        ) {
            return;
        }
        let f = UdpVideoFeedback {
            lane_id,
            display: r.display as i32,
            request_keyframe: true,
            lost_from: r.first_frame,
            lost_to: r.last_frame,
            gdr_ok: self.udp_gdr_ok,
            req_id: r.req_id,
            ..Default::default()
        };
        self.apply_udp_video_feedback(&f).await;
    }

    async fn apply_udp_video_feedback(&mut self, f: &UdpVideoFeedback) {
        use crate::udp_video::host::Repair;
        let Some(lane) = self.udp_video.as_mut() else {
            return;
        };
        match lane.on_feedback(f) {
            Ok(Some(Repair::KeyFrame(display))) => self.lane_key_display(display),
            // The lane already asked the capture loop (`rfi::request`).
            Ok(Some(Repair::Rfi { .. })) => {}
            Ok(Some(Repair::Wave(display))) => request_lane_key_or_wave(
                &self.server,
                self.video_source(),
                self.inner.video_gate.as_ref(),
                display,
                true,
            ),
            Ok(None) => {}
            Err(why) => self.udp_video_stop(&why, true).await,
        }
    }

    /// b23, enable-fast-abr=auto: this viewer is on the internet, sends per-frame feedback, and
    /// the host's pointer is captured by a game (or was released less than 120 s ago). b27: or
    /// a live UDP lane carries the video.
    fn fast_auto_gate(&self) -> bool {
        super::video_qos::fast::auto_gate_lane(
            self.authed_conn_id.as_ref().is_some_and(|a| a.is_wan()),
            self.video_feedback.as_ref().is_some_and(|fb| fb.heard()),
            super::video_qos::fast::pointer_game_active(),
            self.udp_video.as_ref().is_some_and(|l| l.is_live_active()),
        )
    }

    /// b27: a live lane after a TCP fallback starts at the fast ABR's rate of the last one.
    fn udp_restart_rate(&mut self) {
        let Some((kbps, epoch)) = self.udp_restart_kbps.take() else {
            return;
        };
        if let Some((from, to)) = super::video_qos::fast::lane_restart(self.inner.id, kbps, epoch) {
            log::info!(
                "UDPVIDEO host conn={} restart rate kbps={} ratio={:.3}->{:.3}",
                self.inner.id,
                kbps,
                from,
                to
            );
        }
    }

    /// A per-frame feedback batch of the viewer (M23): the estimate, and with
    /// udp-video-fec-adaptive=Y the FEC level of a live lane.
    fn on_video_feedback(&mut self, f: &VideoFeedback) {
        if let (Some(lane), Some(u)) = (self.udp_video.as_mut(), f.udp.as_ref()) {
            lane.on_udp_counts(
                u.datagrams_expected,
                u.datagrams_received,
                std::time::Instant::now(),
            );
        }
        let Some(fb) = self.video_feedback.as_mut() else {
            return;
        };
        let now = std::time::Instant::now();
        let Some(input) = fb.on_batch(f, &self.video_feedback_log, now) else {
            return;
        };
        // b23: the reference of the lane's WAN pacing.
        if let Some(kbps) = input.deliv_peak_kbps {
            self.lane_signal.set_deliv_peak(kbps, now);
        }
        let Some(lane) = self.udp_video.as_ref().filter(|l| l.is_live_active()) else {
            return;
        };
        if let Some(percent) = fb.fec_for(&input, lane.fec_configured(), now) {
            if lane.set_fec_percent(percent) {
                log::info!(
                    "UDPVIDEO host conn={} fec {}% (datagram loss {:.1}% over 1 s, adaptive)",
                    self.inner.id,
                    percent,
                    input.loss.unwrap_or(0.0) * 100.0
                );
            }
        }
    }

    /// Every second, with per-frame feedback (M23): the options, the `VFB host` line
    /// (enable-latency-log=Y), and with video-feedback-qos=Y the live lane's fallback rule.
    async fn video_feedback_second(&mut self) {
        let Some(fb) = self.video_feedback.as_mut() else {
            return;
        };
        fb.refresh_options();
        let now = std::time::Instant::now();
        // Harness: while a live lane runs, the window closes when the lane's `UDPVIDEO host`
        // window did (its 5 s clock), not on a clock of its own that drifts against it.
        let lane_tick = self
            .udp_video
            .as_ref()
            .filter(|l| l.is_live_active())
            .map(|l| l.window_ticks());
        let every = match lane_tick {
            Some(t) if self.vfb_lane_tick.is_some_and(|last| last != t) => Duration::ZERO,
            Some(_) if self.vfb_lane_tick.is_some() => Duration::MAX,
            _ => Duration::from_secs(5),
        };
        if crate::udp_video::opt::get(keys::OPTION_ENABLE_LATENCY_LOG) != "Y" {
            self.vfb_tdelay_n = 0;
        } else {
            // The window rolls over on the same rule as `take_window`, also when it prints no line
            // (no batches): its TestDelay replies must not carry into the next window.
            let rolled = every == Duration::ZERO
                || (every != Duration::MAX && now.saturating_duration_since(self.vfb_win_at) >= every);
            let tdelay_n = if rolled {
                self.vfb_win_at = now;
                std::mem::take(&mut self.vfb_tdelay_n)
            } else {
                self.vfb_tdelay_n
            };
            if let Some(line) = fb.take_window(now, every) {
                // b27: the A/B profile in effect, last. Harness: TestDelay samples in the window,
                // and the run tag.
                log::info!(
                    "VFB host conn={} {} prof={} tdelay_n={}{}",
                    self.inner.id,
                    line,
                    crate::udp_video::host::wan_profile_label(),
                    tdelay_n,
                    crate::udp_video::opt::run_tag_field()
                );
            }
        }
        if every == Duration::ZERO || lane_tick.is_none() || self.vfb_lane_tick.is_none() {
            self.vfb_lane_tick = lane_tick;
        }
        let Some((qdrop, quiet)) = self
            .udp_video
            .as_ref()
            .filter(|l| l.is_live_active())
            .map(|l| {
                (
                    l.qdrop_total(),
                    (l.held() || l.repair_suppressed(), l.resumes()),
                )
            })
        else {
            return;
        };
        // b30 `h`: the frames an outage took while the lane held through it (and the tick
        // after its resume grace, whose feedback may still report them) are not the lane's
        // frame loss: the window starts again instead of stopping the lane.
        if Self::verdict_hold_quiet(&mut self.vfb_hold_quiet, quiet) {
            fb.lane_started();
            return;
        }
        if let Some(why) = fb.lane_verdict(now, qdrop) {
            fb.lane_started();
            // b24: every stop line names its rule.
            self.udp_video_stop(&format!("reason=frame_loss {why}"), true)
                .await;
        }
    }

    /// Every second: ends a lane whose handshake timed out or (live) that went silent or whose
    /// socket fails; makes the next offer after a fallback when its time has come.
    async fn udp_video_check(&mut self) {
        if let Some(Err(why)) = self.udp_video.as_mut().map(|l| l.check()) {
            self.udp_video_stop(&why, true).await;
        }
        if self.udp_video.is_none() && self.udp_retry_at.map_or(false, |at| Instant::now() >= at)
        {
            self.udp_retry_at = None;
            // b24: retries go on every last backoff value; the count is no longer bounded.
            log::info!(
                "UDPVIDEO host conn={} retry {} (backoff {} steps, then every {} s)",
                self.inner.id,
                self.udp_retries,
                self.udp_backoff.len(),
                self.udp_backoff.last().map_or(0, |d| d.as_secs())
            );
            self.udp_video_offer().await;
        }
    }

    async fn udp_video_stop(&mut self, why: &str, tell_viewer: bool) {
        let Some(mut lane) = self.udp_video.take() else {
            return;
        };
        let lane_id = lane.lane_id();
        let backoff = lane.retry_backoff();
        let ran_clean = lane.ran_clean();
        let info = lane.shutdown(why);
        // b27: internet only; LAN lanes restart as before.
        if info.was_live && self.authed_conn_id.as_ref().is_some_and(|a| a.is_wan()) {
            self.udp_restart_kbps = super::video_qos::fast::lane_stop_kbps(self.inner.id);
        }
        self.lane_signal.clear_deliv_peak();
        // The encoder already opened keeps its driver; the next one is chosen without this lane.
        #[cfg(all(windows, feature = "vram"))]
        {
            self.udp_rfi_encoder = None;
        }
        log::warn!(
            "UDPVIDEO host conn={} stop lane={:016x} mode={}: {} (in_band={} displays={:?})",
            self.inner.id,
            lane_id,
            lane.mode().label(),
            why,
            info.in_band,
            info.displays
        );
        drop(lane);
        // b30: what the lane's receive thread queued goes with it (B30-SPEC 4.4); the viewer
        // replays unacked input on TCP after its KindInputTcp.
        self.udp_offered_caps = 0;
        self.lane_repairs.clear();
        self.lane_input.on_lane_stop();
        if let Some((inputs, repairs)) = self.lane_rx.as_mut().map(|rx| rx.drain()) {
            log::info!(
                "UDPVIDEO host conn={} lane stop dropped input_batches={} repairs={} (repair copies paired so far {})",
                self.inner.id,
                inputs,
                repairs,
                self.lane_repairs.dups()
            );
        }
        // The STOP of a live lane that carried frames waits in the tap for the next video item
        // (it must come right before the first TCP frame); otherwise it goes now.
        if tell_viewer && !info.in_band {
            let mut misc = Misc::new();
            misc.set_udp_video_control(UdpVideoControl {
                kind: udp_video_control::Kind::KindStop.into(),
                lane_id,
                reason: why.to_owned(),
                ..Default::default()
            });
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.send(msg).await;
        }
        // Back on TCP: the viewer may have lost UDP frames that those displays' next TCP frames
        // reference, and waits for a key frame (this also brings the in-band STOP out soon on a
        // static screen).
        for display in &info.displays {
            if *display >= 0 {
                self.lane_key_display(*display as usize);
            }
        }
        // A live lane that fell back, or an internet lane whose handshake failed (a lost punch
        // or NAT reply is often transient): the next offer comes after the backoff.
        if info.was_live || info.wan_handshake {
            self.udp_backoff = backoff;
            if let Some(after) = crate::udp_video::host::next_retry(
                backoff,
                &mut self.udp_retries,
                ran_clean,
            ) {
                self.udp_retry_at = Some(Instant::now() + after);
                log::info!(
                    "UDPVIDEO host conn={} video back on TCP, next offer in {} s",
                    self.inner.id,
                    after.as_secs()
                );
            }
        }
    }

    /// File read jobs: `fs::handle_read_jobs` on the whole stream; split, the same steps with
    /// every message queued as bulk (the read job's own order is kept).
    async fn handle_read_jobs(&mut self) -> ResultType<String> {
        if let Some(stream) = self.stream.as_whole_mut() {
            return fs::handle_read_jobs(&mut self.read_jobs, stream).await;
        }
        // fs::init_jobs, with the digest queued instead of sent.
        for job in self.read_jobs.iter_mut() {
            if job.is_last_job {
                continue;
            }
            match job.init_data_stream_for_cm().await {
                Ok(Some((last_modified, file_size))) => {
                    let mut resp = FileResponse::new();
                    resp.set_digest(FileTransferDigest {
                        id: job.id,
                        file_num: job.file_num,
                        last_modified,
                        file_size,
                        is_resume: job.is_resume,
                        ..Default::default()
                    });
                    let mut msg = Message::new();
                    msg.set_file_response(resp);
                    log::info!(
                        "id: {}, file_num: {}, digest message is queued. waiting for confirm.",
                        job.id,
                        job.file_num
                    );
                    self.stream.send_bulk(&msg).await?;
                }
                Ok(None) => {}
                Err(err) => {
                    self.stream
                        .send_bulk(&fs::new_error(job.id(), err, job.file_num()))
                        .await?;
                }
            }
        }
        // fs::handle_read_jobs, one block of the first unfinished job.
        let mut job_log = Default::default();
        let mut finished = Vec::new();
        for job in self.read_jobs.iter_mut() {
            if job.is_last_job {
                continue;
            }
            match job.read().await {
                Err(err) => {
                    self.stream
                        .send_bulk(&fs::new_error(job.id(), err, job.file_num()))
                        .await?;
                }
                Ok(Some(block)) => {
                    self.stream.send_bulk(&fs::new_block(block)).await?;
                }
                Ok(None) => {
                    if job.job_completed() {
                        job_log = fs::serialize_transfer_job(job, true, false, "");
                        finished.push(job.id());
                        match job.job_error() {
                            Some(err) => {
                                job_log = fs::serialize_transfer_job(job, false, false, &err);
                                self.stream
                                    .send_bulk(&fs::new_error(job.id(), err, job.file_num()))
                                    .await?
                            }
                            None => {
                                self.stream
                                    .send_bulk(&fs::new_done(job.id(), job.file_num()))
                                    .await?
                            }
                        }
                    }
                }
            }
            break;
        }
        for id in finished {
            let _ = fs::remove_job(id, &mut self.read_jobs);
        }
        Ok(job_log)
    }

    /// video-sndbuf-kb: SO_SNDBUF of a LAN peer's remote-control or camera session, once it is
    /// authorized. Nothing when the option is empty.
    #[cfg(windows)]
    fn apply_video_sndbuf(
        id: i32,
        socket: Option<&Arc<crate::platform::windows_qos::HostSocket>>,
    ) {
        let Some(bytes) = crate::platform::windows_qos::video_sndbuf_bytes() else {
            return;
        };
        match socket {
            Some(s) if s.is_lan() => match s.set_sndbuf(bytes) {
                Ok((before, after)) => log::info!(
                    "TCPMETER host conn={} sndbuf_kb={} was_kb={} now_kb={}",
                    id,
                    bytes / 1024,
                    before / 1024,
                    after / 1024
                ),
                Err(e) => log::warn!("TCPMETER host conn={} sndbuf failed: {}", id, e),
            },
            Some(_) => {}
            None => log::info!("TCPMETER host conn={} sndbuf: no socket handle", id),
        }
    }

    pub fn alive_conns() -> Vec<i32> {
        ALIVE_CONNS.lock().unwrap().clone()
    }

    #[cfg(windows)]
    fn portable_check(&mut self) {
        if self.portable.is_installed || !self.is_remote() || !self.keyboard {
            return;
        }
        let running = portable_client::running();
        let show_elevation = !running;
        self.send_to_cm(ipc::Data::DataPortableService(
            ipc::DataPortableService::CmShowElevation(show_elevation),
        ));
        if self.authorized {
            let p = &mut self.portable;
            if Some(running) != p.last_running {
                p.last_running = Some(running);
                let mut misc = Misc::new();
                misc.set_portable_service_running(running);
                let mut msg = Message::new();
                msg.set_misc(misc);
                self.inner.send(msg.into());
            }
            let uac = crate::video_service::IS_UAC_RUNNING.lock().unwrap().clone();
            if p.last_uac != uac {
                p.last_uac = uac;
                if !uac || !running {
                    let mut misc = Misc::new();
                    misc.set_uac(uac);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.inner.send(msg.into());
                }
            }
            let foreground_window_elevated = crate::video_service::IS_FOREGROUND_WINDOW_ELEVATED
                .lock()
                .unwrap()
                .clone();
            if p.last_foreground_window_elevated != foreground_window_elevated {
                p.last_foreground_window_elevated = foreground_window_elevated;
                if !foreground_window_elevated || !running {
                    let mut misc = Misc::new();
                    misc.set_foreground_window_elevated(foreground_window_elevated);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.inner.send(msg.into());
                }
            }
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn release_pressed_modifiers(&mut self) {
        for modifier in self.pressed_modifiers.iter() {
            rdev::simulate(&rdev::EventType::KeyRelease(*modifier)).ok();
        }
        self.pressed_modifiers.clear();
    }

    fn get_auto_disconenct_timer() -> Option<(Instant, u64)> {
        if Config::get_option("allow-auto-disconnect") == "Y" {
            let mut minute: u64 = Config::get_option("auto-disconnect-timeout")
                .parse()
                .unwrap_or(10);
            if minute == 0 {
                minute = 10;
            }
            Some((Instant::now(), minute))
        } else {
            None
        }
    }

    fn update_auto_disconnect_timer(&mut self) {
        self.auto_disconnect_timer
            .as_mut()
            .map(|t| t.0 = Instant::now());
    }

    #[cfg(feature = "hwcodec")]
    fn update_supported_encoding(&mut self) {
        let Some(last) = &self.last_supported_encoding else {
            return;
        };
        let usable = scrap::codec::Encoder::usable_encoding();
        let Some(usable) = usable else {
            return;
        };
        if usable.vp8 != last.vp8
            || usable.av1 != last.av1
            || usable.h264 != last.h264
            || usable.h265 != last.h265
        {
            let mut misc: Misc = Misc::new();
            let supported_encoding = SupportedEncoding {
                vp8: usable.vp8,
                av1: usable.av1,
                h264: usable.h264,
                h265: usable.h265,
                ..last.clone()
            };
            log::info!("update supported encoding: {:?}", supported_encoding);
            self.last_supported_encoding = Some(supported_encoding.clone());
            misc.set_supported_encoding(supported_encoding);
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.inner.send(msg.into());
        };
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn handle_cursor_switch_display(&mut self, pos: CursorPosition) {
        if self.multi_ui_session {
            return;
        }
        let displays = super::display_service::get_sync_displays();
        let d_index = displays.iter().position(|d| {
            let scale = d.scale;
            pos.x >= d.x
                && pos.y >= d.y
                && (pos.x - d.x) as f64 * scale < d.width as f64
                && (pos.y - d.y) as f64 * scale < d.height as f64
        });
        if let Some(d_index) = d_index {
            if self.display_idx != d_index {
                let mut misc = Misc::new();
                misc.set_follow_current_display(d_index as i32);
                let mut msg_out = Message::new();
                msg_out.set_misc(misc);
                self.send(msg_out).await;
            }
        }
    }

    #[inline]
    fn session_key(&self) -> SessionKey {
        SessionKey {
            peer_id: self.lr.my_id.clone(),
            name: self.lr.my_name.clone(),
            session_id: self.lr.session_id,
        }
    }

    fn is_authed_remote_conn(&self) -> bool {
        if let Some(id) = self.authed_conn_id.as_ref() {
            return id.conn_type() == AuthConnType::Remote;
        }
        false
    }

    fn is_authed_view_camera_conn(&self) -> bool {
        if let Some(id) = self.authed_conn_id.as_ref() {
            return id.conn_type() == AuthConnType::ViewCamera;
        }
        false
    }

    fn should_handle_render_broadcast_message(&self) -> bool {
        matches!(
            self.authed_conn_type(),
            Some(AuthConnType::Remote | AuthConnType::ViewCamera)
        )
    }

    fn should_handle_text_clipboard_message(&self) -> bool {
        matches!(self.authed_conn_type(), Some(AuthConnType::Remote))
    }

    fn scoped_update_option_message(&self, option: &OptionMessage) -> Option<OptionMessage> {
        match self.authed_conn_type() {
            Some(AuthConnType::ViewCamera) => Self::scoped_view_camera_option(option).0,
            Some(AuthConnType::Terminal) => Self::scoped_terminal_login_option(option).0,
            Some(AuthConnType::Remote | AuthConnType::FileTransfer | AuthConnType::PortForward)
            | None => None,
        }
    }

    fn authed_conn_type(&self) -> Option<AuthConnType> {
        self.authed_conn_id.as_ref().map(|id| id.conn_type())
    }

    async fn handle_authorized_scope_violation(&mut self, message: &'static str) -> bool {
        let conn_type = self
            .authed_conn_type()
            .map(AuthConnType::as_str)
            .unwrap_or("unknown");
        let is_first = self.scope_violation_messages.insert(message);
        if is_first {
            log::warn!(
                "Received out-of-scope message in {} session: {}",
                conn_type,
                message
            );
        } else {
            log::debug!(
                "Received repeated out-of-scope message in {} session: {}",
                conn_type,
                message
            );
        }
        if is_first && Config::get_bool_option(keys::OPTION_ALLOW_SCOPE_VIOLATION_ALARM) {
            self.post_session_scope_violation_alarm(message);
        }
        if Config::get_bool_option(keys::OPTION_ALLOW_SCOPE_VIOLATION_CLOSE) {
            self.send_close_reason_no_retry("Connection not allowed")
                .await;
            self.on_close("Session scope violation", true).await;
            return false;
        }
        true
    }

    fn authorized_scope_violation(&self, msg: &Message) -> Option<&'static str> {
        let Some(conn_type) = self.authed_conn_type() else {
            return (!Self::is_connection_housekeeping_message(msg)).then_some("session.auth_type");
        };
        Self::authorized_message_scope_violation(conn_type, msg)
    }

    async fn update_scoped_login_options(&mut self) {
        let Some(option) = self.options_in_login.take() else {
            return;
        };
        let Some(conn_type) = self.authed_conn_type() else {
            // Unreachable, but just in case, we drop the options if the connection type is unknown.
            log::warn!(
                "Dropping scoped login options because authorized connection type is unknown"
            );
            return;
        };
        let (scoped, violation) = Self::scoped_login_option(conn_type, &option);
        if let Some(message) = violation {
            log::debug!(
                "Filtering {} session login options outside scope: {}",
                conn_type.as_str(),
                message
            );
        }
        if let Some(option) = scoped {
            if option.custom_fps > 0 {
                // Primary viewer rule (M18): the reference of the fps request floor.
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .user_login_custom_fps(self.inner.id(), option.custom_fps as _);
            }
            self.update_options(&option).await;
        }
    }

    fn scoped_login_option(
        conn_type: AuthConnType,
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        match conn_type {
            AuthConnType::Remote => (Some(option.clone()), None),
            AuthConnType::ViewCamera => Self::scoped_view_camera_option(option),
            AuthConnType::Terminal => Self::scoped_terminal_login_option(option),
            AuthConnType::FileTransfer | AuthConnType::PortForward => {
                let violation = Self::option_has_any_field(option).then_some("login.option");
                (None, violation)
            }
        }
    }

    fn scoped_terminal_login_option(
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        let mut scoped = OptionMessage::new();
        let mut violation = false;
        match option.terminal_persistent.enum_value() {
            Ok(value) => scoped.terminal_persistent = value.into(),
            Err(_) => violation = true,
        }
        if Self::option_has_non_terminal_login_field(option) {
            violation = true;
        }
        let scoped = Self::option_has_any_field(&scoped).then_some(scoped);
        (scoped, violation.then_some("login.option"))
    }

    fn authorized_message_scope_violation(
        conn_type: AuthConnType,
        msg: &Message,
    ) -> Option<&'static str> {
        if Self::is_connection_housekeeping_message(msg) {
            return None;
        }
        // Legacy clients can broadcast render-refresh messages to all opened sessions.
        // Clipboard messages may also be broadcast to FileTransfer/Terminal sessions while
        // the client still considers text clipboard sync required, and handlers ignore them.
        let noop_compat = match conn_type {
            AuthConnType::FileTransfer | AuthConnType::Terminal => {
                Self::is_render_broadcast_noop_compat_message(msg)
                    || Self::is_text_clipboard_noop_compat_message(msg)
            }
            AuthConnType::PortForward => Self::is_render_broadcast_noop_compat_message(msg),
            AuthConnType::ViewCamera => Self::is_text_clipboard_noop_compat_message(msg),
            _ => false,
        };
        if noop_compat {
            return None;
        }
        let allowed = match conn_type {
            AuthConnType::Remote => true,
            AuthConnType::FileTransfer => Self::is_file_transfer_scoped_message(msg),
            AuthConnType::PortForward => Self::is_port_forward_scoped_message(msg),
            AuthConnType::ViewCamera => Self::is_view_camera_scoped_message(msg),
            AuthConnType::Terminal => Self::is_terminal_scoped_message(msg),
        };
        (!allowed).then(|| Self::message_family(msg))
    }

    fn is_render_broadcast_noop_compat_message(msg: &Message) -> bool {
        let Some(message::Union::Misc(misc)) = msg.union.as_ref() else {
            return false;
        };
        match misc.union.as_ref() {
            Some(misc::Union::RefreshVideo(_)) | Some(misc::Union::RefreshVideoDisplay(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_supported_decoding_only_option(option),
            _ => false,
        }
    }

    fn is_text_clipboard_noop_compat_message(msg: &Message) -> bool {
        matches!(
            msg.union.as_ref(),
            Some(message::Union::Clipboard(_)) | Some(message::Union::MultiClipboards(_))
        )
    }

    fn is_supported_decoding_only_option(option: &OptionMessage) -> bool {
        option.supported_decoding.is_some()
            && option.viewer_max_resolution.is_none()
            && Self::is_bool_option_not_set(option.native_stream)
            && option.image_quality.enum_value() == Ok(ImageQuality::NotSet)
            && option.custom_image_quality == 0
            && option.custom_fps == 0
            && Self::is_bool_option_not_set(option.lock_after_session_end)
            && Self::is_bool_option_not_set(option.show_remote_cursor)
            && Self::is_bool_option_not_set(option.privacy_mode)
            && Self::is_bool_option_not_set(option.block_input)
            && Self::is_bool_option_not_set(option.disable_audio)
            && Self::is_bool_option_not_set(option.disable_clipboard)
            && Self::is_bool_option_not_set(option.enable_file_transfer)
            && Self::is_bool_option_not_set(option.disable_keyboard)
            && Self::is_bool_option_not_set(option.follow_remote_cursor)
            && Self::is_bool_option_not_set(option.follow_remote_window)
            && Self::is_bool_option_not_set(option.disable_camera)
            && Self::is_bool_option_not_set(option.terminal_persistent)
            && Self::is_bool_option_not_set(option.show_my_cursor)
    }

    fn is_connection_housekeeping_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::LoginRequest(_)) => true,
            Some(message::Union::TestDelay(_)) => true,
            Some(message::Union::Misc(misc)) => {
                matches!(misc.union.as_ref(), Some(misc::Union::CloseReason(_)))
            }
            _ => false,
        }
    }

    fn is_file_transfer_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::FileAction(_)) | Some(message::Union::FileResponse(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_file_transfer_scoped_misc(misc),
            _ => false,
        }
    }

    fn is_file_transfer_scoped_misc(misc: &Misc) -> bool {
        #[cfg(windows)]
        if matches!(misc.union.as_ref(), Some(misc::Union::SelectedSid(_))) {
            return true;
        }
        #[cfg(not(windows))]
        let _ = misc;
        false
    }

    fn is_port_forward_scoped_message(msg: &Message) -> bool {
        matches!(
            msg.union.as_ref(),
            Some(message::Union::PortForwardChannel(_))
        )
    }

    fn is_terminal_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::TerminalAction(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_terminal_scoped_misc(misc),
            _ => false,
        }
    }

    fn is_terminal_scoped_misc(misc: &Misc) -> bool {
        match misc.union.as_ref() {
            Some(misc::Union::ChatMessage(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_terminal_scoped_option(option),
            _ => false,
        }
    }

    fn is_terminal_scoped_option(option: &OptionMessage) -> bool {
        Self::scoped_terminal_login_option(option).1.is_none()
    }

    fn is_view_camera_scoped_message(msg: &Message) -> bool {
        match msg.union.as_ref() {
            Some(message::Union::ScreenshotRequest(_)) => true,
            Some(message::Union::Misc(misc)) => Self::is_view_camera_scoped_misc(misc),
            // Legacy clients may send auto-login input during view-camera connect.
            // The handlers intentionally ignore these messages for view-camera sessions.
            Some(message::Union::MouseEvent(_))
            | Some(message::Union::PointerDeviceEvent(_))
            | Some(message::Union::KeyEvent(_)) => true,
            Some(message::Union::AudioFrame(_))
            | Some(message::Union::VoiceCallRequest(_))
            | Some(message::Union::VoiceCallResponse(_)) => true,
            _ => false,
        }
    }

    fn is_view_camera_scoped_misc(misc: &Misc) -> bool {
        match misc.union.as_ref() {
            Some(misc::Union::SwitchDisplay(_))
            | Some(misc::Union::CaptureDisplays(_))
            | Some(misc::Union::RefreshVideo(_))
            | Some(misc::Union::RefreshVideoDisplay(_))
            | Some(misc::Union::VideoReceived(_))
            | Some(misc::Union::ChatMessage(_))
            | Some(misc::Union::AudioFormat(_))
            | Some(misc::Union::ClientRecordStatus(_))
            // Though these messages are not expected in normal view-camera sessions,
            // keep them allowed to avoid breaking existing clients that may send them.
            | Some(misc::Union::MessageQuery(_))
            | Some(misc::Union::TogglePrivacyMode(_))
            | Some(misc::Union::ToggleVirtualDisplay(_))
            | Some(misc::Union::ChangeResolution(_))
            | Some(misc::Union::ChangeDisplayResolution(_)) => true,
            Some(misc::Union::Option(option)) => Self::is_view_camera_scoped_option(option),
            #[cfg(windows)]
            Some(misc::Union::SelectedSid(_)) => true,
            _ => false,
        }
    }

    fn is_view_camera_scoped_option(option: &OptionMessage) -> bool {
        Self::scoped_view_camera_option(option).1.is_none()
    }

    // Keep these OptionMessage field lists in sync with message.proto and update_options().
    // New fields must be classified here before limited session types can receive them.
    fn scoped_view_camera_option(
        option: &OptionMessage,
    ) -> (Option<OptionMessage>, Option<&'static str>) {
        let mut scoped = OptionMessage::new();
        let mut violation = false;
        if option.image_quality.enum_value().is_ok() {
            scoped.image_quality = option.image_quality;
        }
        if option.custom_image_quality >= 0 {
            scoped.custom_image_quality = option.custom_image_quality;
        }
        if option.custom_fps >= 0 {
            scoped.custom_fps = option.custom_fps;
        }
        scoped.supported_decoding = option.supported_decoding.clone();
        if let Ok(value) = option.disable_audio.enum_value() {
            scoped.disable_audio = value.into();
        }
        if Self::option_has_non_view_camera_login_field(option) {
            violation = true;
        }
        let scoped = Self::option_has_any_field(&scoped).then_some(scoped);
        (scoped, violation.then_some("login.option"))
    }

    fn option_has_non_view_camera_login_field(option: &OptionMessage) -> bool {
        !(Self::is_bool_option_not_set(option.lock_after_session_end)
            && Self::is_bool_option_not_set(option.show_remote_cursor)
            && Self::is_bool_option_not_set(option.privacy_mode)
            && Self::is_bool_option_not_set(option.block_input)
            && Self::is_bool_option_not_set(option.disable_clipboard)
            && Self::is_bool_option_not_set(option.enable_file_transfer)
            && Self::is_bool_option_not_set(option.disable_keyboard)
            && Self::is_bool_option_not_set(option.follow_remote_cursor)
            && Self::is_bool_option_not_set(option.follow_remote_window)
            && Self::is_bool_option_not_set(option.disable_camera)
            && Self::is_bool_option_not_set(option.terminal_persistent)
            && Self::is_bool_option_not_set(option.show_my_cursor))
    }

    fn option_has_non_terminal_login_field(option: &OptionMessage) -> bool {
        option.image_quality.enum_value() != Ok(ImageQuality::NotSet)
            || option.custom_image_quality != 0
            || option.custom_fps != 0
            || option.supported_decoding.is_some()
            || !Self::is_bool_option_not_set(option.lock_after_session_end)
            || !Self::is_bool_option_not_set(option.show_remote_cursor)
            || !Self::is_bool_option_not_set(option.privacy_mode)
            || !Self::is_bool_option_not_set(option.block_input)
            || !Self::is_bool_option_not_set(option.disable_audio)
            || !Self::is_bool_option_not_set(option.disable_clipboard)
            || !Self::is_bool_option_not_set(option.enable_file_transfer)
            || !Self::is_bool_option_not_set(option.disable_keyboard)
            || !Self::is_bool_option_not_set(option.follow_remote_cursor)
            || !Self::is_bool_option_not_set(option.follow_remote_window)
            || !Self::is_bool_option_not_set(option.disable_camera)
            || !Self::is_bool_option_not_set(option.show_my_cursor)
            // Host stream resolution (remote control only; a camera is always streamed at its
            // own size, so view-camera sessions drop them without a violation).
            || option.viewer_max_resolution.is_some()
            || !Self::is_bool_option_not_set(option.native_stream)
    }

    fn option_has_any_field(option: &OptionMessage) -> bool {
        Self::option_has_non_terminal_login_field(option)
            || !Self::is_bool_option_not_set(option.terminal_persistent)
    }

    fn is_bool_option_not_set(option: hbb_common::protobuf::EnumOrUnknown<BoolOption>) -> bool {
        option.enum_value() == Ok(BoolOption::NotSet)
    }

    fn message_family(msg: &Message) -> &'static str {
        match msg.union.as_ref() {
            Some(message::Union::MouseEvent(_)) => "mouse_event",
            Some(message::Union::AudioFrame(_)) => "audio_frame",
            Some(message::Union::PointerDeviceEvent(_)) => "pointer_device_event",
            Some(message::Union::KeyEvent(_)) => "key_event",
            Some(message::Union::Clipboard(_)) => "clipboard",
            Some(message::Union::FileAction(_)) => "file_action",
            Some(message::Union::FileResponse(_)) => "file_response",
            Some(message::Union::VoiceCallRequest(_)) => "voice_call_request",
            Some(message::Union::VoiceCallResponse(_)) => "voice_call_response",
            Some(message::Union::MultiClipboards(_)) => "multi_clipboards",
            Some(message::Union::ScreenshotRequest(_)) => "screenshot_request",
            Some(message::Union::ScreenshotResponse(_)) => "screenshot_response",
            Some(message::Union::TerminalAction(_)) => "terminal_action",
            Some(message::Union::TerminalResponse(_)) => "terminal_response",
            Some(message::Union::PortForwardChannel(_)) => "port_forward_channel",
            Some(message::Union::OsLogin(_)) => "os_login",
            Some(message::Union::Misc(misc)) => Self::misc_message_family(misc),
            Some(_) => "message.other",
            None => "empty",
        }
    }

    fn misc_message_family(misc: &Misc) -> &'static str {
        match misc.union.as_ref() {
            Some(misc::Union::ChatMessage(_)) => "misc.chat_message",
            Some(misc::Union::SwitchDisplay(_)) => "misc.switch_display",
            Some(misc::Union::Option(_)) => "misc.option",
            Some(misc::Union::AudioFormat(_)) => "misc.audio_format",
            Some(misc::Union::CaptureDisplays(_)) => "misc.capture_displays",
            Some(misc::Union::ClientRecordStatus(_)) => "misc.client_record_status",
            Some(misc::Union::TogglePrivacyMode(_)) => "misc.toggle_privacy_mode",
            Some(misc::Union::ToggleVirtualDisplay(_)) => "misc.toggle_virtual_display",
            Some(misc::Union::SelectedSid(_)) => "misc.selected_sid",
            Some(misc::Union::ChangeResolution(_)) => "misc.change_resolution",
            Some(misc::Union::ChangeDisplayResolution(_)) => "misc.change_display_resolution",
            Some(misc::Union::MessageQuery(_)) => "misc.message_query",
            Some(misc::Union::FollowCurrentDisplay(_)) => "misc.follow_current_display",
            Some(misc::Union::SwitchSidesRequest(_)) => "misc.switch_sides_request",
            Some(_) => "misc.other",
            None => "misc.empty",
        }
    }

    #[cfg(feature = "unix-file-copy-paste")]
    async fn handle_file_clip(&mut self, clip: clipboard::ClipboardFile) {
        if !self.authorized {
            log::debug!("Discarding file clipboard message before authorization");
            return;
        }
        let is_stopping_allowed = clip.is_stopping_allowed();
        let file_transfer_enabled = self.file_transfer_enabled();
        let stop = is_stopping_allowed && !file_transfer_enabled;
        log::debug!(
            "Process clipboard message from clip, stop: {}, is_stopping_allowed: {}, file_transfer_enabled: {}",
            stop, is_stopping_allowed, file_transfer_enabled);
        if !stop {
            use base::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
            // Note: Code will not reach here if `crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"` is true.
            // Because `file-clipboard` service will not be subscribed.
            // But we still check it here to keep the same logic to windows version in `ui_cm_interface.rs`.
            if clip.is_beginning_message()
                && crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"
            {
                // If one way file transfer is enabled, don't send clipboard file to client
            } else {
                // Maybe we should end the connection, because copy&paste files causes everything to wait.
                allow_err!(
                    self.stream
                        .send_bulk(&crate::clipboard_file::clip_2_msg(clip))
                        .await
                );
            }
        }
    }

    #[inline]
    #[cfg(feature = "unix-file-copy-paste")]
    fn try_empty_file_clipboard(&mut self) {
        try_empty_clipboard_files(ClipboardSide::Host, self.inner.id());
    }

    #[cfg(all(target_os = "windows", feature = "flutter"))]
    async fn send_printer_request(&mut self, data: Vec<u8>) {
        // This path is only used to identify the printer job.
        let path = format!("RustDesk://FsJob//Printer/{}", get_time());

        let msg = fs::new_send(0, fs::JobType::Printer, path.clone(), 1, false);
        self.send(msg).await;
        self.printer_data
            .retain(|(t, _, _)| t.elapsed().as_secs() < 60);
        self.printer_data.push((Instant::now(), path, data));
    }

    #[cfg(all(target_os = "windows", feature = "flutter"))]
    async fn send_remote_printing_disallowed(&mut self) {
        let mut msg_out = Message::new();
        let res = MessageBox {
            msgtype: "custom-nook-nocancel-hasclose".to_owned(),
            title: "remote-printing-disallowed-tile-tip".to_owned(),
            text: "remote-printing-disallowed-text-tip".to_owned(),
            link: "".to_owned(),
            ..Default::default()
        };
        msg_out.set_message_box(res);
        self.send(msg_out).await;
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn update_terminal_persistence(&mut self, persistent: bool) {
        self.terminal_persistent = persistent;
        terminal_service::set_persistent(&self.terminal_service_id, persistent).ok();
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn init_terminal_service(&mut self) {
        debug_assert!(self.terminal_user_token.is_some());
        let Some(user_token) = self.terminal_user_token.clone() else {
            // unreachable, but keep it for safety
            log::error!("Terminal user token is not set.");
            return;
        };
        if self.terminal_service_id.is_empty() {
            self.terminal_service_id = terminal_service::generate_service_id();
        }
        let s = Box::new(terminal_service::new(
            self.terminal_service_id.clone(),
            self.terminal_persistent,
            user_token.to_terminal_service_token(),
        ));
        s.on_subscribe(self.inner.clone());
        self.terminal_generic_service = Some(s);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn handle_terminal_action(&mut self, action: TerminalAction) -> ResultType<()> {
        debug_assert!(self.terminal_user_token.is_some());
        let Some(user_token) = self.terminal_user_token.clone() else {
            // unreachable, but keep it for safety
            bail!("Terminal user token is not set.");
        };
        let mut proxy = terminal_service::TerminalServiceProxy::new(
            self.terminal_service_id.clone(),
            Some(self.terminal_persistent),
            user_token.to_terminal_service_token(),
        );

        match proxy.handle_action(&action) {
            Ok(Some(response)) => {
                let mut msg_out = Message::new();
                msg_out.set_terminal_response(response);
                self.send(msg_out).await;
            }
            Ok(None) => {
                // No response needed
            }
            Err(err) => {
                let mut response = TerminalResponse::new();
                let mut error = TerminalError::new();
                error.message = format!("Failed to handle action: {}", err);
                response.set_error(error);
                let mut msg_out = Message::new();
                msg_out.set_terminal_response(response);
                self.send(msg_out).await;
            }
        }

        Ok(())
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn insert_switch_sides_uuid(id: String, uuid: uuid::Uuid) {
    SWITCH_SIDES_UUID
        .lock()
        .unwrap()
        .insert(id, (tokio::time::Instant::now(), uuid));
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn insert_pending_switch_sides_uuid(id: String, uuid: uuid::Uuid) -> bool {
    let mut uuids = PENDING_SWITCH_SIDES_UUID.lock().unwrap();
    uuids.retain(|_, (instant, _, _)| instant.elapsed() < SWITCH_SIDES_UUID_TTL);
    if uuids.get(&id).map(|(_, stored_uuid, _)| stored_uuid) == Some(&uuid) {
        return false;
    }
    uuids.insert(id, (tokio::time::Instant::now(), uuid, false));
    true
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn has_pending_switch_sides_uuid(id: &str, uuid: &uuid::Uuid) -> bool {
    let mut uuids = PENDING_SWITCH_SIDES_UUID.lock().unwrap();
    uuids.retain(|_, (instant, _, _)| instant.elapsed() < SWITCH_SIDES_UUID_TTL);
    uuids
        .get(id)
        .map(|(_, stored_uuid, claimed)| stored_uuid == uuid && !*claimed)
        == Some(true)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn claim_pending_switch_sides_uuid(id: &str, uuid: &uuid::Uuid) -> bool {
    let mut uuids = PENDING_SWITCH_SIDES_UUID.lock().unwrap();
    uuids.retain(|_, (instant, _, _)| instant.elapsed() < SWITCH_SIDES_UUID_TTL);
    // Keep claimed entries until expiry so replaying a request cannot launch another connection.
    if let Some((_, stored_uuid, claimed)) = uuids.get_mut(id) {
        if stored_uuid == uuid && !*claimed {
            *claimed = true;
            return true;
        }
    }
    false
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
// IPC bootstrap summary:
// - Start CM when missing, then bridge bidirectional messages between this task and CM IPC.
async fn start_ipc(
    mut rx_to_cm: mpsc::UnboundedReceiver<ipc::Data>,
    tx_from_cm: mpsc::UnboundedSender<ipc::Data>,
) -> ResultType<()> {
    use hbb_common::anyhow::anyhow;

    loop {
        if !crate::platform::is_prelogin() {
            break;
        }
        sleep(1.).await;
    }
    let mut stream = None;
    if let Ok(s) = crate::ipc::connect(1000, "_cm").await {
        stream = Some(s);
    }
    if stream.is_none() {
        let args = vec!["--cm"];
        let run_done;
        if crate::platform::is_root() {
            let mut res = Ok(None);
            for _ in 0..10 {
                #[cfg(not(any(target_os = "linux")))]
                {
                    log::debug!("Start cm");
                    res = crate::platform::run_as_user(args.clone());
                }
                #[cfg(target_os = "linux")]
                {
                    log::debug!("Start cm");
                    res = crate::platform::run_as_user(args.clone(), None, None::<(&str, &str)>);
                }
                if res.is_ok() {
                    break;
                }
                log::error!("Failed to run cm: {res:?}");
                sleep(1.).await;
            }
            if let Some(task) = res? {
                super::CHILD_PROCESS.lock().unwrap().push(task);
            }
            run_done = true;
        } else {
            run_done = false;
        }
        if !run_done {
            log::debug!("Start cm");
            super::CHILD_PROCESS
                .lock()
                .unwrap()
                .push(crate::run_me(args)?);
        }
        for _ in 0..20 {
            sleep(0.3).await;
            if let Ok(s) = crate::ipc::connect(1000, "_cm").await {
                stream = Some(s);
                break;
            }
        }
    }
    if stream.is_none() {
        bail!("Failed to connect to connection manager");
    }

    let mut stream = stream.ok_or(anyhow!("none stream"))?;
    loop {
        tokio::select! {
            res = stream.next() => {
                match res {
                    Err(err) => {
                        return Err(err.into());
                    }
                    Ok(Some(data)) => {
                        match data {
                            ipc::Data::ClickTime(_)=> {
                                let ct = CLICK_TIME.load(Ordering::SeqCst);
                                let data = ipc::Data::ClickTime(ct);
                                stream.send(&data).await?;
                            }
                            // FileBlockFromCM: data is always sent separately via send_raw.
                            // The data field has #[serde(skip)], so it's empty after deserialization.
                            // Read the raw data bytes following this message.
                            //
                            // Note: Empty data (for empty files) is correctly handled. BytesCodec with
                            // raw=false adds a length prefix, so next_raw() returns empty BytesMut for
                            // zero-length frames. This mirrors the WriteBlock pattern below.
                            ipc::Data::FileBlockFromCM { id, file_num, data: _, compressed, conn_id } => {
                                let raw_data = stream.next_raw().await?;
                                tx_from_cm.send(ipc::Data::FileBlockFromCM {
                                    id,
                                    file_num,
                                    data: raw_data.into(),
                                    compressed,
                                    conn_id,
                                })?;
                            }
                            _ => {
                                tx_from_cm.send(data)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            res = rx_to_cm.recv() => {
                match res {
                    Some(data) => {
                        if let Data::FS(ipc::FS::WriteBlock{id,
                            file_num,
                            data,
                            compressed}) = data {
                                stream.send(&Data::FS(ipc::FS::WriteBlock{id, file_num, data: Bytes::new(), compressed})).await?;
                                stream.send_raw(data).await?;
                        } else {
                            stream.send(&data).await?;
                        }
                    }
                    None => {
                        bail!("expected");
                    }
                }
            }
        }
    }
}

// in case screen is sleep and blank, here to activate it
fn try_activate_screen() {
    #[cfg(windows)]
    std::thread::spawn(|| {
        mouse_move_relative(-6, -6);
        std::thread::sleep(std::time::Duration::from_millis(30));
        mouse_move_relative(6, 6);
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AlarmAuditType {
    IpWhitelist = 0,
    ExceedThirtyAttempts = 1,
    SixAttemptsWithinOneMinute = 2,
    // ExceedThirtyLoginAttempts = 3,
    // MultipleLoginsAttemptsWithinOneMinute = 4,
    // MultipleLoginsAttemptsWithinOneHour = 5,
    ExceedIPv6PrefixAttempts = 6,
    TerminalOsLoginBackoff = 7,
    TerminalOsLoginConcurrency = 8,
    SessionScopeViolation = 9,
    IdWhitelist = 10,
}

pub enum FileAuditType {
    RemoteSend = 0,
    RemoteReceive = 1,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileActionLog {
    id: i32,
    conn_id: i32,
    path: String,
    dir: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileRenameLog {
    conn_id: i32,
    path: String,
    new_name: String,
}

struct FileRemoveLogControl {
    conn_id: i32,
    instant: Instant,
    removed_files: Vec<FileRemoveFile>,
    removed_dirs: Vec<FileRemoveDir>,
}

impl FileRemoveLogControl {
    fn new(conn_id: i32) -> Self {
        FileRemoveLogControl {
            conn_id,
            instant: Instant::now(),
            removed_files: vec![],
            removed_dirs: vec![],
        }
    }

    fn on_remove_file(&mut self, f: FileRemoveFile) -> Option<ipc::Data> {
        self.instant = Instant::now();
        self.removed_files.push(f.clone());
        Some(ipc::Data::FileTransferLog((
            "remove".to_string(),
            serde_json::to_string(&FileActionLog {
                id: f.id,
                conn_id: self.conn_id,
                path: f.path,
                dir: false,
            })
            .unwrap_or_default(),
        )))
    }

    fn on_remove_dir(&mut self, d: FileRemoveDir) -> Option<ipc::Data> {
        self.instant = Instant::now();
        let direct_child = |parent: &str, child: &str| {
            PathBuf::from(child).parent().map(|x| x.to_path_buf()) == Some(PathBuf::from(parent))
        };
        self.removed_files
            .retain(|f| !direct_child(&f.path, &d.path));
        self.removed_dirs
            .retain(|x| !direct_child(&d.path, &x.path));
        if !self
            .removed_dirs
            .iter()
            .any(|x| direct_child(&x.path, &d.path))
        {
            self.removed_dirs.push(d.clone());
        }
        Some(ipc::Data::FileTransferLog((
            "remove".to_string(),
            serde_json::to_string(&FileActionLog {
                id: d.id,
                conn_id: self.conn_id,
                path: d.path,
                dir: true,
            })
            .unwrap_or_default(),
        )))
    }

    fn on_timer(&mut self) -> Vec<ipc::Data> {
        if self.instant.elapsed().as_secs() < 1 {
            return vec![];
        }
        let mut v: Vec<ipc::Data> = vec![];
        self.removed_files
            .drain(..)
            .map(|f| {
                v.push(ipc::Data::FileTransferLog((
                    "remove".to_string(),
                    serde_json::to_string(&FileActionLog {
                        id: f.id,
                        conn_id: self.conn_id,
                        path: f.path,
                        dir: false,
                    })
                    .unwrap_or_default(),
                )));
            })
            .count();
        self.removed_dirs
            .drain(..)
            .map(|d| {
                v.push(ipc::Data::FileTransferLog((
                    "remove".to_string(),
                    serde_json::to_string(&FileActionLog {
                        id: d.id,
                        conn_id: self.conn_id,
                        path: d.path,
                        dir: true,
                    })
                    .unwrap_or_default(),
                )));
            })
            .count();
        v
    }
}

fn start_wakelock_thread() -> std::sync::mpsc::Sender<(usize, usize)> {
    // Check if we should keep awake during incoming sessions
    use crate::platform::{get_wakelock, WakeLock};
    let (tx, rx) = std::sync::mpsc::channel::<(usize, usize)>();
    std::thread::spawn(move || {
        let mut wakelock: Option<WakeLock> = None;
        let mut last_display = false;
        loop {
            match rx.recv() {
                Ok((conn_count, remote_count)) => {
                    let keep_awake = config::Config::get_bool_option(
                        keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS,
                    );
                    *WAKELOCK_KEEP_AWAKE_OPTION.lock().unwrap() = Some(keep_awake);
                    if conn_count == 0 || !keep_awake {
                        if wakelock.is_some() {
                            wakelock = None;
                            log::info!("drop wakelock");
                        }
                    } else {
                        let mut display = remote_count > 0;
                        if let Some(_w) = wakelock.as_mut() {
                            if display != last_display {
                                #[cfg(any(target_os = "windows", target_os = "macos"))]
                                {
                                    log::info!("set wakelock display to {display}");
                                    if let Err(e) = _w.set_display(display) {
                                        log::error!(
                                            "failed to set wakelock display to {display}: {e:?}"
                                        );
                                    }
                                }
                            }
                        } else {
                            if cfg!(target_os = "linux") {
                                display = true;
                            }
                            wakelock = Some(get_wakelock(display));
                        }
                        last_display = display;
                    }
                }
                Err(e) => {
                    log::error!("wakelock receive error: {e:?}");
                    break;
                }
            }
        }
    });
    tx
}

#[cfg(all(target_os = "windows", feature = "flutter"))]
pub fn on_printer_data(data: Vec<u8>) {
    crate::server::AUTHED_CONNS
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.printer)
        .next()
        .map(|c| {
            c.sender.send(Data::PrinterData(data)).ok();
        });
}

#[cfg(windows)]
pub struct PortableState {
    pub last_uac: bool,
    pub last_foreground_window_elevated: bool,
    pub last_running: Option<bool>,
    pub is_installed: bool,
}

#[cfg(windows)]
impl Default for PortableState {
    fn default() -> Self {
        Self {
            is_installed: crate::platform::is_installed(),
            last_uac: Default::default(),
            last_foreground_window_elevated: Default::default(),
            last_running: Default::default(),
        }
    }
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        self.release_pressed_modifiers();

        if let Some(s) = self.terminal_generic_service.as_ref() {
            s.join();
        }

        #[cfg(target_os = "windows")]
        if let Some(TerminalUserToken::CurrentLogonUser(token)) = self.terminal_user_token.take() {
            if token.as_raw() != 0 {
                unsafe {
                    hbb_common::allow_err!(CloseHandle(HANDLE(token.as_raw() as _)));
                };
            }
        }
    }
}

extern "C" fn connection_shutdown_hook() {
    // https://stackoverflow.com/questions/35980148/why-does-an-atexit-handler-panic-when-it-accesses-stdout
    // Please make sure there is no print in the call stack
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        *WALLPAPER_REMOVER.lock().unwrap() = None;
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct Retina {
    displays: Vec<DisplayInfo>,
}

#[cfg(target_os = "macos")]
impl Retina {
    #[inline]
    fn set_displays(&mut self, displays: &Vec<DisplayInfo>) {
        self.displays = displays.clone();
    }

    #[inline]
    fn on_mouse_event(&mut self, e: &mut MouseEvent, current: usize) {
        let evt_type = e.mask & crate::input::MOUSE_TYPE_MASK;
        // Delta-based events do not contain absolute coordinates.
        // Avoid applying Retina coordinate scaling to them.
        if evt_type == crate::input::MOUSE_TYPE_WHEEL
            || evt_type == crate::input::MOUSE_TYPE_TRACKPAD
            || evt_type == crate::input::MOUSE_TYPE_MOVE_RELATIVE
        {
            return;
        }
        let Some(d) = self.displays.get(current) else {
            return;
        };
        let s = d.scale;
        if s > 1.0 && e.x >= d.x && e.y >= d.y && e.x < d.x + d.width && e.y < d.y + d.height {
            e.x = d.x + ((e.x - d.x) as f64 / s) as i32;
            e.y = d.y + ((e.y - d.y) as f64 / s) as i32;
        }
    }

    #[inline]
    fn on_cursor_pos(&mut self, pos: &CursorPosition, current: usize) -> Option<Message> {
        let Some(d) = self.displays.get(current) else {
            return None;
        };
        let s = d.scale;
        if s > 1.0
            && pos.x >= d.x
            && pos.y >= d.y
            && (pos.x - d.x) as f64 * s < d.width as f64
            && (pos.y - d.y) as f64 * s < d.height as f64
        {
            let mut pos = pos.clone();
            pos.x = d.x + ((pos.x - d.x) as f64 * s) as i32;
            pos.y = d.y + ((pos.y - d.y) as f64 * s) as i32;
            let mut msg = Message::new();
            msg.set_cursor_position(pos);
            return Some(msg);
        }
        None
    }
}

/// Get control permission state from CONTROL_PERMISSIONS_ARRAY.
/// Returns: Some(false) if any disable, Some(true) if any enable (and no disable), None if not set.
pub fn get_control_permission_state(
    permission: hbb_common::rendezvous_proto::control_permissions::Permission,
    disable_if_has_disabled: bool,
) -> Option<bool> {
    let control_permissions = CONTROL_PERMISSIONS_ARRAY.lock().unwrap();
    let mut has_enable = false;
    let mut has_disable = false;
    for (_, cp) in control_permissions.iter() {
        match crate::get_control_permission(cp.permissions, permission) {
            Some(false) => has_disable = true,
            Some(true) => has_enable = true,
            None => {}
        }
    }
    if disable_if_has_disabled {
        if has_disable {
            Some(false)
        } else if has_enable {
            Some(true)
        } else {
            None
        }
    } else {
        if has_enable {
            Some(true)
        } else if has_disable {
            Some(false)
        } else {
            None
        }
    }
}

pub struct AuthedConn {
    pub conn_id: i32,
    pub conn_type: AuthConnType,
    pub session_key: SessionKey,
    pub sender: mpsc::UnboundedSender<Data>,
    pub printer: bool,
}

mod raii {
    // ALIVE_CONNS: all connections, including unauthorized connections
    // AUTHED_CONNS: all authorized connections
    // CONTROL_PERMISSIONS_ARRAY: all non-None control permissions

    use super::*;
    pub struct ConnectionID(i32);

    impl ConnectionID {
        pub fn new(id: i32) -> Self {
            ALIVE_CONNS.lock().unwrap().push(id);
            Self(id)
        }
    }

    impl Drop for ConnectionID {
        fn drop(&mut self) {
            let mut active_conns_lock = ALIVE_CONNS.lock().unwrap();
            active_conns_lock.retain(|&c| c != self.0);
        }
    }

    /// The third field: a video viewer (remote control, camera) on an internet address, counted
    /// for the internet encoder profile and capped by `wan-max-image-quality` / `wan-max-fps`.
    pub struct AuthedConnID(i32, AuthConnType, bool);

    impl AuthedConnID {
        /// b23: a video viewer on an internet address.
        pub fn is_wan(&self) -> bool {
            self.2
        }

        pub(super) fn is_newer_session_remote(c: &AuthedConn, id: i32, key: &SessionKey) -> bool {
            c.conn_id > id && c.conn_type == AuthConnType::Remote && &c.session_key == key
        }

        /// Whether a newer remote control connection of this session has replaced this one. A
        /// controlling peer whose link dies reconnects while the connection it left behind runs
        /// on here until its own timeout; locking for that one would lock a session that has
        /// already resumed on its replacement.
        pub fn session_reconnected(id: i32, key: &SessionKey) -> bool {
            let conns = AUTHED_CONNS.lock().unwrap();
            conns
                .iter()
                .any(|c| Self::is_newer_session_remote(c, id, key))
        }

        pub fn new(
            conn_id: i32,
            conn_type: AuthConnType,
            session_key: SessionKey,
            sender: mpsc::UnboundedSender<Data>,
            lr: LoginRequest,
            wan: bool,
        ) -> Self {
            let printer = conn_type == crate::server::AuthConnType::Remote
                && crate::is_support_remote_print(&lr.version)
                && lr.my_platform == hbb_common::whoami::Platform::Windows.to_string();
            AUTHED_CONNS.lock().unwrap().push(AuthedConn {
                conn_id,
                conn_type,
                session_key,
                sender,
                printer,
            });
            Self::check_wake_lock();
            use std::sync::Once;
            static _ONCE: Once = Once::new();
            _ONCE.call_once(|| {
                shutdown_hooks::add_shutdown_hook(connection_shutdown_hook);
            });
            let video = conn_type == AuthConnType::Remote || conn_type == AuthConnType::ViewCamera;
            let wan = video && wan;
            if video {
                {
                    let mut qos = video_service::VIDEO_QOS.lock().unwrap();
                    qos.on_connection_open(conn_id);
                    if wan {
                        qos.user_wan(conn_id, Some(crate::server::video_qos::WanCaps::from_options()));
                    }
                }
                if wan {
                    // Before the viewer subscribes: its first encoder opens with the profile.
                    scrap::codec::wan_viewer_joined();
                    log::info!(
                        "WAN conn={conn_id} internet viewer: encoder profile {}, {} internet viewer(s)",
                        if scrap::codec::wan_encoder_profile() {
                            "baseline"
                        } else {
                            "same (wan-encoder-profile=same)"
                        },
                        scrap::codec::wan_viewers()
                    );
                }
                #[cfg(windows)]
                crate::platform::windows_wlan::acquire(crate::platform::windows_wlan::Side::Host);
            }
            Self(conn_id, conn_type, wan)
        }

        fn check_wake_lock() {
            let conn_count = AUTHED_CONNS.lock().unwrap().len();
            let remote_count = AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == AuthConnType::Remote)
                .count();
            allow_err!(WAKELOCK_SENDER
                .lock()
                .unwrap()
                .send((conn_count, remote_count)));
        }

        pub fn check_wake_lock_on_setting_changed() {
            let current =
                config::Config::get_bool_option(keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS);
            let cached = *WAKELOCK_KEEP_AWAKE_OPTION.lock().unwrap();
            if cached != Some(current) {
                Self::check_wake_lock();
            }
        }

        #[cfg(windows)]
        pub fn non_port_forward_conn_count() -> usize {
            AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type != AuthConnType::PortForward)
                .count()
        }

        pub fn check_remove_session(conn_id: i32, key: SessionKey) {
            let mut lock = SESSIONS.lock().unwrap();
            let contains = lock.contains_key(&key);
            if contains {
                // No two remote connections with the same session key, just for ensure.
                let is_remote = AUTHED_CONNS
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|c| c.conn_id == conn_id && c.conn_type == AuthConnType::Remote);
                // If there are 2 connections with the same peer_id and session_id, a remote connection and a file transfer or port forward connection,
                // If any of the connections is closed allowing retry, this will not be called;
                // If the file transfer/port forward connection is closed with no retry, the session should be kept for remote control menu action;
                // If the remote connection is closed with no retry, keep the session is not reasonable in case there is a retry button in the remote side, and ignore network fluctuations.
                let another_remote = AUTHED_CONNS.lock().unwrap().iter().any(|c| {
                    c.conn_id != conn_id
                        && c.session_key == key
                        && c.conn_type == AuthConnType::Remote
                });
                if is_remote || !another_remote {
                    lock.remove(&key);
                    log::info!("remove session");
                } else {
                    // Keep the session if there is another remote connection with same peer_id and session_id.
                    log::info!("skip remove session");
                }
            }
        }

        pub fn update_or_insert_session(
            key: SessionKey,
            password: Option<String>,
            tfa: Option<bool>,
        ) {
            let mut lock = SESSIONS.lock().unwrap();
            let session = lock.get_mut(&key);
            if let Some(session) = session {
                if let Some(password) = password {
                    session.random_password = password;
                }
                if let Some(tfa) = tfa {
                    session.tfa = tfa;
                }
            } else {
                lock.insert(
                    key,
                    Session {
                        random_password: password.unwrap_or_default(),
                        tfa: tfa.unwrap_or_default(),
                        last_recv_time: Arc::new(Mutex::new(Instant::now())),
                    },
                );
            }
        }

        pub fn set_session_2fa(key: SessionKey) {
            let mut lock = SESSIONS.lock().unwrap();
            let session = lock.get_mut(&key);
            if let Some(session) = session {
                session.tfa = true;
            } else {
                lock.insert(
                    key,
                    Session {
                        last_recv_time: Arc::new(Mutex::new(Instant::now())),
                        random_password: "".to_owned(),
                        tfa: true,
                    },
                );
            }
        }

        pub fn conn_type(&self) -> AuthConnType {
            self.1
        }
    }

    impl Drop for AuthedConnID {
        fn drop(&mut self) {
            if self.1 == AuthConnType::Remote || self.1 == AuthConnType::ViewCamera {
                crate::server::stream_size::remove_viewer(self.0);
                scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Remove(self.0));
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .on_connection_close(self.0);
                if self.2 {
                    // A running stream restarts without the profile once no internet viewer is
                    // left (video_service's "wan_profile" switch).
                    scrap::codec::wan_viewer_left();
                    log::info!(
                        "WAN conn={} internet viewer left, {} internet viewer(s)",
                        self.0,
                        scrap::codec::wan_viewers()
                    );
                }
                #[cfg(windows)]
                crate::platform::windows_wlan::release(crate::platform::windows_wlan::Side::Host);
            }
            // Clear per-connection state to avoid stale behavior if conn ids are reused.
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            clear_relative_mouse_active(self.0);
            #[cfg(windows)]
            crate::server::cursor_hider::release(self.0);
            #[cfg(windows)]
            crate::server::gamepad::release(self.0, "connection closed");
            AUTHED_CONNS.lock().unwrap().retain(|c| c.conn_id != self.0);
            let remote_count = AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == AuthConnType::Remote)
                .count();
            if remote_count == 0 {
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                {
                    *WALLPAPER_REMOVER.lock().unwrap() = None;
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                display_service::restore_resolutions();
                #[cfg(windows)]
                let _ = virtual_display_manager::reset_all();
                #[cfg(target_os = "linux")]
                if self.1 == AuthConnType::Remote || self.1 == AuthConnType::ViewCamera {
                    wayland::try_close_portal_session();
                }
            }
            Self::check_wake_lock();
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                use crate::whiteboard;
                whiteboard::unregister_whiteboard(whiteboard::get_key_cursor(self.0));
            }
        }
    }

    pub struct ControlPermissionsID {
        id: i32,
        control_permissions: Option<ControlPermissions>,
    }

    impl Drop for ControlPermissionsID {
        fn drop(&mut self) {
            if self.control_permissions.is_some() {
                let mut lock = CONTROL_PERMISSIONS_ARRAY.lock().unwrap();
                lock.retain(|(conn_id, _)| *conn_id != self.id);
            }
        }
    }
    impl ControlPermissionsID {
        pub fn new(id: i32, control_permissions: &Option<ControlPermissions>) -> Self {
            if let Some(s) = control_permissions {
                CONTROL_PERMISSIONS_ARRAY
                    .lock()
                    .unwrap()
                    .push((id, s.clone()));
            }
            Self {
                id,
                control_permissions: control_permissions.clone(),
            }
        }
    }
}

// An empty whitelist allows everyone.
//
// A peer connecting across servers reports `<its id>@<its own server>` (see
// `create_login_msg`), so the bare id is matched as well. That suffix is self-asserted and
// unsigned, so matching only the full form would reject the honest cross-server peer while
// an attacker just reports the bare id: it can produce false rejects but no true ones.
fn id_whitelist_allows(id_whitelist: &[String], my_id: &str) -> bool {
    if id_whitelist.is_empty() {
        return true;
    }
    let bare_id = my_id.split('@').next().unwrap_or(my_id);
    id_whitelist
        .iter()
        .any(|x| wildcard_match(x, my_id) || wildcard_match(x, bare_id))
}

// Drop `keys` whose last failure (`.0`, in minutes) is at least `window` old. A backwards
// clock gives a negative age and keeps the entry, so it never widens access.
fn decay_stale_failures(
    failures: &mut HashMap<String, (i32, i32, i32)>,
    keys: &[String],
    now: i32,
    window: i32,
) {
    for key in keys {
        if failures
            .get(key)
            .is_some_and(|v| now.saturating_sub(v.0) >= window)
        {
            failures.remove(key);
        }
    }
}

// Unconditionally forget `keys`, unlike `update_failure`'s remove path which requires the
// per-address entry to exist.
fn clear_failures(failures: &mut HashMap<String, (i32, i32, i32)>, keys: &[String]) {
    for key in keys {
        failures.remove(key);
    }
}

// Simple glob matching for the ID whitelist: '*' matches any sequence of characters
// (including the empty one), '?' matches exactly one character. Case-insensitive.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.trim().to_lowercase().chars().collect();
    let t: Vec<char> = text.trim().to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi + 1, ti));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// The UDP video lane's offer gate for a session on `transport` (docs/UDP-VIDEO.md). KCP over
/// b30 (B30-SPEC 2.2): the lane caps a viewer of lane `version` is offered: all the host
/// supports from `caps::VIEWER_CAPS_VERSION` (8) on, none below it (a b27 viewer advertises 7)
/// and none on a LAN lane (whose offer stays as it was; LAN lanes take no b30 feature).
fn lane_offer_params(
    params: crate::udp_video::host::Params,
    version: u32,
    lan: bool,
) -> crate::udp_video::host::Params {
    if lan {
        params
    } else {
        params.with_offer_caps(version)
    }
}

/// IPv6 gets no internet lane: `udp_nat_listen` keys that connection on the viewer's IPv4
/// address as the rendezvous server saw it, not on the IPv6 peer the KCP stream runs on, so the
/// host would punch an address the viewer's HELLOs never come from.
fn udp_video_gate(
    transport: super::TransportKind,
    secured: bool,
    local: SocketAddr,
    peer: SocketAddr,
) -> crate::udp_video::host::Gate {
    use super::TransportKind as T;
    crate::udp_video::host::Gate {
        direct_tcp: matches!(transport, T::Intranet | T::TcpPunch | T::Direct),
        direct_any: matches!(transport, T::Intranet | T::TcpPunch | T::Direct | T::KcpUdp),
        relay: matches!(transport, T::Relay),
        secured,
        local,
        peer,
    }
}

// A space around an entry ("10.0.0.1, 10.0.0.2") is ignored: `IpCidr` rejects " 10.0.0.2", so
// that address was blocked. Entries that are empty after the trim are dropped, so a
// whitespace-only value turns the list off, as in `check_id_whitelist` and the dialogs.
fn ip_whitelist_entries(option: &str) -> Vec<String> {
    option
        .split(',')
        .map(|x| x.trim().to_owned())
        .filter(|x| !x.is_empty())
        .collect()
}

#[cfg(test)]
mod test {
    #[allow(unused)]
    use super::*;

    #[test]
    fn latency_udp_gate_kcp_ipv6_gets_no_internet_lane() {
        use crate::udp_video::host as udp;
        let local: SocketAddr = "0.0.0.0:0".parse().unwrap();
        // The viewer's IPv4 as hbbs saw it: the address a KCP-IPv6 connection keys on.
        let v4: SocketAddr = "81.2.3.4:50000".parse().unwrap();
        let g = udp_video_gate(super::super::TransportKind::KcpIpv6, true, local, v4);
        assert!(!g.direct_tcp && !g.direct_any);
        assert!(udp::wan_gate(&g).is_err());
        let g = udp_video_gate(super::super::TransportKind::KcpUdp, true, local, v4);
        assert!(!g.direct_tcp && g.direct_any);
        assert_eq!(udp::wan_gate(&g), Ok(v4.ip()));
        for t in [
            super::super::TransportKind::Relay,
            super::super::TransportKind::WebRtc,
        ] {
            assert!(udp::wan_gate(&udp_video_gate(t, true, local, v4)).is_err());
        }
    }

    /// b30 `h` (review): the frame-loss verdict skips the seconds of a hold, its resume grace,
    /// the second after, and a second in which a hold ended; it judges again after that. With
    /// no hold (flags off) it never skips.
    #[test]
    fn b30_conn_verdict_skips_hold_and_resume() {
        let mut prev = (false, 0);
        // No hold ever: b27, every second judged.
        for _ in 0..5 {
            assert!(!Connection::verdict_hold_quiet(&mut prev, (false, 0)));
        }
        // Held 2 s, then resume grace 1 s, then the second after.
        assert!(Connection::verdict_hold_quiet(&mut prev, (true, 0)));
        assert!(Connection::verdict_hold_quiet(&mut prev, (true, 0)));
        assert!(Connection::verdict_hold_quiet(&mut prev, (true, 1)));
        assert!(Connection::verdict_hold_quiet(&mut prev, (false, 1)));
        assert!(!Connection::verdict_hold_quiet(&mut prev, (false, 1)));
        // A short hold that began and ended between two seconds still skips one.
        assert!(Connection::verdict_hold_quiet(&mut prev, (false, 2)));
        assert!(!Connection::verdict_hold_quiet(&mut prev, (false, 2)));
    }

    /// b30: lane caps go to a viewer of lane v8 or later only, on internet and forwarded lanes;
    /// a b27 viewer (v7) and every LAN lane get the offer as before (no caps).
    #[test]
    fn b30_conn_old_viewer_gets_no_caps() {
        use crate::udp_video::{caps::CAP_ALL, host as udp};
        let p = udp::Params::from_options(udp::Mode::Live, "", "", "", "");
        assert_eq!(p.offer_caps, 0);
        for v in [0, 3, 6, 7] {
            assert_eq!(lane_offer_params(p, v, false).offer_caps, 0, "v{v}");
        }
        assert_eq!(lane_offer_params(p, 8, false).offer_caps, CAP_ALL);
        assert_eq!(lane_offer_params(p, 9, false).offer_caps, CAP_ALL);
        assert_eq!(lane_offer_params(p, 8, true).offer_caps, 0, "LAN unchanged");
        // The b27 gates still see a v8 viewer as at least v7.
        for gate in [
            udp::VIEWER_LIVE_VERSION,
            udp::VIEWER_FEC_VERSION,
            udp::VIEWER_RFI_VERSION,
            udp::VIEWER_WAN_VERSION,
            udp::VIEWER_FWD_VERSION,
        ] {
            assert!(!(crate::udp_video::caps::VIEWER_CAPS_VERSION < gate));
        }
    }

    /// b30 `i`: lane input goes through the same gate as TCP input (`on_input_message` uses
    /// `input_permitted` for both). A viewer without the keyboard permission moves nothing over
    /// the lane either; a non-input message smuggled onto the lane never reaches it.
    #[test]
    fn b30_conn_lane_input_refused_without_keyboard_permission() {
        use base::message_proto::{
            Clipboard, GamepadState, KeyEvent, MouseEvent, PointerDeviceEvent,
        };
        use hbb_common::protobuf::Message as _;
        let mut key = Message::new();
        key.set_key_event(KeyEvent {
            down: true,
            press: true,
            ..Default::default()
        });
        let mut mouse = Message::new();
        mouse.set_mouse_event(MouseEvent {
            x: 5,
            ..Default::default()
        });
        let mut pointer = Message::new();
        pointer.set_pointer_device_event(PointerDeviceEvent::default());
        let mut pad = Message::new();
        let mut misc = Misc::new();
        misc.set_gamepad_state(GamepadState::default());
        pad.set_misc(misc);
        let mut clip = Message::new();
        clip.set_clipboard(Clipboard::default());
        let events = [&key, &mouse, &clip, &pointer, &pad];
        let mut lane = super::super::lane_input::LaneInputState::new();
        let now = std::time::Instant::now();
        lane.on_control_at(udp_video_control::Kind::KindInputUdp, 0, now);
        let msgs = lane.on_batch_at(
            crate::udp_video::host::LaneInputBatch {
                first_seq: 0,
                send_us: 0,
                recv_at: now,
                events: events.iter().map(|m| m.write_to_bytes().unwrap()).collect(),
            },
            now,
        );
        assert_eq!(
            msgs,
            vec![key.clone(), mouse.clone(), pointer.clone(), pad.clone()]
        );
        assert_eq!(lane.stats().refused, 1);
        assert_eq!(lane.next_seq(), 5);
        for m in &msgs {
            // No keyboard permission: refused, on the lane as on TCP.
            assert!(!Connection::input_permitted(m, true, false, false), "{m:?}");
            // Camera sessions take no input.
            assert!(!Connection::input_permitted(m, false, true, true), "{m:?}");
            // With it, on remote control: applied.
            assert!(Connection::input_permitted(m, true, false, true), "{m:?}");
        }
        assert!(!Connection::input_permitted(&clip, true, false, true));
        // Every lane message is in the set TCP routes through `on_input_message`.
        assert!(msgs.iter().all(crate::udp_video::input::is_lane_input));
    }

    #[test]
    fn latency_udp_gate_relay_gets_forwarded_lane_only() {
        use crate::udp_video::host as udp;
        let local: SocketAddr = "192.168.0.128:21118".parse().unwrap();
        // On relay, `peer` is the viewer's address as hbbs saw it (a CGNAT address here).
        let peer: SocketAddr = "100.64.12.34:40000".parse().unwrap();
        let g = udp_video_gate(super::super::TransportKind::Relay, true, local, peer);
        assert!(g.relay && !g.direct_any);
        assert_eq!(udp::fwd_gate(&g), Ok(()));
        assert!(udp::offer_gate(&g).is_err() && udp::wan_gate(&g).is_err());
        assert!(udp::fwd_gate(&udp_video_gate(
            super::super::TransportKind::Relay,
            false,
            local,
            peer
        ))
        .is_err());
        assert!(udp::fwd_gate(&udp_video_gate(
            super::super::TransportKind::WebRtc,
            true,
            local,
            peer
        ))
        .is_err());
    }

    // The registry is process-global and the harness runs tests in parallel threads, so every
    // test that admits connections holds this first; a poisoned lock is still a lock.
    static UNAUTHORIZED_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn unauthorized_count() -> usize {
        UNAUTHORIZED_CONNS.lock().unwrap().len()
    }

    #[tokio::test]
    async fn tcp_pending_manual_disconnect_has_a_one_second_grace_period() {
        let (host, _peer, _) = stalled_incoming().await;
        assert_eq!(
            peer_close_timeout(&host, false, true, false),
            Some(Duration::from_secs(1))
        );
        assert_eq!(peer_close_timeout(&host, false, false, false), None);
    }

    #[tokio::test]
    async fn tcp_upload_receives_manual_disconnect_reason() {
        use hbb_common::{bytes::Bytes, futures::stream};

        let reason = "Closed manually by the peer";
        let block = fs::new_block(FileTransferBlock {
            data: vec![0; 128 * 1024].into(),
            ..Default::default()
        });
        let upload_block = Bytes::from(block.write_to_bytes().unwrap());

        // A queued close reason can beat the reset even without the wait. Exercise several connections.
        for _ in 0..4 {
            let (mut controlled, mut controller, _) = stalled_incoming().await;
            let block = &block;
            let host = async move {
                controlled.next().await.unwrap().unwrap();
                controlled.send(block).await.unwrap();
                let close = misc_msg(|m| m.set_close_reason(reason.into()));
                controlled.send(&close).await.unwrap();
                let timeout = peer_close_timeout(&controlled, false, true, true).unwrap();
                wait_for_peer_close(&mut controlled, timeout).await;
            };
            let upload_block = upload_block.clone();
            let client = async move {
                let Stream::Tcp(tcp) = &mut controller else {
                    unreachable!("expected loopback TCP");
                };
                let (writer, mut reader) = (&mut tcp.0).split();
                let upload = stream::repeat(upload_block).map(Ok).forward(writer);
                let receive = async {
                    reader.next().await.unwrap().unwrap(); // File data queued ahead of CloseReason.
                    let frame = reader
                        .next()
                        .await
                        .expect("EOF before CloseReason")
                        .unwrap();
                    let message = Message::parse_from_bytes(&frame).unwrap();
                    assert_eq!(message.misc().close_reason(), reason);
                };
                tokio::select! {
                    result = upload => panic!("upload ended before CloseReason: {result:?}"),
                    () = receive => {}
                }
            };
            timeout(5_000, async { tokio::join!(host, client) })
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn webrtc_controller_receives_manual_disconnect_reason() {
        use hbb_common::webrtc::WebRTCStream;

        let (mut controller, mut controlled) = timeout(30_000, async {
            let offerer = WebRTCStream::new("", false, 20000).await.unwrap();
            let offer = offerer.get_local_endpoint().await.unwrap();
            let answerer = WebRTCStream::new(&offer, false, 20000).await.unwrap();
            let answer = answerer.get_local_endpoint().await.unwrap();
            offerer.set_remote_endpoint(&answer).await.unwrap();
            (Stream::WebRTC(offerer), Stream::WebRTC(answerer))
        })
        .await
        .expect("WebRTC setup timed out");

        let reason = "Closed manually by the peer";
        let message = misc_msg(|m| m.set_close_reason(reason.into()));
        let ping = msg(|m| m.set_test_delay(TestDelay::new()));
        controller.send(&ping).await.unwrap();
        controlled.send(&message).await.unwrap();
        let reader = tokio::spawn(async move {
            time::sleep(Duration::from_millis(100)).await;
            let frame = controller.next_timeout(3000).await.expect("close reason");
            Message::parse_from_bytes(&frame.unwrap()).unwrap()
        });
        let timeout = peer_close_timeout(&controlled, false, true, true).unwrap();
        wait_for_peer_close(&mut controlled, timeout).await;
        drop(controlled);
        assert_eq!(reader.await.unwrap().misc().close_reason(), reason);
    }

    #[tokio::test]
    async fn kcp_controller_receives_manual_disconnect_reason() {
        let ((_controller_guard, mut controller), (controlled_guard, mut controlled)) =
            crate::kcp_stream::tests::establish().await;
        let reason = "Closed manually by the peer";
        let sender = tokio::spawn(async move {
            let message = misc_msg(|m| m.set_close_reason(reason.into()));
            controlled.send(&message).await.unwrap();
            let timeout = peer_close_timeout(&controlled, true, true, true).unwrap();
            wait_for_peer_close(&mut controlled, timeout).await;
            drop(controlled);
            drop(controlled_guard);
        });
        let frame = controller
            .next_timeout(3000)
            .await
            .expect("close reason")
            .unwrap();
        let message = Message::parse_from_bytes(&frame).unwrap();
        assert_eq!(message.misc().close_reason(), reason);
        drop(controller);
        sender.await.unwrap();
    }

    #[test]
    fn test_ip_whitelist_entries_ignore_spaces_around_them() {
        let entries = ip_whitelist_entries("192.168.1.0/24, 10.0.0.1 ");
        assert_eq!(entries, vec!["192.168.1.0/24", "10.0.0.1"]);
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        assert!(entries
            .iter()
            .any(|x| IpCidr::from_str(x).map_or(false, |y| y.contains(ip))));
    }

    #[test]
    fn test_ip_whitelist_entries_whitespace_only_is_off() {
        for option in ["", ",", " ", " , "] {
            assert!(ip_whitelist_entries(option).is_empty(), "{option:?}");
        }
        assert_eq!(ip_whitelist_entries("10.0.0.1, "), vec!["10.0.0.1"]);
    }

    #[test]
    fn test_unauthorized_admission_is_per_address() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let a: IpAddr = "203.0.113.1".parse().unwrap();
        let b: IpAddr = "203.0.113.2".parse().unwrap();
        let held: Vec<_> = (0..MAX_UNAUTHORIZED_CONNS_PER_ADDR as i32)
            .map(|i| admit_unauthorized(1_000_000 + i, a).unwrap())
            .collect();
        assert!(admit_unauthorized(1_000_100, a).is_none());
        assert!(
            held.iter().all(|u| !u.is_evicted()),
            "a refusal evicts nobody"
        );
        let other = admit_unauthorized(1_000_101, b).unwrap();
        assert!(!other.is_evicted());
        drop(held);
        assert!(admit_unauthorized(1_000_102, a).is_some());
    }

    /// A loopback TCP connection as create_tcp_connection sees it, and the controller's end,
    /// which never speaks: the connection stalls in the identity handshake.
    async fn stalled_incoming() -> (Stream, Stream, SocketAddr) {
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false)
            .await
            .unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let controller = hbb_common::socket_client::connect_tcp_local(host, None, 3000)
            .await
            .unwrap();
        let (accepted, addr) = listener.accept().await.unwrap();
        let served = Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr));
        (served, controller, addr)
    }

    // Live connections, not bookkeeping: with the limit reached by connections stalled in the
    // handshake, one more arrival is refused and the oldest handshake is ended at once, not on
    // a timer tick, so the live count never exceeds the limit and a place opens only then.
    #[tokio::test]
    async fn test_unauthorized_limit_bounds_live_handshakes() {
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let server = crate::server::new_for_test();
        let mut controllers = Vec::new();
        let mut handshakes = Vec::new();
        for i in 0..MAX_UNAUTHORIZED_CONNS {
            let (served, controller, _) = stalled_incoming().await;
            controllers.push(controller);
            // Each from an address of its own, so only the global limit is in play.
            let addr: SocketAddr = format!("192.0.2.{}:1", i + 1).parse().unwrap();
            let server = server.clone();
            handshakes.push(tokio::spawn(async move {
                crate::server::create_tcp_connection(
                    server,
                    served,
                    addr,
                    true,
                    Default::default(),
                    crate::server::TransportInfo::new(crate::server::TransportKind::Direct),
                )
                .await
            }));
        }
        for _ in 0..200 {
            if unauthorized_count() == MAX_UNAUTHORIZED_CONNS {
                break;
            }
            hbb_common::sleep(0.02).await;
        }
        assert_eq!(unauthorized_count(), MAX_UNAUTHORIZED_CONNS);
        assert!(handshakes.iter().all(|h| !h.is_finished()));

        let (served, _controller, _) = stalled_incoming().await;
        let addr: SocketAddr = "192.0.2.200:1".parse().unwrap();
        let refused = crate::server::create_tcp_connection(
            server.clone(),
            served,
            addr,
            true,
            Default::default(),
            crate::server::TransportInfo::new(crate::server::TransportKind::Direct),
        )
        .await;
        assert!(refused.is_err());
        let ended = hbb_common::timeout(2000, handshakes.remove(0)).await;
        assert!(
            matches!(ended, Ok(Ok(Err(_)))),
            "the oldest handshake ends on eviction"
        );
        assert_eq!(unauthorized_count(), MAX_UNAUTHORIZED_CONNS - 1);
        assert!(
            handshakes.iter().all(|h| !h.is_finished()),
            "only the oldest was ended"
        );

        drop(controllers);
        for h in handshakes {
            assert!(
                matches!(hbb_common::timeout(3000, h).await, Ok(Ok(Err(_)))),
                "a stalled handshake ends when its controller goes"
            );
        }
        assert_eq!(unauthorized_count(), 0, "no handshake outlives the test");
    }

    // The cap is on before the identity handshake reads. A header declaring one byte over it,
    // written to the wire as the codec would read it, ends the handshake on the header alone -
    // the payload is neither waited for nor read - and releases the place the connection held.
    #[tokio::test]
    async fn test_unauthorized_frame_is_refused_on_its_header() {
        use hbb_common::tokio::io::AsyncWriteExt;
        let _serial = UNAUTHORIZED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let server = crate::server::new_for_test();
        let listener = hbb_common::tcp::new_listener("127.0.0.1:0", false)
            .await
            .unwrap();
        let (controller, accepted) = tokio::join!(
            tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let (mut controller, (accepted, addr)) = (controller.unwrap(), accepted.unwrap());
        let served = Stream::Tcp(hbb_common::tcp::FramedStream::from(accepted, addr));
        let handshake = tokio::spawn(async move {
            crate::server::create_tcp_connection(
                server,
                served,
                addr,
                true,
                Default::default(),
                crate::server::TransportInfo::new(crate::server::TransportKind::Direct),
            )
            .await
        });
        let n = MAX_UNAUTHORIZED_MESSAGE + 1;
        controller
            .write_all(&(((n << 2) | 0x3) as u32).to_le_bytes())
            .await
            .unwrap();
        match hbb_common::timeout(2000, handshake).await {
            Ok(Ok(Err(e))) => assert!(e.to_string().contains("Too big packet"), "{}", e),
            Ok(Ok(Ok(_))) => panic!("a frame over the cap was accepted"),
            Ok(Err(e)) => panic!("the handshake task panicked: {}", e),
            Err(_) => panic!("the handshake waited for a payload the header should have refused"),
        }
        assert_eq!(unauthorized_count(), 0);
    }

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn test_pending_switch_sides_uuid_is_claimed_once() {
        let id = uuid::Uuid::new_v4().to_string();
        let uuid = uuid::Uuid::new_v4();
        let other_uuid = uuid::Uuid::new_v4();
        assert!(insert_pending_switch_sides_uuid(id.clone(), uuid.clone()));

        assert!(!insert_pending_switch_sides_uuid(id.clone(), uuid.clone()));
        assert!(has_pending_switch_sides_uuid(&id, &uuid));
        assert!(!has_pending_switch_sides_uuid(&id, &other_uuid));
        assert!(!claim_pending_switch_sides_uuid("other-peer", &uuid));
        assert!(!claim_pending_switch_sides_uuid(&id, &other_uuid));
        assert!(claim_pending_switch_sides_uuid(&id, &uuid));
        assert!(!has_pending_switch_sides_uuid(&id, &uuid));
        assert!(!claim_pending_switch_sides_uuid(&id, &uuid));
        assert!(!insert_pending_switch_sides_uuid(id, uuid));
    }

    #[test]
    fn login_scope_latches_session_scope_across_login_retries() {
        let port_forward = |host: &str| {
            let mut lr = LoginRequest::new();
            lr.my_id = "peer".to_owned();
            lr.set_port_forward(PortForward {
                host: host.to_owned(),
                port: 3389,
                ..Default::default()
            });
            lr
        };
        let first = port_forward("localhost");
        let scope = |lr: &LoginRequest| Connection::login_scope_digest(lr);

        // A retry may carry new credentials, profile data, options, and unknown fields.
        let mut retry = port_forward("localhost");
        retry.password = "secret".into();
        retry.hwid = "hwid".into();
        retry.os_login = Some(OSLogin {
            username: "admin".to_owned(),
            ..Default::default()
        })
        .into();
        retry.my_name = "New Display Name".to_owned();
        retry.avatar = "data:image/png;base64,AAAA".to_owned();
        retry
            .special_fields
            .mut_unknown_fields()
            .add_varint(9999, 1);
        assert_eq!(scope(&first), scope(&retry));

        // It may not change the controller identity, move the target, or switch type.
        let mut rotated_id = first.clone();
        rotated_id.my_id = "rotated-id".to_owned();
        assert_ne!(scope(&first), scope(&rotated_id));
        assert_ne!(scope(&first), scope(&port_forward("10.0.0.5")));
        let mut moved_port = port_forward("localhost");
        moved_port.mut_port_forward().port = 22;
        assert_ne!(scope(&first), scope(&moved_port));
        let terminal = |service_id: &str| {
            let mut lr = LoginRequest::new();
            lr.my_id = "peer".to_owned();
            lr.set_terminal(Terminal {
                service_id: service_id.to_owned(),
                ..Default::default()
            });
            lr
        };
        assert_ne!(scope(&first), scope(&terminal("")));
        assert_ne!(scope(&terminal("a")), scope(&terminal("b")));
    }

    #[test]
    fn test_wildcard_match() {
        // Exact match.
        assert!(wildcard_match("123456789", "123456789"));
        assert!(!wildcard_match("123456789", "123456780"));
        assert!(!wildcard_match("12345678", "123456789"));
        assert!(!wildcard_match("123456789", "12345678"));
        // Case-insensitive.
        assert!(wildcard_match("MyCustomId", "mycustomid"));
        // '*' matches any sequence.
        assert!(wildcard_match("*", "123456789"));
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("*", "*abc"));
        assert!(wildcard_match("123*", "123456789"));
        assert!(wildcard_match("123*", "123"));
        assert!(wildcard_match("12*", "12*9"));
        assert!(!wildcard_match("123*", "124456789"));
        assert!(wildcard_match("*789", "123456789"));
        assert!(wildcard_match("1*9", "123456789"));
        assert!(wildcard_match("1*4*9", "123456789"));
        assert!(!wildcard_match("1*4*9", "123456780"));
        assert!(wildcard_match("*456*", "123456789"));
        // '?' matches exactly one character.
        assert!(wildcard_match("12345678?", "123456789"));
        assert!(!wildcard_match("123456789?", "123456789"));
        assert!(wildcard_match("???456???", "123456789"));
        assert!(wildcard_match("1?3*7?9", "123456789"));
        // Whitespace around entries is ignored.
        assert!(wildcard_match(" 123456789 ", "123456789"));
    }

    #[test]
    fn test_id_whitelist_allows() {
        let list = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // An empty whitelist allows everyone.
        assert!(id_whitelist_allows(&[], "123456789"));

        // Same server: the peer reports a bare id.
        assert!(id_whitelist_allows(&list(&["123456789"]), "123456789"));
        assert!(!id_whitelist_allows(&list(&["123456789"]), "987654321"));

        // Cross server: the peer appends its own server, which must not reject it.
        assert!(id_whitelist_allows(
            &list(&["123456789"]),
            "123456789@example.com:21116"
        ));
        // Cross server from web, whose server is a WebSocket URI.
        assert!(id_whitelist_allows(
            &list(&["123456789"]),
            "123456789@wss://example.com:21118/ws/id"
        ));
        // A different id is still rejected, suffix or not.
        assert!(!id_whitelist_allows(
            &list(&["123456789"]),
            "987654321@example.com:21116"
        ));

        // An entry pinned to one server keeps matching that exact form.
        assert!(id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789@example.com:21116"
        ));
        assert!(!id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789@other.com:21116"
        ));
        // ... and no longer matches the bare id, which is the point of pinning.
        assert!(!id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789"
        ));

        // Wildcards keep working on both forms.
        assert!(id_whitelist_allows(&list(&["abc*"]), "abcdef"));
        assert!(id_whitelist_allows(
            &list(&["abc*"]),
            "abcdef@example.com:21116"
        ));
        assert!(id_whitelist_allows(
            &list(&["*"]),
            "123456789@example.com:21116"
        ));

        // Any entry of the list is enough.
        assert!(id_whitelist_allows(
            &list(&["111111111", "123456789", "222222222"]),
            "123456789@example.com:21116"
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn retina() {
        let mut retina = Retina {
            displays: vec![DisplayInfo {
                x: 10,
                y: 10,
                width: 1000,
                height: 1000,
                scale: 2.0,
                ..Default::default()
            }],
        };
        let mut mouse: MouseEvent = MouseEvent {
            x: 510,
            y: 510,
            ..Default::default()
        };
        retina.on_mouse_event(&mut mouse, 0);
        assert_eq!(mouse.x, 260);
        assert_eq!(mouse.y, 260);
        let pos = CursorPosition {
            x: 260,
            y: 260,
            ..Default::default()
        };
        let msg = retina.on_cursor_pos(&pos, 0).unwrap();
        let pos = msg.cursor_position();
        assert_eq!(pos.x, 510);
        assert_eq!(pos.y, 510);
    }

    fn msg(set: impl FnOnce(&mut Message)) -> Message {
        let mut msg = Message::new();
        set(&mut msg);
        msg
    }

    fn misc_msg(set: impl FnOnce(&mut Misc)) -> Message {
        msg(|msg| {
            let mut misc = Misc::new();
            set(&mut misc);
            msg.set_misc(misc);
        })
    }

    fn option_msg(set: impl FnOnce(&mut OptionMessage)) -> Message {
        misc_msg(|misc| {
            let mut option = OptionMessage::new();
            set(&mut option);
            misc.set_option(option);
        })
    }

    fn assert_scopes(
        conn_type: AuthConnType,
        cases: impl IntoIterator<Item = (Message, Option<&'static str>)>,
    ) {
        for (msg, expected) in cases {
            assert_eq!(
                Connection::authorized_message_scope_violation(conn_type, &msg),
                expected
            );
        }
    }

    #[test]
    fn session_scope_allows_only_messages_for_authenticated_session_type() {
        let cases = [
            (
                AuthConnType::FileTransfer,
                vec![
                    (msg(|m| m.set_file_action(FileAction::new())), None),
                    (msg(|m| m.set_file_response(FileResponse::new())), None),
                    (msg(|m| m.set_login_request(LoginRequest::new())), None),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (
                        misc_msg(|m| m.set_capture_displays(CaptureDisplays::new())),
                        Some("misc.capture_displays"),
                    ),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        Some("misc.switch_sides_request"),
                    ),
                    (msg(|m| m.set_clipboard(Clipboard::new())), None),
                    (
                        msg(|m| m.set_multi_clipboards(MultiClipboards::new())),
                        None,
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default());
                            o.disable_audio = BoolOption::Yes.into();
                        }),
                        Some("misc.option"),
                    ),
                    (
                        msg(|m| m.set_port_forward_channel(PortForwardChannel::new())),
                        Some("port_forward_channel"),
                    ),
                ],
            ),
            (
                AuthConnType::Terminal,
                vec![
                    (msg(|m| m.set_terminal_action(TerminalAction::new())), None),
                    (
                        option_msg(|o| o.terminal_persistent = BoolOption::Yes.into()),
                        None,
                    ),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (
                        msg(|m| m.set_file_action(FileAction::new())),
                        Some("file_action"),
                    ),
                    (
                        misc_msg(|m| m.set_toggle_privacy_mode(TogglePrivacyMode::new())),
                        Some("misc.toggle_privacy_mode"),
                    ),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        Some("misc.switch_sides_request"),
                    ),
                    (misc_msg(|m| m.set_chat_message(ChatMessage::new())), None),
                    (msg(|m| m.set_clipboard(Clipboard::new())), None),
                    (
                        msg(|m| m.set_multi_clipboards(MultiClipboards::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_virtual_display(ToggleVirtualDisplay::new())),
                        Some("misc.toggle_virtual_display"),
                    ),
                    (
                        misc_msg(|m| m.set_change_resolution(Resolution::new())),
                        Some("misc.change_resolution"),
                    ),
                    (
                        misc_msg(|m| m.set_change_display_resolution(DisplayResolution::new())),
                        Some("misc.change_display_resolution"),
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default());
                            o.disable_audio = BoolOption::Yes.into();
                        }),
                        Some("misc.option"),
                    ),
                    (
                        msg(|m| m.set_port_forward_channel(PortForwardChannel::new())),
                        Some("port_forward_channel"),
                    ),
                ],
            ),
            (
                AuthConnType::ViewCamera,
                vec![
                    (
                        misc_msg(|m| m.set_switch_display(SwitchDisplay::new())),
                        None,
                    ),
                    (misc_msg(|m| m.set_chat_message(ChatMessage::new())), None),
                    (
                        msg(|m| m.set_voice_call_request(VoiceCallRequest::new())),
                        None,
                    ),
                    (msg(|m| m.set_audio_frame(AudioFrame::new())), None),
                    (
                        option_msg(|o| o.image_quality = ImageQuality::Balanced.into()),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_privacy_mode(TogglePrivacyMode::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_toggle_virtual_display(ToggleVirtualDisplay::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_change_resolution(Resolution::new())),
                        None,
                    ),
                    (
                        misc_msg(|m| m.set_change_display_resolution(DisplayResolution::new())),
                        None,
                    ),
                    (msg(|m| m.set_mouse_event(MouseEvent::new())), None),
                    (
                        msg(|m| m.set_pointer_device_event(PointerDeviceEvent::new())),
                        None,
                    ),
                    (msg(|m| m.set_key_event(KeyEvent::new())), None),
                    (misc_msg(|m| m.set_client_record_status(true)), None),
                    (
                        msg(|m| m.set_file_response(FileResponse::new())),
                        Some("file_response"),
                    ),
                    (
                        msg(|m| m.set_terminal_action(TerminalAction::new())),
                        Some("terminal_action"),
                    ),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        Some("misc.switch_sides_request"),
                    ),
                ],
            ),
            (
                AuthConnType::Remote,
                vec![
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        None,
                    ),
                    (msg(|m| m.set_terminal_action(TerminalAction::new())), None),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        None,
                    ),
                ],
            ),
            (
                AuthConnType::PortForward,
                vec![
                    (msg(|m| m.set_test_delay(TestDelay::new())), None),
                    (misc_msg(|m| m.set_close_reason("closed".to_owned())), None),
                    (
                        msg(|m| m.set_file_action(FileAction::new())),
                        Some("file_action"),
                    ),
                    (
                        msg(|m| m.set_terminal_action(TerminalAction::new())),
                        Some("terminal_action"),
                    ),
                    (
                        msg(|m| m.set_screenshot_request(ScreenshotRequest::new())),
                        Some("screenshot_request"),
                    ),
                    (
                        misc_msg(|m| m.set_switch_sides_request(SwitchSidesRequest::new())),
                        Some("misc.switch_sides_request"),
                    ),
                    (misc_msg(|m| m.set_refresh_video(true)), None),
                    (misc_msg(|m| m.set_refresh_video_display(0)), None),
                    (
                        option_msg(|o| {
                            o.supported_decoding =
                                hbb_common::protobuf::MessageField::some(Default::default())
                        }),
                        None,
                    ),
                    (
                        msg(|m| m.set_port_forward_channel(PortForwardChannel::new())),
                        None,
                    ),
                ],
            ),
        ];

        for (conn_type, messages) in cases {
            assert_scopes(conn_type, messages);
        }
    }

    #[test]
    fn session_scope_login_options_are_limited_to_authenticated_session_type() {
        let mut option = OptionMessage::new();
        option.image_quality = ImageQuality::Balanced.into();
        option.disable_audio = BoolOption::Yes.into();
        option.block_input = BoolOption::Yes.into();
        option.privacy_mode = BoolOption::Yes.into();

        let (scoped, violation) =
            Connection::scoped_login_option(AuthConnType::ViewCamera, &option);
        let scoped = scoped.unwrap();
        assert_eq!(violation, Some("login.option"));
        assert_eq!(
            scoped.image_quality.enum_value(),
            Ok(ImageQuality::Balanced)
        );
        assert_eq!(scoped.disable_audio.enum_value(), Ok(BoolOption::Yes));
        assert_eq!(scoped.block_input.enum_value(), Ok(BoolOption::NotSet));
        assert_eq!(scoped.privacy_mode.enum_value(), Ok(BoolOption::NotSet));

        let (scoped, violation) =
            Connection::scoped_login_option(AuthConnType::FileTransfer, &option);
        assert!(scoped.is_none());
        assert_eq!(violation, Some("login.option"));
    }

    #[test]
    fn only_a_newer_remote_control_of_the_same_session_keeps_the_screen_unlocked() {
        let replaced_by = super::raii::AuthedConnID::is_newer_session_remote;

        let key = |session_id, peer: &str| SessionKey {
            peer_id: peer.to_owned(),
            name: "".to_owned(),
            session_id,
        };
        let conn = |conn_id, conn_type, session_key| AuthedConn {
            conn_id,
            conn_type,
            session_key,
            sender: mpsc::unbounded_channel().0,
            printer: false,
        };
        let mine = key(7, "peer");
        let remote = AuthConnType::Remote;

        assert!(replaced_by(&conn(3, remote, mine.clone()), 2, &mine));
        // An older one, and itself: of connections ending at once only the last still locks.
        assert!(!replaced_by(&conn(1, remote, mine.clone()), 2, &mine));
        assert!(!replaced_by(&conn(2, remote, mine.clone()), 2, &mine));
        // A kind that keeps no screen in use.
        assert!(!replaced_by(
            &conn(3, AuthConnType::Terminal, mine.clone()),
            2,
            &mine
        ));
        // Another session of this peer, and another peer on the same session id: `SessionKey`
        // is all three fields, and either of those is someone else's screen to lock.
        assert!(!replaced_by(&conn(3, remote, key(8, "peer")), 2, &mine));
        assert!(!replaced_by(&conn(3, remote, key(7, "other")), 2, &mine));
    }
}
