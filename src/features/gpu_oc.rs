use crate::hardware::bios;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;
use serde::Serialize;
use std::sync::OnceLock;

mod offsets;
mod pstates;
mod store;

use offsets::{Driver, Journal};

pub const CORE_MIN_MHZ: i32 = 0;
pub const CORE_MAX_MHZ: i32 = 200;
pub const MEM_MIN_MHZ: i32 = 0;
pub const MEM_MAX_MHZ: i32 = 500;

pub const TGP_MIN_W: u32 = 60;
pub const TGP_MAX_W: u32 = 115;
pub const TEMP_MIN_C: u32 = 75;
pub const TEMP_MAX_C: u32 = 87;
pub const CPU_MIN_W: u32 = 30;
pub const CPU_MAX_W: u32 = 160;
pub const FPS_LIMIT_CHOICES: &[u32] = &[0, 30, 45, 60, 90, 120, 144, 165, 240];

const DRS_FRL_FPS_ID: u32 = 0x1083_5002;
const DRS_PREFERRED_PSTATE_ID: u32 = 0x1057_EB71;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuOcState {
    pub nvapi_supported: bool,
    pub power_limits_supported: bool,
    pub core_offset_mhz: i32,
    pub mem_offset_mhz: i32,
    pub apply_on_boot: bool,
    pub apply_on_game_mode: bool,
    pub max_tgp_w: u32,
    pub max_temp_c: u32,
    pub cpu_wattage_w: u32,
    pub fps_limit: u32,
    pub nv_power_mode: String, // "optimal" | "max"
}

pub fn is_nvapi_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        if !crate::features::gpu_mux::read_status().is_dgpu_active() {
            // If dGPU is currently off, still check if nvapi64.dll exists on the system
            return unsafe {
                windows::Win32::System::LibraryLoader::LoadLibraryW(windows::core::w!(
                    "nvapi64.dll"
                ))
                .map(|h| {
                    let _guard = win32::LibGuard(h);
                    true
                })
                .unwrap_or(false)
            };
        }
        let ok = probe_nvapi_gpu_handle();
        unload_nvapi();
        ok
    })
}

pub fn is_apply_on_game_mode() -> bool {
    registry::read_hkcu_flag(H_SUPER_KEY, "GpuOc.ApplyOnGameMode").unwrap_or(false)
}

pub fn read_state() -> GpuOcState {
    let nvapi_supported = is_nvapi_supported();
    let power_limits_supported =
        crate::features::gpu_mux::is_supported() && crate::features::cooling::is_supported();
    // Preferences only. A malformed pair must never turn into a maximum OC.
    let (core_offset_mhz, mem_offset_mhz) = store::configured_mhz().unwrap_or((0, 0));
    let apply_on_boot = registry::read_hkcu_flag(H_SUPER_KEY, "GpuOc.ApplyOnBoot").unwrap_or(false);
    let apply_on_game_mode = is_apply_on_game_mode();
    let max_tgp_w = registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.MaxTgpW")
        .map(|v| v.clamp(TGP_MIN_W, TGP_MAX_W))
        .unwrap_or(100);
    let max_temp_c = registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.MaxTempC")
        .map(|v| v.clamp(TEMP_MIN_C, TEMP_MAX_C))
        .unwrap_or(87);
    let cpu_wattage_w = registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.CpuWattW")
        .map(|v| v.clamp(CPU_MIN_W, CPU_MAX_W))
        .unwrap_or(65);
    let fps_limit = registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.FpsLimit").unwrap_or(0);
    let nv_power_mode = registry::read_hkcu_string(H_SUPER_KEY, "GpuOc.NvPowerMode")
        .filter(|s| matches!(s.as_str(), "optimal" | "max"))
        .unwrap_or_else(|| "optimal".to_string());

    GpuOcState {
        nvapi_supported,
        power_limits_supported,
        core_offset_mhz,
        mem_offset_mhz,
        apply_on_boot,
        apply_on_game_mode,
        max_tgp_w,
        max_temp_c,
        cpu_wattage_w,
        fps_limit,
        nv_power_mode,
    }
}

pub fn set_apply_on_boot(enable: bool) {
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "GpuOc.ApplyOnBoot", Some(enable));
    if enable {
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "GpuOc.ApplyOnGameMode", Some(false));
    }
}

