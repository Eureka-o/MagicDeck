use crate::hardware::bios;
use crate::native::registry::{self, H_SUPER_KEY};
use crate::native::win32;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;

const MN_DEVICE_PATH: &str = r"\\.\MNDevice";
const IOCTL_MN_GPU: u32 = 0x8000_2000;

pub const BIOS_DISCRETE: u8 = 0x01;
pub const BIOS_HYBRID: u8 = 0x03;

pub const GPU_OP_UNPLUG: u8 = 0x00; // iGPU-only (hot-unplug dGPU)
pub const GPU_OP_PLUGIN: u8 = 0x01; // Hybrid (hot-plug dGPU)

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuMuxStatus {
    pub supported: bool,
    pub bios_setup: Option<u8>,
    pub runtime_state: Option<u8>,
    pub chosen_mode: String,
    pub effective_mode: String,
}

impl GpuMuxStatus {
    pub fn is_dgpu_active(&self) -> bool {
        self.runtime_state != Some(0)
    }
}

fn mn_ioctl(cmd: [u8; 4]) -> Result<[u8; 4], String> {
    let wpath: Vec<u16> = MN_DEVICE_PATH.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wpath.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    }
    .map_err(|e| format!("MNDevice open failed: {e}"))?;

    if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
        return Err("MNDevice invalid handle".into());
    }

    let in_buf: [u8; 8] = [0x01, 0x00, 0x00, 0x00, cmd[0], cmd[1], cmd[2], cmd[3]];
    let mut out_buf: [u8; 4] = [0u8; 4];
    let mut returned: u32 = 0;

    let res = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_MN_GPU,
            Some(in_buf.as_ptr() as *const _),
            in_buf.len() as u32,
            Some(out_buf.as_mut_ptr() as *mut _),
            out_buf.len() as u32,
            Some(&mut returned),
            None,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.map_err(|e| format!("MNDevice IOCTL failed: {e}"))?;
    if out_buf[0] != 0 {
        return Err(format!("MNDevice returned status {}", out_buf[0]));
    }
    Ok(out_buf)
}

fn send_gpu_cmd(cmd: [u8; 4]) -> Result<u8, String> {
    if let Ok(out) = mn_ioctl(cmd) {
        return Ok(out[1]);
    }
    // Fallback to HONOR BIOS WMI command interface
    let reply =
        bios::run(bios::command(cmd[0], cmd[1], &[cmd[2], cmd[3]])).map_err(|e| e.to_string())?;
    bios::byte(&reply, 1).ok_or_else(|| "Empty BIOS GPU reply".into())
}

pub fn read_bios_setup() -> Option<u8> {
    send_gpu_cmd([0x06, 0x2B, 0x00, 0x00])
        .ok()
        .filter(|&v| v == BIOS_DISCRETE || v == BIOS_HYBRID)
}

pub fn read_runtime_state() -> Option<u8> {
    send_gpu_cmd([0x06, 0x2A, 0x00, 0x00]).ok()
}

static MUX_OP_LOCK: Mutex<()> = Mutex::new(());
static MUX_OP_GEN: AtomicU64 = AtomicU64::new(0);

fn send_gpu_power_cmd(op: u8) -> Result<u8, String> {
    if op == GPU_OP_UNPLUG {
        crate::features::gpu_oc::unload_nvapi();
    }
    win32::suspend_nvml();
    let res = send_gpu_cmd([0x06, 0x29, 0xAA, op]);
    if res.is_err() && read_runtime_state() != Some(0) {
        win32::resume_nvml();
    }
    res
}

pub fn is_supported() -> bool {
    static SUPPORTED: Mutex<Option<bool>> = Mutex::new(None);
    if !win32::is_elevated() {
        // Check cached probe result if previously verified elevated
        return registry::read_hkcu_flag(H_SUPER_KEY, "Gpu.MuxSupported").unwrap_or(false);
    }
    if let Ok(g) = SUPPORTED.lock() {
        if let Some(cached) = *g {
            return cached;
        }
    }
    let probed = match mn_ioctl([0x06, 0x2B, 0x00, 0x00]) {
        Ok(out) => Some(out[1] == BIOS_DISCRETE || out[1] == BIOS_HYBRID),
        Err(_) => match bios::run(bios::command(0x06, 0x2B, &[0x00, 0x00])) {
            Ok(reply) => bios::byte(&reply, 1).map(|v| v == BIOS_DISCRETE || v == BIOS_HYBRID),
            Err(bios::BiosError::Refused(_, _)) => Some(false),
            Err(_) => None,
        },
    };
    if let Some(ok) = probed {
        if let Ok(mut g) = SUPPORTED.lock() {
            *g = Some(ok);
        }
        let _ = registry::write_hkcu_flag(H_SUPER_KEY, "Gpu.MuxSupported", Some(ok));
        ok
    } else {
        // Do not cache or overwrite persisted support on transient WMI errors.
        registry::read_hkcu_flag(H_SUPER_KEY, "Gpu.MuxSupported").unwrap_or(false)
    }
}

