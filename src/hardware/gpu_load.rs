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
            PdhGetFormattedCounterArrayW, PdhGetRawCounterArrayW, PdhGetRawCounterValue,
            PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA,
            PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_MORE_DATA, PDH_RAW_COUNTER,
            PDH_RAW_COUNTER_ITEM_W,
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

/// Passively samples per-adapter GPU utilization and optionally dGPU busy processes via DXGI LUIDs + PDH.
/// Never calls `D3D11CreateDevice` or NVML so an idle discrete GPU stays in D3cold.
fn sample_gpu_activity_inner(include_processes: bool) -> GpuActivitySample {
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
        // Skip per-process VRAM enumeration and OpenProcess lookups when only GPU load % is needed.
        let mem_items = if include_processes && pdh.mem_counter != 0 {
            read_pdh_double_items(pdh.mem_counter)
        } else {
            None
        };
        let resolve = if include_processes {
            resolve_process_basename
        } else {
            |pid: u32| format!("PID {pid}")
        };
        analyze_gpu_samples(
            dgpu_luid,
            igpu_luid,
            &engine_items,
            mem_items.as_deref(),
            resolve,
        )
    }
}

pub fn sample_gpu_activity() -> GpuActivitySample {
    sample_gpu_activity_inner(true)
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

const CPU_FREQ_MIN_MHZ: f64 = 200.0;
const CPU_FREQ_MAX_MHZ: f64 = 7000.0;
const CPU_FREQ_PER_CORE_MIN_MHZ: f64 = 100.0;
const CPU_FREQ_PER_CORE_MAX_MHZ: f64 = 8000.0;
const CPU_FREQ_MAX_SAMPLE_AGE: std::time::Duration = std::time::Duration::from_secs(15);
const CPU_FREQ_ACTUAL_FALLBACK_THRESHOLD: u8 = 3;

type CpuInstance = (u32, u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RawPerfSample {
    status: u32,
    first: u64,
    second: u32,
}

impl RawPerfSample {
    fn from_pdh(raw: &PDH_RAW_COUNTER) -> Self {
        Self {
            status: raw.CStatus,
            first: raw.FirstValue as u64,
            second: raw.SecondValue as u32,
        }
    }
}

enum CpuFreqMode {
    ActualFrequency {
        actual_counter: isize,
        previous: Option<RawPerfSample>,
        consecutive_failures: u8,
    },
    PerCoreWeighted {
        perf_counter: isize,
        freq_counter: isize,
        previous_perf: HashMap<CpuInstance, RawPerfSample>,
    },
}

struct CpuFreqPdh {
    query: isize,
    last_sample: std::time::Instant,
    mode: CpuFreqMode,
}

impl Drop for CpuFreqPdh {
    fn drop(&mut self) {
        if self.query != 0 {
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}

static CPU_FREQ_PDH: Mutex<Option<CpuFreqPdh>> = Mutex::new(None);

fn is_valid_pdh_status(status: u32) -> bool {
    matches!(status, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
}

fn parse_cpu_instance(instance: &str) -> Option<CpuInstance> {
    let (node, core) = instance.split_once(',')?;
    Some((node.parse::<u32>().ok()?, core.parse::<u32>().ok()?))
}

/// Computes active-time-weighted CPU frequency (MHz) from raw deltas of
/// `\Processor Information(_Total)\Actual Frequency` (`PERF_AVERAGE_BULK` / 32-bit `PERF_AVERAGE_BASE`).
fn compute_actual_cpu_freq_mhz(prev: RawPerfSample, curr: RawPerfSample) -> Option<u32> {
    if !is_valid_pdh_status(prev.status) || !is_valid_pdh_status(curr.status) {
        return None;
    }
    let d_first = curr.first.checked_sub(prev.first)?;
    let d_second = curr.second.wrapping_sub(prev.second);
    if d_first == 0 || d_second == 0 {
        return None;
    }
    let mhz = d_first as f64 / d_second as f64;
    if !mhz.is_finite() || !(CPU_FREQ_MIN_MHZ..=CPU_FREQ_MAX_MHZ).contains(&mhz) {
        return None;
    }
    Some(mhz.round() as u32)
}

/// Fallback active-time-weighted CPU frequency (MHz) across logical processors:
/// `sum_i (F_i * dPerf_i) / sum_i (dPerfBase_i) / 100`.
/// Preserves each core's own nominal frequency `F_i` so hybrid P/E/LP-E CPUs are not diluted.
fn compute_weighted_per_core_cpu_freq_mhz(
    prev_perf: &HashMap<CpuInstance, RawPerfSample>,
    curr_perf: &HashMap<CpuInstance, RawPerfSample>,
    nominal_mhz: &HashMap<CpuInstance, f64>,
) -> Option<u32> {
    let mut numerator = 0.0_f64;
    let mut denominator = 0_u64;

    for (&inst, &curr) in curr_perf {
        if !is_valid_pdh_status(curr.status) {
            continue;
        }
        let Some(&prev) = prev_perf.get(&inst) else {
            continue;
        };
        if !is_valid_pdh_status(prev.status) {
            continue;
        }
        let Some(&base_mhz) = nominal_mhz.get(&inst) else {
            continue;
        };
        if !base_mhz.is_finite() || !(CPU_FREQ_MIN_MHZ..=6000.0).contains(&base_mhz) {
            continue;
        }
        let Some(dp) = curr.first.checked_sub(prev.first) else {
            continue;
        };
        let db = curr.second.wrapping_sub(prev.second);
        if dp == 0 || db == 0 {
            continue;
        }
        let per_core_mhz = base_mhz * (dp as f64 / db as f64) / 100.0;
        if !per_core_mhz.is_finite()
            || !(CPU_FREQ_PER_CORE_MIN_MHZ..=CPU_FREQ_PER_CORE_MAX_MHZ).contains(&per_core_mhz)
        {
            continue;
        }
        numerator += base_mhz * (dp as f64 / 100.0);
        denominator = denominator.saturating_add(u64::from(db));
    }

    if denominator == 0 {
        return None;
    }
    let mhz = numerator / denominator as f64;
    if !mhz.is_finite() || !(CPU_FREQ_MIN_MHZ..=CPU_FREQ_MAX_MHZ).contains(&mhz) {
        return None;
    }
    Some(mhz.round() as u32)
}

unsafe fn read_pdh_raw_scalar(counter: isize) -> Option<RawPerfSample> {
    let mut raw: PDH_RAW_COUNTER = zeroed();
    if PdhGetRawCounterValue(counter, null_mut(), &mut raw) != ERROR_SUCCESS {
        return None;
    }
    Some(RawPerfSample::from_pdh(&raw))
}

unsafe fn read_pdh_raw_cpu_map(counter: isize) -> Option<HashMap<CpuInstance, RawPerfSample>> {
    if counter == 0 {
        return Some(HashMap::new());
    }
    for _ in 0..2 {
        let mut buf_bytes = 0u32;
        let mut count = 0u32;
        let rc = PdhGetRawCounterArrayW(counter, &mut buf_bytes, &mut count, null_mut());
        if rc == ERROR_SUCCESS && count == 0 {
            return Some(HashMap::new());
        }
        if rc != PDH_MORE_DATA && rc != ERROR_SUCCESS {
            return None;
        }
        if count == 0 || buf_bytes == 0 {
            return Some(HashMap::new());
        }
        let item_size = size_of::<PDH_RAW_COUNTER_ITEM_W>();
        let cap = (buf_bytes as usize).div_ceil(item_size).max(count as usize);
        let mut items: Vec<PDH_RAW_COUNTER_ITEM_W> = vec![zeroed(); cap];
        let mut actual_bytes = u32::try_from(cap.checked_mul(item_size)?).ok()?;
        let rc2 =
            PdhGetRawCounterArrayW(counter, &mut actual_bytes, &mut count, items.as_mut_ptr());
        if rc2 == PDH_MORE_DATA {
            continue;
        }
        if rc2 != ERROR_SUCCESS {
            return None;
        }
        let mut map = HashMap::with_capacity(count as usize);
        for item in items.iter().take((count as usize).min(items.len())) {
            let Some(name) = pwstr_to_string(item.szName) else {
                continue;
            };
            let Some(inst) = parse_cpu_instance(&name) else {
                continue;
            };
            map.insert(inst, RawPerfSample::from_pdh(&item.RawValue));
        }
        return Some(map);
    }
    None
}

unsafe fn open_actual_freq_pdh() -> Option<CpuFreqPdh> {
    let mut query = 0isize;
    if PdhOpenQueryW(null(), 0, &mut query) != ERROR_SUCCESS || query == 0 {
        return None;
    }
    let path = crate::native::sys_util::wide(r"\Processor Information(_Total)\Actual Frequency");
    let mut actual_counter = 0isize;
    if PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut actual_counter) != ERROR_SUCCESS
        || actual_counter == 0
    {
        PdhCloseQuery(query);
        return None;
    }
    let mut handle = CpuFreqPdh {
        query,
        last_sample: std::time::Instant::now(),
        mode: CpuFreqMode::ActualFrequency {
            actual_counter,
            previous: None,
            consecutive_failures: 0,
        },
    };
    if PdhCollectQueryData(handle.query) != ERROR_SUCCESS {
        return None;
    }
    if let CpuFreqMode::ActualFrequency { previous, .. } = &mut handle.mode {
        *previous = read_pdh_raw_scalar(actual_counter).filter(|s| is_valid_pdh_status(s.status));
    }
    handle.last_sample = std::time::Instant::now();
    Some(handle)
}

unsafe fn open_per_core_weighted_pdh() -> Option<CpuFreqPdh> {
    let mut query = 0isize;
    if PdhOpenQueryW(null(), 0, &mut query) != ERROR_SUCCESS || query == 0 {
        return None;
    }
    let perf_path =
        crate::native::sys_util::wide(r"\Processor Information(*)\% Processor Performance");
    let mut perf_counter = 0isize;
    if PdhAddEnglishCounterW(query, perf_path.as_ptr(), 0, &mut perf_counter) != ERROR_SUCCESS
        || perf_counter == 0
    {
        PdhCloseQuery(query);
        return None;
    }
    let freq_path = crate::native::sys_util::wide(r"\Processor Information(*)\Processor Frequency");
    let mut freq_counter = 0isize;
    if PdhAddEnglishCounterW(query, freq_path.as_ptr(), 0, &mut freq_counter) != ERROR_SUCCESS
        || freq_counter == 0
    {
        PdhCloseQuery(query);
        return None;
    }
    let mut handle = CpuFreqPdh {
        query,
        last_sample: std::time::Instant::now(),
        mode: CpuFreqMode::PerCoreWeighted {
            perf_counter,
            freq_counter,
            previous_perf: HashMap::new(),
        },
    };
    if PdhCollectQueryData(handle.query) != ERROR_SUCCESS {
        return None;
    }
    if let CpuFreqMode::PerCoreWeighted { previous_perf, .. } = &mut handle.mode {
        *previous_perf = read_pdh_raw_cpu_map(perf_counter).unwrap_or_default();
    }
    handle.last_sample = std::time::Instant::now();
    Some(handle)
}

/// Samples active-time-weighted CPU frequency (MHz) matching Windows' traditional Task Manager
/// counter (`\Processor Information(_Total)\Actual Frequency`), with a per-logical-processor
/// active-time-weighted fallback (`sum(F_i * dPerf_i) / sum(dPerfBase_i) / 100`) for older builds.
/// No kernel driver required. Released via [`release_cpu_freq_pdh`] when the Game HUD hides.
pub fn sample_cpu_freq_mhz() -> Option<u32> {
    let Ok(mut guard) = CPU_FREQ_PDH.lock() else {
        return None;
    };
    unsafe {
        if guard.is_none() {
            *guard = open_actual_freq_pdh().or_else(|| open_per_core_weighted_pdh());
            return None;
        }
        let now = std::time::Instant::now();
        let mut switch_to_fallback = false;
        let result = {
            let pdh = guard.as_mut()?;
            if PdhCollectQueryData(pdh.query) != ERROR_SUCCESS {
                *guard = None;
                return None;
            }
            let elapsed = now.saturating_duration_since(pdh.last_sample);
            let stale = elapsed > CPU_FREQ_MAX_SAMPLE_AGE;
            pdh.last_sample = now;

            match &mut pdh.mode {
                CpuFreqMode::ActualFrequency {
                    actual_counter,
                    previous,
                    consecutive_failures,
                } => {
                    let prev = *previous;
                    let curr = read_pdh_raw_scalar(*actual_counter);
                    match curr.filter(|s| is_valid_pdh_status(s.status)) {
                        Some(c) => {
                            *previous = Some(c);
                            if stale {
                                *consecutive_failures = 0;
                                None
                            } else if let Some(p) = prev {
                                if let Some(mhz) = compute_actual_cpu_freq_mhz(p, c) {
                                    *consecutive_failures = 0;
                                    Some(mhz)
                                } else {
                                    if elapsed >= std::time::Duration::from_millis(50) {
                                        *consecutive_failures =
                                            consecutive_failures.saturating_add(1);
                                        if *consecutive_failures
                                            >= CPU_FREQ_ACTUAL_FALLBACK_THRESHOLD
                                        {
                                            switch_to_fallback = true;
                                        }
                                    }
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        None => {
                            *previous = None;
                            if !stale && elapsed >= std::time::Duration::from_millis(50) {
                                *consecutive_failures = consecutive_failures.saturating_add(1);
                                if *consecutive_failures >= CPU_FREQ_ACTUAL_FALLBACK_THRESHOLD {
                                    switch_to_fallback = true;
                                }
                            }
                            None
                        }
                    }
                }
                CpuFreqMode::PerCoreWeighted {
                    perf_counter,
                    freq_counter,
                    previous_perf,
                } => {
                    let Some(curr_perf) = read_pdh_raw_cpu_map(*perf_counter) else {
                        previous_perf.clear();
                        return None;
                    };
                    if stale {
                        *previous_perf = curr_perf;
                        return None;
                    }
                    let mhz = read_pdh_raw_cpu_map(*freq_counter).and_then(|nominal_raw| {
                        let nominal_mhz: HashMap<CpuInstance, f64> = nominal_raw
                            .into_iter()
                            .filter_map(|(inst, sample)| {
                                is_valid_pdh_status(sample.status)
                                    .then_some((inst, sample.first as f64))
                            })
                            .collect();
                        compute_weighted_per_core_cpu_freq_mhz(
                            previous_perf,
                            &curr_perf,
                            &nominal_mhz,
                        )
                    });
                    *previous_perf = curr_perf;
                    mhz
                }
            }
        };
        if switch_to_fallback {
            *guard = open_per_core_weighted_pdh();
            return None;
        }
        result
    }
}

pub fn release_cpu_freq_pdh() {
    if let Ok(mut guard) = CPU_FREQ_PDH.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = CPU_POWER_PDH.lock() {
        *guard = None;
    }
    if let Ok(mut guard) = ACPI_TEMP_PDH.lock() {
        *guard = None;
    }
    release_cpu_voltage();
}

/// Embedded official LGPL-2.1 signed PawnIO IntelMSR module (`namazso/PawnIO.Modules` v0.2.12).
/// Loaded only when PawnIO is installed on the host and MagicDeck runs elevated.
const PAWNIO_INTEL_MSR_BLOB: &[u8] = include_bytes!("assets/IntelMSR.bin");
const MSR_IA32_PERF_STATUS: u64 = 0x0198;

type PawnIoOpenFn = unsafe extern "system" fn(*mut *mut std::ffi::c_void) -> i32;
type PawnIoLoadFn = unsafe extern "system" fn(*mut std::ffi::c_void, *const u8, usize) -> i32;
type PawnIoExecuteFn = unsafe extern "system" fn(
    *mut std::ffi::c_void,
    *const i8,
    *const u64,
    usize,
    *mut u64,
    usize,
    *mut usize,
) -> i32;
type PawnIoCloseFn = unsafe extern "system" fn(*mut std::ffi::c_void) -> i32;

struct PawnIoMsr {
    dll: *mut std::ffi::c_void,
    handle: *mut std::ffi::c_void,
    exec_fn: PawnIoExecuteFn,
    close_fn: PawnIoCloseFn,
}

unsafe impl Send for PawnIoMsr {}

impl Drop for PawnIoMsr {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                let _ = (self.close_fn)(self.handle);
                self.handle = null_mut();
            }
            if !self.dll.is_null() {
                windows_sys::Win32::Foundation::FreeLibrary(self.dll);
                self.dll = null_mut();
            }
        }
    }
}

static CPU_VOLT_PIO: Mutex<Option<PawnIoMsr>> = Mutex::new(None);
static CPU_VOLT_RETRY_AFTER: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn pawnio_dll_candidates() -> Vec<String> {
    let mut paths = Vec::with_capacity(3);
    if let Ok(pf) = std::env::var("ProgramFiles") {
        paths.push(format!(r"{pf}\PawnIO\PawnIOLib.dll"));
    }
    if let Ok(pfx86) = std::env::var("ProgramFiles(x86)") {
        let cand = format!(r"{pfx86}\PawnIO\PawnIOLib.dll");
        if !paths.iter().any(|p| p.eq_ignore_ascii_case(&cand)) {
            paths.push(cand);
        }
    }
    let fallback = r"C:\Program Files\PawnIO\PawnIOLib.dll".to_string();
    if !paths.iter().any(|p| p.eq_ignore_ascii_case(&fallback)) {
        paths.push(fallback);
    }
    paths
}

pub fn is_pawnio_installed() -> bool {
    pawnio_dll_candidates()
        .iter()
        .any(|p| std::path::Path::new(p).is_file())
}

pub fn decode_intel_perf_status_voltage(msr_raw: u64) -> Option<f32> {
    let vid = ((msr_raw >> 32) & 0xFFFF) as u32;
    if vid == 0 {
        return None;
    }
    let volts = vid as f32 / 8192.0;
    if (0.20..=1.85).contains(&volts) {
        Some(volts)
    } else {
        None
    }
}

fn open_pawnio_intel_msr() -> Option<PawnIoMsr> {
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    unsafe {
        let mut dll: *mut std::ffi::c_void = null_mut();
        for cand in pawnio_dll_candidates() {
            let w = crate::native::sys_util::wide(&cand);
            let h = LoadLibraryW(w.as_ptr());
            if !h.is_null() {
                dll = h;
                break;
            }
        }
        if dll.is_null() {
            return None;
        }
        let open_p = GetProcAddress(dll, c"pawnio_open".as_ptr() as *const u8);
        let load_p = GetProcAddress(dll, c"pawnio_load".as_ptr() as *const u8);
        let exec_p = GetProcAddress(dll, c"pawnio_execute".as_ptr() as *const u8);
        let close_p = GetProcAddress(dll, c"pawnio_close".as_ptr() as *const u8);
        let (Some(open_p), Some(load_p), Some(exec_p), Some(close_p)) =
            (open_p, load_p, exec_p, close_p)
        else {
            FreeLibrary(dll);
            return None;
        };
        let open_fn: PawnIoOpenFn = std::mem::transmute(open_p);
        let load_fn: PawnIoLoadFn = std::mem::transmute(load_p);
        let exec_fn: PawnIoExecuteFn = std::mem::transmute(exec_p);
        let close_fn: PawnIoCloseFn = std::mem::transmute(close_p);

        let mut handle: *mut std::ffi::c_void = null_mut();
        if open_fn(&mut handle) < 0 || handle.is_null() {
            FreeLibrary(dll);
            return None;
        }
        if load_fn(handle, PAWNIO_INTEL_MSR_BLOB.as_ptr(), PAWNIO_INTEL_MSR_BLOB.len()) < 0 {
            let _ = close_fn(handle);
            FreeLibrary(dll);
            return None;
        }
        Some(PawnIoMsr {
            dll,
            handle,
            exec_fn,
            close_fn,
        })
    }
}

/// Samples live Intel CPU core VID voltage (V) from `MSR_IA32_PERF_STATUS` (`0x198`) via PawnIO.
/// Returns `None` without fabricating data if PawnIO is absent, unprivileged, or non-Intel.
pub fn sample_cpu_voltage_v() -> Option<f32> {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadAffinityMask};
    if let Ok(r) = CPU_VOLT_RETRY_AFTER.lock() {
        if r.is_some_and(|at| std::time::Instant::now() < at) {
            return None;
        }
    }
    let Ok(mut guard) = CPU_VOLT_PIO.lock() else {
        return None;
    };
    if guard.is_none() {
        match open_pawnio_intel_msr() {
            Some(pio) => *guard = Some(pio),
            None => {
                if let Ok(mut r) = CPU_VOLT_RETRY_AFTER.lock() {
                    *r = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
                }
                return None;
            }
        }
    }
    let pio = guard.as_ref()?;
    let inp = [MSR_IA32_PERF_STATUS];
    let mut out = [0u64; 1];
    let mut ret_sz = 0usize;
    let hr = unsafe {
        let cur = GetCurrentThread();
        let prev_mask = SetThreadAffinityMask(cur, 1);
        let hr = (pio.exec_fn)(
            pio.handle,
            c"ioctl_read_msr".as_ptr(),
            inp.as_ptr(),
            inp.len(),
            out.as_mut_ptr(),
            out.len(),
            &mut ret_sz,
        );
        if prev_mask != 0 {
            SetThreadAffinityMask(cur, prev_mask);
        }
        hr
    };
    if hr < 0 || ret_sz == 0 {
        *guard = None;
        if let Ok(mut r) = CPU_VOLT_RETRY_AFTER.lock() {
            *r = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
        }
        return None;
    }
    decode_intel_perf_status_voltage(out[0])
}

pub fn release_cpu_voltage() {
    if let Ok(mut guard) = CPU_VOLT_PIO.lock() {
        *guard = None;
    }
}

struct CpuPowerPdh {
    query: isize,
    pkg_counter: isize,
    pp0_counter: isize,
}

impl Drop for CpuPowerPdh {
    fn drop(&mut self) {
        if self.query != 0 {
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}

static CPU_POWER_PDH: Mutex<Option<CpuPowerPdh>> = Mutex::new(None);
static CPU_POWER_RETRY_AFTER: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn convert_mw_to_watts(mw: f64) -> Option<f32> {
    if !mw.is_finite() || mw <= 0.0 || mw > 500_000.0 {
        return None;
    }
    Some((mw / 1000.0) as f32)
}

/// Samples CPU package (`use_pp0 = false`, `RAPL_Package0_PKG`) or core (`use_pp0 = true`,
/// `RAPL_Package0_PP0`) power in watts via Windows built-in Energy Meter PDH counters.
pub fn sample_cpu_power_w(use_pp0: bool) -> Option<f32> {
    use windows_sys::Win32::System::Performance::{PdhGetFormattedCounterValue, PDH_FMT_COUNTERVALUE};
    if let Ok(r) = CPU_POWER_RETRY_AFTER.lock() {
        if r.is_some_and(|at| std::time::Instant::now() < at) {
            return None;
        }
    }
    let Ok(mut guard) = CPU_POWER_PDH.lock() else {
        return None;
    };
    unsafe {
        if guard.is_none() {
            let mut query = 0isize;
            if PdhOpenQueryW(null(), 0, &mut query) != ERROR_SUCCESS || query == 0 {
                return None;
            }
            let pkg_path = crate::native::sys_util::wide(
                r"\Energy Meter(RAPL_Package0_PKG)\Power",
            );
            let mut pkg_counter = 0isize;
            if PdhAddEnglishCounterW(query, pkg_path.as_ptr(), 0, &mut pkg_counter) != ERROR_SUCCESS
            {
                pkg_counter = 0;
            }

            let pp0_path = crate::native::sys_util::wide(
                r"\Energy Meter(RAPL_Package0_PP0)\Power",
            );
            let mut pp0_counter = 0isize;
            if PdhAddEnglishCounterW(query, pp0_path.as_ptr(), 0, &mut pp0_counter) != ERROR_SUCCESS
            {
                pp0_counter = 0;
            }

            if pkg_counter == 0 && pp0_counter == 0 {
                PdhCloseQuery(query);
                if let Ok(mut r) = CPU_POWER_RETRY_AFTER.lock() {
                    *r = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
                }
                return None;
            }
            let handle = CpuPowerPdh {
                query,
                pkg_counter,
                pp0_counter,
            };
            if PdhCollectQueryData(handle.query) != ERROR_SUCCESS {
                return None;
            }
            *guard = Some(handle);
            return None;
        }
        let pdh = guard.as_ref()?;
        let counter = if use_pp0 {
            pdh.pp0_counter
        } else {
            pdh.pkg_counter
        };
        if counter == 0 {
            return None;
        }
        if PdhCollectQueryData(pdh.query) != ERROR_SUCCESS {
            *guard = None;
            return None;
        }
        let mut val: PDH_FMT_COUNTERVALUE = zeroed();
        if PdhGetFormattedCounterValue(counter, PDH_FMT_DOUBLE, null_mut(), &mut val)
            != ERROR_SUCCESS
            || !matches!(val.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)
        {
            return None;
        }
        convert_mw_to_watts(val.Anonymous.doubleValue)
    }
}

struct AcpiTempPdh {
    query: isize,
    hp_counter: isize,
    std_counter: isize,
}

impl Drop for AcpiTempPdh {
    fn drop(&mut self) {
        if self.query != 0 {
            unsafe {
                PdhCloseQuery(self.query);
            }
        }
    }
}

static ACPI_TEMP_PDH: Mutex<Option<AcpiTempPdh>> = Mutex::new(None);

fn kelvin_to_celsius(raw: f64, high_precision: bool) -> Option<u8> {
    if !raw.is_finite() {
        return None;
    }
    let c = if high_precision {
        raw / 10.0 - 273.15
    } else {
        raw - 273.15
    };
    if (1.0..=120.0).contains(&c) {
        Some(c.round() as u8)
    } else {
        None
    }
}

/// Samples the highest valid ACPI thermal zone temperature (°C) via Windows PDH.
/// Note: some laptops report a static or ambient value on `\_TZ.TZ00`.
pub fn sample_acpi_temp_c() -> Option<u8> {
    let Ok(mut guard) = ACPI_TEMP_PDH.lock() else {
        return None;
    };
    unsafe {
        if guard.is_none() {
            let mut query = 0isize;
            if PdhOpenQueryW(null(), 0, &mut query) != ERROR_SUCCESS || query == 0 {
                return None;
            }
            let hp_path = crate::native::sys_util::wide(
                r"\Thermal Zone Information(*)\High Precision Temperature",
            );
            let mut hp_counter = 0isize;
            if PdhAddEnglishCounterW(query, hp_path.as_ptr(), 0, &mut hp_counter) != ERROR_SUCCESS {
                hp_counter = 0;
            }

            let std_path =
                crate::native::sys_util::wide(r"\Thermal Zone Information(*)\Temperature");
            let mut std_counter = 0isize;
            if PdhAddEnglishCounterW(query, std_path.as_ptr(), 0, &mut std_counter) != ERROR_SUCCESS
            {
                std_counter = 0;
            }

            if hp_counter == 0 && std_counter == 0 {
                PdhCloseQuery(query);
                return None;
            }
            let handle = AcpiTempPdh {
                query,
                hp_counter,
                std_counter,
            };
            *guard = Some(handle);
        }
        let pdh = guard.as_ref()?;
        if PdhCollectQueryData(pdh.query) != ERROR_SUCCESS {
            *guard = None;
            return None;
        }
        let mut best: Option<u8> = None;
        if let Some(items) = read_pdh_double_items(pdh.hp_counter) {
            for (_, status, val) in items {
                if matches!(status, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA) {
                    if let Some(c) = kelvin_to_celsius(val, true) {
                        best = Some(best.map_or(c, |p| p.max(c)));
                    }
                }
            }
        }
        if best.is_none() {
            if let Some(items) = read_pdh_double_items(pdh.std_counter) {
                for (_, status, val) in items {
                    if matches!(status, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA) {
                        if let Some(c) = kelvin_to_celsius(val, false) {
                            best = Some(best.map_or(c, |p| p.max(c)));
                        }
                    }
                }
            }
        }
        best
    }
}

/// Samples discrete GPU engine utilization using passive DXGI + Windows PDH counters.
/// Never queries iGPU utilization or NVML so an idle discrete GPU stays in D3cold.
pub fn sample_gpu_load_pct() -> Option<f32> {
    let s = sample_gpu_activity_inner(false);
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
    fn converts_rapl_mw_and_acpi_kelvin() {
        assert_eq!(convert_mw_to_watts(36_837.66).map(|w| w.round() as u32), Some(37));
        assert_eq!(convert_mw_to_watts(0.0), None);
        assert_eq!(convert_mw_to_watts(-50.0), None);
        assert_eq!(kelvin_to_celsius(3382.0, true), Some(65));
        assert_eq!(kelvin_to_celsius(283.0, false), Some(10));
        assert_eq!(kelvin_to_celsius(0.0, false), None);

        // IA32_PERF_STATUS (0x198): bits 47:32 = VID * 8192 -> 7946 / 8192 = 0.96997V
        let raw_097v = (7946u64 << 32) | 0x0000_2600;
        let v = decode_intel_perf_status_voltage(raw_097v).unwrap();
        assert!((v - 0.97).abs() < 0.005);
        assert_eq!(decode_intel_perf_status_voltage(0), None);
        assert_eq!(decode_intel_perf_status_voltage(0xFFFFu64 << 32), None);
    }

    #[test]
    fn computes_actual_cpu_freq_and_handles_rollover_and_invalid_states() {
        let s = |status, first, second| RawPerfSample {
            status,
            first,
            second,
        };
        assert_eq!(
            compute_actual_cpu_freq_mhz(
                s(PDH_CSTATUS_VALID_DATA, 1_000, 10),
                s(PDH_CSTATUS_NEW_DATA, 430_100, 110),
            ),
            Some(4291)
        );
        // 32-bit unsigned PERF_AVERAGE_BASE rollover: (50u32).wrapping_sub(4294967246) == 100
        assert_eq!(
            compute_actual_cpu_freq_mhz(
                s(PDH_CSTATUS_VALID_DATA, 10_000, u32::MAX - 49),
                s(PDH_CSTATUS_VALID_DATA, 439_100, 50),
            ),
            Some(4291)
        );
        // Zero denominator, numerator reset, invalid PDH status, and out-of-range frequency
        assert_eq!(
            compute_actual_cpu_freq_mhz(
                s(PDH_CSTATUS_VALID_DATA, 10_000, 200),
                s(PDH_CSTATUS_VALID_DATA, 50_000, 200),
            ),
            None
        );
        assert_eq!(
            compute_actual_cpu_freq_mhz(
                s(PDH_CSTATUS_VALID_DATA, 50_000, 100),
                s(PDH_CSTATUS_VALID_DATA, 10_000, 200),
            ),
            None
        );
        assert_eq!(
            compute_actual_cpu_freq_mhz(
                s(0x8000_07D5, 1_000, 10),
                s(PDH_CSTATUS_VALID_DATA, 430_100, 110),
            ),
            None
        );
        assert_eq!(
            compute_actual_cpu_freq_mhz(
                s(PDH_CSTATUS_VALID_DATA, 0, 0),
                s(PDH_CSTATUS_VALID_DATA, 1_080_300, 100),
            ),
            None
        );
    }

    #[test]
    fn computes_weighted_per_core_freq_on_hybrid_and_multi_numa_topologies() {
        assert_eq!(parse_cpu_instance("0,0"), Some((0, 0)));
        assert_eq!(parse_cpu_instance("0,13"), Some((0, 13)));
        assert_eq!(parse_cpu_instance("1,0"), Some((1, 0)));
        assert_eq!(parse_cpu_instance("_Total"), None);
        assert_eq!(parse_cpu_instance("0,_Total"), None);
        assert_eq!(parse_cpu_instance("1,_Total"), None);

        let valid = |first, second| RawPerfSample {
            status: PDH_CSTATUS_VALID_DATA,
            first,
            second,
        };

        // Intel Core Ultra 5 225H: 4 P-cores (1700 MHz, 4560 MHz @ weight 7500),
        // 8 E-cores (1300 MHz, 3850 MHz @ weight 2500 -> 296.15%, well above 255%),
        // 2 idle LP-E cores (700 MHz, weight 0) must not dilute active frequency.
        let mut prev = HashMap::new();
        let mut curr = HashMap::new();
        let mut nom = HashMap::new();

        for i in 0..4u32 {
            prev.insert((0, i), valid(1_000_000, u32::MAX - 999));
            curr.insert((0, i), valid(1_000_000 + 2_011_765, 6_500)); // db=7500 via u32 rollover
            nom.insert((0, i), 1700.0);
        }
        for i in 4..12u32 {
            prev.insert((0, i), valid(500_000, 100));
            curr.insert((0, i), valid(500_000 + 740_385, 2_600)); // db=2500
            nom.insert((0, i), 1300.0);
        }
        for i in 12..14u32 {
            prev.insert((0, i), valid(100_000, 50));
            curr.insert((0, i), valid(100_000, 50)); // idle LP-E (db=0)
            nom.insert((0, i), 700.0);
        }
        assert_eq!(
            compute_weighted_per_core_cpu_freq_mhz(&prev, &curr, &nom),
            Some(4276)
        );

        // Homogeneous cores: Formula 2 equals nominal * aggregate % / 100 identically.
        let mut homo_prev = HashMap::new();
        let mut homo_curr = HashMap::new();
        let mut homo_nom = HashMap::new();
        homo_prev.insert((0, 0), valid(0, 0));
        homo_curr.insert((0, 0), valid(150_000, 1_000)); // 150% -> 4500 MHz (weight 1000)
        homo_nom.insert((0, 0), 3000.0);
        homo_prev.insert((1, 0), valid(0, 0)); // NUMA node 1, local index 0 (distinct from (0, 0))
        homo_curr.insert((1, 0), valid(330_000, 3_000)); // 110% -> 3300 MHz (weight 3000)
        homo_nom.insert((1, 0), 3000.0);
        assert_eq!(
            compute_weighted_per_core_cpu_freq_mhz(&homo_prev, &homo_curr, &homo_nom),
            Some(3600)
        );
    }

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
