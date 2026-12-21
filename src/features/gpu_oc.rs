use crate::hardware::bios;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;
use serde::Serialize;
use std::sync::OnceLock;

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
        probe_nvapi_gpu_handle()
    })
}

pub fn read_state() -> GpuOcState {
    let nvapi_supported = is_nvapi_supported();
    let power_limits_supported =
        crate::features::gpu_mux::is_supported() && crate::features::cooling::is_supported();
    let core_offset_mhz = registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.CoreMhz")
        .map(|v| (v as i32).clamp(CORE_MIN_MHZ, CORE_MAX_MHZ))
        .unwrap_or(0);
    let mem_offset_mhz = registry::read_hkcu_dword(H_SUPER_KEY, "GpuOc.MemMhz")
        .map(|v| (v as i32).clamp(MEM_MIN_MHZ, MEM_MAX_MHZ))
        .unwrap_or(0);
    let apply_on_boot =
        registry::read_hkcu_flag(H_SUPER_KEY, "GpuOc.ApplyOnBoot").unwrap_or(false);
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
        max_tgp_w,
        max_temp_c,
        cpu_wattage_w,
        fps_limit,
        nv_power_mode,
    }
}

pub fn set_apply_on_boot(enable: bool) {
    let _ = registry::write_hkcu_flag(H_SUPER_KEY, "GpuOc.ApplyOnBoot", Some(enable));
}

pub fn apply_clocks(core_mhz: i32, mem_mhz: i32) -> Result<(), String> {
    if !crate::features::gpu_mux::read_status().is_dgpu_active() {
        return Err("Discrete NVIDIA GPU is currently turned off.".into());
    }
    let core = core_mhz.clamp(CORE_MIN_MHZ, CORE_MAX_MHZ);
    let mem = mem_mhz.clamp(MEM_MIN_MHZ, MEM_MAX_MHZ);
    // Always write both domains to NVAPI so re-applying after driver reset or wake takes effect.
    nvapi_set_pstate20_delta(0, core * 1000)?;
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "GpuOc.CoreMhz", Some(core as u32));
    nvapi_set_pstate20_delta(4, mem * 1000)?;
    let _ = registry::write_hkcu_dword(H_SUPER_KEY, "GpuOc.MemMhz", Some(mem as u32));
    crate::maintenance::logger::info(&format!(
        "Applied GPU OC clocks: core=+{core} MHz, mem=+{mem} MHz"
    ));
    Ok(())
}