pub fn saved_mode() -> String {
    registry::read_hkcu_string(H_SUPER_KEY, "Gpu.Mode")
        .filter(|m| matches!(m.as_str(), "Hybrid" | "Smart" | "Integrated" | "Discrete"))
        .unwrap_or_else(|| "Hybrid".to_string())
}

static CACHED_HW: Mutex<Option<(Option<u8>, Option<u8>, Instant)>> = Mutex::new(None);

fn invalidate_hw_cache() {
    if let Ok(mut g) = CACHED_HW.lock() {
        *g = None;
    }
}

pub fn read_status() -> GpuMuxStatus {
    if !is_supported() {
        return GpuMuxStatus {
            supported: false,
            bios_setup: None,
            runtime_state: None,
            chosen_mode: "Hybrid".into(),
            effective_mode: "Hybrid".into(),
        };
    }

    let (bios_setup, runtime_state) = if win32::is_elevated() {
        let cached = CACHED_HW
            .lock()
            .ok()
            .and_then(|g| g.filter(|(_, _, at)| at.elapsed() < Duration::from_secs(10)));
        if let Some((b, r, _)) = cached {
            (b, r)
        } else {
            let b = read_bios_setup();
            let r = read_runtime_state();
            if let Ok(mut g) = CACHED_HW.lock() {
                *g = Some((b, r, Instant::now()));
            }
            (b, r)
        }
    } else {
        (None, None)
    };
    if runtime_state == Some(0) {
        win32::suspend_nvml();
    }
    let chosen = saved_mode();
    let effective = match (bios_setup, runtime_state, chosen.as_str()) {
        (Some(BIOS_DISCRETE), _, _) => "Discrete".to_string(),
        (_, _, "Smart") => "Smart".to_string(),
        (Some(BIOS_HYBRID), Some(0), _) => "Integrated".to_string(),
        (Some(BIOS_HYBRID), Some(_), _) => "Hybrid".to_string(),
        _ => chosen.clone(),
    };

    GpuMuxStatus {
        supported: true,
        bios_setup,
        runtime_state,
        chosen_mode: chosen,
        effective_mode: effective,
    }
}

pub fn check_hdmi_dgpu_in_use() -> Option<&'static str> {
    if let Ok(hdmi) = send_gpu_cmd([0x06, 0x3E, 0x00, 0x00]) {
        if hdmi == 2 {
            return Some("外接显示器正在使用独显，请先断开 HDMI 连接");
        }
    }
    if let Some(plugged) =
        registry::read_hkcu_dword(r"Software\HONOR\PCManager\Performance", "HdmiPlugIn")
    {
        if plugged > 0 {
            return Some("外接显示器正在使用独显，请先断开 HDMI 连接");
        }
    }
    None
}

fn wait_for_runtime_state(expected: u8, max_wait_ms: u64) -> Option<u8> {
    let steps = (max_wait_ms / 250).max(1);
    let mut last = None;
    for _ in 0..steps {
        std::thread::sleep(Duration::from_millis(250));
        last = read_runtime_state();
        if last == Some(expected) {
            return last;
        }
    }
    last
}