pub fn set_apply_on_game_mode(enable: bool) {
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "GpuOc.ApplyOnGameMode", Some(enable));
    if enable {
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "GpuOc.ApplyOnBoot", Some(false));
    }
}

fn valid_mhz(pair: (i32, i32)) -> bool {
    (CORE_MIN_MHZ..=CORE_MAX_MHZ).contains(&pair.0) && (MEM_MIN_MHZ..=MEM_MAX_MHZ).contains(&pair.1)
}

/// Saves clamped preferences without waking or mutating GPU hardware clocks.
pub fn save_clock_offsets(core_mhz: i32, mem_mhz: i32) -> (i32, i32) {
    let pair = (
        core_mhz.clamp(CORE_MIN_MHZ, CORE_MAX_MHZ),
        mem_mhz.clamp(MEM_MIN_MHZ, MEM_MAX_MHZ),
    );
    if let Err(e) = store::Guard::acquire().and_then(|_guard| store::save_mhz(pair)) {
        crate::maintenance::logger::warn(&e);
        return store::configured_mhz().unwrap_or((0, 0));
    }
    pair
}

/// Exact signed P0 deltas and the adapter identification used by the driver journal.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, serde::Deserialize)]
pub(crate) struct LiveOffsets {
    pub adapter: [u32; 4],
    pub khz: (i32, i32),
}

pub(crate) fn read_live_offsets_khz() -> Result<LiveOffsets, String> {
    let _guard = store::Guard::acquire()?;
    pstates::with_driver(|driver| {
        Ok(LiveOffsets {
            adapter: driver.identity()?,
            khz: offsets::live(driver)?,
        })
    })
}

pub(crate) fn configured_offsets_khz() -> Result<(i32, i32), String> {
    let _guard = store::Guard::acquire()?;
    let pair = store::configured_mhz().ok_or("Saved GPU offsets unavailable")?;
    Ok((pair.0 * 1000, pair.1 * 1000))
}

/// Compare identity and both offsets while holding the same physical handle.
pub(crate) fn apply_verified_offsets_khz(
    expected: LiveOffsets,
    target: LiveOffsets,
) -> Result<(), String> {
    let mut guard = store::Guard::acquire()?;
    pstates::with_driver(|driver| {
        if driver.identity()? != expected.adapter || expected.adapter != target.adapter {
            return Err("The game profile belongs to another NVIDIA adapter".into());
        }
        offsets::apply(driver, &mut guard, Some(expected.khz), target.khz)
    })
}

/// Repair an interrupted two-domain write before consulting the game session journal.
/// With no pending record this does not load NVAPI or wake the dGPU.
pub(crate) fn recover_pending_offsets() -> Result<(), String> {
    let mut guard = store::Guard::acquire()?;
    if let Some(pending) = guard.load()? {
        pstates::with_driver(|driver| offsets::restore(driver, &mut guard, pending))?;
    }
    Ok(())
}

fn apply_requested_mhz(pair: (i32, i32), persist: bool) -> Result<(), String> {
    if !valid_mhz(pair) {
        return Err("GPU clock request outside supported MHz range".into());
    }
    let mut guard = store::Guard::acquire()?;
    let target = (pair.0 * 1000, pair.1 * 1000);
    pstates::with_driver(|driver| {
        if let Some(pending) = guard.load()? {
            offsets::restore(driver, &mut guard, pending)?;
        }
        offsets::apply(driver, &mut guard, None, target)
    })?;
    if persist {
        store::save_mhz(pair)
            .map_err(|e| format!("GPU offsets applied, preferences not saved: {e}"))?;
    }
    crate::maintenance::logger::info(&format!(
        "Applied GPU offsets {pair:?} MHz (saved={persist})"
    ));
    Ok(())
}

/// Explicit temporary request only. Session release requires a checked baseline.
pub fn apply_clocks_ephemeral(core_mhz: i32, mem_mhz: i32) -> Result<(), String> {
    if (core_mhz, mem_mhz) == (0, 0) {
        return Err("Temporary GPU reset requires verified applied and previous offsets".into());
    }
    apply_requested_mhz((core_mhz, mem_mhz), false)
}

pub fn apply_clocks(core_mhz: i32, mem_mhz: i32) -> Result<(), String> {
    apply_requested_mhz((core_mhz, mem_mhz), true)
}

