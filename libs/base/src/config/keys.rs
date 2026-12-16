//! Option keys shared across the app.
//!
//! The handful that `hbb_common` itself reads stay defined there and are
//! re-exported here, so callers always use this one path.

pub use hbb_common::config::keys::*;

pub const OPTION_VIEW_ONLY: &str = "view_only";
pub const OPTION_SHOW_MONITORS_TOOLBAR: &str = "show_monitors_toolbar";
pub const OPTION_SHOW_REMOTE_CURSOR: &str = "show_remote_cursor";
pub const OPTION_FOLLOW_REMOTE_CURSOR: &str = "follow_remote_cursor";
pub const OPTION_FOLLOW_REMOTE_WINDOW: &str = "follow_remote_window";
pub const OPTION_SHOW_QUALITY_MONITOR: &str = "show_quality_monitor";
pub const OPTION_DISABLE_AUDIO: &str = "disable_audio";
pub const OPTION_ENABLE_REMOTE_PRINTER: &str = "enable-remote-printer";
pub const OPTION_DISABLE_CLIPBOARD: &str = "disable_clipboard";
pub const OPTION_LOCK_AFTER_SESSION_END: &str = "lock_after_session_end";
pub const OPTION_PRIVACY_MODE: &str = "privacy_mode";
pub const OPTION_REG_RECOVERY: &str = "reg_recovery";
pub const OPTION_TOUCH_MODE: &str = "touch-mode";
pub const OPTION_SYNC_INIT_CLIPBOARD: &str = "sync-init-clipboard";
pub const OPTION_THEME: &str = "theme";
pub const OPTION_REMOTE_MENUBAR_DRAG_LEFT: &str = "remote-menubar-drag-left";
pub const OPTION_REMOTE_MENUBAR_DRAG_RIGHT: &str = "remote-menubar-drag-right";
pub const OPTION_HIDE_AB_TAGS_PANEL: &str = "hideAbTagsPanel";
pub const OPTION_ENABLE_CONFIRM_CLOSING_TABS: &str = "enable-confirm-closing-tabs";
pub const OPTION_ALLOW_CLOSE_OTHER_CONNECTIONS_ON_REMOTE_DESKTOP_WINDOW_CLOSE: &str =
    "allow-close-other-connections-on-remote-desktop-window-close";
pub const OPTION_ENABLE_OPEN_NEW_CONNECTIONS_IN_TABS: &str = "enable-open-new-connections-in-tabs";
pub const OPTION_TEXTURE_RENDER: &str = "use-texture-render";
// Internal health record written by the texture-render watchdog/probe;
// "failed-*" flips the texture-render default to opt-in on this machine.
pub const OPTION_TEXTURE_RENDER_HEALTH: &str = "texture-render-health";
pub const OPTION_ALLOW_D3D_RENDER: &str = "allow-d3d-render";
pub const OPTION_ENABLE_CHECK_UPDATE: &str = "enable-check-update";
pub const OPTION_ALLOW_AUTO_UPDATE: &str = "allow-auto-update";
pub const OPTION_SYNC_AB_WITH_RECENT_SESSIONS: &str = "sync-ab-with-recent-sessions";
pub const OPTION_SYNC_AB_TAGS: &str = "sync-ab-tags";
pub const OPTION_FILTER_AB_BY_INTERSECTION: &str = "filter-ab-by-intersection";
pub const OPTION_ACCESS_MODE: &str = "access-mode";
pub const OPTION_ENABLE_KEYBOARD: &str = "enable-keyboard";
pub const OPTION_ENABLE_CLIPBOARD: &str = "enable-clipboard";
pub const OPTION_ENABLE_FILE_TRANSFER: &str = "enable-file-transfer";
pub const OPTION_ENABLE_CAMERA: &str = "enable-camera";
pub const OPTION_ENABLE_TERMINAL: &str = "enable-terminal";
pub const OPTION_TERMINAL_PERSISTENT: &str = "terminal-persistent";
pub const OPTION_ENABLE_AUDIO: &str = "enable-audio";
pub const OPTION_ENABLE_TUNNEL: &str = "enable-tunnel";
pub const OPTION_ENABLE_REMOTE_RESTART: &str = "enable-remote-restart";
pub const OPTION_ENABLE_RECORD_SESSION: &str = "enable-record-session";
pub const OPTION_ENABLE_BLOCK_INPUT: &str = "enable-block-input";
pub const OPTION_ENABLE_PRIVACY_MODE: &str = "enable-privacy-mode";
pub const OPTION_ENABLE_PERM_CHANGE_IN_ACCEPT_WINDOW: &str = "enable-perm-change-in-accept-window";
pub const OPTION_HIDE_ELEVATE_BUTTON_IN_ACCEPT_WINDOW: &str =
    "hide-elevate-button-in-accept-window";
pub const OPTION_ALLOW_SCOPE_VIOLATION_CLOSE: &str = "allow-scope-violation-close";
pub const OPTION_ALLOW_SCOPE_VIOLATION_ALARM: &str = "allow-scope-violation-alarm";
pub const OPTION_ALLOW_REMOTE_CONFIG_MODIFICATION: &str = "allow-remote-config-modification";
pub const OPTION_ENABLE_LAN_DISCOVERY: &str = "enable-lan-discovery";
pub const OPTION_DIRECT_ACCESS_PORT: &str = "direct-access-port";
pub const OPTION_WHITELIST: &str = "whitelist";
pub const OPTION_ID_WHITELIST: &str = "id-whitelist";
pub const OPTION_ALLOW_AUTO_DISCONNECT: &str = "allow-auto-disconnect";
pub const OPTION_AUTO_DISCONNECT_TIMEOUT: &str = "auto-disconnect-timeout";
pub const OPTION_ALLOW_ONLY_CONN_WINDOW_OPEN: &str = "allow-only-conn-window-open";
pub const OPTION_ALLOW_AUTO_RECORD_INCOMING: &str = "allow-auto-record-incoming";
pub const OPTION_ALLOW_AUTO_RECORD_OUTGOING: &str = "allow-auto-record-outgoing";
pub const OPTION_HIDE_RECORDING_BUTTON: &str = "hide-recording-button";
pub const OPTION_WINDOWS_SERVICE_VIDEO_SAVE_DIRECTORY: &str =
    "windows-service-video-save-directory";
pub const OPTION_VIDEO_SAVE_DIRECTORY: &str = "video-save-directory";
pub const OPTION_ENABLE_ABR: &str = "enable-abr";
pub const OPTION_ALLOW_REMOVE_WALLPAPER: &str = "allow-remove-wallpaper";
pub const OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER: &str = "allow-always-software-render";
pub const OPTION_ENABLE_HWCODEC: &str = "enable-hwcodec";
pub const OPTION_APPROVE_MODE: &str = "approve-mode";
pub const OPTION_VERIFICATION_METHOD: &str = "verification-method";
pub const OPTION_TEMPORARY_PASSWORD_LENGTH: &str = "temporary-password-length";
pub const OPTION_CUSTOM_RENDEZVOUS_SERVER: &str = "custom-rendezvous-server";
pub const OPTION_API_SERVER: &str = "api-server";
pub const OPTION_API_IDLE_HEARTBEAT_INTERVAL_SECONDS: &str = "api-idle-heartbeat-interval-seconds";
pub const OPTION_KEY: &str = "key";
pub const OPTION_PRESET_ADDRESS_BOOK_NAME: &str = "preset-address-book-name";
pub const OPTION_PRESET_ADDRESS_BOOK_TAG: &str = "preset-address-book-tag";
pub const OPTION_PRESET_ADDRESS_BOOK_ALIAS: &str = "preset-address-book-alias";
pub const OPTION_PRESET_ADDRESS_BOOK_PASSWORD: &str = "preset-address-book-password";
pub const OPTION_PRESET_ADDRESS_BOOK_NOTE: &str = "preset-address-book-note";
pub const OPTION_PRESET_DEVICE_USERNAME: &str = "preset-device-username";
pub const OPTION_PRESET_DEVICE_NAME: &str = "preset-device-name";
pub const OPTION_PRESET_NOTE: &str = "preset-note";
pub const OPTION_ENABLE_DIRECTX_CAPTURE: &str = "enable-directx-capture";
pub const OPTION_ENABLE_ANDROID_SOFTWARE_ENCODING_HALF_SCALE: &str =
    "enable-android-software-encoding-half-scale";