/// Applies the requested GPU mode ("Hybrid" | "Smart" | "Integrated" | "Discrete").
/// Returns `Ok(true)` if a reboot is required to complete the BIOS MUX switch,
/// or `Ok(false)` if applied immediately without reboot.
pub fn apply_mode(mode: &str) -> Result<bool, String> {
    let canonical = match mode.to_ascii_lowercase().as_str() {
        "hybrid" | "dual" | "mshybrid" => "Hybrid",
        "smart" | "auto" => "Smart",
        "integrated" | "igpu" | "uma" => "Integrated",
        "discrete" | "dgpu" => "Discrete",
        _ => return Err(format!("Unknown GPU mode: {mode}")),
    };

    let my_gen = MUX_OP_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    let _op_lock = MUX_OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _transition = crate::features::power_tuning::acquire_power_transition_lock()?;

    let cur_bios =
        read_bios_setup().ok_or_else(|| "无法读取 BIOS 显卡模式，请稍后重试".to_string())?;
    let mut needs_reboot = false;
    let mut confirmed_runtime: Option<u8> = None;

    match canonical {
        "Discrete" => {
            if cur_bios != BIOS_DISCRETE {
                let _ = send_gpu_cmd([0x06, 0x3A, BIOS_DISCRETE, 0x00])?;
                needs_reboot = true;
                crate::maintenance::logger::info(&format!(
                    "GPU mode changed BIOS setup {cur_bios:#04x} -> Discrete (reboot required)"
                ));
            }
        }
        "Hybrid" => {
            if cur_bios != BIOS_HYBRID {
                let _ = send_gpu_cmd([0x06, 0x3A, BIOS_HYBRID, 0x00])?;
                needs_reboot = true;
                crate::maintenance::logger::info(&format!(
                    "GPU mode changed BIOS setup {cur_bios:#04x} -> Hybrid (reboot required)"
                ));
            } else if read_runtime_state() == Some(0) {
                let _ = send_gpu_power_cmd(GPU_OP_PLUGIN)?;
                let observed = wait_for_runtime_state(1, 4500);
                if observed != Some(1) {
                    if observed != Some(0) {
                        win32::resume_nvml();
                    }
                    invalidate_hw_cache();
                    return Err("等待独显恢复超时，请稍后重试".into());
                }
                confirmed_runtime = Some(1);
                crate::maintenance::logger::info("GPU mode Hybrid plugged dGPU in (runtime -> 1)");
                std::thread::sleep(Duration::from_millis(800));
                win32::resume_nvml();
            } else {
                confirmed_runtime = Some(1);
                win32::resume_nvml();
            }
        }
        "Integrated" => {
            if let Some(reason) = check_hdmi_dgpu_in_use() {
                return Err(reason.into());
            }
            if cur_bios != BIOS_HYBRID {
                let _ = send_gpu_cmd([0x06, 0x3A, BIOS_HYBRID, 0x00])?;
                needs_reboot = true;
                crate::maintenance::logger::info(&format!(
                    "GPU mode changed BIOS setup {cur_bios:#04x} -> Hybrid/Integrated (reboot required)"
                ));
            } else if read_runtime_state() != Some(0) {
                // Must unload NVAPI and shut down NVML BEFORE unplugging dGPU so neither AVs on stale handle.
                let _ = send_gpu_power_cmd(GPU_OP_UNPLUG)?;
                let observed = wait_for_runtime_state(0, 4500);
                if observed != Some(0) {
                    win32::resume_nvml();
                    invalidate_hw_cache();
                    return Err("等待独显关闭超时，请稍后重试".into());
                }
                confirmed_runtime = Some(0);
                crate::maintenance::logger::info(
                    "GPU mode Integrated unplugged dGPU (runtime -> 0)",
                );
            } else {
                confirmed_runtime = Some(0);
                win32::suspend_nvml();
            }
        }
        "Smart" => {
            if cur_bios != BIOS_HYBRID {
                let _ = send_gpu_cmd([0x06, 0x3A, BIOS_HYBRID, 0x00])?;
                needs_reboot = true;
                crate::maintenance::logger::info(&format!(
                    "GPU mode changed BIOS setup {cur_bios:#04x} -> Hybrid/Smart (reboot required)"
                ));
            } else {
                let plugged = win32::get_power_state().plugged_in;
                if !plugged {
                    if let Some(reason) = check_hdmi_dgpu_in_use() {
                        crate::maintenance::logger::info(&format!(
                            "Deferring Smart GPU dGPU unplug: {reason}"
                        ));
                        let _ = registry::write_hkcu_string(H_SUPER_KEY, "Gpu.Mode", Some(canonical));
                        invalidate_hw_cache();
                        return Ok(false);
                    }
                }
                let op = if plugged {
                    GPU_OP_PLUGIN
                } else {
                    GPU_OP_UNPLUG
                };
                let _ = send_gpu_power_cmd(op)?;
                let expected = if plugged { 1 } else { 0 };
                let observed = wait_for_runtime_state(expected, 4500);
                if observed != Some(expected) {
                    if observed != Some(0) {
                        win32::resume_nvml();
                    }
                    invalidate_hw_cache();
                    return Err("等待显卡模式切换超时，请稍后重试".into());
                }
                confirmed_runtime = Some(expected);
                crate::maintenance::logger::info(&format!(
                    "GPU mode Smart applied (plugged_in={plugged}, runtime -> {expected})"
                ));
                if plugged {
                    std::thread::sleep(Duration::from_millis(800));
                    win32::resume_nvml();
                    if MUX_OP_GEN.load(Ordering::Acquire) == my_gen
                        && crate::features::power_tuning::confirmed_power_source() == Some(true)
                        && !crate::features::app_profiles::protect_game_settings()
                    {
                        let _ = crate::features::power_tuning::apply_refresh_for_power_source(true);
                    }
                } else {
                    // Let Hybrid -> iGPU-only display topology settle before reconciling DC refresh.
                    std::thread::sleep(Duration::from_millis(600));
                    if MUX_OP_GEN.load(Ordering::Acquire) == my_gen
                        && !win32::get_power_state().plugged_in
                        && !crate::features::app_profiles::protect_game_settings()
                    {
                        let _ = crate::features::power_tuning::apply_refresh_for_power_source(false);
                    }
                }
            }
        }
        _ => {}
    }

    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Gpu.Mode", Some(canonical));
    if let Some(rt) = confirmed_runtime {
        if let Ok(mut g) = CACHED_HW.lock() {
            *g = Some((Some(cur_bios), Some(rt), Instant::now()));
        }
    } else {
        invalidate_hw_cache();
    }
    Ok(needs_reboot)
}