/// Applies BIOS GPU/CPU power & thermal limits (`03 17 FF <tgp-60> <temp> <cpu_w>`).
pub fn apply_power_limits(
    max_tgp_w: u32,
    max_temp_c: u32,
    cpu_wattage_w: u32,
) -> Result<(), String> {
    let tgp = max_tgp_w.clamp(TGP_MIN_W, TGP_MAX_W);
    let temp = max_temp_c.clamp(TEMP_MIN_C, TEMP_MAX_C);
    let cpu_w = cpu_wattage_w.clamp(CPU_MIN_W, CPU_MAX_W);

    bios::run(bios::command(
        0x03,
        0x17,
        &[0xFF, (tgp - 60) as u8, temp as u8, cpu_w as u8],
    ))
    .map_err(|e| e.to_string())?;

    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "GpuOc.MaxTgpW", Some(tgp));
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "GpuOc.MaxTempC", Some(temp));
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "GpuOc.CpuWattW", Some(cpu_w));
    Ok(())
}

#[repr(C, align(4))]
struct DrsSetting([u8; 0x3020]);

/// Builds `NVDRS_SETTING_V1` (`0x3020` bytes, version `0x00013020`) for a DWORD setting.
fn build_drs_setting_buf(setting_id: u32, value: u32) -> DrsSetting {
    // NVDRS_SETTING_V1 (version = (1 << 16) | 0x3020 = 0x00013020, sizeof = 0x3020 = 12320):
    //   0x0000: version (u32)
    //   0x0004: settingName (2048 * u16 = 4096 bytes)
    //   0x1004: settingId (u32)
    //   0x1008: settingType (u32, 0 = NVDRS_DWORD_TYPE)
    //   0x100C: settingLocation (u32)
    //   0x1010: isCurrentPredefined (u32)
    //   0x1014: isPredefinedValid (u32)
    //   0x1018: predefinedValue union (u32 / NVDRS_BINARY_SETTING = 4100 bytes = 0x1004)
    //   0x201C: currentValue union (u32 / NVDRS_BINARY_SETTING = 4100 bytes = 0x1004)
    let mut setting = [0u8; 0x3020];
    setting[0x0000..0x0004].copy_from_slice(&0x0001_3020u32.to_le_bytes());
    setting[0x1004..0x1008].copy_from_slice(&setting_id.to_le_bytes());
    setting[0x1008..0x100C].copy_from_slice(&0u32.to_le_bytes()); // DWORD
    setting[0x201C..0x2020].copy_from_slice(&value.to_le_bytes());
    DrsSetting(setting)
}

pub fn clamp_fps_limit(fps: u32) -> u32 {
    if fps == 0 {
        0
    } else {
        fps.clamp(20, 1000)
    }
}

pub fn canonical_nv_power_mode(mode: &str) -> (&'static str, u32) {
    match mode {
        "max" => ("max", 1u32),
        _ => ("optimal", 0u32),
    }
}

/// Sets global NVIDIA Max Frame Rate (`FRL_FPS_ID = 0x10835002`, `0` = off).
pub fn set_fps_limit(fps: u32) -> Result<(), String> {
    if !crate::features::gpu_mux::read_status().is_dgpu_active() {
        return Err("Discrete NVIDIA GPU is currently turned off.".into());
    }
    let val = clamp_fps_limit(fps);
    nvapi_drs_set_u32(DRS_FRL_FPS_ID, val)?;
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "GpuOc.FpsLimit", Some(val));
    Ok(())
}

/// Sets global NVIDIA Power Management Mode (`PREFERRED_PSTATE_ID = 0x1057EB71`).
/// `"optimal"` => `0` (Adaptive/Optimal), `"max"` => `1` (Prefer Maximum Performance).
pub fn set_nv_power_mode(mode: &str) -> Result<(), String> {
    if !crate::features::gpu_mux::read_status().is_dgpu_active() {
        return Err("Discrete NVIDIA GPU is currently turned off.".into());
    }
    let (canonical, drs_val) = canonical_nv_power_mode(mode);
    nvapi_drs_set_u32(DRS_PREFERRED_PSTATE_ID, drs_val)?;
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "GpuOc.NvPowerMode", Some(canonical));
    Ok(())
}