/// Applies BIOS GPU/CPU power & thermal limits (`03 17 FF <tgp-60> <temp> <cpu_w>`).
pub fn apply_power_limits(max_tgp_w: u32, max_temp_c: u32, cpu_wattage_w: u32) -> Result<(), String> {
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

/// Builds `NVDRS_SETTING_V1` (`0x3020` bytes, version `0x00013020`) for a DWORD setting.
pub(crate) fn build_drs_setting_buf(setting_id: u32, value: u32) -> Vec<u8> {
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
    let mut setting = vec![0u8; 0x3020];
    setting[0x0000..0x0004].copy_from_slice(&0x0001_3020u32.to_le_bytes());
    setting[0x1004..0x1008].copy_from_slice(&setting_id.to_le_bytes());
    setting[0x1008..0x100C].copy_from_slice(&0u32.to_le_bytes()); // DWORD
    setting[0x201C..0x2020].copy_from_slice(&value.to_le_bytes());
    setting
}

/// Builds `NV_GPU_PERF_PSTATES20_INFO_V2` (`0x1CF8` bytes, version `0x00031CF8`).
pub(crate) fn build_pstate20_buf(domain_id: u32, delta_khz: i32) -> Vec<u8> {
    let mut buf = vec![0u8; 0x1CF8];
    buf[0..4].copy_from_slice(&0x0003_1CF8u32.to_le_bytes()); // version
    buf[8..12].copy_from_slice(&1u32.to_le_bytes()); // numPstates = 1
    buf[12..16].copy_from_slice(&1u32.to_le_bytes()); // numClocks = 1
    buf[28..32].copy_from_slice(&domain_id.to_le_bytes()); // domainId (0 = Core, 4 = Memory)
    buf[40..44].copy_from_slice(&delta_khz.to_le_bytes()); // freqDelta_kHz.value
    buf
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

/// Sets a DWORD setting on the NVIDIA DRS Base Profile via `nvapi64.dll`.
fn nvapi_drs_set_u32(setting_id: u32, value: u32) -> Result<(), String> {
    type DrsCreateSessionFn = unsafe extern "C" fn(*mut *mut core::ffi::c_void) -> i32;
    type DrsSessionFn = unsafe extern "C" fn(*mut core::ffi::c_void) -> i32;
    type DrsGetBaseProfileFn =
        unsafe extern "C" fn(*mut core::ffi::c_void, *mut *mut core::ffi::c_void) -> i32;
    type DrsSetSettingFn =
        unsafe extern "C" fn(*mut core::ffi::c_void, *mut core::ffi::c_void, *const u8) -> i32;

    let out = with_nvapi_session(|session| {
        let qi = session.qi;
        unsafe {
            let init_ptr = qi(0x0150_E828);
            let create_ptr = qi(0x0694_D52E); // NvAPI_DRS_CreateSession
            let load_ptr = qi(0x375D_BD6B); // NvAPI_DRS_LoadSettings
            let base_ptr = qi(0xDA84_66A0); // NvAPI_DRS_GetBaseProfile
            let set_ptr = qi(0x577D_D202); // NvAPI_DRS_SetSetting
            let save_ptr = qi(0xFCBC_7E14); // NvAPI_DRS_SaveSettings
            let destroy_ptr = qi(0xDAD9_CFF8); // NvAPI_DRS_DestroySession
            if init_ptr.is_null()
                || create_ptr.is_null()
                || load_ptr.is_null()
                || base_ptr.is_null()
                || set_ptr.is_null()
                || save_ptr.is_null()
                || destroy_ptr.is_null()
            {
                return Some(Err("NVAPI DRS functions not available".into()));
            }
            let init: NvApiInitFn = std::mem::transmute(init_ptr);
            let _ = init();

            let create: DrsCreateSessionFn = std::mem::transmute(create_ptr);
            let load: DrsSessionFn = std::mem::transmute(load_ptr);
            let get_base: DrsGetBaseProfileFn = std::mem::transmute(base_ptr);
            let set_setting: DrsSetSettingFn = std::mem::transmute(set_ptr);
            let save: DrsSessionFn = std::mem::transmute(save_ptr);
            let destroy: DrsSessionFn = std::mem::transmute(destroy_ptr);

            let mut session_ptr: *mut core::ffi::c_void = core::ptr::null_mut();
            let rc = create(&mut session_ptr);
            if rc != 0 || session_ptr.is_null() {
                return Some(Err(format!("NvAPI_DRS_CreateSession failed ({rc})")));
            }

            let res = (|| -> Result<(), String> {
                let rc = load(session_ptr);
                if rc != 0 {
                    return Err(format!("NvAPI_DRS_LoadSettings failed ({rc})"));
                }
                let mut profile: *mut core::ffi::c_void = core::ptr::null_mut();
                let rc = get_base(session_ptr, &mut profile);
                if rc != 0 || profile.is_null() {
                    return Err(format!("NvAPI_DRS_GetBaseProfile failed ({rc})"));
                }

                let setting = build_drs_setting_buf(setting_id, value);
                let rc = set_setting(session_ptr, profile, setting.as_ptr());
                if rc != 0 {
                    return Err(format!("NvAPI_DRS_SetSetting failed ({rc})"));
                }
                let rc = save(session_ptr);
                if rc != 0 {
                    return Err(format!("NvAPI_DRS_SaveSettings failed ({rc})"));
                }
                Ok(())
            })();

            let _ = destroy(session_ptr);
            Some(res)
        }
    });
    out.unwrap_or_else(|| Err("nvapi64.dll not available".to_string()))
}

pub fn apply_startup() {
    if !win32::is_elevated() {
        return;
    }
    let st = read_state();
    if st.apply_on_boot
        && st.nvapi_supported
        && (st.core_offset_mhz > 0 || st.mem_offset_mhz > 0)
        && crate::features::gpu_mux::read_status().is_dgpu_active()
    {
        let _ = apply_clocks(st.core_offset_mhz, st.mem_offset_mhz);
    }
}

type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *const core::ffi::c_void;
type NvApiInitFn = unsafe extern "C" fn() -> i32;
type NvApiEnumGpusFn = unsafe extern "C" fn(*mut *mut core::ffi::c_void, *mut u32) -> i32;
type NvApiSetPstates20Fn = unsafe extern "C" fn(*mut core::ffi::c_void, *const u8) -> i32;

struct NvApiSession {
    // `_lib` MUST outlive all resolved NVAPI function pointers and GPU handle in this struct.
    _lib: win32::LibGuard,
    qi: QueryInterfaceFn,
    initialized: bool,
    gpu_handle: Option<usize>,
    set_pstate20: Option<NvApiSetPstates20Fn>,
}

// SAFETY: `HMODULE` and NVAPI function pointers/GPU handle are protected by `NVAPI_SESSION`'s mutex
// and remain valid until `_lib` is dropped (after clearing all cached pointers).
unsafe impl Send for NvApiSession {}

static NVAPI_SESSION: std::sync::Mutex<Option<NvApiSession>> = std::sync::Mutex::new(None);

fn with_nvapi_session<R>(f: impl FnOnce(&mut NvApiSession) -> Option<R>) -> Option<R> {
    let mut guard = NVAPI_SESSION.lock().ok()?;
    if guard.is_none() {
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        let hmod = unsafe { LoadLibraryW(windows::core::w!("nvapi64.dll")) }.ok()?;
        let lib = win32::LibGuard(hmod);
        let proc = unsafe { GetProcAddress(lib.as_raw(), windows::core::s!("nvapi_QueryInterface")) }?;
        let qi: QueryInterfaceFn = unsafe { std::mem::transmute(proc) };
        *guard = Some(NvApiSession {
            _lib: lib,
            qi,
            initialized: false,
            gpu_handle: None,
            set_pstate20: None,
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

fn session_gpu_handle(session: &mut NvApiSession) -> Option<*mut core::ffi::c_void> {
    if !ensure_session_initialized(session) {
        return None;
    }
    if let Some(addr) = session.gpu_handle {
        return Some(addr as *mut core::ffi::c_void);
    }
    unsafe {
        let enum_ptr = (session.qi)(0xE5AC_921F); // NvAPI_EnumPhysicalGPUs
        if enum_ptr.is_null() {
            return None;
        }
        let enum_gpus: NvApiEnumGpusFn = std::mem::transmute(enum_ptr);
        let mut handles = [core::ptr::null_mut(); 64];
        let mut count = 0u32;
        if enum_gpus(handles.as_mut_ptr(), &mut count) != 0 || count == 0 {
            return None;
        }
        session.gpu_handle = Some(handles[0] as usize);
        Some(handles[0])
    }
}

/// Releases the cached `nvapi64.dll` module handle and clears all derived function pointers.
pub fn unload_nvapi() {
    if let Ok(mut guard) = NVAPI_SESSION.lock() {
        *guard = None;
    }
}

fn probe_nvapi_gpu_handle() -> bool {
    with_nvapi_session(|session| session_gpu_handle(session).map(|_| ())).is_some()
}

/// Calls `NvAPI_GPU_SetPstates20` (`0x0F4DAE6B`) with `NV_GPU_PERF_PSTATES20_INFO_V2` (`0x00031CF8`).
/// `domain_id`: `0` = Graphics/Core, `4` = Memory/VRAM.
fn nvapi_set_pstate20_delta(domain_id: u32, delta_khz: i32) -> Result<(), String> {
    let buf = build_pstate20_buf(domain_id, delta_khz);
    let out = with_nvapi_session(|session| {
        let gpu = match session_gpu_handle(session) {
            Some(g) => g,
            None => return Some(Err("No active NVIDIA GPU found".to_string())),
        };
        if session.set_pstate20.is_none() {
            let p = unsafe { (session.qi)(0x0F4D_AE6B) }; // NvAPI_GPU_SetPstates20
            if p.is_null() {
                return Some(Err("NvAPI_GPU_SetPstates20 not exported".into()));
            }
            session.set_pstate20 = Some(unsafe { std::mem::transmute::<_, NvApiSetPstates20Fn>(p) });
        }
        let set_fn = session.set_pstate20?;
        let rc = unsafe { set_fn(gpu, buf.as_ptr()) };
        if rc != 0 {
            session.gpu_handle = None;
            crate::maintenance::logger::warn(&format!(
                "NvAPI_GPU_SetPstates20(domain={domain_id}, delta_khz={delta_khz}) failed (code {rc})"
            ));
            return Some(Err(format!("NvAPI_GPU_SetPstates20 failed (code {rc})")));
        }
        Some(Ok(()))
    });
    out.unwrap_or_else(|| Err("nvapi64.dll not available".to_string()))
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
        let buf = build_drs_setting_buf(DRS_FRL_FPS_ID, 144);
        assert_eq!(buf.len(), 0x3020);
        assert_eq!(u32::from_le_bytes(buf[0x0000..0x0004].try_into().unwrap()), 0x0001_3020);
        assert_eq!(u32::from_le_bytes(buf[0x1004..0x1008].try_into().unwrap()), DRS_FRL_FPS_ID);
        assert_eq!(u32::from_le_bytes(buf[0x1008..0x100C].try_into().unwrap()), 0); // NVDRS_DWORD_TYPE
        assert_eq!(u32::from_le_bytes(buf[0x201C..0x2020].try_into().unwrap()), 144);
        // Old broken offset 0x101C must stay zeroed
        assert_eq!(u32::from_le_bytes(buf[0x101C..0x1020].try_into().unwrap()), 0);
    }

    #[test]
    fn pstate20_v2_abi_matches_hnsdk() {
        let buf = build_pstate20_buf(4, 250_000);
        assert_eq!(buf.len(), 0x1CF8);
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 0x0003_1CF8);
        assert_eq!(u32::from_le_bytes(buf[8..12].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(buf[12..16].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(buf[28..32].try_into().unwrap()), 4);
        assert_eq!(i32::from_le_bytes(buf[40..44].try_into().unwrap()), 250_000);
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