static PENDING_POWER_MUX: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn should_defer_power_mux(plugged_in: bool, protect_game: bool) -> bool {
    if !plugged_in && protect_game {
        PENDING_POWER_MUX.store(true, std::sync::atomic::Ordering::SeqCst);
        return true;
    }
    if plugged_in {
        PENDING_POWER_MUX.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    false
}

pub fn note_deferred_power_unplug() {
    if !is_supported() || saved_mode() != "Smart" {
        return;
    }
    MUX_OP_GEN.fetch_add(1, Ordering::SeqCst);
    if !PENDING_POWER_MUX.swap(true, Ordering::SeqCst) {
        crate::maintenance::logger::info(
            "Deferring Smart GPU dGPU unplug while Game Mode is active",
        );
    }
}

fn sync_smart_gpu_locked(
    my_gen: u64,
    plugin_settle_ms: u64,
    reconcile_ac_refresh: bool,
    context: &str,
) -> bool {
    let _op_lock = MUX_OP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(_transition) = crate::features::power_tuning::acquire_power_transition_lock() else {
        crate::maintenance::logger::warn(
            "Could not acquire power transition lock for Smart GPU synchronization",
        );
        return false;
    };
    if MUX_OP_GEN.load(Ordering::Acquire) != my_gen
        || saved_mode() != "Smart"
        || read_bios_setup() != Some(BIOS_HYBRID)
    {
        return false;
    }
    let live_plugged = win32::get_power_state().plugged_in;
    if should_defer_power_mux(
        live_plugged,
        crate::features::app_profiles::protect_game_settings(),
    ) {
        crate::maintenance::logger::info(
            "Deferring Smart GPU dGPU unplug while Game Mode is active",
        );
        return false;
    }
    let expected = if live_plugged { 1u8 } else { 0u8 };
    let cur_rt = read_runtime_state();
    if cur_rt == Some(expected) {
        if let Ok(mut g) = CACHED_HW.lock() {
            *g = Some((Some(BIOS_HYBRID), Some(expected), Instant::now()));
        }
        if expected == 0 {
            win32::suspend_nvml();
        } else {
            win32::resume_nvml();
        }
        crate::maintenance::logger::info(&format!(
            "Smart GPU {context} already aligned (plugged_in={live_plugged}, runtime={expected})"
        ));
        return false;
    }
    if !live_plugged {
        if let Some(reason) = check_hdmi_dgpu_in_use() {
            crate::maintenance::logger::info(&format!(
                "Deferring Smart GPU dGPU unplug: {reason}"
            ));
            return false;
        }
    }
    let op = if live_plugged {
        GPU_OP_PLUGIN
    } else {
        GPU_OP_UNPLUG
    };
    if let Err(err) = send_gpu_power_cmd(op) {
        invalidate_hw_cache();
        crate::maintenance::logger::warn(&format!(
            "Smart GPU {context} command failed (plugged_in={live_plugged}, expected={expected}): {err}"
        ));
        return false;
    }
    let observed = wait_for_runtime_state(expected, 4500);
    if observed == Some(expected) {
        if let Ok(mut g) = CACHED_HW.lock() {
            *g = Some((Some(BIOS_HYBRID), Some(expected), Instant::now()));
        }
        crate::maintenance::logger::info(&format!(
            "Smart GPU {context} transitioned (plugged_in={live_plugged}, runtime={cur_rt:?} -> {expected})"
        ));
        if live_plugged {
            std::thread::sleep(Duration::from_millis(plugin_settle_ms));
            if MUX_OP_GEN.load(Ordering::Acquire) == my_gen {
                win32::resume_nvml();
                if reconcile_ac_refresh
                    && win32::get_power_state().plugged_in
                    && !crate::features::app_profiles::protect_game_settings()
                {
                    let _ = crate::features::power_tuning::apply_refresh_for_power_source(true);
                }
            }
        } else {
            // Let Hybrid -> iGPU-only display topology settle before reconciling DC refresh.
            std::thread::sleep(Duration::from_millis(600));
            if MUX_OP_GEN.load(Ordering::Acquire) == my_gen
                && !win32::get_power_state().plugged_in
                && !crate::features::app_profiles::protect_game_settings()
            {
                let _ = crate::features::power_tuning::apply_refresh_for_power_source(false);
            }
        }
        true
    } else {
        invalidate_hw_cache();
        crate::maintenance::logger::warn(&format!(
            "Smart GPU {context} transition unconfirmed (plugged_in={live_plugged}, expected={expected}, observed={observed:?})"
        ));
        if observed != Some(0) && MUX_OP_GEN.load(Ordering::Acquire) == my_gen {
            win32::resume_nvml();
        }
        false
    }
}

/// Synchronizes Smart GPU mode for the current power source during startup or resume.
/// Returns `true` only when a hardware transition was confirmed.
pub fn sync_for_power_source_sync(plugged_in: bool) -> bool {
    if !win32::is_elevated() || !is_supported() || saved_mode() != "Smart" {
        return false;
    }
    let live_plugged = win32::get_power_state().plugged_in;
    if live_plugged != plugged_in {
        crate::maintenance::logger::info(&format!(
            "Ignoring stale power source hint (hint={plugged_in}, live={live_plugged})"
        ));
    }
    if should_defer_power_mux(
        live_plugged,
        crate::features::app_profiles::protect_game_settings(),
    ) {
        MUX_OP_GEN.fetch_add(1, Ordering::AcqRel);
        crate::maintenance::logger::info(
            "Deferring Smart GPU dGPU unplug while Game Mode is active",
        );
        return false;
    }
    let my_gen = MUX_OP_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    sync_smart_gpu_locked(my_gen, 800, true, "startup/resume")
}

/// Called automatically on AC/DC power state transitions when Smart GPU mode is active.
pub fn on_power_change(plugged_in: bool) {
    if !win32::is_elevated() || !is_supported() || saved_mode() != "Smart" {
        return;
    }
    let live_plugged = win32::get_power_state().plugged_in;
    if live_plugged != plugged_in {
        crate::maintenance::logger::info(&format!(
            "Ignoring stale power transition hint (hint={plugged_in}, live={live_plugged})"
        ));
    }
    if should_defer_power_mux(
        live_plugged,
        crate::features::app_profiles::protect_game_settings(),
    ) {
        MUX_OP_GEN.fetch_add(1, Ordering::AcqRel);
        crate::maintenance::logger::info(
            "Deferring Smart GPU dGPU unplug while Game Mode is active",
        );
        return;
    }
    let my_gen = MUX_OP_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    std::thread::spawn(move || {
        let _ = sync_smart_gpu_locked(my_gen, 1200, true, "power transition");
    });
}

pub fn flush_deferred_power_change() {
    if crate::features::app_profiles::protect_game_settings() {
        return;
    }
    if !PENDING_POWER_MUX.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if crate::features::app_profiles::protect_game_settings() {
        PENDING_POWER_MUX.store(true, std::sync::atomic::Ordering::SeqCst);
        return;
    }
    on_power_change(win32::get_power_state().plugged_in);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dgpu_active_reflects_runtime_state() {
        let mut st = GpuMuxStatus {
            supported: true,
            bios_setup: Some(BIOS_HYBRID),
            runtime_state: Some(0),
            chosen_mode: "Integrated".into(),
            effective_mode: "Integrated".into(),
        };
        assert!(!st.is_dgpu_active());

        st.runtime_state = Some(1);
        assert!(st.is_dgpu_active());

        st.runtime_state = None;
        assert!(st.is_dgpu_active());
    }

    #[test]
    fn defers_unplug_mux_during_game_mode_and_clears_on_ac() {
        PENDING_POWER_MUX.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(should_defer_power_mux(false, true));
        assert!(PENDING_POWER_MUX.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!should_defer_power_mux(true, true));
        assert!(!PENDING_POWER_MUX.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!should_defer_power_mux(false, false));
    }
}
