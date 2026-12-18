//! Fork-only: the name shown to the user, so this build is not mistaken for stock RustDesk.
//!
//! Display only. Config folders, the install folder, the Windows service, the executable and
//! library names, package ids, the bundle identifier and IPC names keep `crate::get_app_name()`,
//! because the update scripts, the in-place updater and saved settings are keyed on it.

const DISPLAY_NAME: &str = "RustRemote";

/// Translations that name something other than this app: the server products, the Android
/// accessibility service label and the storage folder, which keep their real names.
const KEEP: &[&str] = &[
    "upgrade_rustdesk_server_pro_to_{}_tip",
    "server-oss-not-support-tip",
    "powered_by_me",
    "android_input_permission_tip2",
    "RustDesk storage",
];

/// Hungarian suffixes follow the vowels of the name, so the inflected forms are rewritten whole.
const HU_FORMS: &[(&str, &str)] = &[
    ("RustDesknek", "RustRemote-nak"),
    ("RustDesket", "RustRemote-ot"),
    ("RustDeskből", "RustRemote-ból"),
];

fn active() -> bool {
    #[cfg(not(target_os = "ios"))]
    return crate::is_rustdesk() && crate::fork_feed::enabled();
    #[cfg(target_os = "ios")]
    return false;
}

pub fn display_app_name() -> String {
    if active() {
        DISPLAY_NAME.to_owned()
    } else {
        crate::get_app_name()
    }
}

/// `name` is the translation key, `s` its text before placeholder values are filled in, so a
/// peer name or path passed as a value is never rewritten.
pub fn rebrand(name: &str, s: String) -> String {
    if !s.contains("RustDesk") || KEEP.contains(&name) || !active() {
        return s;
    }
    let mut s = s;
    for (from, to) in HU_FORMS {
        s = s.replace(from, to);
    }
    s.replace("RustDesk", DISPLAY_NAME)
}

/// Appended to the update script: earlier installs registered "RustDesk" as the name in
/// Installed apps, and only a fresh install would rewrite it. An MSI owns that entry itself.
#[cfg(windows)]
pub fn reg_display_name_cmd(subkey: &str, is_msi: bool) -> String {
    if !active() || is_msi {
        return String::new();
    }
    format!("\nreg add {subkey} /f /v DisplayName /t REG_SZ /d \"{DISPLAY_NAME}\"\n")
}
