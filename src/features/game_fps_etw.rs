//! Lightweight real-time ETW frame-rate monitor (zero DLL injection, zero extra binaries).
//!
//! Subscribes to `Microsoft-Windows-DXGI` (`Present_Start` / `PresentMultiplaneOverlay_Start`),
//! `Microsoft-Windows-D3D9` (`Present_Start`), and `Microsoft-Windows-DxgKrnl` (`PresentInfo`)
//! only while a monitored game session is active. Stops immediately when leaving the game.

use std::collections::VecDeque;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, StartTraceW,
    CONTROLTRACE_HANDLE, ENABLE_TRACE_PARAMETERS, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_RAW_TIMESTAMP, PROCESS_TRACE_MODE_REAL_TIME,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

const SESSION_NAME: &str = "MagicDeck-GameFps";

/// Microsoft-Windows-DXGI: `Present_Start` (42), `PresentMultiplaneOverlay_Start` (55).
const DXGI_PROVIDER: GUID = GUID::from_u128(0xCA11_C036_0102_4A2D_A6AD_F03C_FED5_D3C9);
const DXGI_PRESENT_START: u16 = 42;
const DXGI_PRESENT_MPO_START: u16 = 55;
const DXGI_PRESENT_TEST_FLAG: u32 = 1;

/// Microsoft-Windows-D3D9: `Present_Start` (1).
const D3D9_PROVIDER: GUID = GUID::from_u128(0x783A_CA0A_790E_4D7F_8451_AA85_0511_C6B9);
const D3D9_PRESENT_START: u16 = 1;

/// Microsoft-Windows-DxgKrnl: `PresentInfo` (0xB8) — captures Vulkan / OpenGL presents.
const DXGKRNL_PROVIDER: GUID = GUID::from_u128(0x802E_C45A_1E99_4B83_9920_87C9_8277_BA9D);
const DXGKRNL_PRESENT_INFO: u16 = 0xB8;
const DXGKRNL_KEYWORDS: u64 = 0x0000_0000_0800_0001; // Base | Present

/// `win:LogAlways`, `Events | <provider>_Analytic`.
const PRESENT_KEYWORDS: u64 = 0x8000_0000_0000_0002;

/// `EVENT_TRACE_USE_MS_FLUSH_TIMER` (Win8+): FlushTimer interpreted as milliseconds.
const EVENT_TRACE_USE_MS_FLUSH_TIMER: u32 = 0x10;
const FLUSH_TIMER_MS: u32 = 80;
const WNODE_FLAG_TRACED_GUID: u32 = 0x0002_0000;