pub const OPTION_ENABLE_TRUSTED_DEVICES: &str = "enable-trusted-devices";
pub const OPTION_TRUSTED_DEVICE_EXPIRATION: &str = "trusted-device-expiration-days";
pub const OPTION_ALLOW_DRM_CAPTURE: &str = "allow-drm-capture";
pub const OPTION_AV1_TEST: &str = "av1-test";
/// Maximum number of files allowed during a single file transfer request.
///
/// Key: `file-transfer-max-files`.
/// Unit: number of files (not bytes).
///
/// Behaviour:
/// - If set to a positive integer N, at most N files are allowed.
/// - If set to 0, a safe built-in default is used (see DEFAULT_MAX_VALIDATED_FILES).
/// - If unset, negative, or non-integer, no explicit limit is enforced for backward compatibility.
pub const OPTION_FILE_TRANSFER_MAX_FILES: &str = "file-transfer-max-files";
pub const OPTION_DISABLE_UDP: &str = "disable-udp";
pub const OPTION_SHOW_VIRTUAL_MOUSE: &str = "show-virtual-mouse";
// joystick is the virtual mouse.
// So `OPTION_SHOW_VIRTUAL_MOUSE` should also be set if `OPTION_SHOW_VIRTUAL_JOYSTICK` is set.
pub const OPTION_SHOW_VIRTUAL_JOYSTICK: &str = "show-virtual-joystick";
pub const OPTION_ENABLE_FLUTTER_HTTP_ON_RUST: &str = "enable-flutter-http-on-rust";
pub const OPTION_ALLOW_ASK_FOR_NOTE: &str = "allow-ask-for-note";

// built-in options
pub const OPTION_DISPLAY_NAME: &str = "display-name";
pub const OPTION_AVATAR: &str = "avatar";
pub const OPTION_PRESET_DEVICE_GROUP_NAME: &str = "preset-device-group-name";
pub const OPTION_PRESET_USERNAME: &str = "preset-user-name";
pub const OPTION_PRESET_STRATEGY_NAME: &str = "preset-strategy-name";
pub const OPTION_REMOVE_PRESET_PASSWORD_WARNING: &str = "remove-preset-password-warning";
pub const OPTION_HIDE_GENERAL_SETTINGS: &str = "hide-general-settings";
pub const OPTION_HIDE_SECURITY_SETTINGS: &str = "hide-security-settings";
pub const OPTION_HIDE_NETWORK_SETTINGS: &str = "hide-network-settings";
pub const OPTION_HIDE_SERVER_SETTINGS: &str = "hide-server-settings";
pub const OPTION_HIDE_PROXY_SETTINGS: &str = "hide-proxy-settings";
pub const OPTION_HIDE_REMOTE_PRINTER_SETTINGS: &str = "hide-remote-printer-settings";
pub const OPTION_HIDE_WEBSOCKET_SETTINGS: &str = "hide-websocket-settings";
pub const OPTION_HIDE_STOP_SERVICE: &str = "hide-stop-service";
pub const OPTION_HIDE_ACCOUNT_PASSWORD_LOGIN: &str = "hide-account-password-login";
// Menu entries for outgoing connections on the controlling side.
pub const OPTION_HIDE_VIEW_CAMERA_MENU: &str = "hide-view-camera-menu";
pub const OPTION_HIDE_TERMINAL_MENU: &str = "hide-terminal-menu";
pub const OPTION_HIDE_TCP_TUNNELING_MENU: &str = "hide-tcp-tunneling-menu";
pub const OPTION_HIDE_TOOLBAR_OS_PASSWORD: &str = "hide-toolbar-os-password";
pub const OPTION_HIDE_TOOLBAR_SEND_CLIPBOARD_KEYSTROKES: &str =
    "hide-toolbar-send-clipboard-keystrokes";
pub const OPTION_HIDE_TOOLBAR_VIEW_CAMERA: &str = "hide-toolbar-view-camera";
pub const OPTION_HIDE_TOOLBAR_TERMINAL: &str = "hide-toolbar-terminal";
pub const OPTION_HIDE_TOOLBAR_TCP_TUNNELING: &str = "hide-toolbar-tcp-tunneling";
pub const OPTION_HIDE_TOOLBAR_SWITCH_SIDES: &str = "hide-toolbar-switch-sides";
pub const OPTION_HIDE_TOOLBAR_SCREENSHOT: &str = "hide-toolbar-screenshot";
pub const OPTION_HIDE_TOOLBAR_VOICE_CALL: &str = "hide-toolbar-voice-call";
pub const OPTION_HIDE_TOOLBAR_DISPLAY_SETTINGS: &str = "hide-toolbar-display-settings";
pub const OPTION_HIDE_TOOLBAR_KEYBOARD_SETTINGS: &str = "hide-toolbar-keyboard-settings";
pub const OPTION_QUIT_BUTTON_TEXT: &str = "quit-button-text";
pub const OPTION_ALLOW_COMMAND_LINE_SETTINGS_WHEN_SETTINGS_DISABLED: &str =
    "allow-command-line-settings-when-settings-disabled";

// Connection punch-through / port-forward options
pub const OPTION_ENABLE_TCP_PUNCH: &str = "enable-tcp-punch";
pub const OPTION_ENABLE_UDP_PUNCH: &str = "enable-udp-punch";
pub const OPTION_ENABLE_IPV6_PUNCH: &str = "enable-ipv6-punch";
pub const OPTION_ENABLE_PORT_FORWARD_MUX: &str = "enable-port-forward-mux";
pub const OPTION_ENABLE_WEBRTC: &str = "enable-webrtc";
pub const OPTION_RELAY_FALLBACK_DELAY: &str = "relay-fallback-delay";
/// Viewer (M8 2a): hold a relay result back for `relay-fallback-delay` while a direct attempt is
/// still racing, also when no WebRTC offer is in the race. On by default; "N" restores the plain
/// first-result-wins race.
pub const OPTION_ENABLE_RELAY_HOLD: &str = "enable-relay-hold";
/// Viewer (M8 2b): "udp" or "tcp" holds a direct result of the other kind for 300 ms while the
/// preferred kind is still racing. Empty (default) keeps the first-direct-wins race.
pub const OPTION_DIRECT_TRANSPORT_PREFERENCE: &str = "direct-transport-preference";
pub const OPTION_ALLOW_KCP_CC: &str = "allow-kcp-congestion-control";
pub const OPTION_HIDE_USERNAME_ON_CARD: &str = "hide-username-on-card";
pub const OPTION_HIDE_HELP_CARDS: &str = "hide-help-cards";
pub const OPTION_DEFAULT_CONNECT_PASSWORD: &str = "default-connect-password";
pub const OPTION_HIDE_TRAY: &str = "hide-tray";
pub const OPTION_ONE_WAY_CLIPBOARD_REDIRECTION: &str = "one-way-clipboard-redirection";
pub const OPTION_ALLOW_LOGON_SCREEN_PASSWORD: &str = "allow-logon-screen-password";
pub const OPTION_ALLOW_DEEP_LINK_PASSWORD: &str = "allow-deep-link-password";
pub const OPTION_ALLOW_DEEP_LINK_SERVER_SETTINGS: &str = "allow-deep-link-server-settings";
pub const OPTION_ONE_WAY_FILE_TRANSFER: &str = "one-way-file-transfer";
pub const OPTION_ALLOW_HTTPS_21114: &str = "allow-https-21114";
pub const OPTION_USE_RAW_TCP_FOR_API: &str = "use-raw-tcp-for-api";
pub const OPTION_HIDE_POWERED_BY_ME: &str = "hide-powered-by-me";
pub const OPTION_MAIN_WINDOW_ALWAYS_ON_TOP: &str = "main-window-always-on-top";

// flutter local options
pub const OPTION_FLUTTER_REMOTE_MENUBAR_STATE: &str = "remoteMenubarState";
pub const OPTION_FLUTTER_PEER_SORTING: &str = "peer-sorting";
pub const OPTION_FLUTTER_PEER_TAB_INDEX: &str = "peer-tab-index";
pub const OPTION_FLUTTER_PEER_TAB_ORDER: &str = "peer-tab-order";
pub const OPTION_FLUTTER_PEER_TAB_VISIBLE: &str = "peer-tab-visible";
pub const OPTION_FLUTTER_PEER_CARD_UI_TYLE: &str = "peer-card-ui-type";
pub const OPTION_FLUTTER_CURRENT_AB_NAME: &str = "current-ab-name";
pub const OPTION_ALLOW_REMOTE_CM_MODIFICATION: &str = "allow-remote-cm-modification";
pub const OPTION_ALLOW_SYNC_CLIPBOARD_BETWEEN_SESSIONS: &str =
    "allow-sync-clipboard-between-sessions";
pub const OPTION_ALLOW_UNICODE_INPUT: &str = "allow-unicode-input";

pub const OPTION_PRINTER_INCOMING_JOB_ACTION: &str = "printer-incomming-job-action";
pub const OPTION_PRINTER_ALLOW_AUTO_PRINT: &str = "allow-printer-auto-print";
pub const OPTION_PRINTER_SELECTED_NAME: &str = "printer-selected-name";