/// Applies NVIDIA Power Management Mode temporarily without overwriting `GpuOc.NvPowerMode`.
pub fn set_nv_power_mode_ephemeral(mode: &str) -> Result<(), String> {
    if !crate::features::gpu_mux::read_status().is_dgpu_active() {
        return Err("Discrete NVIDIA GPU is currently turned off.".into());
    }
    let (_, drs_val) = canonical_nv_power_mode(mode);
    nvapi_drs_set_u32(DRS_PREFERRED_PSTATE_ID, drs_val)
}

type DrsHandle = *mut core::ffi::c_void;
type DrsSessionFn = unsafe extern "C" fn(DrsHandle) -> i32;
const DRS_GLOBAL_PROFILE: u32 = 0x617B_FF9F; // NvAPI_DRS_GetCurrentGlobalProfile

fn with_drs_profile<T>(
    profile_api: u32,
    op: impl FnOnce(QueryInterfaceFn, DrsHandle, DrsHandle) -> Result<T, String>,
) -> Result<T, String> {
    type Create = unsafe extern "C" fn(*mut DrsHandle) -> i32;
    type Profile = unsafe extern "C" fn(DrsHandle, *mut DrsHandle) -> i32;

    let out = with_nvapi_session(|session| {
        if !ensure_session_initialized(session) {
            return Some(Err("NVAPI initialization failed".into()));
        }
        let qi = session.qi;
        unsafe {
            let create_ptr = qi(0x0694_D52E); // NvAPI_DRS_CreateSession
            let load_ptr = qi(0x375D_BD6B); // NvAPI_DRS_LoadSettings
            let profile_ptr = qi(profile_api);
            let destroy_ptr = qi(0xDAD9_CFF8); // NvAPI_DRS_DestroySession
            if create_ptr.is_null()
                || load_ptr.is_null()
                || profile_ptr.is_null()
                || destroy_ptr.is_null()
            {
                return Some(Err("NVAPI DRS functions not available".into()));
            }
            let create: Create = std::mem::transmute(create_ptr);
            let load: DrsSessionFn = std::mem::transmute(load_ptr);
            let get_profile: Profile = std::mem::transmute(profile_ptr);
            let destroy: DrsSessionFn = std::mem::transmute(destroy_ptr);

            let mut handle = core::ptr::null_mut();
            let rc = create(&mut handle);
            if rc != 0 || handle.is_null() {
                return Some(Err(format!("NvAPI_DRS_CreateSession failed ({rc})")));
            }

            let result = (|| {
                let rc = load(handle);
                if rc != 0 {
                    return Err(format!("NvAPI_DRS_LoadSettings failed ({rc})"));
                }
                let mut profile = core::ptr::null_mut();
                let rc = get_profile(handle, &mut profile);
                if rc != 0 || profile.is_null() {
                    return Err(format!("NVAPI DRS profile lookup failed ({rc})"));
                }
                op(qi, handle, profile)
            })();
            let _ = destroy(handle);
            Some(result)
        }
    });
    unload_nvapi();
    out.unwrap_or_else(|| Err("nvapi64.dll not available".to_string()))
}

fn write_drs_dword(
    qi: QueryInterfaceFn,
    handle: DrsHandle,
    profile: DrsHandle,
    id: u32,
    value: u32,
) -> Result<(), String> {
    type Set = unsafe extern "C" fn(DrsHandle, DrsHandle, *mut DrsSetting) -> i32;
    unsafe {
        let set_ptr = qi(0x577D_D202); // NvAPI_DRS_SetSetting
        let save_ptr = qi(0xFCBC_7E14); // NvAPI_DRS_SaveSettings
        if set_ptr.is_null() || save_ptr.is_null() {
            return Err("NVAPI DRS write unavailable".into());
        }
        let set: Set = std::mem::transmute(set_ptr);
        let save: DrsSessionFn = std::mem::transmute(save_ptr);
        let rc = set(handle, profile, &mut build_drs_setting_buf(id, value));
        if rc != 0 {
            return Err(format!("NvAPI_DRS_SetSetting failed ({rc})"));
        }
        let rc = save(handle);
        if rc != 0 {
            return Err(format!("NvAPI_DRS_SaveSettings failed ({rc})"));
        }
    }
    Ok(())
}

// Share the global profile so manual writes and Game Mode read/write the same DRS profile.
fn nvapi_drs_set_u32(setting_id: u32, value: u32) -> Result<(), String> {
    let _guard = store::Guard::acquire()?;
    with_drs_profile(DRS_GLOBAL_PROFILE, |qi, handle, profile| {
        write_drs_dword(qi, handle, profile, setting_id, value)
    })
}