const FPS_WINDOW_S: f64 = 0.5;
const LOW1_WINDOW_S: f64 = 5.0;
const STALE_TIMEOUT_S: f64 = 1.0;
const API_PRIORITY_WINDOW_S: f64 = 2.0;
const MAX_FRAME_MS: f32 = 1000.0;
const MAX_STORED_FRAMES: usize = 2400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentSource {
    Api,
    Kernel,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FpsSnapshot {
    pub fps: Option<f32>,
    pub low_1pct_fps: Option<f32>,
    pub avg_frametime_ms: Option<f32>,
    pub sample_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EtwStatus {
    Stopped,
    Running(u32),
    AccessDenied,
    Error(String),
}

impl EtwStatus {
    pub fn as_label(&self) -> String {
        match self {
            Self::Stopped => "ETW 未启动".into(),
            Self::Running(0) => "ETW 已就绪".into(),
            Self::Running(pid) => format!("ETW 已挂载 PID {pid}"),
            Self::AccessDenied => "ETW 权限不足（需管理员）".into(),
            Self::Error(msg) => format!("ETW 错误：{msg}"),
        }
    }
}

#[derive(Default)]
struct FrameRing {
    qpc_freq: f64,
    last_present: Option<i64>,
    last_api_present: Option<i64>,
    source: Option<PresentSource>,
    /// `(qpc_timestamp, frame_time_ms)`
    frames: VecDeque<(i64, f32)>,
}

impl FrameRing {
    fn clear(&mut self) {
        self.last_present = None;
        self.last_api_present = None;
        self.source = None;
        self.frames.clear();
    }

    fn record_present(&mut self, qpc_ts: i64, source: PresentSource) {
        if self.qpc_freq <= 0.0 {
            return;
        }
        let api_timeout = (API_PRIORITY_WINDOW_S * self.qpc_freq) as i64;
        if source == PresentSource::Api {
            self.last_api_present = Some(qpc_ts);
        } else if self
            .last_api_present
            .is_some_and(|t| qpc_ts.saturating_sub(t) < api_timeout)
        {
            // Already received DXGI/D3D9 API present for this frame; skip kernel duplicate.
            return;
        }
        if self.source != Some(source) {
            self.source = Some(source);
            self.last_present = None;
        }
        if let Some(prev) = self.last_present.replace(qpc_ts) {
            let dt = qpc_ts.saturating_sub(prev);
            let ms = (dt as f64 / self.qpc_freq * 1000.0) as f32;
            if ms > 0.2 && ms < MAX_FRAME_MS {
                self.frames.push_back((qpc_ts, ms));
                if self.frames.len() > MAX_STORED_FRAMES {
                    self.frames.pop_front();
                }
            }
        }
        let keep_ticks = (LOW1_WINDOW_S * self.qpc_freq) as i64;
        while self
            .frames
            .front()
            .is_some_and(|&(t, _)| qpc_ts.saturating_sub(t) > keep_ticks)
        {
            self.frames.pop_front();
        }
    }

    fn snapshot(&mut self, now_qpc: i64) -> FpsSnapshot {
        if self.qpc_freq <= 0.0 {
            return FpsSnapshot::default();
        }
        let stale_ticks = (STALE_TIMEOUT_S * self.qpc_freq) as i64;
        if let Some(last) = self.last_present {
            if now_qpc.saturating_sub(last) > stale_ticks {
                return FpsSnapshot::default();
            }
        } else {
            return FpsSnapshot::default();
        }
        let keep_ticks = (LOW1_WINDOW_S * self.qpc_freq) as i64;
        while self
            .frames
            .front()
            .is_some_and(|&(t, _)| now_qpc.saturating_sub(t) > keep_ticks)
        {
            self.frames.pop_front();
        }
        if self.frames.is_empty() {
            return FpsSnapshot::default();
        }

        let fps_lo = now_qpc.saturating_sub((FPS_WINDOW_S * self.qpc_freq) as i64);
        let mut win_sum_ms = 0.0f64;
        let mut win_count = 0usize;
        for &(ts, ms) in self.frames.iter().rev() {
            if ts < fps_lo {
                break;
            }
            win_sum_ms += f64::from(ms);
            win_count += 1;
        }
        let (fps, avg_frametime_ms) = if win_count >= 2 && win_sum_ms > 0.0 {
            let avg_ms = win_sum_ms / win_count as f64;
            (Some((1000.0 / avg_ms).clamp(1.0, 2000.0) as f32), Some(avg_ms as f32))
        } else {
            (None, None)
        };

        // 1% Low: inverse mean frametime of the slowest 1% frames over the 5-second ring buffer.
        // Needs at least 20 frames so a single startup hitch does not dominate immediately.
        let low_1pct_fps = if self.frames.len() >= 20 {
            let mut sorted: Vec<f32> = self.frames.iter().map(|&(_, ms)| ms).collect();
            sorted.sort_unstable_by(|a, b| a.total_cmp(b));
            let k = ((sorted.len() as f64 * 0.01).ceil() as usize)
                .max(1)
                .min(sorted.len());
            let slow_sum: f64 = sorted[sorted.len() - k..]
                .iter()
                .map(|&ms| f64::from(ms))
                .sum();
            let slow_avg_ms = slow_sum / k as f64;
            if slow_avg_ms > 0.2 {
                Some((1000.0 / slow_avg_ms).clamp(1.0, 2000.0) as f32)
            } else {
                None
            }
        } else {
            None
        };

        FpsSnapshot {
            fps,
            low_1pct_fps,
            avg_frametime_ms,
            sample_count: self.frames.len(),
        }
    }
}

static TARGET_PID: AtomicU32 = AtomicU32::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
static ACCESS_DENIED_BACKOFF: AtomicBool = AtomicBool::new(false);
static RING: OnceLock<Mutex<FrameRing>> = OnceLock::new();
static STATUS: OnceLock<Mutex<EtwStatus>> = OnceLock::new();
static CAPTURE: Mutex<Option<CaptureHandle>> = Mutex::new(None);

struct CaptureHandle {
    session_handle: u64,
    trace_handle: u64,
    worker: Option<JoinHandle<()>>,
}

fn ring() -> &'static Mutex<FrameRing> {
    RING.get_or_init(|| Mutex::new(FrameRing::default()))
}

fn status_lock() -> &'static Mutex<EtwStatus> {
    STATUS.get_or_init(|| Mutex::new(EtwStatus::Stopped))
}

fn set_status(st: EtwStatus) {
    if let Ok(mut g) = status_lock().lock() {
        *g = st;
    }
}

