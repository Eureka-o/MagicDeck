//! Lightweight OS telemetry. No sensor provider is initialized from this module.
use std::{
    collections::{HashMap, HashSet},
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::Mutex,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, FILETIME},
    Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDriveStringsW},
    System::{
        Performance::{
            PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
            PdhGetFormattedCounterArrayW, PdhOpenQueryW, PDH_CSTATUS_NEW_DATA,
            PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA,
        },
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::{
            GetSystemTimes, OpenProcess, QueryFullProcessImageNameW,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
        WindowsProgramming::DRIVE_FIXED,
    },
};
static CPU_BASELINE: Mutex<Option<(u64, u64)>> = Mutex::new(None);
fn ft(v: FILETIME) -> u64 {
    (u64::from(v.dwHighDateTime) << 32) | u64::from(v.dwLowDateTime)
}
pub fn sample_cpu_load_pct() -> Option<f32> {
    unsafe {
        let mut base = CPU_BASELINE.lock().ok()?;
        let (mut idle, mut kernel, mut user) =
            (std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed());
        if GetSystemTimes(&mut idle, &mut kernel, &mut user) == 0 {
            return None;
        }
        let total = ft(kernel) + ft(user);
        let idle = ft(idle);

        let result = base.map(|(t, i)| {
            let dt = total.saturating_sub(t);
            let di = idle.saturating_sub(i);
            if dt == 0 {
                0.0
            } else {
                (100.0 * (dt.saturating_sub(di)) as f64 / dt as f64) as f32
            }
        });
        *base = Some((total, idle));
        result.map(|x| x.clamp(0.0, 100.0))
    }
}
const MIN_DGPU_UTIL_PCT: f64 = 0.2;
const MIN_DGPU_VRAM_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BUSY_APPS: usize = 6;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuActivitySample {
    pub dgpu_awake: Option<bool>,
    pub dgpu_load_pct: Option<f32>,
    pub igpu_load_pct: Option<f32>,
    pub busy_apps: Vec<String>,
    pub busy_pids: Vec<u32>,
}

