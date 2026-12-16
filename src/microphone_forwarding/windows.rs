use hbb_common::{anyhow::anyhow, log, ResultType};
use std::ffi::c_void;
use windows::{
    core::{IUnknown_Vtbl, Interface, GUID, HRESULT, PCWSTR, PWSTR},
    Win32::{
        Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE},
        Media::Audio::{
            eCapture, eCommunications, eConsole, eMultimedia, ERole, IMMDeviceEnumerator,
            MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
            StructuredStorage::{PropVariantClear, PropVariantToStringAlloc},
            CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
        },
    },
};
use super::record::{previous_for, real_default, roles_to_recover, RouteRecord, ROLES as ROLE_COUNT};
const ROLES: [ERole; ROLE_COUNT] = [eConsole, eMultimedia, eCommunications];
const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};
const POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
// Same PolicyConfig ABI as AudioDeviceCmdlets. The ten unused slots are never called.
#[repr(transparent)]
#[derive(Clone)]
struct PolicyConfig(windows::core::IUnknown);
// Transparent IUnknown ownership with the native PolicyConfig IID and matching vtable.
unsafe impl Interface for PolicyConfig {
    type Vtable = PolicyConfigVTable;
    const IID: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
}
#[repr(C)]
struct PolicyConfigVTable {
    base: IUnknown_Vtbl,
    unused: [usize; 10],
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT,
    set_endpoint_visibility: usize,
}
struct Apartment(bool);
impl Apartment {
    fn enter() -> ResultType<Self> {
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        result.ok()?;
        Ok(Self(true))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}
fn take_string(value: PWSTR) -> ResultType<String> {
    if value.is_null() {
        return Err(anyhow!("Windows returned an empty audio endpoint string"));
    }
    // These strings come from GetId or PropVariantToStringAlloc; both transfer CoTaskMem ownership.
    let result = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    let text = result?;
    if text.is_empty() {
        return Err(anyhow!("Windows returned an empty audio endpoint string"));
    }
    Ok(text)
}
fn default_id(devices: &IMMDeviceEnumerator, role: ERole) -> ResultType<String> {
    take_string(unsafe { devices.GetDefaultAudioEndpoint(eCapture, role)?.GetId()? })
}
fn set_default(policy: &PolicyConfig, id: &str, role: ERole) -> ResultType<()> {
    let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
    // IID fixes the vtable ABI; the UTF-16 buffer remains alive until the call returns.
    unsafe {
        (policy.vtable().set_default_endpoint)(policy.as_raw(), PCWSTR(wide.as_ptr()), role)
            .ok()?;
    }
    Ok(())
}
fn record_path() -> std::path::PathBuf {
    hbb_common::config::Config::path(super::record::FILE_NAME)
}
fn save_record(record: &RouteRecord) {
    if let Err(error) = super::record::save(&record_path(), record) {
        log::warn!("Could not save the forwarded microphone route record: {error}");
    }
}
fn current_defaults(devices: &IMMDeviceEnumerator) -> [Option<String>; ROLE_COUNT] {
    ROLES.map(|role| default_id(devices, role).ok())
}
pub struct Route {
    // Per role: the endpoint to put back. None when the role was already on the cable and no
    // real device is known for it (no interrupted route to take it from, no other role on one).
    previous: [Option<String>; ROLE_COUNT],
    target: String,
    restored: bool,
}
impl Route {
    pub fn open() -> ResultType<Self> {
        let _apartment = Apartment::enter()?;
        let devices: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let policy: PolicyConfig = unsafe { CoCreateInstance(&POLICY_CONFIG, None, CLSCTX_ALL)? };
        let endpoints = unsafe { devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
        let mut target = None;
        for index in 0..unsafe { endpoints.GetCount()? } {
            let endpoint = unsafe { endpoints.Item(index)? };
            let store = unsafe { endpoint.OpenPropertyStore(STGM_READ)? };
            let mut property = unsafe { store.GetValue(&FRIENDLY_NAME)? };
            let name = unsafe { PropVariantToStringAlloc(&property) }
                .map_err(hbb_common::anyhow::Error::from)
                .and_then(take_string);
            unsafe { PropVariantClear(&mut property)? };
            if name?.starts_with("CABLE Output") {
                if target.is_some() {
                    return Err(anyhow!(
                        "Exactly one active VB-CABLE recording endpoint is required"
                    ));
                }
                target = Some(take_string(unsafe { endpoint.GetId()? })?);
            }
        }
        let target = target.ok_or_else(|| {
            anyhow!("Install VB-CABLE: no active CABLE Output recording endpoint")
        })?;
        let remembered = super::record::load(&record_path()).unwrap_or_default();
        let mut current = Vec::with_capacity(ROLE_COUNT);
        for role in ROLES.iter() {
            current.push(default_id(&devices, *role)?);
        }
        let other_role = real_default(&current, &target);
        let mut previous: [Option<String>; ROLE_COUNT] = Default::default();
        for (index, role) in ROLES.iter().enumerate() {
            previous[index] = previous_for(
                &current[index],
                &target,
                remembered.remembered(&target, index),
                other_role,
            );
            if previous[index].is_none() {
                log::warn!(
                    "Default microphone role {} is already the VB-CABLE output and no real microphone is known; it stays there when forwarding stops. Choose a real default recording device in Windows Sound settings",
                    role.0
                );
            }
        }
        let route = Self {
            previous,
            target,
            restored: false,
        };
        // On disk before the switch, so a crash from here on can still be undone at startup.
        save_record(&route.record(true));
        let switch = || -> ResultType<()> {
            for role in ROLES.iter() {
                if default_id(&devices, *role)? != route.target {
                    set_default(&policy, &route.target, *role)?;
                }
                if default_id(&devices, *role)? != route.target {
                    return Err(anyhow!("VB-CABLE capture switch was not applied"));
                }
            }
            Ok(())
        };
        if let Err(error) = switch() {
            let restored = route.restore_roles(&devices, &policy);
            save_record(&route.record(!restored));
            return Err(error);
        }
        Ok(route)
    }
    pub fn output(&self) -> &str {
        "CABLE Input"
    }
    fn record(&self, open: bool) -> RouteRecord {
        RouteRecord {
            open,
            target: self.target.clone(),
            previous: self.previous.clone(),
        }
    }
    /// False when a role that should go back could not be checked or switched.
    fn restore_roles(&self, devices: &IMMDeviceEnumerator, policy: &PolicyConfig) -> bool {
        let mut all = true;
        for (role, previous) in ROLES.iter().zip(&self.previous) {
            let Some(previous) = previous else {
                continue;
            };
            let restore = || -> ResultType<()> {
                if default_id(devices, *role)? == self.target && previous != &self.target {
                    set_default(policy, previous, *role)?;
                }
                Ok(())
            };
            if let Err(error) = restore() {
                log::warn!("Could not restore microphone role {}: {error}", role.0);
                all = false;
            }
        }
        all
    }
    pub fn restore(&mut self) {
        if self.restored {
            return;
        }
        let restore = || -> ResultType<bool> {
            let _apartment = Apartment::enter()?;
            let devices: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
            let policy: PolicyConfig =
                unsafe { CoCreateInstance(&POLICY_CONFIG, None, CLSCTX_ALL)? };
            Ok(self.restore_roles(&devices, &policy))
        };
        let done = match restore() {
            Ok(done) => done,
            Err(error) => {
                log::warn!("Could not restore forwarded microphone: {error}");
                false
            }
        };
        // Left open when a role could not go back, so the next server start retries it (the
        // device may be back by then).
        save_record(&self.record(!done));
        self.restored = true;
    }
}

/// Puts back the default microphone roles a route left on the cable when the process died
/// before restoring them. Call only while no route is open. Returns false when it should be
/// tried again later (audio service not ready yet, a device not present yet); the record then
/// stays open.
pub fn recover() -> bool {
    let path = record_path();
    let Some(record) = super::record::load(&path) else {
        return true;
    };
    if !record.open {
        return true;
    }
    let recover = || -> ResultType<bool> {
        let _apartment = Apartment::enter()?;
        let devices: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let policy: PolicyConfig = unsafe { CoCreateInstance(&POLICY_CONFIG, None, CLSCTX_ALL)? };
        let current = current_defaults(&devices);
        if current.iter().any(Option::is_none) {
            return Ok(false);
        }
        let mut done = true;
        for (index, previous) in roles_to_recover(&record, &current) {
            match set_default(&policy, &previous, ROLES[index]) {
                Ok(()) => log::info!(
                    "Restored default microphone role {} left on the VB-CABLE output by an interrupted forwarding",
                    ROLES[index].0
                ),
                Err(error) => {
                    log::warn!(
                        "Could not restore default microphone role {} after an interrupted forwarding: {error}",
                        ROLES[index].0
                    );
                    done = false;
                }
            }
        }
        Ok(done)
    };
    match recover() {
        Ok(true) => {
            save_record(&RouteRecord {
                open: false,
                ..record
            });
            true
        }
        Ok(false) => false,
        Err(error) => {
            log::warn!("Could not recover the forwarded microphone route: {error}");
            false
        }
    }
}