pub fn current_status() -> EtwStatus {
    status_lock()
        .lock()
        .map(|g| g.clone())
        .unwrap_or(EtwStatus::Stopped)
}

pub fn is_running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

pub fn target_pid() -> u32 {
    TARGET_PID.load(Ordering::Relaxed)
}

pub fn set_target_pid(pid: u32) {
    if let Ok(mut r) = ring().lock() {
        if TARGET_PID.swap(pid, Ordering::SeqCst) != pid {
            r.clear();
        }
    }
    if RUNNING.load(Ordering::SeqCst) {
        set_status(EtwStatus::Running(pid));
    }
}

pub fn read_snapshot() -> FpsSnapshot {
    if !RUNNING.load(Ordering::Relaxed) || TARGET_PID.load(Ordering::Relaxed) == 0 {
        return FpsSnapshot::default();
    }
    let now_qpc = query_qpc();
    ring()
        .lock()
        .map(|mut r| r.snapshot(now_qpc))
        .unwrap_or_default()
}

fn query_qpc() -> i64 {
    let mut counter = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    counter
}

fn query_qpc_freq() -> f64 {
    let mut freq = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    freq.max(1) as f64
}

#[repr(C)]
struct TracePropsBuf {
    props: EVENT_TRACE_PROPERTIES,
    logger_name: [u16; 128],
}

impl TracePropsBuf {
    fn new(name: &str) -> Self {
        let mut props = EVENT_TRACE_PROPERTIES::default();
        props.Wnode.BufferSize = size_of::<Self>() as u32;
        props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        props.Wnode.ClientContext = 1; // QPC timestamps
        props.BufferSize = 64; // 64 KB buffers
        props.MinimumBuffers = 2;
        props.MaximumBuffers = 8;
        props.LogFileMode = EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_USE_MS_FLUSH_TIMER;
        props.FlushTimer = FLUSH_TIMER_MS;
        props.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        let mut logger_name = [0u16; 128];
        for (i, ch) in name.encode_utf16().take(127).enumerate() {
            logger_name[i] = ch;
        }
        Self { props, logger_name }
    }
}

fn wide_name(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn stop_existing_session_by_name() {
    let mut buf = TracePropsBuf::new(SESSION_NAME);
    let wname = wide_name(SESSION_NAME);
    unsafe {
        let _ = ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            PCWSTR(wname.as_ptr()),
            &mut buf.props,
            EVENT_TRACE_CONTROL_STOP,
        );
    }
}

unsafe fn is_dxgi_present_test(
    header_flags: u16,
    user_data: *const core::ffi::c_void,
    user_data_len: u16,
) -> bool {
    if user_data.is_null() {
        return false;
    }
    // Flags is a u32 immediately after the SwapChain pointer: +8 on 64-bit (0x0040), +4 on 32-bit (0x0020).
    let flags_offset = if (header_flags & 0x0040) != 0 && user_data_len >= 12 {
        8
    } else if (header_flags & 0x0020) != 0 && user_data_len >= 8 {
        4
    } else {
        return false;
    };
    let flags_ptr = (user_data as *const u8).add(flags_offset) as *const u32;
    (std::ptr::read_unaligned(flags_ptr) & DXGI_PRESENT_TEST_FLAG) != 0
}

unsafe extern "system" fn event_record_callback(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    let rec = &*record;
    let target = TARGET_PID.load(Ordering::Relaxed);
    if target == 0 {
        return;
    }
    let hdr = &rec.EventHeader;
    if hdr.ProcessId != target {
        return;
    }
    let id = hdr.EventDescriptor.Id;
    let provider = hdr.ProviderId;
    let source = if provider == DXGI_PROVIDER {
        if id == DXGI_PRESENT_START {
            if is_dxgi_present_test(hdr.Flags, rec.UserData, rec.UserDataLength) {
                return;
            }
            PresentSource::Api
        } else if id == DXGI_PRESENT_MPO_START {
            PresentSource::Api
        } else {
            return;
        }
    } else if provider == D3D9_PROVIDER && id == D3D9_PRESENT_START {
        PresentSource::Api
    } else if provider == DXGKRNL_PROVIDER && id == DXGKRNL_PRESENT_INFO {
        PresentSource::Kernel
    } else {
        return;
    };

    if let Ok(mut r) = ring().lock() {
        // Double-check target under the ring lock so switching targets never mixes frames.
        if TARGET_PID.load(Ordering::Relaxed) == target {
            r.record_present(hdr.TimeStamp, source);
        }
    }
}

