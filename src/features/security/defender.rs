//! Microsoft Defender control adapter: native WMI COM (`root\Microsoft\Windows\Defender`)
//! for status/preferences/exclusions/threat history, and `MpCmdRun.exe` directly for scans,
//! signature updates, and quarantine restore. Never bypasses Tamper Protection or stops WinDefend.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefenderRunningMode {
    Normal,
    Passive,
    SxsPassive,
    Disabled,
    Unknown,
}

impl DefenderRunningMode {
    pub fn from_wmi(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("normal") => Self::Normal,
            Some("passive") | Some("passive mode") => Self::Passive,
            Some("sxs passive mode") => Self::SxsPassive,
            Some("disabled") | Some("not running") => Self::Disabled,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefenderStatus {
    pub available: bool,
    pub running_mode: Option<DefenderRunningMode>,
    pub is_tamper_protected: Option<bool>,
    pub antivirus_enabled: Option<bool>,
    pub realtime_enabled: Option<bool>,
    pub behavior_enabled: Option<bool>,
    pub ioav_enabled: Option<bool>,
    pub nis_enabled: Option<bool>,
    pub on_access_enabled: Option<bool>,
    pub sig_version: Option<String>,
    pub sig_updated_unix: Option<i64>,
    pub quick_scan_age_days: Option<u32>,
    pub full_scan_age_days: Option<u32>,
    pub quick_scan_end_unix: Option<i64>,
    pub full_scan_end_unix: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefenderPreferences {
    pub disable_realtime: Option<bool>,
    pub disable_behavior: Option<bool>,
    pub disable_ioav: Option<bool>,
    pub disable_ips: Option<bool>,
    pub maps_reporting: Option<u32>,
    pub submit_samples: Option<u32>,
    pub pua_protection: Option<u32>,
    pub exclusions_readable: bool,
    pub exclusion_paths: Vec<String>,
    pub exclusion_processes: Vec<String>,
    pub exclusion_extensions: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefenderOverview {
    pub status: DefenderStatus,
    pub prefs: DefenderPreferences,
    pub mp_cmd_available: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PreferencePatch {
    pub disable_realtime: Option<bool>,
    pub disable_behavior: Option<bool>,
    pub disable_ioav: Option<bool>,
    pub maps_reporting: Option<u32>,
    pub submit_samples: Option<u32>,
    pub pua_protection: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusionKind {
    Path,
    Process,
    Extension,
}

impl ExclusionKind {
    fn wmi_prop(self) -> &'static str {
        match self {
            Self::Path => "ExclusionPath",
            Self::Process => "ExclusionProcess",
            Self::Extension => "ExclusionExtension",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefenderThreat {
    pub threat_id: String,
    pub threat_name: String,
    pub severity_id: u32,
    pub category_id: u32,
    pub is_active: bool,
    pub action_success: Option<bool>,
    pub detected_unix: Option<i64>,
    pub resources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuarantineItem {
    pub threat_name: String,
    pub details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanKind {
    Quick,
    Full,
    CustomPath(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOutcome {
    Clean { elapsed_ms: u64 },
    ThreatsFound { elapsed_ms: u64, summary: String },
    Cancelled { elapsed_ms: u64 },
    Unavailable(String),
    Failed(String),
}

const DEFENDER_NS: &str = r"root\Microsoft\Windows\Defender";

pub fn mp_cmd_run_path() -> Option<PathBuf> {
    let pf = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    let p = pf.join("Windows Defender").join("MpCmdRun.exe");
    p.is_file().then_some(p)
}

fn clean_age(raw: Option<u32>) -> Option<u32> {
    raw.filter(|&v| v != u32::MAX && v < 100_000)
}

fn parse_exclusions(raw: Option<Vec<String>>) -> (bool, Vec<String>) {
    let Some(items) = raw else {
        return (true, Vec::new());
    };
    if items
        .iter()
        .any(|s| s.to_ascii_lowercase().starts_with("n/a: must be an administrator"))
    {
        return (false, Vec::new());
    }
    let cleaned = items
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    (true, cleaned)
}

#[cfg(windows)]
pub fn query_overview() -> DefenderOverview {
    use crate::native::wmi;
    let mp_cmd_available = mp_cmd_run_path().is_some();

    let mut status = DefenderStatus::default();
    let mut error = None;

    match wmi::query_rows(DEFENDER_NS, "SELECT * FROM MSFT_MpComputerStatus", 3000, 1) {
        Ok(mut rows) => {
            if let Some(row) = rows.pop() {
                status.available = true;
                status.running_mode = row.string("AMRunningMode").map(|s| DefenderRunningMode::from_wmi(Some(&s)));
                status.is_tamper_protected = row.bool("IsTamperProtected");
                status.antivirus_enabled = row.bool("AntivirusEnabled");
                status.realtime_enabled = row.bool("RealTimeProtectionEnabled");
                status.behavior_enabled = row.bool("BehaviorMonitorEnabled");
                status.ioav_enabled = row.bool("IoavProtectionEnabled");
                status.nis_enabled = row.bool("NISEnabled");
                status.on_access_enabled = row.bool("OnAccessProtectionEnabled");
                status.sig_version = row.string("AntivirusSignatureVersion");
                status.sig_updated_unix = row.cim_datetime_unix("AntivirusSignatureLastUpdated");
                status.quick_scan_age_days = clean_age(row.u32("QuickScanAge"));
                status.full_scan_age_days = clean_age(row.u32("FullScanAge"));
                status.quick_scan_end_unix = row.cim_datetime_unix("QuickScanEndTime");
                status.full_scan_end_unix = row.cim_datetime_unix("FullScanEndTime");
            }
        }
        Err(e) => {
            error = Some(e);
        }
    }

    let mut prefs = DefenderPreferences::default();
    match wmi::query_rows(DEFENDER_NS, "SELECT * FROM MSFT_MpPreference", 3000, 1) {
        Ok(mut rows) => {
            if let Some(row) = rows.pop() {
                prefs.disable_realtime = row.bool("DisableRealtimeMonitoring");
                prefs.disable_behavior = row.bool("DisableBehaviorMonitoring");
                prefs.disable_ioav = row.bool("DisableIOAVProtection");
                prefs.disable_ips = row.bool("DisableIntrusionPreventionSystem");
                prefs.maps_reporting = row.u32("MAPSReporting");
                prefs.submit_samples = row.u32("SubmitSamplesConsent");
                prefs.pua_protection = row.u32("PUAProtection");
                let (r1, paths) = parse_exclusions(row.string_array("ExclusionPath"));
                let (r2, procs) = parse_exclusions(row.string_array("ExclusionProcess"));
                let (r3, exts) = parse_exclusions(row.string_array("ExclusionExtension"));
                prefs.exclusions_readable = r1 && r2 && r3;
                prefs.exclusion_paths = paths;
                prefs.exclusion_processes = procs;
                prefs.exclusion_extensions = exts;
            }
        }
        Err(e) => {
            if error.is_none() {
                error = Some(e);
            }
        }
    }

    DefenderOverview {
        status,
        prefs,
        mp_cmd_available,
        error,
    }
}

#[cfg(not(windows))]
pub fn query_overview() -> DefenderOverview {
    DefenderOverview::default()
}

fn friendly_wmi_error(hr: i32, raw: String) -> String {
    match hr as u32 {
        0x8007_0005 => "拒绝访问：请以管理员身份运行 MagicDeck，或在 Windows 安全中心修改".into(),
        0x8001_06ba | 0x8004_1001 => {
            if raw.to_ascii_lowercase().contains("access") {
                "拒绝访问：该选项可能受篡改防护或组策略锁定".into()
            } else {
                format!("Windows Defender 拒绝了修改（可能受篡改防护锁定）：{raw}")
            }
        }
        0x8004_1002 | 0x8004_1017 => format!("当前系统版本不支持该 Defender 策略参数：{raw}"),
        _ => format!("Defender 设置修改失败（0x{:08X}）：{raw}", hr as u32),
    }
}

#[cfg(windows)]
pub fn set_preference_patch(patch: &PreferencePatch) -> Result<(), String> {
    use crate::native::wmi::{self, WmiArg};

    let mut args: Vec<(&str, WmiArg)> = Vec::new();
    if let Some(v) = patch.disable_realtime {
        args.push(("DisableRealtimeMonitoring", WmiArg::Bool(v)));
    }
    if let Some(v) = patch.disable_behavior {
        args.push(("DisableBehaviorMonitoring", WmiArg::Bool(v)));
    }
    if let Some(v) = patch.disable_ioav {
        args.push(("DisableIOAVProtection", WmiArg::Bool(v)));
    }
    if let Some(v) = patch.maps_reporting {
        args.push(("MAPSReporting", WmiArg::U32(v.min(2))));
    }
    if let Some(v) = patch.submit_samples {
        args.push(("SubmitSamplesConsent", WmiArg::U32(v.min(3))));
    }
    if let Some(v) = patch.pua_protection {
        args.push(("PUAProtection", WmiArg::U32(v.min(2))));
    }
    if args.is_empty() {
        return Ok(());
    }
    wmi::exec_static_method(DEFENDER_NS, "MSFT_MpPreference", "Set", &args)
        .map_err(|(hr, msg)| friendly_wmi_error(hr, msg))
}

#[cfg(not(windows))]
pub fn set_preference_patch(_patch: &PreferencePatch) -> Result<(), String> {
    Err("Unsupported platform".into())
}

pub(super) fn decode_windows_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, CP_OEMCP, MB_ERR_INVALID_CHARS};
        if bytes.is_empty() {
            return String::new();
        }
        for cp in [CP_OEMCP, CP_ACP] {
            let needed = unsafe { MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes, None) };
            if needed > 0 {
                let mut wbuf = vec![0u16; needed as usize];
                let written = unsafe {
                    MultiByteToWideChar(cp, MB_ERR_INVALID_CHARS, bytes, Some(&mut wbuf))
                };
                if written > 0 {
                    return String::from_utf16_lossy(&wbuf[..written as usize]);
                }
            }
        }
    }
    String::from_utf8_lossy(bytes).to_string()
}

pub fn validate_exclusion(kind: ExclusionKind, raw: &str) -> Result<String, String> {
    let val = raw.trim();
    if val.is_empty() || val.chars().any(char::is_control) {
        return Err("排除项不能为空或包含控制字符".into());
    }
    match kind {
        ExclusionKind::Path => {
            let unprefixed = val
                .strip_prefix(r"\\?\")
                .or_else(|| val.strip_prefix(r"\\.\"))
                .unwrap_or(val);
            let stripped = unprefixed.trim_end_matches(['\\', '/', '*', '?', ' ']);
            let is_bare_drive = stripped.len() == 2
                && stripped.as_bytes()[0].is_ascii_alphabetic()
                && stripped.as_bytes()[1] == b':';
            let wildcard_only = val
                .trim_matches(|c: char| matches!(c, '*' | '?' | '.' | '\\' | '/' | ' '))
                .is_empty();
            if is_bare_drive || wildcard_only || (val.len() <= 3 && val.ends_with(['\\', '/'])) {
                return Err("拒绝添加整盘或通配符根目录作为排除项".into());
            }
        }
        ExclusionKind::Process => {
            let wildcard_only = val
                .trim_matches(|c: char| matches!(c, '*' | '?' | '.' | ' '))
                .is_empty();
            if wildcard_only || val.eq_ignore_ascii_case("*.exe") || val.starts_with("*.") {
                return Err("拒绝添加全局通配符进程".into());
            }
        }
        ExclusionKind::Extension => {
            let meaningful = val.trim_matches(|c: char| matches!(c, '.' | ' '));
            if meaningful.is_empty()
                || val.contains(['\\', '/', '*', '?'])
            {
                return Err("扩展名格式无效（例如 .log 或 .tmp）".into());
            }
        }
    }
    Ok(val.to_string())
}

#[cfg(windows)]
pub fn add_exclusion(kind: ExclusionKind, raw: &str) -> Result<(), String> {
    use crate::native::wmi::{self, WmiArg};
    let clean = validate_exclusion(kind, raw)?;
    let args = [(kind.wmi_prop(), WmiArg::StringArray(vec![clean]))];
    wmi::exec_static_method(DEFENDER_NS, "MSFT_MpPreference", "Add", &args)
        .map_err(|(hr, msg)| friendly_wmi_error(hr, msg))
}

#[cfg(windows)]
pub fn remove_exclusion(kind: ExclusionKind, value: &str) -> Result<(), String> {
    use crate::native::wmi::{self, WmiArg};
    let clean = value.trim().to_string();
    if clean.is_empty() {
        return Err("排除项为空".into());
    }
    let args = [(kind.wmi_prop(), WmiArg::StringArray(vec![clean]))];
    wmi::exec_static_method(DEFENDER_NS, "MSFT_MpPreference", "Remove", &args)
        .map_err(|(hr, msg)| friendly_wmi_error(hr, msg))
}

#[cfg(not(windows))]
pub fn add_exclusion(_kind: ExclusionKind, _raw: &str) -> Result<(), String> {
    Err("Unsupported platform".into())
}

#[cfg(not(windows))]
pub fn remove_exclusion(_kind: ExclusionKind, _value: &str) -> Result<(), String> {
    Err("Unsupported platform".into())
}

#[cfg(windows)]
pub fn query_threats() -> Result<Vec<DefenderThreat>, String> {
    use crate::native::wmi;
    let mut threat_meta: HashMap<String, (String, u32, u32, bool)> = HashMap::new();
    if let Ok(rows) = wmi::query_rows(
        DEFENDER_NS,
        "SELECT ThreatID, ThreatName, SeverityID, CategoryID, IsActive FROM MSFT_MpThreat",
        3000,
        128,
    ) {
        for r in rows {
            if let Some(id) = r.string("ThreatID").or_else(|| r.u32("ThreatID").map(|v| v.to_string())) {
                let name = r.string("ThreatName").unwrap_or_else(|| format!("Threat #{id}"));
                let sev = r.u32("SeverityID").unwrap_or(0);
                let cat = r.u32("CategoryID").unwrap_or(0);
                let active = r.bool("IsActive").unwrap_or(false);
                threat_meta.insert(id, (name, sev, cat, active));
            }
        }
    }

    let det_rows = wmi::query_rows(
        DEFENDER_NS,
        "SELECT ThreatID, ActionSuccess, InitialDetectionTime, Resources FROM MSFT_MpThreatDetection",
        3000,
        128,
    )?;
    let mut out = Vec::with_capacity(det_rows.len());
    for r in det_rows {
        let id = r
            .string("ThreatID")
            .or_else(|| r.u32("ThreatID").map(|v| v.to_string()))
            .unwrap_or_default();
        let (name, sev, cat, active) = threat_meta
            .get(&id)
            .cloned()
            .unwrap_or_else(|| (format!("Threat #{id}"), 0, 0, false));
        out.push(DefenderThreat {
            threat_id: id,
            threat_name: name,
            severity_id: sev,
            category_id: cat,
            is_active: active,
            action_success: r.bool("ActionSuccess"),
            detected_unix: r.cim_datetime_unix("InitialDetectionTime"),
            resources: r.string_array("Resources").unwrap_or_default(),
        });
    }
    out.sort_by(|a, b| b.detected_unix.cmp(&a.detected_unix));
    Ok(out)
}

#[cfg(not(windows))]
pub fn query_threats() -> Result<Vec<DefenderThreat>, String> {
    Ok(Vec::new())
}

pub fn parse_quarantine_output(stdout: &str) -> Vec<QuarantineItem> {
    let mut items = Vec::new();
    let mut cur: Option<QuarantineItem> = None;
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("ThreatName").and_then(|s| s.trim_start().strip_prefix('=')) {
            if let Some(prev) = cur.take() {
                items.push(prev);
            }
            let name = rest.trim().to_string();
            if !name.is_empty() {
                cur = Some(QuarantineItem {
                    threat_name: name,
                    details: Vec::new(),
                });
            }
        } else if let Some(item) = cur.as_mut() {
            if item.details.len() < 8 {
                item.details.push(line.to_string());
            }
        }
    }
    if let Some(last) = cur {
        items.push(last);
    }
    items
}

#[cfg(windows)]
pub fn query_quarantine_list() -> Result<Vec<QuarantineItem>, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Some(exe) = mp_cmd_run_path() else {
        return Err("未找到 MpCmdRun.exe".into());
    };
    let out = std::process::Command::new(exe)
        .args(["-Restore", "-ListAll"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法调用 MpCmdRun.exe：{e}"))?;
    let stdout = decode_windows_bytes(&out.stdout);
    if !out.status.success() {
        let err = decode_windows_bytes(&out.stderr).trim().to_string();
        let detail = if !err.is_empty() { err } else { stdout.trim().to_string() };
        if detail.to_ascii_lowercase().contains("no quarantined") || out.status.code() == Some(2) {
            return Ok(Vec::new());
        }
        return Err(if detail.is_empty() {
            format!("MpCmdRun -Restore -ListAll 失败（退出码 {:?}）", out.status.code())
        } else {
            detail
        });
    }
    Ok(parse_quarantine_output(&stdout))
}

#[cfg(not(windows))]
pub fn query_quarantine_list() -> Result<Vec<QuarantineItem>, String> {
    Ok(Vec::new())
}

#[cfg(windows)]
pub fn restore_quarantine_item(threat_name: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let name = threat_name.trim();
    if name.is_empty() || name.starts_with('-') || name.chars().any(char::is_control) {
        return Err("无效的隔离项名称".into());
    }
    let Some(exe) = mp_cmd_run_path() else {
        return Err("未找到 MpCmdRun.exe".into());
    };
    let out = std::process::Command::new(exe)
        .args(["-Restore", "-Name", name])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法调用 MpCmdRun.exe：{e}"))?;
    if out.status.success() {
        Ok(format!("已还原：{name}"))
    } else {
        let msg = decode_windows_bytes(&out.stdout).trim().to_string();
        let err = decode_windows_bytes(&out.stderr).trim().to_string();
        Err(if !err.is_empty() { err } else if !msg.is_empty() { msg } else { format!("还原失败（退出码 {:?}）", out.status.code()) })
    }
}

#[cfg(not(windows))]
pub fn restore_quarantine_item(_threat_name: &str) -> Result<String, String> {
    Err("Unsupported platform".into())
}

#[cfg(windows)]
fn run_mpcmd_cancellable(args: &[String], cancel: &AtomicBool) -> Result<(Option<i32>, String, u64), ScanOutcome> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let Some(exe) = mp_cmd_run_path() else {
        return Err(ScanOutcome::Unavailable("未找到 Windows Defender 扫描工具 MpCmdRun.exe".into()));
    };
    let start = Instant::now();
    let mut child = std::process::Command::new(exe)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| ScanOutcome::Failed(format!("无法启动 MpCmdRun.exe：{e}")))?;

    // Drain both pipes concurrently so verbose MpCmdRun output cannot deadlock the child.
    let out_handle = child.stdout.take().map(|mut stdout| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        })
    });
    let err_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        })
    });

    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(h) = out_handle {
                let _ = h.join();
            }
            if let Some(h) = err_handle {
                let _ = h.join();
            }
            return Err(ScanOutcome::Cancelled {
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let out_bytes = out_handle.and_then(|h| h.join().ok()).unwrap_or_default();
                let err_bytes = err_handle.and_then(|h| h.join().ok()).unwrap_or_default();
                let stdout = decode_windows_bytes(&out_bytes);
                let stderr = decode_windows_bytes(&err_bytes);
                let tail = stdout
                    .lines()
                    .chain(stderr.lines())
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .last()
                    .unwrap_or("")
                    .to_string();
                return Ok((status.code(), tail, start.elapsed().as_millis() as u64));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = out_handle {
                    let _ = h.join();
                }
                if let Some(h) = err_handle {
                    let _ = h.join();
                }
                return Err(ScanOutcome::Failed(format!("等待扫描进程失败：{e}")));
            }
        }
    }
}

pub fn start_scan(kind: &ScanKind, cancel: &AtomicBool) -> ScanOutcome {
    #[cfg(windows)]
    {
        let args: Vec<String> = match kind {
            ScanKind::Quick => vec!["-Scan".into(), "-ScanType".into(), "1".into()],
            ScanKind::Full => vec!["-Scan".into(), "-ScanType".into(), "2".into()],
            ScanKind::CustomPath(path) => {
                if !path.exists() {
                    return ScanOutcome::Failed("所选扫描路径不存在".into());
                }
                vec![
                    "-Scan".into(),
                    "-ScanType".into(),
                    "3".into(),
                    "-File".into(),
                    path.to_string_lossy().to_string(),
                ]
            }
        };
        match run_mpcmd_cancellable(&args, cancel) {
            Ok((Some(0), _, elapsed_ms)) => ScanOutcome::Clean { elapsed_ms },
            Ok((Some(2), tail, elapsed_ms)) => ScanOutcome::ThreatsFound {
                elapsed_ms,
                summary: if tail.is_empty() {
                    "检测到威胁，请查看「历史与隔离」或 Windows 安全中心".into()
                } else {
                    tail
                },
            },
            Ok((code, tail, _)) => ScanOutcome::Failed(if tail.is_empty() {
                format!("Defender 扫描异常结束（退出码 {code:?}）")
            } else {
                tail
            }),
            Err(outcome) => outcome,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (kind, cancel);
        ScanOutcome::Unavailable("Unsupported platform".into())
    }
}

pub fn scan_file_sync(path: &Path, cancel: &AtomicBool) -> ScanOutcome {
    start_scan(&ScanKind::CustomPath(path.to_path_buf()), cancel)
}

pub fn update_signatures(cancel: &AtomicBool) -> Result<String, String> {
    #[cfg(windows)]
    {
        let args = vec!["-SignatureUpdate".to_string()];
        match run_mpcmd_cancellable(&args, cancel) {
            Ok((Some(0), tail, _)) => Ok(if tail.is_empty() {
                "病毒库已更新至最新版本".into()
            } else {
                tail
            }),
            Ok((code, tail, _)) => Err(if tail.is_empty() {
                format!("定义更新失败（退出码 {code:?}）")
            } else {
                tail
            }),
            Err(ScanOutcome::Cancelled { .. }) => Err("已取消定义更新".into()),
            Err(ScanOutcome::Unavailable(m)) | Err(ScanOutcome::Failed(m)) => Err(m),
            Err(ScanOutcome::Clean { .. } | ScanOutcome::ThreatsFound { .. }) => {
                Ok("定义更新完成".into())
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cancel;
        Err("Unsupported platform".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_sentinel_scan_age_and_parses_admin_notice() {
        assert_eq!(clean_age(Some(u32::MAX)), None);
        assert_eq!(clean_age(Some(66)), Some(66));
        let (ok, list) = parse_exclusions(Some(vec![
            "N/A: Must be an administrator to view exclusions".into(),
        ]));
        assert!(!ok);
        assert!(list.is_empty());
        let (ok2, list2) = parse_exclusions(Some(vec![r"D:\Games".into()]));
        assert!(ok2);
        assert_eq!(list2, vec![r"D:\Games"]);
    }

    #[test]
    fn validates_exclusions_safely() {
        assert!(validate_exclusion(ExclusionKind::Path, r"C:\").is_err());
        assert!(validate_exclusion(ExclusionKind::Path, "C:").is_err());
        assert!(validate_exclusion(ExclusionKind::Path, r"C:\*").is_err());
        assert!(validate_exclusion(ExclusionKind::Path, r"\\?\C:\").is_err());
        assert!(validate_exclusion(ExclusionKind::Path, "*").is_err());
        assert!(validate_exclusion(ExclusionKind::Path, ".*").is_err());
        assert!(validate_exclusion(ExclusionKind::Path, r"D:\Desktop\tmp").is_ok());
        assert!(validate_exclusion(ExclusionKind::Process, "*.exe").is_err());
        assert!(validate_exclusion(ExclusionKind::Process, "*.dll").is_err());
        assert!(validate_exclusion(ExclusionKind::Process, "*.*").is_err());
        assert!(validate_exclusion(ExclusionKind::Process, "demo.exe").is_ok());
        assert!(validate_exclusion(ExclusionKind::Extension, ".*").is_err());
        assert!(validate_exclusion(ExclusionKind::Extension, "*").is_err());
        assert!(validate_exclusion(ExclusionKind::Extension, ".log").is_ok());
    }

    #[test]
    fn parses_mpcmdrun_restore_listall() {
        let sample = "
The following items are quarantined:

ThreatName = Trojan:Win32/Test!rfn
    file:C:\\Users\\demo\\a.exe
    quarantined at: 2026-12-20

ThreatName = PUA:Win32/Demo
    file:C:\\Users\\demo\\b.exe
";
        let items = parse_quarantine_output(sample);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].threat_name, "Trojan:Win32/Test!rfn");
        assert_eq!(items[0].details.len(), 2);
        assert_eq!(items[1].threat_name, "PUA:Win32/Demo");
    }

    #[test]
    #[ignore]
    fn live_windows_security_read_smoke() {
        eprintln!("[1] query_all_providers...");
        let providers = crate::features::security::query_all_providers();
        eprintln!("[1] OK: {providers:?}");
        eprintln!("[2] query_registered_products...");
        let products = crate::features::security::query_registered_products();
        eprintln!("[2] OK: {products:?}");
        eprintln!("[3] query_overview...");
        let overview = query_overview();
        eprintln!("[3] OK: {:?}", overview.status);
        eprintln!("[4] firewall::query_status...");
        let fw = crate::features::security::firewall::query_status();
        eprintln!("[4] OK: {fw:?}");
        eprintln!("[5] query_threats...");
        let threats = query_threats();
        eprintln!("[5] OK: {:?}", threats.as_ref().map(|v| v.len()));
        assert!(providers.is_ok());
        assert!(overview.status.available);
        assert!(fw.any_known());
    }
}