// android floating window options
pub const OPTION_DISABLE_FLOATING_WINDOW: &str = "disable-floating-window";
pub const OPTION_FLOATING_WINDOW_SIZE: &str = "floating-window-size";
pub const OPTION_FLOATING_WINDOW_UNTOUCHABLE: &str = "floating-window-untouchable";
pub const OPTION_FLOATING_WINDOW_TRANSPARENCY: &str = "floating-window-transparency";
pub const OPTION_FLOATING_WINDOW_SVG: &str = "floating-window-svg";

// android keep screen on
pub const OPTION_KEEP_SCREEN_ON: &str = "keep-screen-on";

// Server-side: keep host system awake during incoming sessions (Security setting)
pub const OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS: &str = "keep-awake-during-incoming-sessions";

// Client-side: keep client system awake during outgoing sessions (General setting)
pub const OPTION_KEEP_AWAKE_DURING_OUTGOING_SESSIONS: &str = "keep-awake-during-outgoing-sessions";

pub const OPTION_DISABLE_GROUP_PANEL: &str = "disable-group-panel";
pub const OPTION_DISABLE_DISCOVERY_PANEL: &str = "disable-discovery-panel";
pub const OPTION_PRE_ELEVATE_SERVICE: &str = "pre-elevate-service";
// "Y" turns on the LATENCY log lines: local option on the viewer, server option on the host.
// Compared with "Y" directly because option2bool() treats "enable-*" as on by default.
pub const OPTION_ENABLE_LATENCY_LOG: &str = "enable-latency-log";
// Windows viewer: "N" keeps the Flutter-based relative mouse instead of raw input (on by default).
pub const OPTION_ENABLE_RAW_RELATIVE_MOUSE: &str = "enable-raw-relative-mouse";
// Windows viewer: enter relative mouse mode when the peer's game takes the pointer (on by default).
pub const OPTION_ENABLE_AUTO_GAME_MODE: &str = "enable-auto-game-mode";
// Windows host, server option: "N" keeps the server process and the capture thread at normal
// priority (on by default: ABOVE_NORMAL process, MMCSS "Capture" for a hardware-encoder video
// thread). A change applies from the next capture restart.
pub const OPTION_ENABLE_HOST_PRIORITY_BOOST: &str = "enable-host-priority-boost";
// Windows host, server option (Config): GPU scheduling priority for capture and encode (roadmap
// M17). "Y" turns it on; anything else (default) leaves the GPU scheduler alone. While a capture
// runs: SeIncreaseBasePriorityPrivilege, D3DKMTSetProcessSchedulingPriorityClass(HIGH, never
// REALTIME; ABOVE_NORMAL when HIGH is refused) for the server process, restored when the last
// capture ends, and SetGPUThreadPriority(7) on the capture device and on D3D11 devices hwcodec
// encoders open themselves. Independent of enable-host-priority-boost. Applies from the next
// capture restart. See docs/LATENCY-METRICS.md ("gpu_priority").
pub const OPTION_ENABLE_HOST_GPU_PRIORITY: &str = "enable-host-gpu-priority";
// Windows host, server option (Config): DwmEnableMMCSS(TRUE) while a capture runs (roadmap M17),
// so DWM composes on MMCSS time. "Y" turns it on; anything else (default) leaves it. Kept apart
// from enable-host-gpu-priority to A/B it: the roadmap keeps it only if it measurably helps.
pub const OPTION_ENABLE_HOST_DWM_MMCSS: &str = "enable-host-dwm-mmcss";
// Windows, on by default: "N" leaves the Wi-Fi driver out of media streaming mode (fewer background
// scans and power-save stalls). Server option on the host (while video streams), local option on
// the viewer (while a remote session is open).
pub const OPTION_ENABLE_WLAN_STREAMING_MODE: &str = "enable-wlan-streaming-mode";
// Windows host, server option, LAN peers only: "N" leaves the host's session TCP socket unmarked (on
// by default: qWAVE AudioVideo, DSCP 40 / WMM video on Wi-Fi). The socket is marked at accept time,
// before login, so file-transfer, port-forward and terminal connections from LAN peers are marked
// too (known limit). Applies from the next connection.
pub const OPTION_ENABLE_LAN_QOS: &str = "enable-lan-qos";
// Windows host, server option: "N" restores the relative frame pacing of the capture loop (sleep
// for what is left of the frame period, so every iteration's oversleep adds up). On by default:
// absolute deadlines (next tick += frame period, a new schedule from now when more than one
// period late, no catch-up burst), and DXGI waits ceil(period) + 2 ms for a new image instead of
// the period truncated to ms. A change applies from the next capture restart. See
// docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_CAPTURE_DEADLINE_PACING: &str = "enable-capture-deadline-pacing";
// Windows host, server option (Config), default on: "N" restores upstream's GDI fallback. A new
// DXGI capturer gets 2 s (not 4 empty waits) for its first image before falling back to GDI, and
// after a fallback to GDI the capturer tries DXGI again after 3 s, 10 s, 30 s, then every 60 s
// (reset after 30 s on DXGI). Fullscreen games switching display modes otherwise leave the session
// on GDI capture (~25 fps at 1440p) until it restarts.
pub const OPTION_ENABLE_DXGI_RETRY: &str = "enable-dxgi-retry";
// Windows host, server option (Config), off by default ("Y" turns it on, any other value keeps
// the legacy restart). A viewer's RefreshVideo then forces a key frame (IDR) on the running
// encoder instead of restarting capturer and encoder (`SWITCH`). On a static screen the key frame
// is encoded from the kept last image. Refreshes are merged into a pending key frame, at most one
// key frame per 200 ms; the legacy SWITCH stays for screenshots, display, codec or resolution
// changes, encoders without a forced key frame, a key frame that does not come, and 3 refreshes
// within 3 s already served by key frames. Read on every refresh. See docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_REFRESH_KEYFRAME: &str = "enable-refresh-keyframe";
// Windows host, server option (Config): VBV (rate-control buffer) of the nvenc encoders in frames,
// rc_buffer_size = N * bitrate / encoder frame rate, kept on every bitrate change. Empty or "0"
// (default) keeps FFmpeg's default VBV; "1" is Sunshine's one-frame VBV, clamped to 60. Smaller
// key and scene-change frames, less sharp until static refine (below) improves them. Read when an
// encoder is created. Only together with static refine: enable-static-refine=N turns the VBV off
// too. See docs/LATENCY-METRICS.md.
// b23: also applies to hwcodec's NV SDK driver (rc vbvBufferSize = vbvInitialDelay, kept in
// frames on every bitrate and frame rate change; lowDelayKeyFrameScale only at "1"). With an
// internet viewer connected the NV SDK driver runs at this value, or 2 when it is empty (the
// internet encoder profile does not turn it off there).
pub const OPTION_NVENC_VBV_FRAMES: &str = "nvenc-vbv-frames";
// Windows host, server option (Config), b23: multiPass of hwcodec's NV SDK driver: "quarter"
// (two-pass, first pass at quarter resolution: NVIDIA's lever for a strict VBV at ultra-low
// latency), "full" (two-pass at full resolution); anything else (default) keeps the preset's.
// Costs encode time. Read when an encoder opens.
pub const OPTION_NVENC_MULTIPASS: &str = "nvenc-multipass";
// Windows host, server option (Config), b23: slices per picture of the nvenc encoders (FFmpeg
// nvenc and the NV SDK driver; AMF and QSV unchanged). Empty or "1" (default): one slice, as
// before; 2-32 for an A/B of the bit cost (no early send yet). Read when an encoder opens.
pub const OPTION_NVENC_SLICES: &str = "nvenc-slices";
// Windows host, server option (Config), b23, off by default (docs/UDP-VIDEO.md "GDR"): "Y"
// repairs a live UDP lane's loss with an intra-refresh wave of the NV SDK driver (HEVC, with
// enable-nvenc-rfi and the GPU's intra refresh cap) instead of an IDR, when reference frame
// invalidation is too late and the viewer said its decoder can resume on a wave (gdr_ok). The
// lag key, TCP overflow repair, new viewers and fresh decoders still get IDRs; 4 waves in 5 s
// escalate to an IDR. Read when an encoder opens (the wave config) and at each login (Features.gdr).
pub const OPTION_ENABLE_NVENC_GDR: &str = "enable-nvenc-gdr";
// Windows host, server option (Config), b23 GDR: frames per intra-refresh wave, default 8
// (12-16 on a starved link spreads the intra cost thinner); clamped to 5..60 (a shorter wave
// would end while frames still list the lost ones as references).
pub const OPTION_NVENC_GDR_FRAMES: &str = "nvenc-gdr-frames";
// Windows host, server option (Config), b23 GDR: "Y" repeats SPS/PPS on a wave's first frame
// (only needed for a decoder starting on a wave, which is deferred); default off.
pub const OPTION_NVENC_GDR_SPSPPS: &str = "nvenc-gdr-spspps";
// Host, server option (Config), b23 (docs/LATENCY-METRICS.md "Ladder"): the resolution ladder.
// "shadow" (default) logs the rung step it would take (`LADDER shadow`) without changing
// anything; "N" turns it off; "Y" (live) is refused until the encoder can change its size in
// place (NV SDK driver `set_size`), and runs as shadow meanwhile. Read every second.
pub const OPTION_STREAM_LADDER: &str = "stream-ladder";
// Windows host, server option (Config): static refine. After a key frame or a large frame, when
// the screen then stays unchanged for 150 ms, the last image is encoded again up to 3 times so a
// small VBV does not leave text blurry. On exactly when nvenc-vbv-frames > 0 (roadmap M14: the two
// only go on together); "N" turns both off, other values change nothing. Read when the capture
// loop starts. See docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_STATIC_REFINE: &str = "enable-static-refine";
// Windows host, server option (Config): virtual framerate of the nvenc encoders (roadmap M7). A
// number N > 0 opens nvenc at N fps (clamped to 10-120; 60 is the intended value) and rescales
// the bitrate to the frame rate the capture loop runs at, bitrate * clamp(N / fps, 0.5, 4), so
// the real bitrate matches the QoS bitrate; fps changes need no restart. Empty or "0" (default)
// keeps today's open at 30 fps without rescaling. AMF, QSV and software encoders are unchanged.
// Read when an encoder is created. See docs/LATENCY-METRICS.md.
pub const OPTION_NVENC_NOMINAL_FPS: &str = "nvenc-nominal-fps";
// Windows host, server option (Config): with nvenc-nominal-fps > 0, "Y" takes the running frame
// rate from the frames encoded in the last second instead of the QoS fps cap, kept between half
// the cap and the cap: a sparse desktop (typing) keeps today's bits per frame, full motion gets
// the QoS bitrate. Other values (default): the QoS fps cap. Read when the capture loop starts.
pub const OPTION_NVENC_FPS_FROM_SEND_RATE: &str = "nvenc-fps-from-send-rate";
// Host, server option (Config): encoder profile while a video viewer on an internet address (not
// LAN, loopback or link-local; relayed sessions count by the peer's own address) is connected.
// Empty or "baseline" (default): the encoders open as in the 2026-11-17 build that ran well over
// the internet (rustdesk-final-win): no virtual framerate (nvenc-nominal-fps and
// nvenc-fps-from-send-rate ignored), FFmpeg's default VBV and no static refine (nvenc-vbv-frames
// ignored), and a refresh restarts capture instead of forcing a key frame (enable-refresh-keyframe
// ignored). "same": the configured options everywhere. Read when an encoder is created; a running
// stream restarts (switch reason "wan_profile") when the profile it opened with no longer holds.
// b23: hwcodec's NV SDK driver reconfigures its frame rate and VBV instead (no restart).
pub const OPTION_WAN_ENCODER_PROFILE: &str = "wan-encoder-profile";
// Host, server option (Config): the highest custom image quality (viewer scale, 100 = ratio 2.0)
// the stream runs at while a video viewer on an internet address is connected, divided by the
// number of displays streamed. Empty (default): 100. "0" or anything unparsable but empty: no cap.
// Preset qualities (Best, Balanced, Low) are not capped. Read when such a viewer logs in.
pub const OPTION_WAN_MAX_IMAGE_QUALITY: &str = "wan-max-image-quality";
// Host, server option (Config): the highest frame rate an internet viewer's request counts for
// (custom fps), like wan-max-image-quality. Empty (default): 60. "0": no cap. Read when such a
// viewer logs in.
pub const OPTION_WAN_MAX_FPS: &str = "wan-max-fps";
// Host, server option (Config), b23, empty or "0" by default: on an encoder that takes its bitrate
// in kbps (hwcodec's NV SDK driver), the kbps that wan-max-image-quality stands for while an
// internet viewer is connected; the encoder's curve is scaled by it at every quality (the lowest
// value among such viewers). Default: the curve's own value (about 6.6 Mbps at 1440p, 4.8 Mbps at
// 1080p for HEVC). Read when such a viewer logs in.
pub const OPTION_WAN_MAX_KBPS: &str = "wan-max-kbps";
// Viewer, local option: present pacing, "always show the newest frame". Every frame is still
// decoded, but a stale one is not handed to the UI while a newer one waits; the soft renderer
// replaces a buffer Flutter has not fetched yet instead of dropping the newer frame. On by
// default on Windows ("N" turns it off); off by default elsewhere ("Y" turns it on). Read when a
// display's video thread starts. See docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_VIEWER_PRESENT_PACING: &str = "enable-viewer-present-pacing";
// Viewer, local option: gentle fps control. The fps the viewer asks the host for follows the
// decoder thread's measured load with hysteresis, steps of x0.85 down and +max(3, 10%) up, and
// a floor of min(custom fps, 24) (10 only after 10 s of measured capacity below it), instead of
// the legacy controller, which halves the fps down to 1 on queue growth. Same message to the
// host (custom_fps). On by default on Windows ("N" restores the legacy controller); off by
// default elsewhere ("Y" turns it on). Read when a connection starts. See
// docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_GENTLE_FPS_CONTROL: &str = "enable-gentle-fps-control";
// Windows viewer, local option: game policy of gentle fps control. While the host reports its
// pointer captured by a game (Misc.pointer_captured), and for 120 s after a release, the floor is
// 3/4 of the custom fps, frames present pacing skips do not count as a present overload (only
// soft-render drops do), a calm tick no longer needs 90 % of received frames shown, and the fps
// climbs back to min(custom, capacity / 1.2) after 2 calm ticks and 2 s. On by default ("N"
// turns it off); has no effect on other platforms. Read every status tick while the pointer is
// captured or held. See docs/LATENCY-METRICS.md.
pub const OPTION_VIEWER_GAME_FPS_POLICY: &str = "viewer-game-fps-policy";
// Windows viewer: smooth playout. Received frames are held and released on an even cadence,
// with a depth from the measured arrival jitter (p95 of the lateness over 10 s, up to
// `viewer-playout-max-ms`). "smooth" always, "low" never (the existing newest-frame path), empty
// or "auto": smooth only while the host reports its pointer captured by a game (or released less
// than 120 s ago) on an internet connection (relay, a public address, or rtt_min >= 8 ms). A
// per-peer value (the toolbar's Playback item) wins over this local one. No effect on other
// platforms. Read every status tick. See docs/LATENCY-METRICS.md.
pub const OPTION_VIEWER_PLAYOUT: &str = "viewer-playout";
// Windows viewer, local option: the most smooth playout may add, in ms (0-250, default 100).
// Read when a display's video thread starts.
pub const OPTION_VIEWER_PLAYOUT_MAX_MS: &str = "viewer-playout-max-ms";
// Windows viewer, local option, b24: smooth playout releases a frame that arrived at or past its
// depth (late) on the next slot of the due grid at or after now, and a late frame never restarts
// the grid (only one early by more than half an interval, or a floor restart, does). On unless
// "N" ("N": the b23 rule, a late frame due at once). Read when a display's video thread starts.
pub const OPTION_VIEWER_PLAYOUT_LATE_GRID: &str = "viewer-playout-late-grid";
// Viewer, local option: send the decode-capacity fps limit as Misc.auto_adjust_fps (upstream
// tag 28) instead of OptionMessage.custom_fps (roadmap M16), so custom_fps stays the user's
// setting and the host can tell the two apart. Only to hosts of version 1.2.2 or later, which
// cap the stream at min(custom_fps, auto_adjust_fps) exactly as at a lower custom_fps; older
// hosts get custom_fps as before. Same for the legacy and the gentle controller. Off by default
// on every platform ("Y" turns it on) until the stock host versions in use are checked to cap
// on tag 28. Read when a connection starts. See docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_FPS_CAP_SPLIT: &str = "enable-fps-cap-split";
// Windows viewer, local option: "N" leaves the viewer at normal priority (on by default). While a
// remote-control or camera session is open, its io_loop thread and each display's decoder thread
// run at THREAD_PRIORITY_ABOVE_NORMAL, and the process at ABOVE_NORMAL_PRIORITY_CLASS (only raised
// from NORMAL or lower, restored when the last such session ends) with EcoQoS/power throttling
// turned off. Read when a session round or a video thread starts. See docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_VIEWER_PRIORITY_BOOST: &str = "enable-viewer-priority-boost";
// Viewer, local option: decode without output. A frame present pacing will not show is decoded
// without its YUV->RGBA conversion (VP8/VP9/AV1, hardware decoding to RAM, Android MediaCodec)
// or, on the FFmpeg D3D11 GPU decoder, without the NV12->BGRA shader and texture hand-off (one GPU
// sync query is kept). Only acts while enable-viewer-present-pacing is on. On by default ("N"
// converts every frame, as before). Read when a display's video thread starts. See
// docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_VIEWER_DECODE_NO_OUTPUT: &str = "enable-viewer-decode-no-output";
// Android viewer, local option: H.264/H.265 are decoded by the device's hardware decoder
// (MediaCodec) straight into a Surface that Flutter shows as a Texture, instead of software
// decoding plus a copy of every frame to Dart. The software path stays the automatic fallback
// (no surface, two viewers of one display, the all-displays view, recording, any codec error,
// no output for 1 s). On by default ("N" turns it off). Read when a display's video thread starts
// and when a view starts, so a change applies from the next connection. See
// docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_ANDROID_SURFACE_DECODE: &str = "enable-android-surface-decode";
// Windows viewer, local option: a display's decoder thread registers with the Multimedia Class
// Scheduler as a "Playback" task while it decodes on the GPU (D3D11 texture output), without
// changing the process priority class. On by default ("N" turns it off). Read when a display's
// video thread starts. See docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_VIEWER_MMCSS: &str = "enable-viewer-mmcss";
// Viewer, local option: playback buffer target for received audio, in ms. Empty: adaptive target
// clamp(p95 of the audio arrival lateness over 20 s + 20 ms, 60, 300) ms, raised by 20 ms per
// output underrun during a network stall (decays 10 ms per 15 s without one); buffered audio that
// stays above target + 20 ms for 2 s is trimmed down to the target. A number N > 0: the same with
// N ms as the lower bound. "0": the legacy rule (trim at most every 12 s, nothing below 600 ms).
// Default adaptive on Windows; elsewhere empty means "0" (set a number to turn it on). Read when
// the audio format of a session starts. See docs/LATENCY-METRICS.md.
pub const OPTION_AUDIO_TARGET_MS: &str = "audio-target-ms";
// Windows host, server option, off by default: TCP meter on the host's session socket. "Y" for
// LAN peers, "all" for every peer, on the paths that accept the session socket themselves
// (intranet, direct access, accepted TCP punch; not relay, dialed punch, KCP or WebRTC). A
// pass-through stream wrapper counts the bytes the session wrote and samples SIO_TCP_INFO;
// with enable-latency-log=Y it logs one `LATENCY tcp` line per connection every 5 s. Any
// error turns the sampling off, never the connection. Applies from the next connection. See
// docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_TCP_METER: &str = "enable-tcp-meter";
// Windows host, server option, empty by default (the socket keeps Windows' dynamic send
// buffering): a number of KB sets SO_SNDBUF of the session socket once a LAN peer has logged in
// to remote control or camera view (never for file transfer, terminal or port forward).
// Accepted paths only, as for enable-tcp-meter. An experiment (A/B 256 and 512); applies from
// the next connection. See docs/LATENCY-METRICS.md.
pub const OPTION_VIDEO_SNDBUF_KB: &str = "video-sndbuf-kb";
// Windows host, server option, off by default: "Y" splits an authorized remote-control or
// camera session over TCP or KCP into a read half that stays in the connection loop and one
// writer task that writes control, video and bulk messages (src/session_io.rs), so input is read
// while a video write waits on the socket. Wire bytes, encryption and per-source order are
// unchanged. WebSocket and WebRTC sessions stay whole. Two split sessions ending early (under 60
// s, not closed by the user or the CM) turn it off until the service restarts. Applies from the
// next connection; `rustdesk --option enable-split-session-io N` from a terminal session (never
// split) turns it off. See docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_SPLIT_SESSION_IO: &str = "enable-split-session-io";
// Windows host, server option, b23 (docs/LATENCY-METRICS.md "Host: TCP video write pacing"): the
// split writer of an internet viewer's TCP session (not KCP) writes each video frame in chunks
// at R = clamp(frame / (0.75 x frame interval), k x ref, 2.5 x ref), ref the larger of the
// encoder's bitrate and the frame bytes queued over 1 s. The value is k (1..=2.5, e.g. "1.25");
// empty, "0" or invalid: off (the default, one write per frame as before). Read every second.
pub const OPTION_TCP_VIDEO_PACE: &str = "tcp-video-pace";
// Host, server option (Config): fast bitrate estimator in shadow mode (roadmap M15). Windows: on
// unless "N"; other platforms: off unless "Y". Each authorized remote-control or camera
// connection runs a delay-based congestion estimator fed by its video writes, the TCP meter (when enable-tcp-meter gives one) and the
// capture loop's wait, and logs the bitrate it would set (`FASTABR` lines, `LATENCY fast` with
// enable-latency-log). It changes nothing the host sends; while any connection runs it, the
// capture loop waits for a slow connection in slices of 2 frame periods instead of 300 ms, to
// report stalls. Created when a connection is authorized; "N" stops it within a second (also
// the shorter slices and the stall reports, once no connection has it on). See
// docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_FAST_ABR_SHADOW: &str = "enable-fast-abr-shadow";
// Host, server option (Config): fast bitrate adaptation live (roadmap M16). "Y" turns it on for
// every connection; empty or "auto" (b23 default) turns it on per connection while that viewer is
// on the internet, has per-frame feedback, streams one display and the host's pointer is captured
// by a game (or was released less than 120 s ago), and hands the bitrate back (shadow) when that
// ends; anything else ("N") leaves the bitrate to the TestDelay controller. With "Y" each
// connection's estimator (the one enable-fast-abr-shadow runs; "Y" runs it even with the shadow
// option "N") sets the shared encoder's bitrate within 100-200 ms: the stream takes the lowest
// target over the connections whose estimator is eligible (one display, ABR on, no frame acks),
// the TestDelay loop no longer raises the bitrate and does not cut within 2 s of a fast cut,
// and its fps reductions wait for the bitrate floor or 1 s of probe excess. Stock viewers need
// nothing. Read every second; "N" or empty hands the bitrate back within a second. See
// docs/LATENCY-METRICS.md.
pub const OPTION_ENABLE_FAST_ABR: &str = "enable-fast-abr";
// Windows host, server option (Config): the "primary viewer" rule for several viewers of one
// stream (roadmap M18). "Y" turns it on; anything else (default) keeps the minimum over all
// viewers. Primary viewers are those with control (keyboard permission on a remote-control
// session) and input within the last 30 s, or all viewers when none has. Only they set the
// stream's fps, bitrate and quality; a lowered custom_fps (stock viewers halve it under load)
// counts as at least min(the viewer's login custom_fps, 24). A non-primary viewer that keeps
// falling behind (2 s; 5 s clean to leave) is LAGGING: the capture loop waits at most one frame
// period for it, and with 3 frames unwritten its frames are dropped up to the next key frame,
// which is forced at most once per 3 s per display (M13 forced key frames). Stock viewers need
// nothing. Read every second. See docs/LATENCY-METRICS.md ("PRIMARY").
pub const OPTION_ENABLE_PRIMARY_VIEWER_RULE: &str = "enable-primary-viewer-rule";
// Host and viewer, server option (Config), empty by default: KCP send window in segments
// (32..1024; KCP's turbo profile uses 1024). Bounds the queue KCP keeps in front of the link to
// about 2 x N segments (the endpoint stops taking data above that) instead of about 2048. Applies
// to KCP sessions made after it is set; together with allow-kcp-congestion-control or alone. See
// docs/LATENCY-METRICS.md.
pub const OPTION_KCP_SNDWND: &str = "kcp-sndwnd";
// UDP video lane (roadmap M19 shadow probe, M20 live, docs/UDP-VIDEO.md). The same key on both
// sides:
// - Windows host, server option (Config), off by default. Offered to a fork viewer that
//   advertised a lane, after a remote-control login over direct, encrypted TCP with both
//   addresses on the LAN:
//   "live": live (M20): video frames go over UDP, everything else stays on TCP; falls back to
//        TCP video in the same session on loss, socket errors or silence. Needs a viewer of
//        lane v3; an older fork viewer gets no offer.
//   "shadow" or "Y" (M19's value, still shadow): video stays on TCP; a copy of every Nth frame
//        also goes over UDP to be measured.
//   Read at each login; `rustdesk --option enable-udp-video N` turns it off.
// - Windows viewer, local option (LocalConfig), on by default: "N" stops advertising the lane
//   (and refuses an offer), so a reconnect gives a plain TCP session without touching the host.
pub const OPTION_ENABLE_UDP_VIDEO: &str = "enable-udp-video";
// Windows host, server option: shadow mode copies one frame in this many to UDP (1..=60). Empty
// or invalid: 2. Read at each offer.
pub const OPTION_UDP_VIDEO_SHADOW_EVERY: &str = "udp-video-shadow-every";
// Windows host, server option, live mode: datagrams the sender puts on the wire back to back
// before it waits for the pacer (1..=64, "0" = unpaced, every frame at once). Empty or invalid:
// 8 (about 11 KB); b23: 4 on an internet or forwarded lane with udp-video-pace-wan on. Read at
// each offer.
pub const OPTION_UDP_VIDEO_BURST: &str = "udp-video-burst";
// Windows host, server option, b23 (docs/UDP-VIDEO.md "WAN pacing"): on an internet or forwarded
// live lane the pacing rate follows the stream instead of the LAN rule: max(frame / 60 ms,
// clamp(frame / (0.75 x frame interval), 1.5 x ref, udp-video-pace-kmax x ref)) with ref the
// larger of the encoder's bitrate with FEC and the bytes queued to the lane over 1 s (b24: no
// longer the viewer's peak per-frame delivery rate, which is only logged). On unless "N" ("N"
// restores the b22 rule and burst). Read at each offer.
pub const OPTION_UDP_VIDEO_PACE_WAN: &str = "udp-video-pace-wan";
// Windows host, server option, b23: the highest multiple of ref the WAN pacing rate takes for a
// frame (1.5..=10). Empty or invalid: 2.5. Read at each offer.
pub const OPTION_UDP_VIDEO_PACE_KMAX: &str = "udp-video-pace-kmax";
// Windows host, server option, live mode: no authenticated datagram from the other end for this
// many milliseconds ends the lane and video goes back to TCP (200..=10000). Empty or invalid:
// 1000. Sent to the viewer in the offer, which uses it the same way. Read at each offer.
pub const OPTION_UDP_VIDEO_TIMEOUT_MS: &str = "udp-video-timeout-ms";
// Windows host, server option (roadmap M21): Reed-Solomon FEC parity of the UDP video lane, in
// percent of each block's data shards (Sunshine style: at least 2 parity shards per block, at
// most 4 blocks of at most 200 data shards per frame). "0" sends no parity; empty or invalid
// (above 100): 20. Applies to live and shadow lanes, only for a viewer of lane v4 (older fork
// viewers get lanes without parity). Read at each offer. See docs/UDP-VIDEO.md, "FEC".
pub const OPTION_UDP_VIDEO_FEC_PERCENT: &str = "udp-video-fec-percent";
// UDP video lane over the internet (roadmap M24, docs/UDP-VIDEO.md "Internet lane"). The same
// key on both sides:
// - Windows host, server option (Config), off by default: "Y" also offers the lane (in the mode
//   enable-udp-video asks for) when the session is not on the LAN but on a direct internet path
//   (TCP punch, direct IP access, KCP over a punched UDP socket; never relay or WebRTC) and no
//   proxy is set. The lane punches its own UDP socket to the viewer (public ports learned from
//   the rendezvous server), sends datagrams of at most 1024 (IPv4) / 1184 (IPv6) bytes and
//   marks no DSCP. Any failure leaves the video on the session stream. Read at each offer.
// - Windows viewer, local option (LocalConfig), on by default: "N" stops advertising internet
//   lanes (lane v5 instead of v7, which also takes forwarded lanes), so a reconnect keeps a WAN
//   session's video on TCP/KCP. LAN lanes are unaffected (enable-udp-video governs them).
pub const OPTION_ENABLE_UDP_VIDEO_WAN: &str = "enable-udp-video-wan";
// Windows viewer, local option, b24 (docs/UDP-VIDEO.md): a live lane's oldest incomplete frame is
// lost on its timer only when something arrived after its last fragment (the host moved on);
// while the lane is silent (a cellular stall) it waits up to 400 ms, and frames read out of a
// stalled queue give no delivery rate sample. On unless "N" ("N": the b23 rule). Read when a lane
// starts.
pub const OPTION_UDP_VIDEO_STALL_TOLERANT: &str = "udp-video-stall-tolerant";
// Forwarded UDP video lane (docs/UDP-VIDEO.md "Forwarded lane"). Windows host, server options,
// both empty by default (off). With enable-udp-video live or shadow and enable-udp-video-wan=Y,
// a session the LAN lane refuses (relay included, never WebRTC) gets an internet lane on this
// fixed UDP port (1024..=65535), which the router forwards to this PC, at the address
// udp-video-public-host names (a DNS name or IPv4 address, resolved at each offer). Only a
// viewer of lane v7 gets it; the viewer sends HELLO first, so it works behind a CGNAT. A busy
// port or an unresolved name leaves the video on the session stream. Read at each offer.
pub const OPTION_UDP_VIDEO_PORT: &str = "udp-video-port";
pub const OPTION_UDP_VIDEO_PUBLIC_HOST: &str = "udp-video-public-host";
// Per-frame video feedback (roadmap M23, docs/UDP-VIDEO.md "Per-frame feedback"). The same key
// on both sides:
// - Windows host, server option (Config), on by default since b23 ("N" turns it off): advertises
//   Features.video_feedback to remote-control viewers, records each video frame's send time
//   and size, and takes the viewer's feedback batches: one-way queueing delay (`q_owd`), GCC
//   trendline, jitter, the viewer's own delay, UDP loss, and (b23) the peak per-frame delivery
//   rate of a live lane. Measurement only when video-feedback-qos is "N". Read at each login.
// - Windows viewer, local option (LocalConfig), on by default: "N" sends no feedback even to a
//   host that asks for it. Read at each login.
pub const OPTION_ENABLE_VIDEO_FEEDBACK: &str = "enable-video-feedback";
// Windows host, server option, on by default since b23 ("N" turns it off) (M23): the viewer's
// feedback steers the host: the queueing delay and UDP datagram loss it reports go into
// video_qos's delay sample, and a live UDP lane whose frames keep getting lost after FEC goes back
// to TCP. Needs enable-video-feedback. Read every second.
pub const OPTION_VIDEO_FEEDBACK_QOS: &str = "video-feedback-qos";
// Windows host, server option, off by default (M23): "Y" adapts the FEC parity of a live UDP
// lane to the datagram loss the viewer's feedback reports: clamp(10, 50, 2 x loss% + 5),
// raised at once, lowered after 2 s. Needs enable-video-feedback=Y and a lane with parity
// (viewer lane v4, udp-video-fec-percent not "0"). Read every second.
pub const OPTION_UDP_VIDEO_FEC_ADAPTIVE: &str = "udp-video-fec-adaptive";
// Windows host, server option, on by default since b23 ("N" turns it off) (roadmap M22,
// docs/UDP-VIDEO.md "RFI"): repairs a live UDP lane's frame loss by reference frame invalidation
// instead of a key frame. b23: HEVC on NVIDIA is opened as the NV SDK driver from the start
// (unless it is scaled for the stream size or failed in this process), so no capture restart
// switches to it when a lane comes. The
// viewer's loss report then invalidates the lost frames on the encoder and the next frame,
// flagged RECOVERY_POINT on that lane only, references only frames the viewer has; when that is
// not possible (more frames since the loss than the DPB minus one, H.264, no NVENC support) a key
// frame repairs it as before. Needs an NVIDIA GPU with the HEVC codec and a viewer of lane v5:
// while such a lane is offered, HEVC on NVIDIA is encoded by the NV SDK driver of hwcodec (b24:
// DPB up to 15, the HEVC level 5.1 limit for the size less the current picture, falling back
// to 8 and 5; one
// reference, forced IDRs and encode_last) instead of FFmpeg nvenc (an NV SDK driver encoder that
// hwcodec picked itself gets the same settings), switched at the next encoder start or by a
// capture restart; a failing NV SDK driver with RFI goes back to the encoder as before for the
// process. Without such a lane every encoder opens as upstream. Read at each offer and when an
// encoder is created.
pub const OPTION_ENABLE_NVENC_RFI: &str = "enable-nvenc-rfi";
// Host stream resolution (b23, docs/LATENCY-METRICS.md "Stream size"). Windows host, server option
// (Config), on by default: "N" streams every display at its own size (and restarts the encoder on
// every display mode change, as before). Otherwise a display captured through DXGI with a texture
// encoder on hwcodec's FFmpeg or MFX driver is encoded at most at the largest screen of its
// viewers (fork viewers report it at login; stream-max-resolution caps all of them), scaled down
// on the GPU, aspect kept, never up; the host reports the display at that size and maps mouse
// and cursor coordinates. With no size to go by (stock or Android viewers, no cap) a display mode
// change of the same aspect ratio that is not smaller keeps the encoder's size. A display mode
// change that keeps the stream size re-duplicates the output without restarting the encoder.
// Read when an encoder opens.
pub const OPTION_STREAM_SCALE: &str = "stream-scale";
// Host, server option (Config), empty by default: the largest stream size, "WIDTHxHEIGHT" (e.g.
// "1920x1080"), for every viewer including stock and Android ones. Only where stream-scale applies.
// Read when an encoder opens.
pub const OPTION_STREAM_MAX_RESOLUTION: &str = "stream-max-resolution";
// Viewer, per-peer toggle option ("Native stream resolution"), off by default: "Y" asks the host to
// stream its displays at their own size instead of the largest local screen. Sent at login and
// when toggled.
pub const OPTION_NATIVE_STREAM: &str = "native-stream";
// b32 viewer, local option: on unless "N". On every connection to a host that advertises
// platform_additions "vdisplay_follow", the viewer asks for its own screen (the monitor of the
// session window, else the primary one: size and refresh rate) on the host's current display and
// sets its custom fps to that rate. The host applies the size and rate to its RustDesk IDD
// displays only. Read when the peer info arrives.
pub const OPTION_AUTO_MATCH_LOCAL_DISPLAY: &str = "auto-match-local-display";