// NvApiDriverSettings.h EValues_PREFERRED_PSTATE. NUM_VALUES is not a mode.
fn checked_power_mode(value: u32) -> Result<u32, String> {
    match value {
        0..=5 => Ok(value),
        _ => Err(format!("Unsupported NVIDIA power mode {value}")),
    }
}

fn decode_power_mode(setting: &DrsSetting) -> Result<u32, String> {
    let word = |i: usize| u32::from_le_bytes(setting.0[i..i + 4].try_into().unwrap());
    if word(0) != 0x0001_3020 || word(0x1004) != DRS_PREFERRED_PSTATE_ID || word(0x1008) != 0 {
        return Err("Invalid NVIDIA power mode setting or type".into());
    }
    checked_power_mode(word(0x201C)) // u32CurrentValue, never u32PredefinedValue
}

fn get_power_mode(
    qi: QueryInterfaceFn,
    handle: DrsHandle,
    profile: DrsHandle,
) -> Result<u32, String> {
    type Get = unsafe extern "C" fn(DrsHandle, DrsHandle, u32, *mut DrsSetting) -> i32;
    // Invalid output sentinels prevent a short response from looking like Adaptive (0).
    let mut setting = build_drs_setting_buf(0, u32::MAX);
    let rc = unsafe {
        let ptr = qi(0x73BF_8338); // NvAPI_DRS_GetSetting
        if ptr.is_null() {
            return Err("NvAPI_DRS_GetSetting unavailable".into());
        }
        let get: Get = std::mem::transmute(ptr);
        get(handle, profile, DRS_PREFERRED_PSTATE_ID, &mut setting)
    };
    if rc != 0 {
        return Err(format!("NvAPI_DRS_GetSetting failed ({rc})"));
    }
    decode_power_mode(&setting)
}

fn power_mode_guard() -> Result<store::Guard, String> {
    let guard = store::Guard::acquire()?;
    if !crate::features::gpu_mux::read_status().is_dgpu_active() {
        return Err("Discrete NVIDIA GPU is currently turned off.".into());
    }
    Ok(guard)
}

/// Raw current global DWORD. Unsupported or unreadable settings cannot be taken over.
pub(crate) fn read_live_power_mode() -> Result<u32, String> {
    let _guard = power_mode_guard()?;
    with_drs_profile(DRS_GLOBAL_PROFILE, get_power_mode)
}

/// Preserve the exact mode without changing MagicDeck's saved two-choice preference.
pub(crate) fn set_live_power_mode(expected: u32, value: u32) -> Result<(), String> {
    checked_power_mode(value)?;
    let _guard = power_mode_guard()?;
    with_drs_profile(DRS_GLOBAL_PROFILE, |qi, handle, profile| {
        let current = get_power_mode(qi, handle, profile)?;
        if current != expected {
            return Err("NVIDIA power mode changed before write".into());
        }
        if current == value {
            return Ok(());
        }
        write_drs_dword(qi, handle, profile, DRS_PREFERRED_PSTATE_ID, value)
    })?;
    // Reopen and reload: the session used for SetSetting can still hold staged data.
    if with_drs_profile(DRS_GLOBAL_PROFILE, get_power_mode)? != value {
        return Err("NVIDIA power mode write verification failed".into());
    }
    Ok(())
}

pub fn apply_startup() {
    if !win32::is_elevated() {
        return;
    }
    if let Err(e) = recover_pending_offsets() {
        crate::maintenance::logger::warn(&format!("GPU recovery: {e}"));
        return;
    }
    let st = read_state();
    if st.apply_on_boot
        && !st.apply_on_game_mode
        && st.nvapi_supported
        && (st.core_offset_mhz > 0 || st.mem_offset_mhz > 0)
        && crate::features::gpu_mux::read_status().is_dgpu_active()
    {
        if let Err(e) = apply_clocks(st.core_offset_mhz, st.mem_offset_mhz) {
            crate::maintenance::logger::warn(&format!("GPU startup: {e}"));
        }
    }
}

type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *const core::ffi::c_void;
type NvApiInitFn = unsafe extern "C" fn() -> i32;
type NvApiEnumGpusFn = unsafe extern "C" fn(*mut *mut core::ffi::c_void, *mut u32) -> i32;

