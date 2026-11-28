//! Quest physical-mouse capture: `FFI.sendQuestMouse` (ffi.kt), called by
//! `QuestMouseCapture.kt` while the headset holds Android pointer capture for a Bluetooth / USB
//! mouse because the host's foreground game took the pointer (`Misc.pointer_captured`). Every
//! call is one relative-mouse message for UI session `sid`, sent through the same
//! `Session::send_mouse` the Windows raw-input path uses (flutter_ffi.rs
//! `session_set_raw_relative_mouse`), so swap-left-right and reverse-wheel apply as usual.
//!
//! `kind`: 0 = relative move (a = dx, b = dy), 1 = button (a = MOUSE_BUTTON_* bit, b = 1 down /
//! 0 up), 2 = wheel (a = x notches, b = y notches, + = up as Android AXIS_VSCROLL).
//!
//! Kept out of flutter_ffi.rs, which must stay byte-identical to the main checkout's.

use crate::{flutter::sessions, input::*};
use hbb_common::log;
use jni::{
    objects::{JClass, JString},
    sys::jint,
    JNIEnv,
};
use std::{collections::HashSet, sync::Mutex};

/// No UI session with this id (closed, or a bad id).
const NO_SESSION: jint = -1;
/// Unknown `kind`.
const BAD_KIND: jint = -2;
/// The host is older than relative mouse mode (1.4.5): nothing was sent.
const NOT_SUPPORTED: jint = -3;
/// The session is view-only: only button ups go out (nothing may stay held on the host).
const VIEW_ONLY: jint = -4;

lazy_static::lazy_static! {
    /// UI session ids whose first message was logged.
    static ref LOGGED: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
}

/// `FFI.sendQuestMouse(sid, kind, a, b)`. Returns 0 when sent, else a negative code above.
#[no_mangle]
pub extern "system" fn Java_ffi_FFI_sendQuestMouse(
    mut env: JNIEnv,
    _class: JClass,
    sid: JString,
    kind: jint,
    a: jint,
    b: jint,
) -> jint {
    let sid: String = env
        .get_string(&sid)
        .map(String::from)
        .unwrap_or_default()
        .to_lowercase();
    let Ok(id) = uuid::Uuid::parse_str(&sid) else {
        return NO_SESSION;
    };
    let Some(session) = sessions::get_session_by_session_id(&id) else {
        return NO_SESSION;
    };
    let version = session.lc.read().unwrap().version;
    let first = LOGGED.lock().unwrap().insert(sid.clone());
    if !crate::common::is_support_relative_mouse_mode_num(version) {
        if first {
            log::info!(
                "QuestMouse viewer: host version {} has no relative mouse mode, nothing sent sid={}",
                version,
                sid
            );
        }
        return NOT_SUPPORTED;
    }
    // Dart releases the capture when view-only turns on; this covers the gap until it does.
    if !(kind == 1 && b == 0) && session.get_toggle_option("view-only".to_string()) {
        return VIEW_ONLY;
    }
    if first {
        log::info!(
            "QuestMouse viewer: first relative mouse message kind={} a={} b={} sid={}",
            kind,
            a,
            b,
            sid
        );
    }
    match kind {
        0 => session.send_mouse(
            MOUSE_TYPE_MOVE_RELATIVE,
            a.clamp(-10000, 10000),
            b.clamp(-10000, 10000),
            false,
            false,
            false,
            false,
        ),
        1 => {
            let button = match a {
                MOUSE_BUTTON_LEFT | MOUSE_BUTTON_RIGHT | MOUSE_BUTTON_WHEEL | MOUSE_BUTTON_BACK
                | MOUSE_BUTTON_FORWARD => a,
                _ => return BAD_KIND,
            };
            let ty = if b != 0 { MOUSE_TYPE_DOWN } else { MOUSE_TYPE_UP };
            session.send_mouse(ty | (button << 3), 0, 0, false, false, false, false);
        }
        2 => session.send_mouse(
            MOUSE_TYPE_WHEEL,
            a.clamp(-100, 100),
            b.clamp(-100, 100),
            false,
            false,
            false,
            false,
        ),
        _ => return BAD_KIND,
    }
    0
}