pub const IPC_PRESERVED_KEYS: &[&str] = &[OPTION_REG_RECOVERY];

// DEFAULT_DISPLAY_SETTINGS, OVERWRITE_DISPLAY_SETTINGS
pub const OPTION_AUTO_FORWARD_MICROPHONE: &str = "allow-auto-forward-microphone";
pub const OPTION_ALLOW_FORWARDED_MICROPHONE: &str = "allow-forwarded-microphone";

pub const KEYS_DISPLAY_SETTINGS: &[&str] = &[
    OPTION_VIEW_ONLY,
    OPTION_SHOW_MONITORS_TOOLBAR,
    OPTION_COLLAPSE_TOOLBAR,
    OPTION_SHOW_REMOTE_CURSOR,
    OPTION_FOLLOW_REMOTE_CURSOR,
    OPTION_FOLLOW_REMOTE_WINDOW,
    OPTION_ZOOM_CURSOR,
    OPTION_SHOW_QUALITY_MONITOR,
    OPTION_DISABLE_AUDIO,
    OPTION_ENABLE_FILE_COPY_PASTE,
    OPTION_DISABLE_CLIPBOARD,
    OPTION_LOCK_AFTER_SESSION_END,
    OPTION_PRIVACY_MODE,
    OPTION_TOUCH_MODE,
    OPTION_I444,
    OPTION_REVERSE_MOUSE_WHEEL,
    OPTION_SWAP_LEFT_RIGHT_MOUSE,
    OPTION_DISPLAYS_AS_INDIVIDUAL_WINDOWS,
    OPTION_USE_ALL_MY_DISPLAYS_FOR_THE_REMOTE_SESSION,
    OPTION_VIEW_STYLE,
    OPTION_TERMINAL_PERSISTENT,
    OPTION_KEYBOARD_MODE,
    OPTION_SCROLL_STYLE,
    OPTION_EDGE_SCROLL_EDGE_THICKNESS,
    OPTION_IMAGE_QUALITY,
    OPTION_CUSTOM_IMAGE_QUALITY,
    OPTION_CUSTOM_FPS,
    OPTION_CODEC_PREFERENCE,
    OPTION_SYNC_INIT_CLIPBOARD,
    OPTION_TRACKPAD_SPEED,
];
// DEFAULT_LOCAL_SETTINGS, OVERWRITE_LOCAL_SETTINGS
pub const KEYS_LOCAL_SETTINGS: &[&str] = &[
    OPTION_AUTO_FORWARD_MICROPHONE,
    OPTION_THEME,
    OPTION_LANGUAGE,
    OPTION_ENABLE_CONFIRM_CLOSING_TABS,
    OPTION_ALLOW_CLOSE_OTHER_CONNECTIONS_ON_REMOTE_DESKTOP_WINDOW_CLOSE,
    OPTION_ENABLE_OPEN_NEW_CONNECTIONS_IN_TABS,
    OPTION_TEXTURE_RENDER,
    OPTION_ALLOW_D3D_RENDER,
    OPTION_SYNC_AB_WITH_RECENT_SESSIONS,
    OPTION_SYNC_AB_TAGS,
    OPTION_FILTER_AB_BY_INTERSECTION,
    OPTION_REMOTE_MENUBAR_DRAG_LEFT,
    OPTION_REMOTE_MENUBAR_DRAG_RIGHT,
    OPTION_HIDE_AB_TAGS_PANEL,
    OPTION_FLUTTER_REMOTE_MENUBAR_STATE,
    OPTION_FLUTTER_PEER_SORTING,
    OPTION_FLUTTER_PEER_TAB_INDEX,
    OPTION_FLUTTER_PEER_TAB_ORDER,
    OPTION_FLUTTER_PEER_TAB_VISIBLE,
    OPTION_FLUTTER_PEER_CARD_UI_TYLE,
    OPTION_FLUTTER_CURRENT_AB_NAME,
    OPTION_DISABLE_FLOATING_WINDOW,
    OPTION_FLOATING_WINDOW_SIZE,
    OPTION_FLOATING_WINDOW_UNTOUCHABLE,
    OPTION_FLOATING_WINDOW_TRANSPARENCY,
    OPTION_FLOATING_WINDOW_SVG,
    OPTION_KEEP_SCREEN_ON,
    // Client-side: keep client system awake during outgoing sessions (General setting)
    OPTION_KEEP_AWAKE_DURING_OUTGOING_SESSIONS,
    OPTION_ENABLE_RAW_RELATIVE_MOUSE,
    OPTION_ENABLE_AUTO_GAME_MODE,
    OPTION_ENABLE_VIEWER_PRESENT_PACING,
    OPTION_ENABLE_GENTLE_FPS_CONTROL,
    OPTION_VIEWER_GAME_FPS_POLICY,
    OPTION_VIEWER_PLAYOUT,
    OPTION_VIEWER_PLAYOUT_MAX_MS,
    OPTION_VIEWER_PLAYOUT_LATE_GRID,
    OPTION_ENABLE_FPS_CAP_SPLIT,
    OPTION_AUTO_MATCH_LOCAL_DISPLAY,
    OPTION_ENABLE_VIEWER_PRIORITY_BOOST,
    OPTION_ENABLE_VIEWER_DECODE_NO_OUTPUT,
    OPTION_ENABLE_ANDROID_SURFACE_DECODE,
    OPTION_ENABLE_VIEWER_MMCSS,
    OPTION_AUDIO_TARGET_MS,
    OPTION_ENABLE_UDP_VIDEO,
    OPTION_ENABLE_UDP_VIDEO_WAN,
    OPTION_UDP_VIDEO_STALL_TOLERANT,
    OPTION_ENABLE_VIDEO_FEEDBACK,
    OPTION_DISABLE_GROUP_PANEL,
    OPTION_DISABLE_DISCOVERY_PANEL,
    OPTION_PRE_ELEVATE_SERVICE,
    OPTION_ALLOW_REMOTE_CM_MODIFICATION,
    OPTION_ALLOW_SYNC_CLIPBOARD_BETWEEN_SESSIONS,
    OPTION_ENABLE_CHECK_UPDATE,
    OPTION_PRINTER_INCOMING_JOB_ACTION,
    OPTION_PRINTER_ALLOW_AUTO_PRINT,
    OPTION_PRINTER_SELECTED_NAME,
    OPTION_ALLOW_AUTO_RECORD_OUTGOING,
    OPTION_HIDE_RECORDING_BUTTON,
    OPTION_VIDEO_SAVE_DIRECTORY,
    OPTION_ENABLE_TCP_PUNCH,
    OPTION_ENABLE_UDP_PUNCH,
    OPTION_ENABLE_IPV6_PUNCH,
    OPTION_ENABLE_PORT_FORWARD_MUX,
    OPTION_ENABLE_WEBRTC,
    OPTION_RELAY_FALLBACK_DELAY,
    OPTION_ENABLE_RELAY_HOLD,
    OPTION_DIRECT_TRANSPORT_PREFERENCE,
    OPTION_TOUCH_MODE,
    OPTION_SHOW_VIRTUAL_MOUSE,
    OPTION_SHOW_VIRTUAL_JOYSTICK,
    OPTION_ENABLE_FLUTTER_HTTP_ON_RUST,
    OPTION_ALLOW_ASK_FOR_NOTE,
];
// DEFAULT_SETTINGS, OVERWRITE_SETTINGS
pub const KEYS_SETTINGS: &[&str] = &[
    OPTION_ALLOW_FORWARDED_MICROPHONE,
    OPTION_ACCESS_MODE,
    OPTION_ENABLE_KEYBOARD,
    OPTION_ENABLE_CLIPBOARD,
    OPTION_ENABLE_FILE_TRANSFER,
    OPTION_ENABLE_CAMERA,
    OPTION_ENABLE_TERMINAL,
    OPTION_ENABLE_REMOTE_PRINTER,
    OPTION_ENABLE_AUDIO,
    OPTION_ENABLE_TUNNEL,
    OPTION_ENABLE_REMOTE_RESTART,
    OPTION_ENABLE_RECORD_SESSION,
    OPTION_ENABLE_BLOCK_INPUT,
    OPTION_ENABLE_PRIVACY_MODE,
    OPTION_ALLOW_SCOPE_VIOLATION_CLOSE,
    OPTION_ALLOW_SCOPE_VIOLATION_ALARM,
    OPTION_ALLOW_REMOTE_CONFIG_MODIFICATION,
    OPTION_ALLOW_NUMERNIC_ONE_TIME_PASSWORD,
    OPTION_ENABLE_LAN_DISCOVERY,
    OPTION_DIRECT_SERVER,
    OPTION_DIRECT_ACCESS_PORT,
    OPTION_WHITELIST,
    OPTION_ID_WHITELIST,
    OPTION_ALLOW_AUTO_DISCONNECT,
    OPTION_AUTO_DISCONNECT_TIMEOUT,
    OPTION_ALLOW_ONLY_CONN_WINDOW_OPEN,
    OPTION_ALLOW_AUTO_RECORD_INCOMING,
    OPTION_WINDOWS_SERVICE_VIDEO_SAVE_DIRECTORY,
    OPTION_ENABLE_ABR,
    OPTION_ALLOW_REMOVE_WALLPAPER,
    OPTION_ALLOW_ALWAYS_SOFTWARE_RENDER,
    OPTION_ENABLE_HWCODEC,
    OPTION_APPROVE_MODE,
    OPTION_VERIFICATION_METHOD,
    OPTION_TEMPORARY_PASSWORD_LENGTH,
    OPTION_PROXY_URL,
    OPTION_PROXY_USERNAME,
    OPTION_PROXY_PASSWORD,
    OPTION_CUSTOM_RENDEZVOUS_SERVER,
    OPTION_API_SERVER,
    OPTION_API_IDLE_HEARTBEAT_INTERVAL_SECONDS,
    OPTION_KEY,
    OPTION_ALLOW_WEBSOCKET,
    OPTION_WEBSOCKET_PORT,
    OPTION_PRESET_ADDRESS_BOOK_NAME,
    OPTION_PRESET_ADDRESS_BOOK_TAG,
    OPTION_PRESET_ADDRESS_BOOK_ALIAS,
    OPTION_PRESET_ADDRESS_BOOK_PASSWORD,
    OPTION_PRESET_ADDRESS_BOOK_NOTE,
    OPTION_PRESET_DEVICE_USERNAME,
    OPTION_PRESET_DEVICE_NAME,
    OPTION_PRESET_NOTE,
    OPTION_ENABLE_DIRECTX_CAPTURE,
    OPTION_ENABLE_ANDROID_SOFTWARE_ENCODING_HALF_SCALE,
    OPTION_ENABLE_TRUSTED_DEVICES,
    OPTION_TRUSTED_DEVICE_EXPIRATION,
    OPTION_RELAY_SERVER,
    OPTION_ICE_SERVERS,
    OPTION_DISABLE_UDP,
    OPTION_ALLOW_INSECURE_TLS_FALLBACK,
    OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS,
    OPTION_ALLOW_AUTO_UPDATE,
    OPTION_ALLOW_KCP_CC,
    OPTION_ALLOW_WEBRTC_CC,
    OPTION_ALLOW_DRM_CAPTURE,
];