struct GpuPdh {
    query: isize,
    engine_counter: isize,
    mem_counter: isize,
}
impl Drop for GpuPdh {
    fn drop(&mut self) {
        if self.query != 0 {
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}
static GPU_PDH: Mutex<Option<GpuPdh>> = Mutex::new(None);
#[cfg(test)]
fn sum_gpu_utilization(samples: &[(u32, f64)]) -> Option<f32> {
    let mut sum = 0.0f64;
    let mut valid = 0usize;
    for &(status, value) in samples {
        if matches!(status, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
            && value.is_finite()
            && value >= 0.0
        {
            sum += value;
            valid += 1;
        }
    }
    (valid > 0).then_some((sum as f32).clamp(0.0, 100.0))
}

fn parse_hex_u32(s: &str) -> Option<u32> {
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    u32::from_str_radix(hex, 16).ok()
}

fn parse_gpu_pid_luid(instance: &str) -> Option<(u32, u64, &str)> {
    let base = instance.split('#').next().unwrap_or(instance);
    let after_pid = base.strip_prefix("pid_")?;
    let (pid_str, after_luid) = after_pid.split_once("_luid_")?;
    let pid = pid_str.parse::<u32>().ok()?;
    let mut parts = after_luid.split('_');
    let high = parse_hex_u32(parts.next()?)?;
    let low = parse_hex_u32(parts.next()?)?;
    let luid = (u64::from(high) << 32) | u64::from(low);
    Some((pid, luid, base))
}

pub fn parse_gpu_engine_instance(instance: &str) -> Option<(u32, u64, String)> {
    let (pid, luid, base) = parse_gpu_pid_luid(instance)?;
    let engtype = base
        .split_once("_engtype_")
        .map(|(_, eng)| eng.to_owned())
        .unwrap_or_default();
    Some((pid, luid, engtype))
}

pub fn parse_gpu_mem_instance(instance: &str) -> Option<(u32, u64)> {
    let (pid, luid, _) = parse_gpu_pid_luid(instance)?;
    Some((pid, luid))
}

pub fn format_gpu_busy_app(name: &str, util_pct: f64, vram_bytes: u64) -> String {
    let util_part = if util_pct >= 0.5 {
        Some(format!("{util_pct:.0}%"))
    } else if util_pct >= MIN_DGPU_UTIL_PCT {
        Some(format!("{util_pct:.1}%"))
    } else {
        None
    };

    let vram_part = if vram_bytes >= 1024 * 1024 * 1024 {
        Some(format!(
            "{:.1} GB",
            vram_bytes as f64 / (1024.0 * 1024.0 * 1024.0)
        ))
    } else if vram_bytes >= MIN_DGPU_VRAM_BYTES {
        Some(format!("{:.0} MB", vram_bytes as f64 / (1024.0 * 1024.0)))
    } else {
        None
    };

    match (util_part, vram_part) {
        (Some(u), Some(v)) => format!("{name} ({u} · {v})"),
        (Some(u), None) => format!("{name} ({u})"),
        (None, Some(v)) => format!("{name} ({v})"),
        (None, None) => name.to_owned(),
    }
}

pub(crate) fn query_gpu_adapter_luids() -> (Option<u64>, Option<u64>) {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return (None, None);
    };
    let mut dgpu_luid = None;
    let mut igpu_luid = None;
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        // Skip software adapters (DXGI_ADAPTER_FLAG_SOFTWARE = 2).
        if (desc.Flags & 2) != 0 {
            continue;
        }
        let luid = (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
            | u64::from(desc.AdapterLuid.LowPart);
        if desc.VendorId == 0x10DE && dgpu_luid.is_none() {
            dgpu_luid = Some(luid);
        } else if desc.VendorId == 0x8086 && igpu_luid.is_none() {
            igpu_luid = Some(luid);
        }
    }
    (dgpu_luid, igpu_luid)
}

unsafe fn pwstr_to_string(ptr: *const u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < 1024 && *ptr.add(len) != 0 {
        len += 1;
    }
    Some(String::from_utf16_lossy(std::slice::from_raw_parts(
        ptr, len,
    )))
}

unsafe fn read_pdh_double_items(counter: isize) -> Option<Vec<(String, u32, f64)>> {
    if counter == 0 {
        return Some(Vec::new());
    }
    let mut buf_bytes = 0u32;
    let mut count = 0u32;
    let rc = PdhGetFormattedCounterArrayW(
        counter,
        PDH_FMT_DOUBLE,
        &mut buf_bytes,
        &mut count,
        null_mut(),
    );
    if rc == ERROR_SUCCESS && count == 0 {
        return Some(Vec::new());
    }
    if rc != PDH_MORE_DATA && rc != ERROR_SUCCESS {
        return None;
    }
    if count == 0 || buf_bytes == 0 {
        return Some(Vec::new());
    }
    let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    let cap = (buf_bytes as usize).div_ceil(item_size).max(count as usize);
    let mut items: Vec<PDH_FMT_COUNTERVALUE_ITEM_W> = vec![zeroed(); cap];
    let mut actual_bytes = (cap * item_size) as u32;
    if PdhGetFormattedCounterArrayW(
        counter,
        PDH_FMT_DOUBLE,
        &mut actual_bytes,
        &mut count,
        items.as_mut_ptr(),
    ) != ERROR_SUCCESS
    {
        return None;
    }
    let out = items
        .iter()
        .take(count as usize)
        .filter_map(|item| {
            let name = pwstr_to_string(item.szName)?;
            Some((
                name,
                item.FmtValue.CStatus,
                item.FmtValue.Anonymous.doubleValue,
            ))
        })
        .collect();
    Some(out)
}

fn resolve_process_basename(pid: u32) -> String {
    unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if raw.is_null() {
            return format!("PID {pid}");
        }
        let _handle = crate::native::sys_util::Handle(raw);
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(raw, 0, buf.as_mut_ptr(), &mut len) == 0 || len == 0 {
            return format!("PID {pid}");
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("PID {pid}"))
    }
}

fn analyze_gpu_samples(
    dgpu_luid: Option<u64>,
    igpu_luid: Option<u64>,
    engine_items: &[(String, u32, f64)],
    mem_items: Option<&[(String, u32, f64)]>,
    resolve_name: impl Fn(u32) -> String,
) -> GpuActivitySample {
    let mut adapter_eng_totals: HashMap<(u64, String), f64> = HashMap::new();
    let mut pid_dgpu_eng_totals: HashMap<(u32, String), f64> = HashMap::new();

    for (name, status, value) in engine_items {
        if !matches!(*status, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
            || !value.is_finite()
            || *value < 0.0
        {
            continue;
        }
        let Some((pid, luid, engtype)) = parse_gpu_engine_instance(name) else {
            continue;
        };
        *adapter_eng_totals
            .entry((luid, engtype.clone()))
            .or_insert(0.0) += *value;
        if Some(luid) == dgpu_luid && pid > 4 {
            *pid_dgpu_eng_totals.entry((pid, engtype)).or_insert(0.0) += *value;
        }
    }

    let mut pid_dgpu_vram: HashMap<u32, u64> = HashMap::new();
    for (name, status, value) in mem_items.unwrap_or_default() {
        if !matches!(*status, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
            || !value.is_finite()
            || *value < 0.0
        {
            continue;
        }
        let Some((pid, luid)) = parse_gpu_mem_instance(name) else {
            continue;
        };
        if Some(luid) == dgpu_luid && pid > 4 {
            *pid_dgpu_vram.entry(pid).or_insert(0) += *value as u64;
        }
    }

    let adapter_load = |target_luid: Option<u64>| -> Option<f32> {
        let target = target_luid?;
        let peak = adapter_eng_totals
            .iter()
            .filter(|((l, _), _)| *l == target)
            .map(|(_, v)| *v)
            .reduce(f64::max)?;
        Some((peak as f32).clamp(0.0, 100.0))
    };

    let dgpu_load_pct = adapter_load(dgpu_luid);
    let igpu_load_pct = adapter_load(igpu_luid);

    let mut pid_dgpu_util: HashMap<u32, f64> = HashMap::new();
    for ((pid, _), val) in pid_dgpu_eng_totals {
        let entry = pid_dgpu_util.entry(pid).or_insert(0.0);
        if val > *entry {
            *entry = val;
        }
    }

    let candidate_pids: HashSet<u32> = pid_dgpu_util
        .keys()
        .copied()
        .chain(pid_dgpu_vram.keys().copied())
        .collect();

    let mut active: Vec<(u32, f64, u64)> = candidate_pids
        .into_iter()
        .filter_map(|pid| {
            let util = pid_dgpu_util.get(&pid).copied().unwrap_or(0.0).min(100.0);
            let vram = pid_dgpu_vram.get(&pid).copied().unwrap_or(0);
            (util >= MIN_DGPU_UTIL_PCT || vram >= MIN_DGPU_VRAM_BYTES).then_some((pid, util, vram))
        })
        .collect();

    active.sort_by(|a, b| {
        let sort_a = if a.1 >= MIN_DGPU_UTIL_PCT { a.1 } else { 0.0 };
        let sort_b = if b.1 >= MIN_DGPU_UTIL_PCT { b.1 } else { 0.0 };
        sort_b
            .total_cmp(&sort_a)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    let busy_pids: Vec<u32> = active.iter().map(|(pid, _, _)| *pid).collect();
    let busy_apps: Vec<String> = active
        .iter()
        .take(MAX_BUSY_APPS)
        .map(|(pid, util, vram)| format_gpu_busy_app(&resolve_name(*pid), *util, *vram))
        .collect();

    let dgpu_awake = if !busy_pids.is_empty()
        || dgpu_load_pct.is_some_and(|load| f64::from(load) >= MIN_DGPU_UTIL_PCT)
    {
        Some(true)
    } else {
        // An absent/invalid sample is not evidence that the dGPU is idle.
        dgpu_load_pct.zip(mem_items).map(|_| false)
    };

    GpuActivitySample {
        dgpu_awake,
        dgpu_load_pct,
        igpu_load_pct,
        busy_apps,
        busy_pids,
    }
}

/// Passively samples per-adapter GPU utilization and dGPU busy processes via DXGI LUIDs + PDH.
/// Never calls `D3D11CreateDevice` or NVML so an idle discrete GPU stays in D3cold.
pub fn sample_gpu_activity() -> GpuActivitySample {
    let (dgpu_luid, igpu_luid) = query_gpu_adapter_luids();
    if dgpu_luid.is_none() && igpu_luid.is_none() {
        return GpuActivitySample::default();
    }

    let Ok(mut guard) = GPU_PDH.lock() else {
        return GpuActivitySample::default();
    };
    unsafe {
        if guard.is_none() {
            let mut query = 0isize;
            if PdhOpenQueryW(null(), 0, &mut query) != ERROR_SUCCESS || query == 0 {
                return GpuActivitySample::default();
            }
            let engine_path = crate::native::sys_util::wide(r"\GPU Engine(*)\Utilization Percentage");
            let mut engine_counter = 0isize;
            if PdhAddEnglishCounterW(query, engine_path.as_ptr(), 0, &mut engine_counter)
                != ERROR_SUCCESS
                || engine_counter == 0
            {
                PdhCloseQuery(query);
                return GpuActivitySample::default();
            }
            let mem_path = crate::native::sys_util::wide(r"\GPU Process Memory(*)\Dedicated Usage");
            let mut mem_counter = 0isize;
            if PdhAddEnglishCounterW(query, mem_path.as_ptr(), 0, &mut mem_counter) != ERROR_SUCCESS
            {
                mem_counter = 0;
            }
            let handle = GpuPdh {
                query,
                engine_counter,
                mem_counter,
            };
            if PdhCollectQueryData(handle.query) != ERROR_SUCCESS {
                return GpuActivitySample::default();
            }
            *guard = Some(handle);
            // Rate counters need two collection intervals before a formatted value exists.
            return GpuActivitySample::default();
        }

        let Some(pdh) = guard.as_ref() else {
            return GpuActivitySample::default();
        };
        if PdhCollectQueryData(pdh.query) != ERROR_SUCCESS {
            *guard = None;
            return GpuActivitySample::default();
        }
        let Some(engine_items) = read_pdh_double_items(pdh.engine_counter) else {
            return GpuActivitySample::default();
        };
        let mem_items = (pdh.mem_counter != 0)
            .then(|| read_pdh_double_items(pdh.mem_counter))
            .flatten();
        analyze_gpu_samples(
            dgpu_luid,
            igpu_luid,
            &engine_items,
            mem_items.as_deref(),
            resolve_process_basename,
        )
    }
}

pub(crate) fn dgpu_only_load_pct(s: &GpuActivitySample) -> Option<f32> {
    if s.dgpu_awake == Some(false) {
        return None;
    }
    s.dgpu_load_pct
}

/// Releases the cached wildcard PDH query so idle or non-GPU pages do not retain it.
pub fn release_gpu_pdh() {
    if let Ok(mut guard) = GPU_PDH.lock() {
        *guard = None;
    }
}

/// Samples discrete GPU engine utilization using passive DXGI + Windows PDH counters.
/// Never queries iGPU utilization or NVML so an idle discrete GPU stays in D3cold.
pub fn sample_gpu_load_pct() -> Option<f32> {
    let s = sample_gpu_activity();
    dgpu_only_load_pct(&s)
}
pub fn sample_ram_status() -> Option<(f64, f64, u8)> {
    unsafe {
        let mut m: MEMORYSTATUSEX = std::mem::zeroed();
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut m) == 0 || m.ullTotalPhys == 0 {
            return None;
        }
        let g = 1024.0f64.powi(3);
        let total = m.ullTotalPhys as f64 / g;
        let used = (m.ullTotalPhys - m.ullAvailPhys) as f64 / g;
        Some((used, total, ((used / total * 100.0).round() as u8).min(100)))
    }
}
pub fn sample_ssd_status() -> Option<(f64, f64, u8)> {
    unsafe {
        let mut buf = vec![0u16; 512];
        let n = GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr());
        if n == 0 || n as usize >= buf.len() {
            return None;
        }
        let mut total = 0u64;
        let mut free = 0u64;
        let mut seen = std::collections::HashSet::new();
        for root in buf[..n as usize]
            .split(|c| *c == 0)
            .filter(|s| !s.is_empty())
        {
            if GetDriveTypeW(root.as_ptr()) != DRIVE_FIXED {
                continue;
            }
            let key = String::from_utf16_lossy(root).to_ascii_lowercase();
            if !seen.insert(key) {
                continue;
            }
            let (mut avail, mut size, mut actual_free) = (0, 0, 0);
            if GetDiskFreeSpaceExW(root.as_ptr(), &mut avail, &mut size, &mut actual_free) != 0 {
                total += size;
                free += actual_free;
            }
        }
        if total == 0 {
            return None;
        }
        let g = 1024.0f64.powi(3);
        let t = total as f64 / g;
        let u = (total - free) as f64 / g;
        Some((u, t, ((u / t * 100.0).round() as u8).min(100)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gpu_pdh_sum_clamps_and_filters_invalid() {
        assert_eq!(sum_gpu_utilization(&[]), None);
        assert_eq!(
            sum_gpu_utilization(&[(PDH_CSTATUS_VALID_DATA, 12.5), (0x8000_07D5, 99.0)]),
            Some(12.5)
        );
        assert_eq!(
            sum_gpu_utilization(&[(PDH_CSTATUS_NEW_DATA, 65.0), (PDH_CSTATUS_VALID_DATA, 55.0)]),
            Some(100.0)
        );
        assert_eq!(
            sum_gpu_utilization(&[(PDH_CSTATUS_VALID_DATA, f64::NAN)]),
            None
        );
    }

    #[test]
    fn parses_gpu_pdh_instances_and_formats_busy_apps() {
        assert_eq!(
            parse_gpu_engine_instance(
                "pid_4812_luid_0x00000000_0x00012ABC_phys_0_eng_0_engtype_3D"
            ),
            Some((4812, 0x0001_2ABC, "3D".into()))
        );
        assert_eq!(
            parse_gpu_engine_instance(
                "pid_9001_luid_0x00000001_0x00000002_phys_0_eng_3_engtype_Compute_0#1"
            ),
            Some((9001, 0x0000_0001_0000_0002, "Compute_0".into()))
        );
        assert_eq!(
            parse_gpu_mem_instance("pid_4812_luid_0x00000000_0x00012ABC_phys_0"),
            Some((4812, 0x0001_2ABC))
        );
        assert_eq!(parse_gpu_engine_instance("invalid"), None);
        assert_eq!(parse_gpu_mem_instance("pid_abc_luid_0x0_0x1"), None);

        assert_eq!(
            format_gpu_busy_app("forza_gaming.de.exe", 66.2, 5_046_586_572),
            "forza_gaming.de.exe (66% · 4.7 GB)"
        );
        assert_eq!(
            format_gpu_busy_app("app.exe", 0.0, 420 * 1024 * 1024),
            "app.exe (420 MB)"
        );
    }

    #[test]
    fn missing_dgpu_counters_do_not_report_idle() {
        let dgpu = Some(0x11111);
        let igpu = Some(0x22222);
        let engine = |luid: u64, load| {
            (
                format!("pid_500_luid_0x00000000_0x{luid:08x}_phys_0_eng_0_engtype_3D"),
                PDH_CSTATUS_VALID_DATA,
                load,
            )
        };
        let sample = |rows: &[(String, u32, f64)], mem| {
            analyze_gpu_samples(dgpu, igpu, rows, mem, |pid| format!("p{pid}"))
        };
        assert_eq!(sample(&[], Some(&[])).dgpu_awake, None);
        assert_eq!(sample(&[engine(0x22222, 50.0)], Some(&[])).dgpu_awake, None);
        assert_eq!(sample(&[engine(0x11111, 0.0)], None).dgpu_awake, None);
        assert_eq!(
            sample(&[engine(0x11111, 30.0)], None).dgpu_awake,
            Some(true)
        );
    }

    #[test]
    fn analyzes_dgpu_awake_and_sleeping_states_accurately() {
        let dgpu = 0x0001_1111u64;
        let igpu = 0x0002_2222u64;

        // Sleeping dGPU: only iGPU desktop work and sub-4MiB / System pid=4 entries exist.
        let sleeping = analyze_gpu_samples(
            Some(dgpu),
            Some(igpu),
            &[
                (
                    "pid_1200_luid_0x00000000_0x00022222_phys_0_eng_0_engtype_3D".into(),
                    PDH_CSTATUS_VALID_DATA,
                    18.5,
                ),
                (
                    "pid_4_luid_0x00000000_0x00011111_phys_0_eng_0_engtype_Copy".into(),
                    PDH_CSTATUS_VALID_DATA,
                    0.0,
                ),
            ],
            Some(&[(
                "pid_4_luid_0x00000000_0x00011111_phys_0".into(),
                PDH_CSTATUS_VALID_DATA,
                (10 * 1024 * 1024) as f64,
            )]),
            |pid| format!("p{pid}.exe"),
        );
        assert_eq!(sleeping.dgpu_awake, Some(false));
        assert_eq!(sleeping.dgpu_load_pct, Some(0.0));
        assert_eq!(sleeping.igpu_load_pct, Some(18.5));
        assert_eq!(dgpu_only_load_pct(&sleeping), None);
        assert!(sleeping.busy_apps.is_empty());
        assert!(sleeping.busy_pids.is_empty());

        // Active dGPU: sorts by util desc then vram desc and excludes pid <= 4.
        let active = analyze_gpu_samples(
            Some(dgpu),
            Some(igpu),
            &[
                (
                    "pid_500_luid_0x00000000_0x00011111_phys_0_eng_0_engtype_3D".into(),
                    PDH_CSTATUS_VALID_DATA,
                    66.0,
                ),
                (
                    "pid_600_luid_0x00000000_0x00011111_phys_0_eng_1_engtype_Copy".into(),
                    PDH_CSTATUS_NEW_DATA,
                    0.0,
                ),
            ],
            Some(&[
                (
                    "pid_500_luid_0x00000000_0x00011111_phys_0".into(),
                    PDH_CSTATUS_VALID_DATA,
                    5_046_586_572.0,
                ),
                (
                    "pid_600_luid_0x00000000_0x00011111_phys_0".into(),
                    PDH_CSTATUS_VALID_DATA,
                    (420 * 1024 * 1024) as f64,
                ),
            ]),
            |pid| match pid {
                500 => "forza_gaming.de.exe".into(),
                600 => "app.exe".into(),
                _ => format!("PID {pid}"),
            },
        );
        assert_eq!(active.dgpu_awake, Some(true));
        assert_eq!(active.dgpu_load_pct, Some(66.0));
        assert_eq!(active.busy_pids, vec![500, 600]);
        assert_eq!(
            active.busy_apps,
            vec![
                "forza_gaming.de.exe (66% · 4.7 GB)".to_string(),
                "app.exe (420 MB)".to_string(),
            ]
        );
    }
}