fn enable_provider(
    session: CONTROLTRACE_HANDLE,
    provider: GUID,
    keywords: u64,
) -> Result<(), WIN32_ERROR> {
    let params = ENABLE_TRACE_PARAMETERS {
        Version: 2,
        ..Default::default()
    };
    let rc = unsafe {
        EnableTraceEx2(
            session,
            &provider,
            EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
            0, // TRACE_LEVEL_NONE / win:LogAlways
            keywords,
            0,
            0,
            Some(&params),
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(rc)
    }
}

/// Starts the ETW frame capture session if not already running and attaches `pid`.
pub fn start(pid: u32) -> Result<(), EtwStatus> {
    set_target_pid(pid);
    if RUNNING.load(Ordering::SeqCst) {
        set_status(EtwStatus::Running(pid));
        return Ok(());
    }
    if ACCESS_DENIED_BACKOFF.load(Ordering::SeqCst) {
        return Err(EtwStatus::AccessDenied);
    }
    let mut cap_guard = match CAPTURE.lock() {
        Ok(g) => g,
        Err(_) => return Err(EtwStatus::Error("mutex poisoned".into())),
    };
    if let Some(dead) = cap_guard.take() {
        if RUNNING.load(Ordering::SeqCst) {
            *cap_guard = Some(dead);
            return Ok(());
        }
        close_capture_handle(dead);
    }

    if let Ok(mut r) = ring().lock() {
        r.qpc_freq = query_qpc_freq();
        r.clear();
    }

    // Clear any orphaned session from a prior crash with the same name.
    stop_existing_session_by_name();

    let mut props_buf = TracePropsBuf::new(SESSION_NAME);
    let mut wname = wide_name(SESSION_NAME);
    let mut session = CONTROLTRACE_HANDLE::default();
    let rc = unsafe { StartTraceW(&mut session, PCWSTR(wname.as_ptr()), &mut props_buf.props) };
    if rc == ERROR_ACCESS_DENIED {
        ACCESS_DENIED_BACKOFF.store(true, Ordering::SeqCst);
        let st = EtwStatus::AccessDenied;
        set_status(st.clone());
        crate::maintenance::logger::warn("Game FPS ETW access denied (admin rights required)");
        return Err(st);
    }
    if rc != ERROR_SUCCESS {
        let st = EtwStatus::Error(format!("StartTraceW({:#x})", rc.0));
        set_status(st.clone());
        crate::maintenance::logger::warn(&format!("Game FPS ETW start failed: {st:?}"));
        return Err(st);
    }

    let dxgi_res = enable_provider(session, DXGI_PROVIDER, PRESENT_KEYWORDS);
    let d3d9_res = enable_provider(session, D3D9_PROVIDER, PRESENT_KEYWORDS);
    let dxgk_res = enable_provider(session, DXGKRNL_PROVIDER, DXGKRNL_KEYWORDS);
    if dxgi_res.is_err() && d3d9_res.is_err() && dxgk_res.is_err() {
        let mut stop_buf = TracePropsBuf::new(SESSION_NAME);
        unsafe {
            let _ = ControlTraceW(
                session,
                PCWSTR::null(),
                &mut stop_buf.props,
                EVENT_TRACE_CONTROL_STOP,
            );
        }
        let st = EtwStatus::Error("无法启用任何图形 Present 提供程序".into());
        set_status(st.clone());
        return Err(st);
    }

    let mut logfile = EVENT_TRACE_LOGFILEW::default();
    logfile.LoggerName = windows::core::PWSTR(wname.as_mut_ptr());
    logfile.Anonymous1.ProcessTraceMode =
        PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
    logfile.Anonymous2.EventRecordCallback = Some(event_record_callback);

    let trace_handle = unsafe { OpenTraceW(&mut logfile) };
    if trace_handle.Value == u64::MAX {
        let mut stop_buf = TracePropsBuf::new(SESSION_NAME);
        unsafe {
            let _ = ControlTraceW(
                session,
                PCWSTR::null(),
                &mut stop_buf.props,
                EVENT_TRACE_CONTROL_STOP,
            );
        }
        let st = EtwStatus::Error("OpenTraceW failed".into());
        set_status(st.clone());
        return Err(st);
    }

    let th_val = trace_handle.Value;
    // Set RUNNING before spawn so a fast thread exit cannot be overwritten by a late store.
    RUNNING.store(true, Ordering::SeqCst);

    let worker = match std::thread::Builder::new()
        .name("md-game-fps-etw".into())
        .spawn(move || {
            let handles = [PROCESSTRACE_HANDLE { Value: th_val }];
            unsafe {
                let _ = ProcessTrace(&handles, None, None);
            }
            RUNNING.store(false, Ordering::SeqCst);
        }) {
        Ok(w) => w,
        Err(e) => {
            let mut stop_buf = TracePropsBuf::new(SESSION_NAME);
            unsafe {
                let _ = ControlTraceW(
                    session,
                    PCWSTR::null(),
                    &mut stop_buf.props,
                    EVENT_TRACE_CONTROL_STOP,
                );
                let _ = CloseTrace(PROCESSTRACE_HANDLE { Value: th_val });
            }
            RUNNING.store(false, Ordering::SeqCst);
            TARGET_PID.store(0, Ordering::SeqCst);
            let st = EtwStatus::Error(format!("ETW consumer thread spawn failed: {e}"));
            set_status(st.clone());
            crate::maintenance::logger::warn(&format!(
                "Game FPS ETW consumer thread spawn failed: {e}"
            ));
            return Err(st);
        }
    };

    set_status(EtwStatus::Running(pid));
    *cap_guard = Some(CaptureHandle {
        session_handle: session.Value,
        trace_handle: th_val,
        worker: Some(worker),
    });
    crate::maintenance::logger::info(&format!("Game FPS ETW session started for PID {pid}"));
    Ok(())
}

fn close_capture_handle(h: CaptureHandle) {
    let mut stop_buf = TracePropsBuf::new(SESSION_NAME);
    unsafe {
        let _ = ControlTraceW(
            CONTROLTRACE_HANDLE {
                Value: h.session_handle,
            },
            PCWSTR::null(),
            &mut stop_buf.props,
            EVENT_TRACE_CONTROL_STOP,
        );
        let _ = CloseTrace(PROCESSTRACE_HANDLE {
            Value: h.trace_handle,
        });
    }
    if let Some(w) = h.worker {
        let _ = w.join();
    }
}

/// Stops the ETW session and releases all kernel buffers immediately.
pub fn stop() {
    let handle = CAPTURE.lock().ok().and_then(|mut g| g.take());
    TARGET_PID.store(0, Ordering::SeqCst);
    RUNNING.store(false, Ordering::SeqCst);
    ACCESS_DENIED_BACKOFF.store(false, Ordering::SeqCst);
    if let Ok(mut r) = ring().lock() {
        r.clear();
    }
    if let Some(h) = handle {
        close_capture_handle(h);
        crate::maintenance::logger::info("Game FPS ETW session stopped");
    }
    set_status(EtwStatus::Stopped);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_ring_computes_fps_low1_and_skips_kernel_dups() {
        let mut ring = FrameRing {
            qpc_freq: 1000.0, // 1 tick = 1 ms for simple math
            ..Default::default()
        };
        // 100 API frames at 10 ms (100 FPS), with duplicate Kernel events interleaved.
        let mut t = 10_000i64;
        for _ in 0..100 {
            ring.record_present(t, PresentSource::Api);
            ring.record_present(t + 1, PresentSource::Kernel);
            t += 10;
        }
        // Inject one slow 25 ms hitch inside the 5s window.
        ring.record_present(t + 15, PresentSource::Api);
        let now = t + 15;
        let snap = ring.snapshot(now);
        assert!(snap.fps.unwrap() > 80.0 && snap.fps.unwrap() < 105.0);
        // P99 sees the 25 ms hitch -> ~40 FPS 1% low.
        assert!(snap.low_1pct_fps.unwrap() < 55.0);
        assert!(snap.sample_count >= 99);

        // Stale stream (>1s gap) returns empty snapshot.
        let stale = ring.snapshot(now + 2000);
        assert!(stale.fps.is_none());
        assert!(stale.low_1pct_fps.is_none());
    }

    #[test]
    fn detects_dxgi_present_test_for_32_and_64_bit_headers() {
        let mut buf64 = [0u8; 12];
        buf64[8..12].copy_from_slice(&DXGI_PRESENT_TEST_FLAG.to_le_bytes());
        assert!(unsafe { is_dxgi_present_test(0x0040, buf64.as_ptr().cast(), 12) });
        assert!(!unsafe { is_dxgi_present_test(0x0040, buf64.as_ptr().cast(), 11) });

        let mut buf32 = [0u8; 8];
        buf32[4..8].copy_from_slice(&DXGI_PRESENT_TEST_FLAG.to_le_bytes());
        assert!(unsafe { is_dxgi_present_test(0x0020, buf32.as_ptr().cast(), 8) });
        assert!(!unsafe { is_dxgi_present_test(0x0020, buf32.as_ptr().cast(), 7) });
        buf32[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert!(!unsafe { is_dxgi_present_test(0x0020, buf32.as_ptr().cast(), 8) });
    }
}