// BUILDIN_SETTINGS
pub const KEYS_BUILDIN_SETTINGS: &[&str] = &[
    OPTION_DISPLAY_NAME,
    OPTION_AVATAR,
    OPTION_PRESET_DEVICE_GROUP_NAME,
    OPTION_PRESET_USERNAME,
    OPTION_PRESET_STRATEGY_NAME,
    OPTION_REMOVE_PRESET_PASSWORD_WARNING,
    OPTION_HIDE_GENERAL_SETTINGS,
    OPTION_HIDE_SECURITY_SETTINGS,
    OPTION_HIDE_NETWORK_SETTINGS,
    OPTION_HIDE_SERVER_SETTINGS,
    OPTION_HIDE_PROXY_SETTINGS,
    OPTION_HIDE_REMOTE_PRINTER_SETTINGS,
    OPTION_HIDE_WEBSOCKET_SETTINGS,
    OPTION_HIDE_STOP_SERVICE,
    OPTION_HIDE_ACCOUNT_PASSWORD_LOGIN,
    OPTION_HIDE_VIEW_CAMERA_MENU,
    OPTION_HIDE_TERMINAL_MENU,
    OPTION_HIDE_TCP_TUNNELING_MENU,
    OPTION_HIDE_TOOLBAR_OS_PASSWORD,
    OPTION_HIDE_TOOLBAR_SEND_CLIPBOARD_KEYSTROKES,
    OPTION_HIDE_TOOLBAR_VIEW_CAMERA,
    OPTION_HIDE_TOOLBAR_TERMINAL,
    OPTION_HIDE_TOOLBAR_TCP_TUNNELING,
    OPTION_HIDE_TOOLBAR_SWITCH_SIDES,
    OPTION_HIDE_TOOLBAR_SCREENSHOT,
    OPTION_HIDE_TOOLBAR_VOICE_CALL,
    OPTION_HIDE_TOOLBAR_DISPLAY_SETTINGS,
    OPTION_HIDE_TOOLBAR_KEYBOARD_SETTINGS,
    OPTION_HIDE_USERNAME_ON_CARD,
    OPTION_HIDE_HELP_CARDS,
    OPTION_DEFAULT_CONNECT_PASSWORD,
    OPTION_HIDE_TRAY,
    OPTION_ONE_WAY_CLIPBOARD_REDIRECTION,
    OPTION_ALLOW_LOGON_SCREEN_PASSWORD,
    OPTION_ALLOW_DEEP_LINK_PASSWORD,
    OPTION_ALLOW_DEEP_LINK_SERVER_SETTINGS,
    OPTION_ONE_WAY_FILE_TRANSFER,
    OPTION_ALLOW_HTTPS_21114,
    OPTION_ALLOW_HOSTNAME_AS_ID,
    OPTION_REGISTER_DEVICE,
    OPTION_HIDE_POWERED_BY_ME,
    OPTION_MAIN_WINDOW_ALWAYS_ON_TOP,
    OPTION_FILE_TRANSFER_MAX_FILES,
    OPTION_DISABLE_CHANGE_PERMANENT_PASSWORD,
    OPTION_DISABLE_CHANGE_ID,
    OPTION_DISABLE_UNLOCK_PIN,
    OPTION_USE_RAW_TCP_FOR_API,
    OPTION_ENABLE_PERM_CHANGE_IN_ACCEPT_WINDOW,
    OPTION_HIDE_ELEVATE_BUTTON_IN_ACCEPT_WINDOW,
    OPTION_ALLOW_COMMAND_LINE_SETTINGS_WHEN_SETTINGS_DISABLED,
    OPTION_QUIT_BUTTON_TEXT,
];

#[cfg(test)]
mod tests {
    /// The glob above and the constants below share one namespace, and Rust
    /// silently prefers the explicit item over a glob import. A key defined on
    /// both sides would therefore compile, with the client and the server
    /// disagreeing about its string value and nothing to signal it. Keep the
    /// two sets apart.
    #[test]
    fn key_names_do_not_collide_with_hbb_common() {
        fn names(src: &str) -> Vec<&str> {
            src.lines()
                .filter_map(|l| l.trim().strip_prefix("pub const "))
                .filter_map(|l| l.split(':').next())
                .map(str::trim)
                .filter(|n| n.starts_with("OPTION_") || n.starts_with("KEYS_"))
                .collect()
        }

        let here = names(include_str!("keys.rs"));
        let there = names(include_str!("../../../hbb_common/src/config.rs"));
        assert!(
            !here.is_empty() && !there.is_empty(),
            "key parsing found nothing"
        );

        let both: Vec<_> = here.iter().filter(|n| there.contains(n)).collect();
        assert!(
            both.is_empty(),
            "defined in both crates, so the local one shadows hbb_common's \
             with no diagnostic: {:?}",
            both
        );
    }
}