struct NvApiSession {
    // All resolved pointers are used only while the session mutex pins this module.
    _lib: win32::LibGuard,
    qi: QueryInterfaceFn,
    initialized: bool,
}

// SAFETY: the module and query function are protected by NVAPI_SESSION's mutex.
unsafe impl Send for NvApiSession {}

static NVAPI_SESSION: std::sync::Mutex<Option<NvApiSession>> = std::sync::Mutex::new(None);

fn with_nvapi_session<R>(f: impl FnOnce(&mut NvApiSession) -> Option<R>) -> Option<R> {
    let mut guard = NVAPI_SESSION.lock().ok()?;
    if guard.is_none() {
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        let hmod = unsafe { LoadLibraryW(windows::core::w!("nvapi64.dll")) }.ok()?;
        let lib = win32::LibGuard(hmod);
        let proc =
            unsafe { GetProcAddress(lib.as_raw(), windows::core::s!("nvapi_QueryInterface")) }?;
        let qi: QueryInterfaceFn = unsafe { std::mem::transmute(proc) };
        *guard = Some(NvApiSession {
            _lib: lib,
            qi,
            initialized: false,
        });
    }
    f(guard.as_mut()?)
}

fn ensure_session_initialized(session: &mut NvApiSession) -> bool {
    if session.initialized {
        return true;
    }
    let init_ptr = unsafe { (session.qi)(0x0150_E828) }; // NvAPI_Initialize
    if init_ptr.is_null() {
        return false;
    }
    let init: NvApiInitFn = unsafe { std::mem::transmute(init_ptr) };
    session.initialized = unsafe { init() } == 0;
    session.initialized
}

fn session_gpu_handle(session: &mut NvApiSession) -> Option<(*mut core::ffi::c_void, u32)> {
    if !ensure_session_initialized(session) {
        return None;
    }
    unsafe {
        let enum_ptr = (session.qi)(0xE5AC_921F); // NvAPI_EnumPhysicalGPUs
        if enum_ptr.is_null() {
            return None;
        }
        let enum_gpus: NvApiEnumGpusFn = std::mem::transmute(enum_ptr);
        let mut handles = [core::ptr::null_mut(); 64];
        let mut count = 0u32;
        if enum_gpus(handles.as_mut_ptr(), &mut count) != 0
            || !(1..=64).contains(&count)
            || handles[0].is_null()
        {
            return None;
        }
        Some((handles[0], count))
    }
}

/// Releases the cached `nvapi64.dll` module handle and clears all derived function pointers.
pub fn unload_nvapi() {
    if let Ok(mut guard) = NVAPI_SESSION.lock() {
        if let Some(mut session) = guard.take() {
            if session.initialized {
                type NvApiUnloadFn = unsafe extern "C" fn() -> i32;
                let unload_ptr = unsafe { (session.qi)(0xD22B_DD7E) }; // NvAPI_Unload
                if !unload_ptr.is_null() {
                    let unload: NvApiUnloadFn = unsafe { std::mem::transmute(unload_ptr) };
                    let _ = unsafe { unload() };
                }
                session.initialized = false;
            }
            drop(session);
        }
    }
}

fn probe_nvapi_gpu_handle() -> bool {
    with_nvapi_session(|session| session_gpu_handle(session).map(|_| ())).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_safe_clamping_ranges() {
        assert_eq!(999i32.clamp(CORE_MIN_MHZ, CORE_MAX_MHZ), 200);
        assert_eq!((-50i32).clamp(CORE_MIN_MHZ, CORE_MAX_MHZ), 0);
        assert_eq!(1000i32.clamp(MEM_MIN_MHZ, MEM_MAX_MHZ), 500);
        assert_eq!(200u32.clamp(TGP_MIN_W, TGP_MAX_W), 115);
        assert_eq!(40u32.clamp(TGP_MIN_W, TGP_MAX_W), 60);
        assert_eq!(95u32.clamp(TEMP_MIN_C, TEMP_MAX_C), 87);
        assert_eq!(250u32.clamp(CPU_MIN_W, CPU_MAX_W), 160);
    }

    #[test]
    fn nvdrs_setting_v1_abi_matches_nvapi_header() {
        let buf = build_drs_setting_buf(DRS_FRL_FPS_ID, 144).0;
        assert_eq!(buf.len(), 0x3020);
        assert_eq!(
            u32::from_le_bytes(buf[0x0000..0x0004].try_into().unwrap()),
            0x0001_3020
        );
        assert_eq!(
            u32::from_le_bytes(buf[0x1004..0x1008].try_into().unwrap()),
            DRS_FRL_FPS_ID
        );
        assert_eq!(
            u32::from_le_bytes(buf[0x1008..0x100C].try_into().unwrap()),
            0
        ); // NVDRS_DWORD_TYPE
        assert_eq!(
            u32::from_le_bytes(buf[0x201C..0x2020].try_into().unwrap()),
            144
        );
        // Old broken offset 0x101C must stay zeroed
        assert_eq!(
            u32::from_le_bytes(buf[0x101C..0x1020].try_into().unwrap()),
            0
        );
    }

    #[test]
    fn drs_reads_current_global_dword_and_retains_all_known_modes() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static RAW: AtomicU32 = AtomicU32::new(5);

        unsafe extern "C" fn get(
            _: DrsHandle,
            _: DrsHandle,
            id: u32,
            setting: *mut DrsSetting,
        ) -> i32 {
            if id != 0x1057_EB71 || unsafe { (*setting).0[2] } != 1 {
                return -1;
            }
            let mut result = build_drs_setting_buf(id, RAW.load(Ordering::SeqCst));
            result.0[0x1018..0x101C].copy_from_slice(&1u32.to_le_bytes());
            unsafe { *setting = result };
            0
        }
        unsafe extern "C" fn set(_: DrsHandle, _: DrsHandle, setting: *mut DrsSetting) -> i32 {
            let Ok(value) = decode_power_mode(unsafe { &*setting }) else {
                return -1;
            };
            RAW.store(value, Ordering::SeqCst);
            0
        }
        unsafe extern "C" fn save(_: DrsHandle) -> i32 {
            0
        }
        unsafe extern "C" fn query(id: u32) -> *const core::ffi::c_void {
            match id {
                0x73BF_8338 => get as *const core::ffi::c_void,
                0x577D_D202 => set as *const core::ffi::c_void,
                0xFCBC_7E14 => save as *const core::ffi::c_void,
                _ => core::ptr::null(),
            }
        }

        let h = core::ptr::null_mut();
        assert_eq!(get_power_mode(query, h, h).unwrap(), 5);
        for value in 0..=5 {
            write_drs_dword(query, h, h, DRS_PREFERRED_PSTATE_ID, value).unwrap();
            assert_eq!(get_power_mode(query, h, h).unwrap(), value);
        }
    }

    #[test]
    fn drs_rejects_missing_invalid_or_unsupported_power_settings() {
        unsafe extern "C" fn missing(_: u32) -> *const core::ffi::c_void {
            core::ptr::null()
        }
        assert!(get_power_mode(missing, core::ptr::null_mut(), core::ptr::null_mut()).is_err());
        for bad in [6, 8, u32::MAX] {
            assert!(checked_power_mode(bad).is_err());
            assert!(
                decode_power_mode(&build_drs_setting_buf(DRS_PREFERRED_PSTATE_ID, bad)).is_err()
            );
        }
        for index in [0, 0x1004, 0x1008] {
            let mut setting = build_drs_setting_buf(DRS_PREFERRED_PSTATE_ID, 0);
            setting.0[index] ^= 1;
            assert!(decode_power_mode(&setting).is_err());
        }
    }

    #[test]
    fn clamps_fps_limit_and_maps_power_mode() {
        assert_eq!(clamp_fps_limit(0), 0);
        assert_eq!(clamp_fps_limit(5), 20);
        assert_eq!(clamp_fps_limit(144), 144);
        assert_eq!(clamp_fps_limit(5000), 1000);

        assert_eq!(canonical_nv_power_mode("max"), ("max", 1));
        assert_eq!(canonical_nv_power_mode("optimal"), ("optimal", 0));
        assert_eq!(canonical_nv_power_mode("unknown"), ("optimal", 0));

        // FPS_LIMIT_CHOICES must be sorted ascending starting with 0 (Off)
        assert_eq!(FPS_LIMIT_CHOICES.first(), Some(&0));
        for w in FPS_LIMIT_CHOICES.windows(2) {
            assert!(w[1] > w[0]);
        }
    }
}
