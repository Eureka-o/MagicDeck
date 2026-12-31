//! Top-docked, click-through native game performance HUD bar (Plan A).
//!
//! Design goals:
//! - Zero DLL injection, zero extra GPU D3D device (`D2D1_RENDER_TARGET_TYPE_SOFTWARE`).
//! - Zero live screen-capture blur (fixed translucent dark capsule with thin border).
//! - Reuses one 32-bpp top-down DIB `Surface` and caches `BindDC` until pixel size changes.
//! - Uses DirectWrite `tnum` (`DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES`) with fixed-width
//!   metric slots so numbers never cause horizontal jitter.
//! - Applies decoupled `500 ms` / `1000 ms` display refresh + EMA damping + deadbands.
//! - Completely dormant (no timer, no window shown, no ETW, no PDH handle) when outside games.

use super::d2d::{monitor_dpi_scale, D2dContext};
use super::theme::Rgba;
use crate::features::app_profiles::{
    self, CpuPowerSource, CpuTempSource, FpsWarnPolicy, GameModeConfig, HudPosition, HudStyle,
};
use crate::features::game_fps_etw;
use crate::hardware::{gpu_load, sensors};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Instant;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW,
    D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
    D2D_SIZE_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory, ID2D1PathGeometry, ID2D1SolidColorBrush,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_SMALL,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT,
    D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, IDWriteTypography, DWRITE_FONT_FEATURE,
    DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_RANGE,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC,
    GetMonitorInfoW, MonitorFromWindow, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetForegroundWindow, GetWindow,
    IsIconic, IsWindow, IsWindowVisible, KillTimer, LoadCursorW, PostMessageW, RegisterClassW,
    SetTimer, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, UpdateLayeredWindow, GW_HWNDPREV,
    HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IDC_ARROW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_DESTROY, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const TIMER_TICK: usize = 1;
const TIMER_ANIM: usize = 2;
const TIMER_TRACK: usize = 3;
const ANIM_INTERVAL_MS: u32 = 33;
const TRACK_ACTIVE_MS: u32 = 80;
const TRACK_IDLE_MS: u32 = 400;
const TRACK_MINIMIZED_MS: u32 = 500;
const TRACK_SETTLE_MS: u64 = 800;
const FADE_DURATION_MS: f32 = 180.0;
const BAR_PAD_X_DIP: f32 = 14.0;
const GROUP_GAP_DIP: f32 = 16.0;
const STRIP_GROUP_GAP_DIP: f32 = 20.0;
const PAIR_GAP_DIP: f32 = 6.0;
const SUB_GAP_DIP: f32 = 9.0;
const EDGE_MARGIN_DIP: f32 = 12.0;

fn anim_duration_for_refresh(refresh_ms: u32) -> f32 {
    match app_profiles::normalize_hud_refresh_ms(refresh_ms) {
        250 => 200.0,
        500 => 360.0,
        1000 => 540.0,
        _ => 680.0,
    }
}

pub const WM_APP_GAME_HUD_SYNC: u32 = 0x8000 + 30;
pub const WM_APP_GAME_HUD_PREVIEW: u32 = 0x8000 + 31;
const WM_APP_GAME_HUD_SAMPLE_READY: u32 = 0x8000 + 32;
pub const HOTKEY_ID_HUD_TOGGLE: i32 = 0x4D44;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SampleTarget {
    pid: Option<u32>,
    hwnd: Option<isize>,
    preview: bool,
    session: u64,
}

impl SampleTarget {
    fn from_live(live: &app_profiles::ActiveGameStatus, preview: bool) -> Self {
        Self {
            pid: live.active_pid,
            hwnd: live.active_hwnd,
            preview,
            session: live.generation,
        }
    }

    fn same_session(&self, other: Self) -> bool {
        self.pid == other.pid && self.preview == other.preview && self.session == other.session
    }

    fn accepts(
        self,
        sample: Self,
        sample_gen: u64,
        current_gen: u64,
        hidden: bool,
        wanted: bool,
    ) -> bool {
        self.same_session(sample)
            && should_accept_hud_sample(sample_gen, current_gen, hidden, wanted)
    }
}

static HUD_SESSION_GEN: AtomicU64 = AtomicU64::new(1);
static PENDING_HUD_SAMPLE: Mutex<Option<(u64, CachedHudSample, GameModeConfig, SampleTarget)>> =
    Mutex::new(None);

struct HudSamplerState {
    pending: Option<(isize, u64, GameModeConfig, SampleTarget)>,
    shutdown: bool,
    running: bool,
}

static HUD_SAMPLER: OnceLock<(Mutex<HudSamplerState>, Condvar)> = OnceLock::new();

fn hud_sampler() -> &'static (Mutex<HudSamplerState>, Condvar) {
    HUD_SAMPLER.get_or_init(|| {
        (
            Mutex::new(HudSamplerState {
                pending: None,
                shutdown: false,
                running: false,
            }),
            Condvar::new(),
        )
    })
}

fn bump_hud_gen() -> u64 {
    HUD_SESSION_GEN
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1)
}

fn invalidate_hud_samples() {
    bump_hud_gen();
    *PENDING_HUD_SAMPLE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if let Some((lock, _)) = HUD_SAMPLER.get() {
        lock.lock().unwrap_or_else(|e| e.into_inner()).pending = None;
    }
}

fn should_accept_hud_sample(
    sample_gen: u64,
    current_gen: u64,
    manually_hidden: bool,
    want_hud: bool,
) -> bool {
    !manually_hidden && want_hud && sample_gen == current_gen
}

static HOST_HWND: AtomicIsize = AtomicIsize::new(0);
static PREVIEW_MODE: AtomicBool = AtomicBool::new(false);
static MANUAL_HIDDEN: AtomicBool = AtomicBool::new(false);
static HOTKEY_REGISTERED: AtomicBool = AtomicBool::new(false);
static REGISTERED: OnceLock<bool> = OnceLock::new();

pub fn register_host_hwnd(hwnd: isize) {
    HOST_HWND.store(hwnd, Ordering::SeqCst);
}

pub fn notify_sync() {
    let h = HOST_HWND.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(
                HWND(h as *mut _),
                WM_APP_GAME_HUD_SYNC,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

pub fn toggle_preview() {
    set_preview(!PREVIEW_MODE.load(Ordering::SeqCst));
}

pub fn set_preview(on: bool) {
    if PREVIEW_MODE.swap(on, Ordering::SeqCst) != on {
        invalidate_hud_samples();
    }
    if on {
        MANUAL_HIDDEN.store(false, Ordering::SeqCst);
    }
    notify_sync();
}

pub fn is_preview() -> bool {
    PREVIEW_MODE.load(Ordering::SeqCst)
}

pub fn toggle_manual_hide() {
    let next = !MANUAL_HIDDEN.load(Ordering::SeqCst);
    MANUAL_HIDDEN.store(next, Ordering::SeqCst);
    if next {
        invalidate_hud_samples();
    }
    notify_sync();
}

pub fn sync_hotkey(host_hwnd: HWND) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT,
    };
    let want = app_profiles::is_enabled() && app_profiles::read_config().hud_hotkey_enabled;
    let have = HOTKEY_REGISTERED.load(Ordering::SeqCst);
    if want && !have {
        let ok = unsafe {
            RegisterHotKey(
                host_hwnd,
                HOTKEY_ID_HUD_TOGGLE,
                MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                b'O' as u32,
            )
            .is_ok()
        };
        if ok {
            HOTKEY_REGISTERED.store(true, Ordering::SeqCst);
        } else {
            crate::maintenance::logger::warn("Game HUD hotkey Ctrl+Shift+O is already in use");
        }
    } else if !want && have {
        unsafe {
            let _ = UnregisterHotKey(host_hwnd, HOTKEY_ID_HUD_TOGGLE);
        }
        HOTKEY_REGISTERED.store(false, Ordering::SeqCst);
    }
}

pub fn unregister_hotkey(host_hwnd: HWND) {
    use windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
    if HOTKEY_REGISTERED.swap(false, Ordering::SeqCst) && !host_hwnd.0.is_null() {
        unsafe {
            let _ = UnregisterHotKey(host_hwnd, HOTKEY_ID_HUD_TOGGLE);
        }
    }
}

/// Decoupled metric smoother with input jitter filtering and cubic ease-out display interpolation.
/// Hardware polling stays slow (500/1000 ms) while digits glide smoothly on demand and settle cleanly.
#[derive(Debug, Default, Clone, Copy)]
struct AnimatedMetric {
    display: Option<f32>,
    start: f32,
    target: f32,
    elapsed_ms: f32,
    duration_ms: f32,
    animating: bool,
    snap_eps: f32,
}

impl AnimatedMetric {
    #[cfg(test)]
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn value(&self) -> Option<f32> {
        self.display
    }

    fn ingest(
        &mut self,
        raw: Option<f32>,
        ema_alpha: f32,
        noise_deadband: f32,
        snap_eps: f32,
        duration_ms: f32,
        animate: bool,
    ) {
        let Some(r) = raw.filter(|v| v.is_finite()) else {
            *self = Self::default();
            return;
        };
        self.snap_eps = snap_eps;
        let Some(cur) = self.display else {
            self.display = Some(r);
            self.start = r;
            self.target = r;
            self.elapsed_ms = 0.0;
            self.duration_ms = duration_ms;
            self.animating = false;
            return;
        };

        // Filter tiny sensor jitter against `target` (never against `cur`) so values never stall.
        let next_target = if (r - self.target).abs() < noise_deadband {
            self.target
        } else {
            let filtered = self.target + ema_alpha * (r - self.target);
            if (r - filtered).abs() <= snap_eps {
                r
            } else {
                filtered
            }
        };

        if !animate || (next_target - cur).abs() <= snap_eps {
            self.target = next_target;
            self.start = next_target;
            self.display = Some(next_target);
            self.elapsed_ms = 0.0;
            self.animating = false;
        } else {
            self.start = cur;
            self.target = next_target;
            self.elapsed_ms = 0.0;
            self.duration_ms = duration_ms.max(80.0);
            self.animating = true;
        }
    }

    fn advance(&mut self, dt_ms: f32) -> bool {
        if !self.animating {
            return false;
        }
        self.elapsed_ms = (self.elapsed_ms + dt_ms).min(self.duration_ms);
        let u = (self.elapsed_ms / self.duration_ms.max(1.0)).clamp(0.0, 1.0);
        let eased = 1.0 - (1.0 - u).powi(3);
        let val = self.start + (self.target - self.start) * eased;
        if u >= 1.0 || (self.target - val).abs() <= self.snap_eps {
            self.display = Some(self.target);
            self.start = self.target;
            self.animating = false;
        } else {
            self.display = Some(val);
        }
        self.animating
    }
}

#[derive(Default)]
struct MetricSmoother {
    fps: AnimatedMetric,
    low_1pct_fps: AnimatedMetric,
    frametime_ms: AnimatedMetric,
    cpu_temp_c: AnimatedMetric,
    cpu_load: AnimatedMetric,
    cpu_power_w: AnimatedMetric,
    cpu_freq_mhz: AnimatedMetric,
    cpu_voltage_v: AnimatedMetric,
    gpu_temp_c: AnimatedMetric,
    gpu_load: AnimatedMetric,
    gpu_power_w: AnimatedMetric,
    gpu_clock_mhz: AnimatedMetric,
    vram_used_gb: AnimatedMetric,
    vram_temp_c: AnimatedMetric,
    vram_clock_mhz: AnimatedMetric,
    ram_pct: AnimatedMetric,
    ram_used_gb: AnimatedMetric,
}

impl MetricSmoother {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn ingest(&mut self, cfg: &GameModeConfig, sample: &CachedHudSample, animate: bool) {
        let dur = anim_duration_for_refresh(cfg.hud_refresh_ms);
        self.fps
            .ingest(sample.fps.fps, 0.78, 0.4, 0.35, dur, animate);
        self.low_1pct_fps
            .ingest(sample.fps.low_1pct_fps, 0.78, 0.4, 0.35, dur, animate);
        self.frametime_ms
            .ingest(sample.fps.avg_frametime_ms, 0.65, 0.08, 0.04, dur, animate);

        let cpu_temp = match cfg.cpu_temp_source {
            CpuTempSource::Ec => sample.sens.cpu_temp_c,
            CpuTempSource::Acpi => sample.cpu_temp_override,
            CpuTempSource::Off => None,
        };
        self.cpu_temp_c
            .ingest(cpu_temp.map(f32::from), 1.0, 0.0, 0.35, dur, animate);
        self.cpu_load.ingest(
            sample.sens.cpu_load_pct.map(f32::from),
            0.65,
            0.5,
            0.35,
            dur,
            animate,
        );
        self.cpu_power_w
            .ingest(sample.cpu_power_w, 0.65, 0.4, 0.35, dur, animate);
        // PDH already averages over the sampling window. Animate the display only,
        // keeping the exact weighted MHz as the target even for small changes.
        self.cpu_freq_mhz.ingest(
            sample.cpu_freq_mhz.map(|v| v as f32),
            1.0,
            0.0,
            0.35,
            dur,
            animate && cfg!(feature = "ui-winui"),
        );
        self.cpu_voltage_v
            .ingest(sample.cpu_voltage_v, 0.70, 0.008, 0.004, dur, animate);

        self.gpu_temp_c.ingest(
            sample.sens.gpu_temp_c.map(|v| v as f32),
            1.0,
            0.0,
            0.35,
            dur,
            animate,
        );
        self.gpu_load.ingest(
            sample.sens.gpu_load_pct.map(f32::from),
            0.65,
            0.5,
            0.35,
            dur,
            animate,
        );
        self.gpu_power_w
            .ingest(sample.sens.gpu_power_w, 0.65, 0.4, 0.35, dur, animate);
        self.gpu_clock_mhz.ingest(
            sample.sens.gpu_clock_mhz.map(|v| v as f32),
            0.65,
            15.0,
            4.0,
            dur,
            animate,
        );

        let vram_used_gb = match (sample.sens.gpu_mem_used_mb, sample.sens.gpu_mem_total_mb) {
            (Some(u), Some(tot)) if tot > 0 => Some(u as f32 / 1024.0),
            _ => None,
        };
        self.vram_used_gb
            .ingest(vram_used_gb, 0.85, 0.02, 0.04, dur, animate);
        self.vram_temp_c.ingest(
            sample.sens.gpu_mem_temp_c.map(|v| v as f32),
            1.0,
            0.0,
            0.35,
            dur,
            animate,
        );
        self.vram_clock_mhz.ingest(
            sample.sens.gpu_mem_clock_mhz.map(|v| v as f32),
            0.70,
            15.0,
            4.0,
            dur,
            animate,
        );

        self.ram_pct.ingest(
            sample.sens.mem_load_pct.map(f32::from),
            1.0,
            0.0,
            0.35,
            dur,
            animate,
        );
        let ram_used = (sample.sens.mem_total_gb > 0.1).then_some(sample.sens.mem_used_gb);
        self.ram_used_gb
            .ingest(ram_used, 0.85, 0.02, 0.04, dur, animate);
    }

    fn advance(&mut self, dt_ms: f32) -> bool {
        let mut active = false;
        active |= self.fps.advance(dt_ms);
        active |= self.low_1pct_fps.advance(dt_ms);
        active |= self.frametime_ms.advance(dt_ms);
        active |= self.cpu_temp_c.advance(dt_ms);
        active |= self.cpu_load.advance(dt_ms);
        active |= self.cpu_power_w.advance(dt_ms);
        active |= self.cpu_freq_mhz.advance(dt_ms);
        active |= self.cpu_voltage_v.advance(dt_ms);
        active |= self.gpu_temp_c.advance(dt_ms);
        active |= self.gpu_load.advance(dt_ms);
        active |= self.gpu_power_w.advance(dt_ms);
        active |= self.gpu_clock_mhz.advance(dt_ms);
        active |= self.vram_used_gb.advance(dt_ms);
        active |= self.vram_temp_c.advance(dt_ms);
        active |= self.vram_clock_mhz.advance(dt_ms);
        active |= self.ram_pct.advance(dt_ms);
        active |= self.ram_used_gb.advance(dt_ms);
        active
    }

    fn is_animating(&self) -> bool {
        self.fps.animating
            || self.low_1pct_fps.animating
            || self.frametime_ms.animating
            || self.cpu_temp_c.animating
            || self.cpu_load.animating
            || self.cpu_power_w.animating
            || self.cpu_freq_mhz.animating
            || self.cpu_voltage_v.animating
            || self.gpu_temp_c.animating
            || self.gpu_load.animating
            || self.gpu_power_w.animating
            || self.gpu_clock_mhz.animating
            || self.vram_used_gb.animating
            || self.vram_temp_c.animating
            || self.vram_clock_mhz.animating
            || self.ram_pct.animating
            || self.ram_used_gb.animating
    }
}

#[derive(Default)]
struct CachedHudSample {
    fps: game_fps_etw::FpsSnapshot,
    sens: sensors::SensorSnapshot,
    cpu_temp_override: Option<u8>,
    cpu_power_w: Option<f32>,
    cpu_freq_mhz: Option<u32>,
    cpu_voltage_v: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SectionKind {
    Fps,
    Low1,
    Ft,
    Cpu,
    Gpu,
    Vram,
    Ram,
    Clock,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MetricPart {
    text: String,
    /// Representative widest string for tabular stability; measured with the active DirectWrite font.
    slot_template: &'static str,
    /// 0=normal, 1=warn(amber), 2=hot/crit(red), 3=fps_good(green), 4=low1(gold), 5=gpu_accent(sky), 6=fps_threshold_good(always green)
    tone: u8,
}

impl MetricPart {
    fn new(text: String, slot_template: &'static str, tone: u8) -> Self {
        Self {
            text,
            slot_template,
            tone,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MetricCell {
    kind: SectionKind,
    label: &'static str,
    parts: Vec<MetricPart>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RenderSignature {
    cells: Vec<MetricCell>,
    style: HudStyle,
    pos: HudPosition,
    offset_x: i16,
    offset_y: i16,
    colored_labels: bool,
    opacity_pct: u8,
    fade_x100: u8,
    font_family: String,
    font_size: u8,
    target_rect: (i32, i32, i32, i32),
    scale_x100: u32,
    anchored_fg: bool,
}

struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    w: i32,
    h: i32,
}

impl Surface {
    fn new(w: i32, h: i32) -> Result<Self, String> {
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return Err("CreateCompatibleDC failed".into());
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) => b,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(format!("CreateDIBSection failed: {e}"));
                }
            };
            let old = SelectObject(dc, bitmap);
            Ok(Self {
                dc,
                bitmap,
                old,
                w,
                h,
            })
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ShadowCacheKey {
    win_w: i32,
    win_h: i32,
    core_l_x10: i32,
    core_r_x10: i32,
    core_b_x10: i32,
    rad_x10: i32,
    sigma_x10: i32,
    peak_x1000: u16,
    scale_x100: u32,
}

struct HudResources {
    d2d: D2dContext,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    label_fmt: IDWriteTextFormat,
    value_fmt: IDWriteTextFormat,
    font_family: String,
    font_size: u8,
    line_height_dip: f32,
    tnum: IDWriteTypography,
    label_widths: HashMap<&'static str, f32>,
    slot_widths: HashMap<&'static str, f32>,
    text_widths: HashMap<String, f32>,
    surface: Option<Surface>,
    bound_size: (i32, i32),
    shadow_cache: Option<(ShadowCacheKey, ID2D1Bitmap)>,
}

/// Fast Abramowitz & Stegun 7.1.26 erf(x) approximation (max abs error < 1.5e-7).
#[inline]
fn approx_erf(x: f32) -> f32 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * ax);
    let y = 1.0
        - (((((1.0614054 * t - 1.4531520) * t) + 1.4214137) * t - 0.2844967) * t + 0.2548296)
            * t
            * (-ax * ax).exp();
    sign * y
}

/// Evaluates the normalized alpha [0, peak_alpha] of a top-flush, Gaussian-feathered rounded-pill
/// backdrop shadow at DIP coordinate `(dx, dy)` (matches GamePP's edge-blurred dark shadow bar).
#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_topstrip_shadow_alpha(
    dx: f32,
    dy: f32,
    core_l: f32,
    core_r: f32,
    core_b: f32,
    rad: f32,
    sigma: f32,
    peak_alpha: f32,
) -> f32 {
    if peak_alpha <= 0.001 || sigma <= 0.01 {
        return 0.0;
    }
    // Extend top far above y = 0 so the top edge stays flush with zero fade-in gap.
    let core_t = -100.0f32;
    let cx = (core_l + core_r) * 0.5;
    let cy = (core_t + core_b) * 0.5;
    let hx = ((core_r - core_l) * 0.5 - rad).max(0.0);
    let hy = ((core_b - core_t) * 0.5 - rad).max(0.0);
    let qx = (dx - cx).abs() - hx;
    let qy = (dy - cy).abs() - hy;
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    let sdf = outside + inside - rad;

    let cutoff = 2.75 * sigma;
    if sdf >= cutoff {
        return 0.0;
    }
    let u = sdf / (std::f32::consts::SQRT_2 * sigma);
    let gauss = 0.5 * (1.0 - approx_erf(u));
    // Smooth window taper to exact 0 at cutoff so the layered window edge never clips.
    let fade_start = 2.0 * sigma;
    let window = if sdf > fade_start {
        let k = ((cutoff - sdf) / (cutoff - fade_start)).clamp(0.0, 1.0);
        k * k * (3.0 - 2.0 * k)
    } else {
        1.0
    };
    (peak_alpha * gauss * window).clamp(0.0, 1.0)
}

fn measure_line_height(
    d2d: &D2dContext,
    label_fmt: &IDWriteTextFormat,
    value_fmt: &IDWriteTextFormat,
    font_size: u8,
) -> f32 {
    let probe: Vec<u16> = "显存 88°C 4589MHz".encode_utf16().collect();
    let mut h = f32::from(font_size) * 1.35;
    for fmt in [label_fmt, value_fmt] {
        if let Ok(layout) = unsafe { d2d.dwrite.CreateTextLayout(&probe, fmt, 2000.0, 200.0) } {
            let mut m = Default::default();
            if unsafe { layout.GetMetrics(&mut m) }.is_ok() {
                h = h.max(m.height.ceil());
            }
        }
    }
    h
}

fn create_text_formats(
    d2d: &D2dContext,
    font_family: &str,
    font_size: u8,
) -> Result<(IDWriteTextFormat, IDWriteTextFormat, f32), String> {
    let val_sz = f32::from(font_size.clamp(10, 18));
    let lbl_sz = (val_sz - 0.5).max(9.5);
    let family = if font_family.trim().is_empty() {
        "Segoe UI Variable Text"
    } else {
        font_family.trim()
    };
    let fwide: Vec<u16> = family.encode_utf16().chain(std::iter::once(0)).collect();
    let label_fmt = unsafe {
        d2d.dwrite.CreateTextFormat(
            PCWSTR(fwide.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            lbl_sz,
            w!(""),
        )
    }
    .map_err(|e| format!("CreateTextFormat(label) failed: {e}"))?;
    unsafe {
        let _ = label_fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = label_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
        let _ = label_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }

    let value_fmt = unsafe {
        d2d.dwrite.CreateTextFormat(
            PCWSTR(fwide.as_ptr()),
            None,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            val_sz,
            w!(""),
        )
    }
    .map_err(|e| format!("CreateTextFormat(value) failed: {e}"))?;
    unsafe {
        let _ = value_fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = value_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING);
        let _ = value_fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    }
    let lh = measure_line_height(d2d, &label_fmt, &value_fmt, font_size.clamp(10, 18));
    Ok((label_fmt, value_fmt, lh))
}

impl HudResources {
    fn new(font_family: &str, font_size: u8) -> Result<Self, String> {
        let d2d = D2dContext::new()?;
        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let rt = unsafe { d2d.factory.CreateDCRenderTarget(&rt_props) }
            .map_err(|e| format!("CreateDCRenderTarget failed: {e}"))?;
        unsafe {
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        }
        let brush =
            unsafe { rt.CreateSolidColorBrush(&Rgba::new(255, 255, 255, 1.0).to_d2d(), None) }
                .map_err(|e| format!("CreateSolidColorBrush failed: {e}"))?;

        let (label_fmt, value_fmt, line_height_dip) =
            create_text_formats(&d2d, font_family, font_size)?;

        let tnum = unsafe { d2d.dwrite.CreateTypography() }
            .map_err(|e| format!("CreateTypography failed: {e}"))?;
        unsafe {
            let _ = tnum.AddFontFeature(DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                parameter: 1,
            });
        }

        Ok(Self {
            d2d,
            rt,
            brush,
            label_fmt,
            value_fmt,
            font_family: font_family.to_string(),
            font_size: font_size.clamp(10, 18),
            line_height_dip,
            tnum,
            label_widths: HashMap::new(),
            slot_widths: HashMap::new(),
            text_widths: HashMap::new(),
            surface: None,
            bound_size: (0, 0),
            shadow_cache: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn get_or_build_topstrip_shadow(
        &mut self,
        win_w: i32,
        win_h: i32,
        core_l: f32,
        core_r: f32,
        core_b: f32,
        rad: f32,
        sigma: f32,
        peak_alpha: f32,
        scale: f32,
    ) -> Option<ID2D1Bitmap> {
        if win_w <= 0 || win_h <= 0 || peak_alpha <= 0.001 {
            return None;
        }
        let key = ShadowCacheKey {
            win_w,
            win_h,
            core_l_x10: (core_l * 10.0).round() as i32,
            core_r_x10: (core_r * 10.0).round() as i32,
            core_b_x10: (core_b * 10.0).round() as i32,
            rad_x10: (rad * 10.0).round() as i32,
            sigma_x10: (sigma * 10.0).round() as i32,
            peak_x1000: (peak_alpha * 1000.0).round().clamp(0.0, 1000.0) as u16,
            scale_x100: (scale * 100.0).round() as u32,
        };
        if let Some((k, ref bmp)) = self.shadow_cache {
            if k == key {
                return Some(bmp.clone());
            }
        }
        let w = win_w as usize;
        let h = win_h as usize;
        let inv_scale = 1.0 / scale.max(0.5);
        let mut buf = vec![0u8; w * h * 4];
        for py in 0..h {
            let dy = (py as f32 + 0.5) * inv_scale;
            let row_off = py * w * 4;
            for px in 0..w {
                let dx = (px as f32 + 0.5) * inv_scale;
                let a = eval_topstrip_shadow_alpha(
                    dx, dy, core_l, core_r, core_b, rad, sigma, peak_alpha,
                );
                if a > 0.0005 {
                    let ab = (a * 255.0).round().clamp(0.0, 255.0) as u8;
                    let r = (8.0 * a).round().clamp(0.0, 255.0) as u8;
                    let g = (10.0 * a).round().clamp(0.0, 255.0) as u8;
                    let b = (15.0 * a).round().clamp(0.0, 255.0) as u8;
                    let idx = row_off + px * 4;
                    buf[idx] = b;
                    buf[idx + 1] = g;
                    buf[idx + 2] = r;
                    buf[idx + 3] = ab;
                }
            }
        }
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: scale * 96.0,
            dpiY: scale * 96.0,
        };
        let size = D2D_SIZE_U {
            width: win_w as u32,
            height: win_h as u32,
        };
        let bmp = unsafe {
            self.rt.CreateBitmap(
                size,
                Some(buf.as_ptr() as *const core::ffi::c_void),
                (win_w * 4) as u32,
                &props,
            )
        }
        .ok()?;
        self.shadow_cache = Some((key, bmp.clone()));
        Some(bmp)
    }

    fn ensure_typography(&mut self, font_family: &str, font_size: u8) {
        let sz = font_size.clamp(10, 18);
        if self.font_family == font_family && self.font_size == sz {
            return;
        }
        if let Ok((lf, vf, lh)) = create_text_formats(&self.d2d, font_family, sz) {
            self.label_fmt = lf;
            self.value_fmt = vf;
            self.font_family = font_family.to_string();
            self.font_size = sz;
            self.line_height_dip = lh;
            self.label_widths.clear();
            self.slot_widths.clear();
            self.text_widths.clear();
        }
    }

    fn ensure_surface(&mut self, w: i32, h: i32) -> Result<HDC, String> {
        let need_new = self.surface.as_ref().is_none_or(|s| s.w != w || s.h != h);
        if need_new {
            let s = Surface::new(w, h)?;
            self.bound_size = (0, 0);
            self.surface = Some(s);
        }
        let s = self.surface.as_ref().unwrap();
        if self.bound_size != (w, h) {
            let rc = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            unsafe {
                self.rt
                    .BindDC(s.dc, &rc)
                    .map_err(|e| format!("BindDC failed: {e}"))?;
            }
            self.bound_size = (w, h);
        }
        Ok(s.dc)
    }

    fn measure_raw_text(&self, text: &str, fmt: &IDWriteTextFormat, apply_tnum: bool) -> f32 {
        let wide: Vec<u16> = text.encode_utf16().collect();
        if wide.is_empty() {
            return 0.0;
        }
        if let Ok(layout) = unsafe { self.d2d.dwrite.CreateTextLayout(&wide, fmt, 2000.0, 200.0) } {
            if apply_tnum {
                unsafe {
                    let _ = layout.SetTypography(
                        &self.tnum,
                        DWRITE_TEXT_RANGE {
                            startPosition: 0,
                            length: wide.len() as u32,
                        },
                    );
                }
            }
            let mut m = Default::default();
            if unsafe { layout.GetMetrics(&mut m) }.is_ok() {
                let ink_w = if let Ok(ov) = unsafe { layout.GetOverhangMetrics() } {
                    (2000.0 + ov.left + ov.right).max(0.0)
                } else {
                    0.0
                };
                return m
                    .widthIncludingTrailingWhitespace
                    .max(m.width)
                    .max(ink_w)
                    .ceil()
                    + 2.0;
            }
        }
        (text.chars().count() as f32 * f32::from(self.font_size) * 0.72).ceil() + 2.0
    }

    fn measure_label(&mut self, text: &'static str) -> f32 {
        if let Some(&w) = self.label_widths.get(text) {
            return w;
        }
        let measured = self.measure_raw_text(text, &self.label_fmt, false);
        self.label_widths.insert(text, measured);
        measured
    }

    fn measure_value_str(&mut self, text: &str) -> f32 {
        if let Some(&w) = self.text_widths.get(text) {
            return w;
        }
        if self.text_widths.len() > 256 {
            self.text_widths.clear();
        }
        let measured = self.measure_raw_text(text, &self.value_fmt, true);
        self.text_widths.insert(text.to_string(), measured);
        measured
    }

    fn measure_slot(&mut self, part: &MetricPart) -> f32 {
        let tpl_w = if let Some(&w) = self.slot_widths.get(part.slot_template) {
            w
        } else {
            let w = self.measure_raw_text(part.slot_template, &self.value_fmt, true);
            self.slot_widths.insert(part.slot_template, w);
            w
        };
        let actual_w = self.measure_value_str(&part.text);
        tpl_w.max(actual_w)
    }
}

struct HudState {
    hwnd: HWND,
    visible: bool,
    timer_ms: u32,
    anim_active: bool,
    track_ms: u32,
    last_track_change: Option<Instant>,
    fade_alpha: f32,
    last_anim_tick: Option<Instant>,
    last_cfg: Option<Rc<GameModeConfig>>,
    target: Option<SampleTarget>,
    last_target_hwnd: Option<isize>,
    cached_sample: CachedHudSample,
    smoother: MetricSmoother,
    last_sig: Option<RenderSignature>,
    res: Option<HudResources>,
}

thread_local! {
    static HUD: RefCell<Option<HudState>> = const { RefCell::new(None) };
}

fn temp_tone(c: u32, cfg: &GameModeConfig) -> u8 {
    if !cfg.temp_warn_enabled {
        return 0;
    }
    let warn = cfg.temp_warn_c.clamp(60, 105);
    let hot = cfg.temp_hot_c.clamp(warn.saturating_add(5), 115);
    if c >= hot {
        2
    } else if c >= warn {
        1
    } else {
        0
    }
}

fn fps_tone(fps_val: f32, is_low1: bool, cfg: &GameModeConfig) -> u8 {
    let applies = match cfg.fps_warn_policy {
        FpsWarnPolicy::Off => false,
        FpsWarnPolicy::FpsOnly => !is_low1,
        FpsWarnPolicy::FpsAndLow1 => true,
    };
    if applies {
        let warn = cfg.fps_warn_fps.clamp(20, 240);
        let crit = cfg.fps_crit_fps.clamp(10, warn.saturating_sub(5).max(10));
        let v = fps_val.round().clamp(0.0, 9999.0) as u32;
        if v < crit {
            return 2;
        } else if v < warn {
            return 1;
        }
        return 6;
    }
    if is_low1 {
        4
    } else {
        3
    }
}

fn label_color(kind: SectionKind, colored: bool) -> Rgba {
    if !colored {
        return Rgba::new(182, 190, 204, 0.94);
    }
    match kind {
        SectionKind::Fps | SectionKind::Low1 | SectionKind::Ft => Rgba::new(224, 230, 240, 0.92),
        SectionKind::Cpu => Rgba::new(112, 174, 255, 1.0),
        SectionKind::Gpu => Rgba::new(238, 142, 92, 1.0),
        SectionKind::Vram => Rgba::new(240, 132, 114, 1.0),
        SectionKind::Ram => Rgba::new(110, 224, 168, 1.0),
        SectionKind::Clock => Rgba::new(118, 176, 255, 1.0),
    }
}

fn accent_bar_color(kind: SectionKind, colored: bool) -> Rgba {
    if !colored {
        return Rgba::new(178, 188, 204, 0.72);
    }
    match kind {
        SectionKind::Fps | SectionKind::Low1 | SectionKind::Ft => Rgba::new(82, 224, 106, 0.95),
        other => label_color(other, true),
    }
}

fn part_color(tone: u8, colored: bool) -> Rgba {
    match tone {
        2 => Rgba::new(255, 106, 106, 1.0),
        1 => Rgba::new(255, 196, 86, 1.0),
        6 => Rgba::new(82, 224, 106, 1.0),
        3 if colored => Rgba::new(82, 224, 106, 1.0),
        4 if colored => Rgba::new(236, 198, 72, 1.0),
        5 if colored => Rgba::new(72, 176, 255, 1.0),
        _ => Rgba::new(244, 247, 252, 0.98),
    }
}

fn build_cells(
    cfg: &GameModeConfig,
    sample: &CachedHudSample,
    smoother: &MetricSmoother,
) -> Vec<MetricCell> {
    let mut cells = Vec::new();
    let sens = &sample.sens;
    let clock_label = if cfg.hud_style == HudStyle::TopStrip {
        "当前时间"
    } else {
        "时间"
    };
    for sec in cfg.normalized_hud_layout() {
        if !sec.enabled {
            continue;
        }
        match sec.id.as_str() {
            "fps" => {
                for it in sec.items {
                    if !it.enabled {
                        continue;
                    }
                    match it.id.as_str() {
                        "fps" => {
                            let (val, tpl, tone) = match smoother.fps.value() {
                                Some(v) => {
                                    let n = v.round().clamp(0.0, 9999.0) as u32;
                                    (
                                        format!("{n}"),
                                        if n >= 1000 { "8888" } else { "888" },
                                        fps_tone(v, false, cfg),
                                    )
                                }
                                None => ("--".into(), "888", 0),
                            };
                            cells.push(MetricCell {
                                kind: SectionKind::Fps,
                                label: "FPS",
                                parts: vec![MetricPart::new(val, tpl, tone)],
                            });
                        }
                        "low1" => {
                            let (val, tpl, tone) = match smoother.low_1pct_fps.value() {
                                Some(v) => {
                                    let n = v.round().clamp(0.0, 9999.0) as u32;
                                    (
                                        format!("{n}"),
                                        if n >= 1000 { "8888" } else { "888" },
                                        fps_tone(v, true, cfg),
                                    )
                                }
                                None => ("--".into(), "888", 0),
                            };
                            cells.push(MetricCell {
                                kind: SectionKind::Low1,
                                label: "Low 1%",
                                parts: vec![MetricPart::new(val, tpl, tone)],
                            });
                        }
                        "ft" => {
                            let val = smoother
                                .frametime_ms
                                .value()
                                .map(|v| format!("{v:.1}ms"))
                                .unwrap_or_else(|| "--ms".into());
                            cells.push(MetricCell {
                                kind: SectionKind::Ft,
                                label: "FT",
                                parts: vec![MetricPart::new(val, "88.8ms", 0)],
                            });
                        }
                        _ => {}
                    }
                }
            }
            "cpu" => {
                let mut parts = Vec::new();
                for it in sec.items {
                    if !it.enabled {
                        continue;
                    }
                    match it.id.as_str() {
                        "temp" if cfg.cpu_temp_source != CpuTempSource::Off => {
                            if let Some(t) = smoother.cpu_temp_c.value() {
                                let ti = t.round().clamp(0.0, 150.0) as u32;
                                parts.push(MetricPart::new(
                                    format!("{ti}°C"),
                                    "99°C",
                                    temp_tone(ti, cfg),
                                ));
                            } else {
                                parts.push(MetricPart::new("--°C".into(), "99°C", 0));
                            }
                        }
                        "load" => {
                            let load = smoother
                                .cpu_load
                                .value()
                                .map(|v| format!("{}%", v.round().clamp(0.0, 100.0) as u32))
                                .unwrap_or_else(|| "--%".into());
                            parts.push(MetricPart::new(load, "100%", 0));
                        }
                        "power" if cfg.cpu_power_source != CpuPowerSource::Off => {
                            if let Some(w) = smoother.cpu_power_w.value() {
                                let wi = w.round().clamp(0.0, 999.0) as u32;
                                let tpl = if wi >= 100 { "999W" } else { "99W" };
                                parts.push(MetricPart::new(format!("{wi}W"), tpl, 0));
                            }
                        }
                        "freq" => {
                            if let Some(mhz) = smoother.cpu_freq_mhz.value() {
                                parts.push(MetricPart::new(
                                    format!("{}MHz", mhz.round() as u32),
                                    "9999MHz",
                                    0,
                                ));
                            }
                        }
                        "volt" => {
                            if let Some(v) = smoother.cpu_voltage_v.value() {
                                parts.push(MetricPart::new(format!("{v:.2}V"), "1.88V", 0));
                            }
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    cells.push(MetricCell {
                        kind: SectionKind::Cpu,
                        label: "CPU",
                        parts,
                    });
                }
            }
            "gpu" => {
                let mut parts = Vec::new();
                for it in sec.items {
                    if !it.enabled {
                        continue;
                    }
                    match it.id.as_str() {
                        "temp" => {
                            if let Some(t) = smoother.gpu_temp_c.value() {
                                let ti = t.round().clamp(0.0, 150.0) as u32;
                                parts.push(MetricPart::new(
                                    format!("{ti}°C"),
                                    "99°C",
                                    temp_tone(ti, cfg),
                                ));
                            } else {
                                parts.push(MetricPart::new("--°C".into(), "99°C", 0));
                            }
                        }
                        "load" => {
                            let load = smoother
                                .gpu_load
                                .value()
                                .map(|v| format!("{}%", v.round().clamp(0.0, 100.0) as u32))
                                .unwrap_or_else(|| "--%".into());
                            parts.push(MetricPart::new(load, "100%", 0));
                        }
                        "power" => {
                            if let Some(w) = smoother.gpu_power_w.value() {
                                let wi = w.round().clamp(0.0, 999.0) as u32;
                                let tpl = if wi >= 100 { "999W" } else { "99W" };
                                parts.push(MetricPart::new(format!("{wi}W"), tpl, 5));
                            }
                        }
                        "freq" => {
                            if let Some(mhz) = smoother.gpu_clock_mhz.value() {
                                parts.push(MetricPart::new(
                                    format!("{}MHz", mhz.round() as u32),
                                    "9999MHz",
                                    5,
                                ));
                            }
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    cells.push(MetricCell {
                        kind: SectionKind::Gpu,
                        label: "GPU",
                        parts,
                    });
                }
            }
            "vram" => {
                let mut parts = Vec::new();
                for it in sec.items {
                    if !it.enabled {
                        continue;
                    }
                    match it.id.as_str() {
                        "used" => {
                            let (val, tpl) =
                                match (smoother.vram_used_gb.value(), sens.gpu_mem_total_mb) {
                                    (Some(u_gb), Some(tot_mb)) if tot_mb > 0 => {
                                        let tot_gb = tot_mb as f32 / 1024.0;
                                        let tpl = if tot_gb < 10.0 {
                                            "8.8/8.8G"
                                        } else {
                                            "88.8/88.8G"
                                        };
                                        (format!("{u_gb:.1}/{tot_gb:.1}G"), tpl)
                                    }
                                    _ => ("--G".into(), "8.8/8.8G"),
                                };
                            parts.push(MetricPart::new(val, tpl, 0));
                        }
                        "temp" => {
                            if let Some(t) = smoother.vram_temp_c.value() {
                                let ti = t.round().clamp(0.0, 150.0) as u32;
                                parts.push(MetricPart::new(
                                    format!("{ti}°C"),
                                    "99°C",
                                    temp_tone(ti, cfg),
                                ));
                            } else {
                                parts.push(MetricPart::new("--°C".into(), "99°C", 0));
                            }
                        }
                        "freq" => {
                            if let Some(mhz) = smoother.vram_clock_mhz.value() {
                                let m = mhz.round() as u32;
                                let tpl = if m >= 10_000 { "99999MHz" } else { "9999MHz" };
                                parts.push(MetricPart::new(format!("{m}MHz"), tpl, 0));
                            }
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    cells.push(MetricCell {
                        kind: SectionKind::Vram,
                        label: "显存",
                        parts,
                    });
                }
            }
            "sys" => {
                let mut ram_parts: Vec<MetricPart> = Vec::new();
                for it in sec.items {
                    if !it.enabled {
                        continue;
                    }
                    match it.id.as_str() {
                        "ram_pct" => {
                            let val = smoother
                                .ram_pct
                                .value()
                                .map(|p| format!("{}%", p.round().clamp(0.0, 100.0) as u32))
                                .unwrap_or_else(|| "--%".into());
                            ram_parts.push(MetricPart::new(val, "100%", 0));
                        }
                        "ram_used" => {
                            let (val, tpl) = match smoother.ram_used_gb.value() {
                                Some(u_gb) if sens.mem_total_gb > 0.1 => {
                                    let tpl = if sens.mem_total_gb < 100.0 {
                                        "88.8/88.8G"
                                    } else {
                                        "88.8/188.8G"
                                    };
                                    (format!("{u_gb:.1}/{:.1}G", sens.mem_total_gb), tpl)
                                }
                                _ => ("--G".into(), "88.8/88.8G"),
                            };
                            ram_parts.push(MetricPart::new(val, tpl, 0));
                        }
                        "clock" => {
                            if !ram_parts.is_empty() {
                                cells.push(MetricCell {
                                    kind: SectionKind::Ram,
                                    label: "内存",
                                    parts: std::mem::take(&mut ram_parts),
                                });
                            }
                            let now = chrono::Local::now();
                            cells.push(MetricCell {
                                kind: SectionKind::Clock,
                                label: clock_label,
                                parts: vec![MetricPart::new(
                                    now.format("%H:%M:%S").to_string(),
                                    "88:88:88",
                                    0,
                                )],
                            });
                        }
                        _ => {}
                    }
                }
                if !ram_parts.is_empty() {
                    cells.push(MetricCell {
                        kind: SectionKind::Ram,
                        label: "内存",
                        parts: ram_parts,
                    });
                }
            }
            _ => {}
        }
    }
    cells
}

fn target_monitor_rect(target_hwnd: Option<isize>) -> (i32, i32, i32, i32) {
    let hwnd = target_hwnd
        .filter(|&h| h != 0)
        .map(|h| HWND(h as *mut _))
        .unwrap_or_default();
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
        let r = mi.rcMonitor;
        (r.left, r.top, r.right, r.bottom)
    } else {
        (0, 0, 1920, 1080)
    }
}

struct TargetBounds {
    rect: (i32, i32, i32, i32),
    window_anchored: bool,
    windowed_non_fs: bool,
    minimized: bool,
    target_is_fg: bool,
}

fn resolve_target_bounds(
    target_hwnd: Option<isize>,
    anchor_game_window: bool,
    preview: bool,
) -> TargetBounds {
    let mon = target_monitor_rect(target_hwnd);
    if preview || !anchor_game_window {
        return TargetBounds {
            rect: mon,
            window_anchored: false,
            windowed_non_fs: false,
            minimized: false,
            target_is_fg: true,
        };
    }
    let Some(raw) = target_hwnd.filter(|&h| h != 0) else {
        return TargetBounds {
            rect: mon,
            window_anchored: false,
            windowed_non_fs: false,
            minimized: false,
            target_is_fg: true,
        };
    };
    let hwnd = HWND(raw as *mut _);
    unsafe {
        if !IsWindow(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return TargetBounds {
                rect: mon,
                window_anchored: false,
                windowed_non_fs: false,
                minimized: false,
                target_is_fg: true,
            };
        }
        if IsIconic(hwnd).as_bool() {
            return TargetBounds {
                rect: mon,
                window_anchored: true,
                windowed_non_fs: true,
                minimized: true,
                target_is_fg: false,
            };
        }
        let mut cr = RECT::default();
        if GetClientRect(hwnd, &mut cr).is_ok() {
            let cw = cr.right - cr.left;
            let ch = cr.bottom - cr.top;
            if cw >= 320 && ch >= 120 {
                let mut tl = POINT {
                    x: cr.left,
                    y: cr.top,
                };
                if ClientToScreen(hwnd, &mut tl).as_bool() {
                    let rect = (tl.x, tl.y, tl.x + cw, tl.y + ch);
                    let mon_w = (mon.2 - mon.0).max(1);
                    let mon_h = (mon.3 - mon.1).max(1);
                    let windowed_non_fs = cw + 16 < mon_w || ch + 16 < mon_h;
                    let target_is_fg = GetForegroundWindow() == hwnd;
                    return TargetBounds {
                        rect,
                        window_anchored: true,
                        windowed_non_fs,
                        minimized: false,
                        target_is_fg,
                    };
                }
            }
        }
    }
    TargetBounds {
        rect: mon,
        window_anchored: false,
        windowed_non_fs: false,
        minimized: false,
        target_is_fg: true,
    }
}

fn desired_track_interval_ms(
    window_anchored: bool,
    windowed_non_fs: bool,
    minimized: bool,
    changed_recently: bool,
) -> u32 {
    if minimized {
        return TRACK_MINIMIZED_MS;
    }
    if !window_anchored || !windowed_non_fs {
        return 0;
    }
    if changed_recently {
        TRACK_ACTIVE_MS
    } else {
        TRACK_IDLE_MS
    }
}

fn stop_track_timer(state: &mut HudState) {
    if state.track_ms != 0 && !state.hwnd.0.is_null() {
        unsafe {
            let _ = KillTimer(state.hwnd, TIMER_TRACK);
        }
    }
    state.track_ms = 0;
    state.last_track_change = None;
}

fn sync_track_timer(state: &mut HudState, bounds: &TargetBounds, changed: bool) {
    let now = Instant::now();
    if changed {
        state.last_track_change = Some(now);
    }
    let changed_recently = state
        .last_track_change
        .is_some_and(|t| now.saturating_duration_since(t).as_millis() < TRACK_SETTLE_MS as u128);
    let desired_ms = desired_track_interval_ms(
        bounds.window_anchored,
        bounds.windowed_non_fs,
        bounds.minimized,
        changed_recently,
    );
    if desired_ms == 0 {
        if state.track_ms != 0 {
            stop_track_timer(state);
        }
        return;
    }
    if state.track_ms != desired_ms && !state.hwnd.0.is_null() {
        unsafe {
            let _ = SetTimer(state.hwnd, TIMER_TRACK, desired_ms, None);
        }
        state.track_ms = desired_ms;
    }
}

fn stop_anim_timer(state: &mut HudState) {
    if state.anim_active && !state.hwnd.0.is_null() {
        unsafe {
            let _ = KillTimer(state.hwnd, TIMER_ANIM);
        }
    }
    state.anim_active = false;
    state.last_anim_tick = None;
}

fn sync_anim_timer(state: &mut HudState, allow_anim: bool) {
    let want_anim =
        allow_anim && state.visible && (state.smoother.is_animating() || state.fade_alpha < 0.999);
    if want_anim && !state.anim_active {
        unsafe {
            let _ = SetTimer(state.hwnd, TIMER_ANIM, ANIM_INTERVAL_MS, None);
        }
        state.anim_active = true;
        state.last_anim_tick = Some(Instant::now());
    } else if !want_anim && state.anim_active {
        stop_anim_timer(state);
    }
}

/// A pure request plan maps visible HUD metrics to hardware groups. Normalize
/// the configured layout once per tick, not once per item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HudSamplePlan {
    fps: bool,
    sensors: sensors::HudSensorRequest,
    cpu_temp_acpi: bool,
    cpu_power: bool,
    cpu_freq: bool,
    cpu_voltage: bool,
}

fn hud_sample_plan(cfg: &GameModeConfig) -> HudSamplePlan {
    let layout = cfg.normalized_hud_layout();
    let enabled = |section: &str, item: &str| {
        layout.iter().any(|s| {
            s.id == section && s.enabled && s.items.iter().any(|i| i.id == item && i.enabled)
        })
    };
    let any = |section: &str| {
        layout
            .iter()
            .any(|s| s.id == section && s.enabled && s.items.iter().any(|i| i.enabled))
    };
    HudSamplePlan {
        fps: any("fps"),
        sensors: sensors::HudSensorRequest {
            cpu_load: enabled("cpu", "load"),
            cpu_ec_temp: enabled("cpu", "temp") && cfg.cpu_temp_source == CpuTempSource::Ec,
            gpu: any("gpu") || any("vram"),
            gpu_load: enabled("gpu", "load"),
            gpu_temp: enabled("gpu", "temp"),
            ram: enabled("sys", "ram_pct") || enabled("sys", "ram_used"),
        },
        cpu_temp_acpi: enabled("cpu", "temp") && cfg.cpu_temp_source == CpuTempSource::Acpi,
        cpu_power: enabled("cpu", "power") && cfg.cpu_power_source != CpuPowerSource::Off,
        cpu_freq: enabled("cpu", "freq"),
        cpu_voltage: enabled("cpu", "volt"),
    }
}

fn collect_hud_sample(cfg: &GameModeConfig) -> CachedHudSample {
    let plan = hud_sample_plan(cfg);
    let fps = if plan.fps {
        game_fps_etw::read_snapshot()
    } else {
        game_fps_etw::FpsSnapshot::default()
    };
    let sens = sensors::read_hud(plan.sensors);
    let cpu_temp_override = if plan.cpu_temp_acpi {
        gpu_load::sample_acpi_temp_c()
    } else {
        None
    };
    let cpu_power_w = if plan.cpu_power {
        match cfg.cpu_power_source {
            CpuPowerSource::Pkg => gpu_load::sample_cpu_power_w(false),
            CpuPowerSource::Pp0 => gpu_load::sample_cpu_power_w(true),
            CpuPowerSource::Off => None,
        }
    } else {
        None
    };
    let cpu_freq_mhz = if plan.cpu_freq {
        gpu_load::sample_cpu_freq_mhz()
    } else {
        None
    };
    let cpu_voltage_v = if plan.cpu_voltage {
        gpu_load::sample_cpu_voltage_v()
    } else {
        None
    };

    CachedHudSample {
        fps,
        sens,
        cpu_temp_override,
        cpu_power_w,
        cpu_freq_mhz,
        cpu_voltage_v,
    }
}

fn apply_hud_sample(
    state: &mut HudState,
    cfg: &GameModeConfig,
    target_hwnd: Option<isize>,
    sample: CachedHudSample,
) {
    let animate = !cfg.hud_reduce_motion;
    if !state.visible {
        state.fade_alpha = if animate { 0.15 } else { 1.0 };
    } else if !animate {
        state.fade_alpha = 1.0;
    }
    state.smoother.ingest(cfg, &sample, animate);
    state.cached_sample = sample;
    // Animation/tracking timers now only clone an Rc, not the entire config
    // and its nested metric layouts. A fresh Rc is needed only on real edits.
    if state.last_cfg.as_deref() != Some(cfg) {
        state.last_cfg = Some(Rc::new(cfg.clone()));
    }
    state.last_target_hwnd = target_hwnd;

    paint_hud(state, cfg, target_hwnd);
    sync_anim_timer(state, animate);
}

fn run_hud_sampler_loop() {
    let (lock, cvar) = hud_sampler();
    loop {
        let (hwnd_raw, sample_gen, cfg, target) = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.shutdown {
                    st.pending = None;
                    st.running = false;
                    return;
                }
                if let Some(req) = st.pending.take() {
                    break req;
                }
                st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };

        if sample_gen != HUD_SESSION_GEN.load(Ordering::SeqCst) {
            continue;
        }
        let sample = collect_hud_sample(&cfg);
        if sample_gen != HUD_SESSION_GEN.load(Ordering::SeqCst) {
            continue;
        }
        *PENDING_HUD_SAMPLE.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((sample_gen, sample, cfg, target));
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd_raw as *mut _),
                WM_APP_GAME_HUD_SAMPLE_READY,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn spawn_async_hud_sample(hwnd: HWND, cfg: GameModeConfig, target: SampleTarget) {
    let sample_gen = HUD_SESSION_GEN.load(Ordering::SeqCst);
    let hwnd_raw = hwnd.0 as isize;
    let (lock, cvar) = hud_sampler();
    let need_spawn = {
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.pending = Some((hwnd_raw, sample_gen, cfg, target));
        st.shutdown = false;
        if st.running {
            false
        } else {
            st.running = true;
            true
        }
    };
    if need_spawn {
        let spawned = std::thread::Builder::new()
            .name("md-hud-sampler".into())
            .spawn(run_hud_sampler_loop);
        if spawned.is_err() {
            lock.lock().unwrap_or_else(|e| e.into_inner()).running = false;
        }
    } else {
        cvar.notify_one();
    }
}

fn pt(x: f32, y: f32) -> D2D_POINT_2F {
    D2D_POINT_2F { x, y }
}

fn arc_seg(end_x: f32, end_y: f32, r: f32) -> D2D1_ARC_SEGMENT {
    D2D1_ARC_SEGMENT {
        point: pt(end_x, end_y),
        size: D2D_SIZE_F {
            width: r,
            height: r,
        },
        rotationAngle: 0.0,
        sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
        arcSize: D2D1_ARC_SIZE_SMALL,
    }
}

/// Builds a closed D2D path rectangle with independent corner radii (clockwise).
#[allow(clippy::too_many_arguments)]
fn build_selective_round_rect(
    factory: &ID2D1Factory,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
    r_tl: f32,
    r_tr: f32,
    r_br: f32,
    r_bl: f32,
) -> Option<ID2D1PathGeometry> {
    unsafe {
        let geo = factory.CreatePathGeometry().ok()?;
        let sink = geo.Open().ok()?;
        sink.BeginFigure(pt(l + r_tl, t), D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLine(pt(r - r_tr, t));
        if r_tr > 0.0 {
            sink.AddArc(&arc_seg(r, t + r_tr, r_tr));
        }
        sink.AddLine(pt(r, b - r_br));
        if r_br > 0.0 {
            sink.AddArc(&arc_seg(r - r_br, b, r_br));
        }
        sink.AddLine(pt(l + r_bl, b));
        if r_bl > 0.0 {
            sink.AddArc(&arc_seg(l, b - r_bl, r_bl));
        }
        sink.AddLine(pt(l, t + r_tl));
        if r_tl > 0.0 {
            sink.AddArc(&arc_seg(l + r_tl, t, r_tl));
        }
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close().ok()?;
        Some(geo)
    }
}

/// Builds an open 3-sided border stroke omitting the flush screen-docked edge.
fn build_docked_border_stroke(
    factory: &ID2D1Factory,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
    rad: f32,
    dock_edge: u8, // 0=top flush, 1=left flush, 2=right flush
) -> Option<ID2D1PathGeometry> {
    unsafe {
        let geo = factory.CreatePathGeometry().ok()?;
        let sink = geo.Open().ok()?;
        match dock_edge {
            0 => {
                // Flush top: right side down -> BR arc -> bottom -> BL arc -> left side up.
                sink.BeginFigure(pt(r, t), D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddLine(pt(r, b - rad));
                if rad > 0.0 {
                    sink.AddArc(&arc_seg(r - rad, b, rad));
                }
                sink.AddLine(pt(l + rad, b));
                if rad > 0.0 {
                    sink.AddArc(&arc_seg(l, b - rad, rad));
                }
                sink.AddLine(pt(l, t));
            }
            1 => {
                // Flush left: top -> TR arc -> right -> BR arc -> bottom.
                sink.BeginFigure(pt(l, t), D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddLine(pt(r - rad, t));
                if rad > 0.0 {
                    sink.AddArc(&arc_seg(r, t + rad, rad));
                }
                sink.AddLine(pt(r, b - rad));
                if rad > 0.0 {
                    sink.AddArc(&arc_seg(r - rad, b, rad));
                }
                sink.AddLine(pt(l, b));
            }
            _ => {
                // Flush right: bottom -> BL arc -> left -> TL arc -> top.
                sink.BeginFigure(pt(r, b), D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddLine(pt(l + rad, b));
                if rad > 0.0 {
                    sink.AddArc(&arc_seg(l, b - rad, rad));
                }
                sink.AddLine(pt(l, t + rad));
                if rad > 0.0 {
                    sink.AddArc(&arc_seg(l + rad, t, rad));
                }
                sink.AddLine(pt(r, t));
            }
        }
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        sink.Close().ok()?;
        Some(geo)
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_label_text(
    res: &HudResources,
    text: &str,
    x: f32,
    top: f32,
    w: f32,
    h: f32,
    color: Rgba,
    shadow: bool,
) {
    let lwide: Vec<u16> = text.encode_utf16().collect();
    if shadow {
        // Subtle single-pass drop shadow (matches GamePP reference without heavy dark haloing
        // that smears thin glyphs on transparent layered windows).
        res.brush.SetColor(&Rgba::new(0, 0, 0, 0.42).to_d2d());
        let drect = D2D_RECT_F {
            left: x + 0.75,
            top: top + 0.9,
            right: x + w + 4.75,
            bottom: top + h + 0.9,
        };
        res.rt.DrawText(
            &lwide,
            &res.label_fmt,
            &drect,
            &res.brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
            windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
        );
    }
    res.brush.SetColor(&color.to_d2d());
    let lrect = D2D_RECT_F {
        left: x,
        top,
        right: x + w + 4.0,
        bottom: top + h,
    };
    res.rt.DrawText(
        &lwide,
        &res.label_fmt,
        &lrect,
        &res.brush,
        D2D1_DRAW_TEXT_OPTIONS_NONE,
        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
    );
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_value_text(
    res: &HudResources,
    text: &str,
    x: f32,
    top: f32,
    slot_w: f32,
    h: f32,
    color: Rgba,
    shadow: bool,
) {
    let vwide: Vec<u16> = text.encode_utf16().collect();
    let Ok(layout) = res
        .d2d
        .dwrite
        .CreateTextLayout(&vwide, &res.value_fmt, slot_w, h)
    else {
        return;
    };
    let _ = layout.SetTypography(
        &res.tnum,
        DWRITE_TEXT_RANGE {
            startPosition: 0,
            length: vwide.len() as u32,
        },
    );
    if shadow {
        res.brush.SetColor(&Rgba::new(0, 0, 0, 0.42).to_d2d());
        res.rt.DrawTextLayout(
            pt(x + 0.75, top + 0.9),
            &layout,
            &res.brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
        );
    }
    res.brush.SetColor(&color.to_d2d());
    res.rt
        .DrawTextLayout(pt(x, top), &layout, &res.brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
}

/// Tracking ticks detect geometry/Z-order changes cheaply. Static windows do
/// not allocate the cell/layout vectors or rebuild render signatures at 80 ms.
fn track_hud(state: &mut HudState, cfg: &GameModeConfig, target_hwnd: Option<isize>) {
    let preview = PREVIEW_MODE.load(Ordering::SeqCst);
    let bounds = resolve_target_bounds(target_hwnd, cfg.hud_anchor_game_window, preview);
    if bounds.minimized {
        sync_track_timer(state, &bounds, false);
        if state.visible {
            paint_hud(state, cfg, target_hwnd);
        }
        return;
    }
    let rect = bounds.rect;
    let scale = monitor_dpi_scale(rect.0 + (rect.2 - rect.0) / 2, rect.1 + 10);
    let anchored_fg = !bounds.window_anchored || bounds.target_is_fg;
    let unchanged = state.visible
        && state.last_sig.as_ref().is_some_and(|sig| {
            sig.target_rect == rect
                && sig.scale_x100 == (scale * 100.0).round() as u32
                && sig.anchored_fg == anchored_fg
        });
    sync_track_timer(state, &bounds, !unchanged);
    if unchanged {
        return;
    }
    paint_hud(state, cfg, target_hwnd);
}

fn paint_hud(state: &mut HudState, cfg: &GameModeConfig, target_hwnd: Option<isize>) {
    let cells = build_cells(cfg, &state.cached_sample, &state.smoother);
    if cells.is_empty() {
        hide_hwnd(state);
        return;
    }

    let style = cfg.hud_style;
    let pos = style.normalize_position(cfg.hud_position);
    let offset_x = if style.supports_offset_x(pos) {
        cfg.hud_offset_x.clamp(-300, 300)
    } else {
        0
    };
    let offset_y = if style.supports_offset_y(pos) {
        cfg.hud_offset_y.clamp(-200, 200)
    } else {
        0
    };
    let colored = cfg.hud_colored_labels;
    let font_size = cfg.hud_font_size.clamp(10, 18);
    let font_family = if cfg.hud_font_family.trim().is_empty() {
        "Segoe UI Variable Text"
    } else {
        cfg.hud_font_family.trim()
    };

    let preview = PREVIEW_MODE.load(Ordering::SeqCst);
    let bounds = resolve_target_bounds(target_hwnd, cfg.hud_anchor_game_window, preview);
    if bounds.minimized {
        if state.visible && !state.hwnd.0.is_null() {
            unsafe {
                let _ = ShowWindow(state.hwnd, SW_HIDE);
            }
            state.visible = false;
            state.last_sig = None;
        }
        sync_track_timer(state, &bounds, false);
        return;
    }

    let mon = bounds.rect;
    let scale = monitor_dpi_scale(mon.0 + (mon.2 - mon.0) / 2, mon.1 + 10);
    let scale_x100 = (scale * 100.0).round() as u32;
    let anchored_fg = !bounds.window_anchored || bounds.target_is_fg;
    let geom_changed = state.last_sig.as_ref().is_none_or(|sig| {
        sig.target_rect != mon || sig.scale_x100 != scale_x100 || sig.anchored_fg != anchored_fg
    });
    sync_track_timer(state, &bounds, geom_changed);
    let fade = state.fade_alpha.clamp(0.0, 1.0);
    let sig = RenderSignature {
        cells: cells.clone(),
        style,
        pos,
        offset_x,
        offset_y,
        colored_labels: colored,
        opacity_pct: cfg.hud_opacity_pct,
        fade_x100: (fade * 100.0).round() as u8,
        font_family: font_family.to_string(),
        font_size,
        target_rect: mon,
        scale_x100,
        anchored_fg,
    };

    if state.visible && state.last_sig.as_ref() == Some(&sig) {
        return;
    }

    if state.res.is_none() {
        match HudResources::new(font_family, font_size) {
            Ok(r) => state.res = Some(r),
            Err(e) => {
                crate::maintenance::logger::warn(&format!("Game HUD init failed: {e}"));
                return;
            }
        }
    }
    let Some(res) = state.res.as_mut() else {
        return;
    };
    res.ensure_typography(font_family, font_size);

    let size_scale = f32::from(font_size) / 12.0;
    let line_h = res.line_height_dip;
    let mon_w_px = (mon.2 - mon.0).max(320);
    let mon_w_dip = (mon_w_px as f32 / scale).max(320.0);

    // Pre-measure every label and value slot with active DirectWrite typography (0% overlap).
    let measured_cells: Vec<(f32, Vec<f32>)> = cells
        .iter()
        .map(|cell| {
            let lw = if cell.label.is_empty() {
                0.0
            } else {
                res.measure_label(cell.label)
            };
            let pws = cell.parts.iter().map(|p| res.measure_slot(p)).collect();
            (lw, pws)
        })
        .collect();

    let is_vertical = matches!(style, HudStyle::SideCard)
        || (style == HudStyle::MinimalText
            && matches!(pos, HudPosition::MiddleLeft | HudPosition::MiddleRight));

    let bg_alpha = if style == HudStyle::TopStrip {
        (cfg.hud_opacity_pct as f32 / 100.0).clamp(0.0, 1.0)
    } else {
        (cfg.hud_opacity_pct as f32 / 100.0).clamp(0.15, 1.0)
    };
    let surface_alpha = if style == HudStyle::MinimalText {
        (fade * bg_alpha.max(0.35)).clamp(0.0, 1.0)
    } else {
        fade
    };

    if is_vertical {
        // Group contiguous FPS/Low1/FT cells into one header row when vertical.
        let mut fps_indices: Vec<usize> = Vec::new();
        let mut body_indices: Vec<usize> = Vec::new();
        for (i, c) in cells.iter().enumerate() {
            if matches!(
                c.kind,
                SectionKind::Fps | SectionKind::Low1 | SectionKind::Ft
            ) {
                fps_indices.push(i);
            } else {
                body_indices.push(i);
            }
        }
        let pad_x = if style == HudStyle::MinimalText {
            6.0
        } else {
            (13.0 * size_scale).round()
        };
        let pad_y = if style == HudStyle::MinimalText {
            6.0
        } else {
            (10.0 * size_scale).round()
        };
        let accent_w = if style == HudStyle::SideCard {
            3.0
        } else {
            0.0
        };
        let accent_gap = if style == HudStyle::SideCard {
            (8.0 * size_scale).round()
        } else {
            0.0
        };
        let pair_gap = (8.0 * size_scale).round();
        let sub_gap = (10.0 * size_scale).round();
        let fps_sep_gap = (14.0 * size_scale).round();
        let row_h = (line_h + 6.0 * size_scale).ceil().max(20.0);
        let row_gap = (3.0 * size_scale).round().max(2.0);
        let has_divider =
            style == HudStyle::SideCard && !fps_indices.is_empty() && !body_indices.is_empty();
        let div_extra = if has_divider { 9.0 } else { 0.0 };

        let max_body_lbl = body_indices
            .iter()
            .map(|&i| measured_cells[i].0)
            .fold(0.0f32, f32::max);
        let fps_first_lbl = fps_indices
            .first()
            .map(|&i| measured_cells[i].0)
            .unwrap_or(0.0);
        let label_col_w = max_body_lbl.max(fps_first_lbl);

        let mut max_row_w = 0.0f32;
        if !fps_indices.is_empty() {
            let mut rw = accent_w + accent_gap;
            for (k, &ci) in fps_indices.iter().enumerate() {
                if k > 0 {
                    rw += fps_sep_gap;
                }
                let (lw, ref pws) = measured_cells[ci];
                if k == 0 && fps_indices.len() == 1 {
                    rw += label_col_w + pair_gap;
                } else {
                    rw += lw + pair_gap;
                }
                for (pi, &pw) in pws.iter().enumerate() {
                    if pi > 0 {
                        rw += sub_gap;
                    }
                    rw += pw;
                }
            }
            max_row_w = max_row_w.max(rw);
        }
        for &ci in &body_indices {
            let (_, ref pws) = measured_cells[ci];
            let mut rw = accent_w + accent_gap + label_col_w + pair_gap;
            for (pi, &pw) in pws.iter().enumerate() {
                if pi > 0 {
                    rw += sub_gap;
                }
                rw += pw;
            }
            max_row_w = max_row_w.max(rw);
        }
        let row_count = (if fps_indices.is_empty() { 0 } else { 1 }) + body_indices.len();
        let card_w = (max_row_w + pad_x * 2.0).ceil().min(mon_w_dip);
        let card_h = (pad_y * 2.0
            + row_count as f32 * row_h
            + row_count.saturating_sub(1) as f32 * row_gap
            + div_extra)
            .ceil();

        let win_w = (card_w * scale).ceil().max(1.0) as i32;
        let win_h = (card_h * scale).ceil().max(1.0) as i32;
        let Ok(mem_dc) = res.ensure_surface(win_w, win_h) else {
            return;
        };

        unsafe {
            res.rt.SetDpi(scale * 96.0, scale * 96.0);
            res.rt.BeginDraw();
            res.rt.Clear(Some(&Rgba::new(0, 0, 0, 0.0).to_d2d()));

            if style == HudStyle::SideCard {
                let rad = (10.0 * size_scale).min(card_h * 0.25);
                res.brush
                    .SetColor(&Rgba::new(14, 16, 20, bg_alpha).to_d2d());
                match pos {
                    HudPosition::MiddleLeft => {
                        if let Some(fill) = build_selective_round_rect(
                            &res.d2d.factory,
                            0.0,
                            0.5,
                            card_w - 0.5,
                            card_h - 0.5,
                            0.0,
                            rad,
                            rad,
                            0.0,
                        ) {
                            res.rt.FillGeometry(&fill, &res.brush, None);
                        }
                        if let Some(stroke) = build_docked_border_stroke(
                            &res.d2d.factory,
                            0.0,
                            0.5,
                            card_w - 0.5,
                            card_h - 0.5,
                            rad,
                            1,
                        ) {
                            res.brush.SetColor(&Rgba::new(255, 255, 255, 0.14).to_d2d());
                            res.rt.DrawGeometry(&stroke, &res.brush, 1.0, None);
                        }
                    }
                    HudPosition::MiddleRight => {
                        if let Some(fill) = build_selective_round_rect(
                            &res.d2d.factory,
                            0.5,
                            0.5,
                            card_w,
                            card_h - 0.5,
                            rad,
                            0.0,
                            0.0,
                            rad,
                        ) {
                            res.rt.FillGeometry(&fill, &res.brush, None);
                        }
                        if let Some(stroke) = build_docked_border_stroke(
                            &res.d2d.factory,
                            0.5,
                            0.5,
                            card_w,
                            card_h - 0.5,
                            rad,
                            2,
                        ) {
                            res.brush.SetColor(&Rgba::new(255, 255, 255, 0.14).to_d2d());
                            res.rt.DrawGeometry(&stroke, &res.brush, 1.0, None);
                        }
                    }
                    _ => {
                        let rr = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: 0.75,
                                top: 0.75,
                                right: card_w - 0.75,
                                bottom: card_h - 0.75,
                            },
                            radiusX: rad,
                            radiusY: rad,
                        };
                        res.rt.FillRoundedRectangle(&rr, &res.brush);
                        res.brush.SetColor(&Rgba::new(255, 255, 255, 0.14).to_d2d());
                        res.rt.DrawRoundedRectangle(&rr, &res.brush, 1.0, None);
                    }
                }
            }

            let shadow = style == HudStyle::MinimalText;
            let mut y = pad_y;

            if !fps_indices.is_empty() {
                if style == HudStyle::SideCard {
                    let bar_pad = (row_h * 0.22).max(3.0);
                    res.brush
                        .SetColor(&accent_bar_color(SectionKind::Fps, colored).to_d2d());
                    let pill = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: pad_x,
                            top: y + bar_pad,
                            right: pad_x + accent_w,
                            bottom: y + row_h - bar_pad,
                        },
                        radiusX: 1.5,
                        radiusY: 1.5,
                    };
                    res.rt.FillRoundedRectangle(&pill, &res.brush);
                }
                let mut x = pad_x + accent_w + accent_gap;
                for (k, &ci) in fps_indices.iter().enumerate() {
                    if k > 0 {
                        x += fps_sep_gap;
                    }
                    let cell = &cells[ci];
                    let (lw, ref pws) = measured_cells[ci];
                    let adv_lbl = if k == 0 && fps_indices.len() == 1 {
                        label_col_w
                    } else {
                        lw
                    };
                    draw_label_text(
                        res,
                        cell.label,
                        x,
                        y,
                        lw,
                        row_h,
                        label_color(cell.kind, colored),
                        shadow,
                    );
                    x += adv_lbl + pair_gap;
                    for (pi, part) in cell.parts.iter().enumerate() {
                        if pi > 0 {
                            x += sub_gap;
                        }
                        let pw = pws[pi];
                        draw_value_text(
                            res,
                            &part.text,
                            x,
                            y,
                            pw,
                            row_h,
                            part_color(part.tone, colored),
                            shadow,
                        );
                        x += pw;
                    }
                }
                y += row_h;
                if has_divider {
                    let dy = y + div_extra * 0.5;
                    res.brush.SetColor(&Rgba::new(255, 255, 255, 0.12).to_d2d());
                    res.rt
                        .DrawLine(pt(pad_x, dy), pt(card_w - pad_x, dy), &res.brush, 1.0, None);
                    y += div_extra;
                } else if !body_indices.is_empty() {
                    y += row_gap;
                }
            }

            for (bi, &ci) in body_indices.iter().enumerate() {
                if bi > 0 {
                    y += row_gap;
                }
                let cell = &cells[ci];
                let (lw, ref pws) = measured_cells[ci];
                if style == HudStyle::SideCard {
                    let bar_pad = (row_h * 0.22).max(3.0);
                    res.brush
                        .SetColor(&accent_bar_color(cell.kind, colored).to_d2d());
                    let pill = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: pad_x,
                            top: y + bar_pad,
                            right: pad_x + accent_w,
                            bottom: y + row_h - bar_pad,
                        },
                        radiusX: 1.5,
                        radiusY: 1.5,
                    };
                    res.rt.FillRoundedRectangle(&pill, &res.brush);
                }
                let mut x = pad_x + accent_w + accent_gap;
                if !cell.label.is_empty() {
                    draw_label_text(
                        res,
                        cell.label,
                        x,
                        y,
                        lw,
                        row_h,
                        label_color(cell.kind, colored),
                        shadow,
                    );
                }
                x += label_col_w + pair_gap;
                for (pi, part) in cell.parts.iter().enumerate() {
                    if pi > 0 {
                        x += sub_gap;
                    }
                    let pw = pws[pi];
                    draw_value_text(
                        res,
                        &part.text,
                        x,
                        y,
                        pw,
                        row_h,
                        part_color(part.tone, colored),
                        shadow,
                    );
                    x += pw;
                }
                y += row_h;
            }
            let _ = res.rt.EndDraw(None, None);
        }
        present_hud_window(
            state,
            mem_dc,
            mon,
            scale,
            style,
            pos,
            offset_x,
            offset_y,
            win_w,
            win_h,
            surface_alpha,
            bounds.window_anchored,
            bounds.target_is_fg,
            target_hwnd,
        );
        state.visible = true;
        state.last_sig = Some(sig);
        return;
    } else {
        // Horizontal styles: TopStrip, TopNotch, MinimalText (horizontal), FloatingPill.
        let strip_sigma = (5.8 * size_scale).clamp(4.5, 9.0);
        let strip_feather_x = (2.8 * strip_sigma).ceil();
        let strip_feather_y = (2.8 * strip_sigma).ceil();
        let strip_core_pad_x = (7.0 * size_scale).round();
        let mut pad_x = match style {
            HudStyle::TopStrip => strip_core_pad_x + strip_feather_x,
            HudStyle::MinimalText => 6.0,
            _ => (BAR_PAD_X_DIP * size_scale).round(),
        };
        let mut group_gap = match style {
            HudStyle::TopStrip => (STRIP_GROUP_GAP_DIP * size_scale).round(),
            _ => (GROUP_GAP_DIP * size_scale).round(),
        };
        let mut pair_gap = (PAIR_GAP_DIP * size_scale).round();
        let mut sub_gap = (SUB_GAP_DIP * size_scale).round();

        let compute_content_w = |gg: f32, pg: f32, sg: f32| -> f32 {
            let mut w = 0.0f32;
            for (idx, (lw, pws)) in measured_cells.iter().enumerate() {
                if idx > 0 {
                    w += gg;
                }
                if *lw > 0.0 {
                    w += lw + pg;
                }
                for (pi, &pw) in pws.iter().enumerate() {
                    if pi > 0 {
                        w += sg;
                    }
                    w += pw;
                }
            }
            w
        };

        let mut content_w = compute_content_w(group_gap, pair_gap, sub_gap);
        // If total width exceeds monitor at large font sizes, tighten gaps first (never shrink slots!).
        if content_w + pad_x * 2.0 > mon_w_dip {
            let tight_pad = pad_x.min(8.0);
            let tight_gg = (group_gap * 0.55).max(8.0);
            let tight_sg = (sub_gap * 0.65).max(5.0);
            let tight_pg = (pair_gap * 0.75).max(4.0);
            pad_x = tight_pad;
            group_gap = tight_gg;
            sub_gap = tight_sg;
            pair_gap = tight_pg;
            content_w = compute_content_w(group_gap, pair_gap, sub_gap);
        }

        let bar_h = match style {
            HudStyle::TopStrip => (line_h + 10.0 * size_scale).ceil().max(24.0),
            HudStyle::MinimalText => (line_h + 6.0).ceil().max(20.0),
            _ => (line_h + 11.0 * size_scale).ceil().max(26.0),
        };
        let strip_core_b = (bar_h - 1.5).max(12.0);
        let strip_peak_alpha = (bg_alpha * 0.78).clamp(0.0, 0.85);
        let total_w = (content_w + pad_x * 2.0).ceil().min(mon_w_dip);
        let total_h = match style {
            HudStyle::TopStrip if strip_peak_alpha > 0.001 => {
                (strip_core_b + strip_feather_y).ceil()
            }
            _ => bar_h,
        };

        let win_w = (total_w * scale).ceil().max(1.0) as i32;
        let win_h = (total_h * scale).ceil().max(1.0) as i32;
        let Ok(mem_dc) = res.ensure_surface(win_w, win_h) else {
            return;
        };

        let start_x = match style {
            HudStyle::TopStrip => ((total_w - content_w) * 0.5).max(pad_x.min(6.0)),
            _ => pad_x,
        };
        let strip_shadow_bmp = if style == HudStyle::TopStrip && strip_peak_alpha > 0.001 {
            let core_l = (start_x - strip_core_pad_x).max(0.0);
            let core_r = (start_x + content_w + strip_core_pad_x).min(total_w);
            let rad = (9.0 * size_scale).min((core_r - core_l) * 0.25).max(4.0);
            res.get_or_build_topstrip_shadow(
                win_w,
                win_h,
                core_l,
                core_r,
                strip_core_b,
                rad,
                strip_sigma,
                strip_peak_alpha,
                scale,
            )
        } else {
            None
        };
        let draw_dividers = matches!(style, HudStyle::FloatingPill | HudStyle::TopNotch);
        let div_pad_y = (bar_h * 0.27).clamp(5.0, bar_h * 0.36);
        // When TopStrip has its feathered blurred backdrop behind the bar, keep glyphs razor-sharp
        // without per-letter shadow halos; fall back to subtle drop shadow only when backdrop is near 0%.
        let shadow = match style {
            HudStyle::MinimalText => true,
            HudStyle::TopStrip => strip_peak_alpha < 0.20,
            _ => false,
        };

        unsafe {
            res.rt.SetDpi(scale * 96.0, scale * 96.0);
            res.rt.BeginDraw();
            res.rt.Clear(Some(&Rgba::new(0, 0, 0, 0.0).to_d2d()));

            match style {
                HudStyle::TopStrip => {
                    if let Some(ref bmp) = strip_shadow_bmp {
                        let dst = D2D_RECT_F {
                            left: 0.0,
                            top: 0.0,
                            right: total_w,
                            bottom: total_h,
                        };
                        res.rt.DrawBitmap(
                            bmp,
                            Some(&dst),
                            1.0,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                }
                HudStyle::TopNotch => {
                    let rad = (11.0 * size_scale).min((total_h - 2.0) * 0.48);
                    res.brush
                        .SetColor(&Rgba::new(12, 14, 18, bg_alpha).to_d2d());
                    if let Some(fill) = build_selective_round_rect(
                        &res.d2d.factory,
                        0.5,
                        0.0,
                        total_w - 0.5,
                        total_h - 0.5,
                        0.0,
                        0.0,
                        rad,
                        rad,
                    ) {
                        res.rt.FillGeometry(&fill, &res.brush, None);
                    }
                    if let Some(stroke) = build_docked_border_stroke(
                        &res.d2d.factory,
                        0.5,
                        0.0,
                        total_w - 0.5,
                        total_h - 0.5,
                        rad,
                        0,
                    ) {
                        res.brush.SetColor(&Rgba::new(255, 255, 255, 0.14).to_d2d());
                        res.rt.DrawGeometry(&stroke, &res.brush, 1.0, None);
                    }
                }
                HudStyle::FloatingPill => {
                    let rad = (total_h - 2.0) * 0.48;
                    let pill = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: 1.0,
                            top: 1.0,
                            right: total_w - 1.0,
                            bottom: total_h - 1.0,
                        },
                        radiusX: rad,
                        radiusY: rad,
                    };
                    res.brush
                        .SetColor(&Rgba::new(14, 16, 20, bg_alpha).to_d2d());
                    res.rt.FillRoundedRectangle(&pill, &res.brush);
                    res.brush.SetColor(&Rgba::new(255, 255, 255, 0.16).to_d2d());
                    res.rt.DrawRoundedRectangle(&pill, &res.brush, 1.0, None);
                }
                HudStyle::MinimalText | HudStyle::SideCard => {}
            }

            let mut x = start_x;
            for (idx, cell) in cells.iter().enumerate() {
                if idx > 0 {
                    if draw_dividers {
                        let dx = x - group_gap * 0.5;
                        res.brush.SetColor(&Rgba::new(255, 255, 255, 0.13).to_d2d());
                        res.rt.DrawLine(
                            pt(dx, div_pad_y),
                            pt(dx, bar_h - div_pad_y),
                            &res.brush,
                            1.0,
                            None,
                        );
                    }
                }
                let (lw, ref pws) = measured_cells[idx];
                if !cell.label.is_empty() {
                    draw_label_text(
                        res,
                        cell.label,
                        x,
                        0.0,
                        lw,
                        bar_h,
                        label_color(cell.kind, colored),
                        shadow,
                    );
                    x += lw + pair_gap;
                }
                for (pi, part) in cell.parts.iter().enumerate() {
                    if pi > 0 {
                        x += sub_gap;
                    }
                    let slot_w = pws[pi];
                    draw_value_text(
                        res,
                        &part.text,
                        x,
                        0.0,
                        slot_w,
                        bar_h,
                        part_color(part.tone, colored),
                        shadow,
                    );
                    x += slot_w;
                }
                x += group_gap;
            }
            let _ = res.rt.EndDraw(None, None);
        }

        present_hud_window(
            state,
            mem_dc,
            mon,
            scale,
            style,
            pos,
            offset_x,
            offset_y,
            win_w,
            win_h,
            surface_alpha,
            bounds.window_anchored,
            bounds.target_is_fg,
            target_hwnd,
        );
        state.visible = true;
        state.last_sig = Some(sig);
    }
}

#[allow(clippy::too_many_arguments)]
fn present_hud_window(
    state: &HudState,
    mem_dc: HDC,
    mon: (i32, i32, i32, i32),
    scale: f32,
    style: HudStyle,
    pos: HudPosition,
    offset_x: i16,
    offset_y: i16,
    win_w: i32,
    win_h: i32,
    surface_alpha: f32,
    window_anchored: bool,
    target_is_fg: bool,
    target_hwnd: Option<isize>,
) {
    let margin_px = (EDGE_MARGIN_DIP * scale).round() as i32;
    let top_pill_y = (8.0 * scale).round() as i32;
    let off_x_px = (f32::from(offset_x) * scale).round() as i32;
    let off_y_px = (f32::from(offset_y) * scale).round() as i32;

    let (raw_x, raw_y) = match style {
        HudStyle::TopStrip => {
            let bx = match pos {
                HudPosition::TopCenter | HudPosition::TopCenterSnapped => {
                    mon.0 + (mon.2 - mon.0 - win_w) / 2
                }
                HudPosition::TopRight => mon.2 - win_w,
                _ => mon.0,
            };
            (bx, mon.1)
        }
        HudStyle::TopNotch => {
            let bx = match pos {
                HudPosition::TopLeft => mon.0 + margin_px,
                HudPosition::TopRight => mon.2 - win_w - margin_px,
                _ => mon.0 + (mon.2 - mon.0 - win_w) / 2,
            };
            (bx + off_x_px, mon.1)
        }
        HudStyle::SideCard => {
            let (bx, by) = match pos {
                HudPosition::TopLeft => (mon.0 + margin_px, mon.1 + margin_px),
                HudPosition::TopRight => (mon.2 - win_w - margin_px, mon.1 + margin_px),
                HudPosition::BottomLeft => (mon.0 + margin_px, mon.3 - win_h - margin_px),
                HudPosition::BottomRight => (mon.2 - win_w - margin_px, mon.3 - win_h - margin_px),
                HudPosition::MiddleLeft => (mon.0, mon.1 + (mon.3 - mon.1 - win_h) / 2),
                HudPosition::MiddleRight => (mon.2 - win_w, mon.1 + (mon.3 - mon.1 - win_h) / 2),
                _ => (mon.0 + margin_px, mon.1 + margin_px),
            };
            let fx = if matches!(pos, HudPosition::MiddleLeft | HudPosition::MiddleRight) {
                bx
            } else {
                bx + off_x_px
            };
            (fx, by + off_y_px)
        }
        HudStyle::MinimalText | HudStyle::FloatingPill => {
            let (bx, by) = match pos {
                HudPosition::TopLeft => (mon.0 + margin_px, mon.1 + top_pill_y),
                HudPosition::TopCenter | HudPosition::TopCenterSnapped => {
                    (mon.0 + (mon.2 - mon.0 - win_w) / 2, mon.1 + top_pill_y)
                }
                HudPosition::TopRight => (mon.2 - win_w - margin_px, mon.1 + top_pill_y),
                HudPosition::BottomLeft => (mon.0 + margin_px, mon.3 - win_h - margin_px),
                HudPosition::BottomCenter => (
                    mon.0 + (mon.2 - mon.0 - win_w) / 2,
                    mon.3 - win_h - margin_px,
                ),
                HudPosition::BottomRight => (mon.2 - win_w - margin_px, mon.3 - win_h - margin_px),
                HudPosition::MiddleLeft => (mon.0 + margin_px, mon.1 + (mon.3 - mon.1 - win_h) / 2),
                HudPosition::MiddleRight => (
                    mon.2 - win_w - margin_px,
                    mon.1 + (mon.3 - mon.1 - win_h) / 2,
                ),
            };
            (bx + off_x_px, by + off_y_px)
        }
    };

    let max_x = (mon.2 - win_w).max(mon.0);
    let max_y = (mon.3 - win_h).max(mon.1);
    let win_x = raw_x.clamp(mon.0, max_x);
    let win_y = raw_y.clamp(mon.1, max_y);

    unsafe {
        let screen_dc = GetDC(None);
        let dst = POINT { x: win_x, y: win_y };
        let size = SIZE {
            cx: win_w,
            cy: win_h,
        };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: (surface_alpha * 255.0).round().clamp(0.0, 255.0) as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            state.hwnd,
            screen_dc,
            Some(&dst),
            Some(&size),
            mem_dc,
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        ReleaseDC(None, screen_dc);

        if window_anchored && !target_is_fg {
            // Keep HUD cleanly attached right above the game window in Z-order so unrelated
            // windows dragged over a windowed game cover the HUD naturally (in-window feel).
            let _ = SetWindowPos(
                state.hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
            let insert_after = target_hwnd
                .filter(|&h| h != 0)
                .map(|h| HWND(h as *mut _))
                .and_then(|gh| {
                    GetWindow(gh, GW_HWNDPREV)
                        .ok()
                        .filter(|p| !p.0.is_null() && *p != state.hwnd)
                })
                .unwrap_or(HWND_TOP);
            let _ = SetWindowPos(
                state.hwnd,
                insert_after,
                win_x,
                win_y,
                win_w,
                win_h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        } else {
            let _ = SetWindowPos(
                state.hwnd,
                HWND_TOPMOST,
                win_x,
                win_y,
                win_w,
                win_h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
}

fn hide_hwnd(state: &mut HudState) {
    stop_anim_timer(state);
    stop_track_timer(state);
    if state.visible && !state.hwnd.0.is_null() {
        unsafe {
            let _ = ShowWindow(state.hwnd, SW_HIDE);
        }
    }
    state.visible = false;
    state.fade_alpha = 0.0;
    state.last_sig = None;
    state.smoother.reset();
}

fn ensure_hud_state() -> bool {
    let exists = HUD.with(|c| c.borrow().as_ref().is_some_and(|s| !s.hwnd.0.is_null()));
    if exists {
        return true;
    }
    let cls = w!("MagicDeckGameHud");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    REGISTERED.get_or_init(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hud_wnd_proc),
            hInstance: hinst.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: cls,
            ..Default::default()
        };
        unsafe {
            RegisterClassW(&wc);
        }
        true
    });

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            cls,
            w!("MagicDeckGameHUD"),
            WS_POPUP,
            0,
            0,
            320,
            28,
            None,
            None,
            hinst,
            None,
        )
    }
    .unwrap_or_default();
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    }
    HUD.with(|c| {
        *c.borrow_mut() = Some(HudState {
            hwnd,
            visible: false,
            timer_ms: 0,
            anim_active: false,
            track_ms: 0,
            last_track_change: None,
            fade_alpha: 0.0,
            last_anim_tick: None,
            last_cfg: None,
            target: None,
            last_target_hwnd: None,
            cached_sample: CachedHudSample::default(),
            smoother: MetricSmoother::default(),
            last_sig: None,
            res: None,
        });
    });
    true
}

/// Evaluates Game Mode live state + preview flag to show/hide the HUD bar and start/stop ETW.
pub fn sync_now() {
    let cfg = app_profiles::read_config();
    let live = app_profiles::read_live_status();
    let mut preview = PREVIEW_MODE.load(Ordering::SeqCst);
    if preview
        && !crate::native::win32::is_single_instance_running("Local\\MagicDeckUiSingleInstance")
    {
        PREVIEW_MODE.store(false, Ordering::SeqCst);
        invalidate_hud_samples();
        preview = false;
    }
    let hidden = MANUAL_HIDDEN.load(Ordering::SeqCst);

    let want_hud =
        !hidden && (preview || (cfg.hud_enabled && live.hud_wanted && live.active_exe.is_some()));
    let want_etw = !hidden
        && !preview
        && cfg.etw_enabled
        && cfg.has_any_fps_item()
        && live.etw_wanted
        && live.active_pid.is_some();

    let mut etw_changed = false;
    if want_etw {
        let pid = live.active_pid.unwrap_or(0);
        let _ = game_fps_etw::start(pid);
        etw_changed = true;
    } else if game_fps_etw::is_running() {
        game_fps_etw::stop();
        etw_changed = true;
    }
    if live.active_exe.is_some() || etw_changed {
        app_profiles::refresh_live_status();
    }

    if !want_hud {
        invalidate_hud_samples();
        gpu_load::release_cpu_freq_pdh();
        gpu_load::release_gpu_pdh();
        crate::native::win32::note_gpu_consumer_idle();
        HUD.with(|c| {
            if let Some(s) = c.borrow_mut().as_mut() {
                if s.timer_ms != 0 {
                    unsafe {
                        let _ = KillTimer(s.hwnd, TIMER_TICK);
                    }
                    s.timer_ms = 0;
                }
                hide_hwnd(s);
            }
        });
        return;
    }

    if !ensure_hud_state() {
        return;
    }
    let desired_ms = app_profiles::normalize_hud_refresh_ms(cfg.hud_refresh_ms);
    HUD.with(|c| {
        if let Some(s) = c.borrow_mut().as_mut() {
            let target = SampleTarget::from_live(&live, preview);
            if s.target != Some(target) {
                if s.target.is_some_and(|prev| prev.same_session(target)) {
                    // Same game session recreated its HWND: rebind without hiding or resetting metrics.
                    s.target = Some(target);
                    s.last_target_hwnd = target.hwnd;
                    s.last_sig = None;
                } else {
                    invalidate_hud_samples();
                    // Never repaint another game's cache or interpolate its metrics.
                    hide_hwnd(s);
                    s.target = Some(target);
                    s.last_cfg = None;
                    s.last_target_hwnd = None;
                    s.cached_sample = CachedHudSample::default();
                }
            }
            if s.timer_ms != desired_ms {
                unsafe {
                    let _ = SetTimer(s.hwnd, TIMER_TICK, desired_ms, None);
                }
                s.timer_ms = desired_ms;
            }
            // Keep sync_now() non-blocking on the tray message loop: repaint immediately from cache if visible.
            if s.visible {
                paint_hud(s, &cfg, live.active_hwnd);
            }
            spawn_async_hud_sample(s.hwnd, cfg, target);
        }
    });
}

pub fn invalidate_display_cache() {
    HUD.with(|c| {
        if let Some(s) = c.borrow_mut().as_mut() {
            s.last_sig = None;
        }
    });
    if PREVIEW_MODE.load(Ordering::SeqCst) || app_profiles::read_live_status().hud_wanted {
        notify_sync();
    }
}

pub fn shutdown() {
    PREVIEW_MODE.store(false, Ordering::SeqCst);
    invalidate_hud_samples();
    if let Some((lock, cvar)) = HUD_SAMPLER.get() {
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.shutdown = true;
        st.pending = None;
        cvar.notify_one();
    }
    game_fps_etw::stop();
    gpu_load::release_cpu_freq_pdh();
    gpu_load::release_gpu_pdh();
    crate::native::win32::note_gpu_consumer_idle();
    HUD.with(|c| {
        if let Some(s) = c.borrow_mut().take() {
            if !s.hwnd.0.is_null() {
                unsafe {
                    let _ = KillTimer(s.hwnd, TIMER_TICK);
                    let _ = KillTimer(s.hwnd, TIMER_ANIM);
                    let _ = KillTimer(s.hwnd, TIMER_TRACK);
                    let _ = DestroyWindow(s.hwnd);
                }
            }
        }
    });
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER if wparam.0 == TIMER_TICK => {
            let cfg = app_profiles::read_config();
            let live = app_profiles::read_live_status();
            let preview = PREVIEW_MODE.load(Ordering::SeqCst);
            let hidden = MANUAL_HIDDEN.load(Ordering::SeqCst);
            if hidden
                || (preview
                    && !crate::native::win32::is_single_instance_running(
                        "Local\\MagicDeckUiSingleInstance",
                    ))
                || (!preview && !(cfg.hud_enabled && live.hud_wanted && live.active_exe.is_some()))
            {
                sync_now();
            } else if !preview
                && live
                    .active_pid
                    .is_some_and(|pid| !app_profiles::is_process_alive(pid))
            {
                if let Some(pid) = live.active_pid {
                    app_profiles::notify_process_exited(pid, live.generation);
                }
            } else {
                // Keep sensor/PDH/EC sampling off the HUD paint/message thread (U04).
                let target = SampleTarget::from_live(&live, preview);
                if HUD.with(|c| c.borrow().as_ref().and_then(|s| s.target)) != Some(target) {
                    sync_now();
                } else {
                    spawn_async_hud_sample(hwnd, cfg, target);
                }
            }
            LRESULT(0)
        }
        WM_APP_GAME_HUD_SAMPLE_READY => {
            let pending = PENDING_HUD_SAMPLE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some((sample_gen, sample, cfg, target)) = pending {
                let current_cfg = app_profiles::read_config();
                let live = app_profiles::read_live_status();
                let preview = PREVIEW_MODE.load(Ordering::SeqCst);
                let hidden = MANUAL_HIDDEN.load(Ordering::SeqCst);
                let want_hud_now = preview
                    || (current_cfg.hud_enabled && live.hud_wanted && live.active_exe.is_some());
                let current_gen = HUD_SESSION_GEN.load(Ordering::SeqCst);
                let current = SampleTarget::from_live(&live, preview);
                if current.accepts(target, sample_gen, current_gen, hidden, want_hud_now) {
                    HUD.with(|c| {
                        if let Some(s) = c
                            .borrow_mut()
                            .as_mut()
                            .filter(|s| s.target.is_some_and(|t| t.same_session(target)))
                        {
                            if s.target != Some(current) {
                                s.target = Some(current);
                                s.last_target_hwnd = current.hwnd;
                                s.last_sig = None;
                            }
                            apply_hud_sample(s, &cfg, current.hwnd, sample);
                        }
                    });
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_ANIM => {
            HUD.with(|c| {
                if let Some(s) = c.borrow_mut().as_mut() {
                    if !s.visible {
                        stop_anim_timer(s);
                        return;
                    }
                    let now = Instant::now();
                    let dt_ms = s
                        .last_anim_tick
                        .map(|t| {
                            (now.saturating_duration_since(t).as_secs_f32() * 1000.0)
                                .clamp(1.0, 100.0)
                        })
                        .unwrap_or(ANIM_INTERVAL_MS as f32);
                    s.last_anim_tick = Some(now);
                    let mut still_anim = s.smoother.advance(dt_ms);
                    if s.fade_alpha < 1.0 {
                        s.fade_alpha = (s.fade_alpha + dt_ms / FADE_DURATION_MS).min(1.0);
                        if s.fade_alpha < 0.999 {
                            still_anim = true;
                        }
                    }
                    if let Some(cfg) = s.last_cfg.clone() {
                        let target_hwnd = s.last_target_hwnd;
                        paint_hud(s, &cfg, target_hwnd);
                    }
                    if !still_anim {
                        stop_anim_timer(s);
                    }
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_TRACK => {
            HUD.with(|c| {
                if let Some(s) = c.borrow_mut().as_mut() {
                    if let Some(cfg) = s.last_cfg.clone() {
                        let target_hwnd = s.last_target_hwnd;
                        track_hud(s, &cfg, target_hwnd);
                    } else {
                        stop_track_timer(s);
                    }
                }
            });
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fps_only_plan_does_not_request_any_hardware() {
        let mut cfg = GameModeConfig::default();
        for section in ["cpu", "gpu", "vram", "sys"] {
            cfg.set_hud_section_enabled(section, false);
        }
        cfg.set_hud_section_enabled("fps", true);
        cfg.set_hud_item_enabled("fps", "fps", true);
        let plan = hud_sample_plan(&cfg);
        assert!(plan.fps);
        assert!(plan.sensors.is_empty());
        assert!(!plan.cpu_temp_acpi && !plan.cpu_power && !plan.cpu_freq && !plan.cpu_voltage);
    }

    #[test]
    fn ram_clock_and_temperature_source_choose_only_enabled_groups() {
        let mut cfg = GameModeConfig::default();
        for section in ["fps", "cpu", "gpu", "vram", "sys"] {
            cfg.set_hud_section_enabled(section, false);
        }
        cfg.set_hud_section_enabled("sys", true);
        cfg.set_hud_item_enabled("sys", "ram_pct", false);
        cfg.set_hud_item_enabled("sys", "ram_used", false);
        cfg.set_hud_item_enabled("sys", "clock", true);
        assert!(hud_sample_plan(&cfg).sensors.is_empty());
        cfg.set_hud_item_enabled("sys", "ram_pct", true);
        assert!(hud_sample_plan(&cfg).sensors.ram);
        cfg.set_hud_section_enabled("cpu", true);
        for item in ["load", "freq", "power", "volt"] {
            cfg.set_hud_item_enabled("cpu", item, false);
        }
        cfg.set_hud_item_enabled("cpu", "temp", true);
        cfg.cpu_temp_source = CpuTempSource::Ec;
        assert!(hud_sample_plan(&cfg).sensors.cpu_ec_temp);
        cfg.cpu_temp_source = CpuTempSource::Acpi;
        let plan = hud_sample_plan(&cfg);
        assert!(plan.cpu_temp_acpi && !plan.sensors.cpu_ec_temp);
        assert!(!plan.sensors.gpu && !plan.sensors.cpu_load);
    }

    #[test]
    fn animated_metric_glides_and_converges_without_stalling() {
        let mut m = AnimatedMetric::default();
        // First sample snaps immediately.
        m.ingest(Some(100.0), 0.75, 0.4, 0.35, 360.0, true);
        assert_eq!(m.value(), Some(100.0));
        assert!(!m.animating);

        // Tiny noise within deadband stays calm.
        m.ingest(Some(100.2), 0.75, 0.4, 0.35, 360.0, true);
        assert!(!m.animating);
        assert_eq!(m.value(), Some(100.0));

        // Large step initiates smooth cubic ease-out glide and reaches target cleanly.
        m.ingest(Some(140.0), 1.0, 0.4, 0.35, 360.0, true);
        assert!(m.animating);
        assert!(m.advance(120.0));
        let mid = m.value().unwrap();
        assert!(mid > 100.0 && mid < 140.0, "expected midpoint, got {mid}");
        assert!(!m.advance(300.0));
        assert_eq!(m.value(), Some(140.0));

        m.reset();
        m.ingest(None, 0.75, 0.4, 0.35, 360.0, true);
        assert_eq!(m.value(), None);
    }

    #[test]
    fn build_cells_separates_gpu_and_vram_and_respects_temp_tones() {
        let off_cfg = GameModeConfig::default();
        assert!(!off_cfg.temp_warn_enabled);
        assert_eq!(temp_tone(99, &off_cfg), 0);

        let warn_cfg = GameModeConfig {
            temp_warn_enabled: true,
            temp_warn_c: 85,
            temp_hot_c: 95,
            ..Default::default()
        };
        assert_eq!(temp_tone(75, &warn_cfg), 0);
        assert_eq!(temp_tone(86, &warn_cfg), 1);
        assert_eq!(temp_tone(96, &warn_cfg), 2);

        let fps_cfg = GameModeConfig {
            fps_warn_policy: FpsWarnPolicy::FpsAndLow1,
            fps_warn_fps: 60,
            fps_crit_fps: 30,
            ..Default::default()
        };
        assert_eq!(fps_tone(120.0, false, &fps_cfg), 6);
        assert_eq!(fps_tone(60.0, false, &fps_cfg), 6);
        assert_eq!(fps_tone(55.0, false, &fps_cfg), 1);
        assert_eq!(fps_tone(25.0, false, &fps_cfg), 2);
        assert_eq!(fps_tone(90.0, true, &fps_cfg), 6);
        assert_eq!(fps_tone(60.0, true, &fps_cfg), 6);
        assert_eq!(fps_tone(45.0, true, &fps_cfg), 1);
        assert_eq!(fps_tone(20.0, true, &fps_cfg), 2);
        let expected_green = Rgba::new(82, 224, 106, 1.0);
        for colored in [true, false] {
            let c = part_color(6, colored);
            assert_eq!(
                (c.r, c.g, c.b, c.a),
                (
                    expected_green.r,
                    expected_green.g,
                    expected_green.b,
                    expected_green.a
                )
            );
        }
        let fps_only_cfg = GameModeConfig {
            fps_warn_policy: FpsWarnPolicy::FpsOnly,
            fps_warn_fps: 60,
            fps_crit_fps: 30,
            ..Default::default()
        };
        assert_eq!(fps_tone(90.0, false, &fps_only_cfg), 6);
        assert_eq!(fps_tone(20.0, true, &fps_only_cfg), 4);
        assert_eq!(fps_tone(90.0, true, &fps_only_cfg), 4);

        let cfg = GameModeConfig {
            show_fps: true,
            show_low1: false,
            show_frametime: true,
            show_cpu: false,
            show_gpu: false,
            show_vram: false,
            show_ram: true,
            show_clock: false,
            ..Default::default()
        };
        let sample = CachedHudSample {
            fps: game_fps_etw::FpsSnapshot {
                fps: Some(143.6),
                low_1pct_fps: Some(98.0),
                avg_frametime_ms: Some(6.95),
                sample_count: 60,
            },
            sens: sensors::SensorSnapshot {
                gpu_temp_c: Some(72),
                gpu_mem_used_mb: Some(5120),
                gpu_mem_total_mb: Some(8192),
                gpu_mem_clock_mhz: Some(11401),
                gpu_mem_temp_c: None,
                mem_load_pct: Some(58),
                mem_used_gb: 18.3,
                mem_total_gb: 31.5,
                ..Default::default()
            },
            cpu_temp_override: None,
            cpu_power_w: Some(32.0),
            cpu_freq_mhz: Some(3890),
            cpu_voltage_v: Some(0.97),
        };
        let mut sm = MetricSmoother::default();
        sm.ingest(&cfg, &sample, false);
        let cells = build_cells(&cfg, &sample, &sm);
        let labels: Vec<&str> = cells.iter().map(|c| c.label).collect();
        assert_eq!(labels, vec!["FPS", "FT", "内存"]);
        assert_eq!(cells[0].parts[0].text, "144");
        assert_eq!(cells[2].parts[0].text, "58%");
        assert_eq!(cells[2].parts[1].text, "18.3/31.5G");

        let mut reordered = GameModeConfig::default();
        reordered.move_hud_section("gpu", -1);
        reordered.move_hud_item("cpu", "freq", -2);
        reordered.set_hud_item_enabled("cpu", "temp", false);
        let mut sm2 = MetricSmoother::default();
        sm2.ingest(&reordered, &sample, false);
        let cells2 = build_cells(&reordered, &sample, &sm2);
        let labels2: Vec<&str> = cells2.iter().map(|c| c.label).collect();
        assert_eq!(
            labels2,
            vec!["FPS", "Low 1%", "GPU", "CPU", "显存", "内存", "当前时间"]
        );
        assert_eq!(cells2[3].parts[0].text, "3890MHz");
        assert_eq!(cells2[3].parts.last().unwrap().text, "0.97V");
        assert_eq!(cells2[4].label, "显存");
        assert_eq!(cells2[4].parts[0].text, "5.0/8.0G");
        assert_eq!(cells2[4].parts[1].text, "11401MHz");
    }

    #[cfg(feature = "ui-winui")]
    #[test]
    fn cpu_frequency_animates_display_and_settles_at_exact_sample() {
        for refresh in [250, 500, 1000, 2000] {
            let mut cfg = GameModeConfig {
                hud_refresh_ms: refresh,
                ..Default::default()
            };
            cfg.move_hud_item("cpu", "freq", -2);
            cfg.set_hud_item_enabled("cpu", "temp", false);
            let mut sm = MetricSmoother::default();
            let mut sample = CachedHudSample {
                cpu_freq_mhz: Some(3710),
                ..Default::default()
            };
            sm.ingest(&cfg, &sample, true);
            assert!(!sm.is_animating());
            let mut previous = 3710.0;
            for next in [4291, 4299, 3587] {
                sample.cpu_freq_mhz = Some(next);
                sm.ingest(&cfg, &sample, true);
                assert_eq!(sm.cpu_freq_mhz.value(), Some(previous));
                assert!(sm.is_animating());
                assert!(sm.advance(ANIM_INTERVAL_MS as f32));
                let mid = sm.cpu_freq_mhz.value().unwrap();
                let target = next as f32;
                assert!(mid > previous.min(target) && mid < previous.max(target));
                let cells = build_cells(&cfg, &sample, &sm);
                let cpu = cells.iter().find(|c| c.label == "CPU").unwrap();
                assert_eq!(cpu.parts[0].text, format!("{}MHz", mid.round() as u32));
                assert!(!sm.advance(anim_duration_for_refresh(refresh)));
                assert_eq!(sm.cpu_freq_mhz.value(), Some(target));
                assert!(!sm.is_animating());
                previous = target;
            }
        }
    }

    #[cfg(feature = "ui-winui")]
    #[test]
    fn cpu_frequency_retargets_without_jumps_and_respects_motion_and_sample_loss() {
        let cfg = GameModeConfig::default();
        let mut sm = MetricSmoother::default();
        let mut sample = CachedHudSample {
            cpu_freq_mhz: Some(3200),
            ..Default::default()
        };
        sm.ingest(&cfg, &sample, true);
        sample.cpu_freq_mhz = Some(4500);
        sm.ingest(&cfg, &sample, true);
        assert!(sm.advance(33.0));
        let mid = sm.cpu_freq_mhz.value().unwrap();
        sample.cpu_freq_mhz = Some(2700);
        sm.ingest(&cfg, &sample, true);
        assert_eq!(sm.cpu_freq_mhz.value(), Some(mid));
        assert!(sm.advance(33.0));
        assert!(sm.cpu_freq_mhz.value().unwrap() < mid);
        sm.ingest(&cfg, &sample, false);
        assert_eq!(sm.cpu_freq_mhz.value(), Some(2700.0));
        assert!(!sm.is_animating());
        sample.cpu_freq_mhz = Some(4100);
        sm.ingest(&cfg, &sample, true);
        sample.cpu_freq_mhz = None;
        sm.ingest(&cfg, &sample, true);
        assert_eq!(sm.cpu_freq_mhz.value(), None);
        assert!(!sm.is_animating());
        sample.cpu_freq_mhz = Some(3910);
        sm.ingest(&cfg, &sample, true);
        assert_eq!(sm.cpu_freq_mhz.value(), Some(3910.0));
        assert!(!sm.is_animating());
    }

    #[test]
    fn topstrip_feathered_shadow_falls_off_smoothly() {
        let peak = 0.56f32;
        let sigma = 5.8f32;
        let core_l = 17.0f32;
        let core_r = 600.0f32;
        let core_b = 24.5f32;
        let rad = 9.0f32;

        // Flush top inside text band reaches ~peak alpha with no top gap.
        let top_mid =
            eval_topstrip_shadow_alpha(300.0, 2.0, core_l, core_r, core_b, rad, sigma, peak);
        assert!(top_mid > 0.54 && top_mid <= peak);

        // At core bottom edge, Gaussian feather is ~half peak.
        let edge_b =
            eval_topstrip_shadow_alpha(300.0, core_b, core_l, core_r, core_b, rad, sigma, peak);
        assert!((edge_b - peak * 0.5).abs() < 0.03, "edge_b={edge_b}");

        // Monotonic fade-out downward to exact 0 before layered window bottom.
        let below1 = eval_topstrip_shadow_alpha(
            300.0,
            core_b + 6.0,
            core_l,
            core_r,
            core_b,
            rad,
            sigma,
            peak,
        );
        let below2 = eval_topstrip_shadow_alpha(
            300.0,
            core_b + 12.0,
            core_l,
            core_r,
            core_b,
            rad,
            sigma,
            peak,
        );
        let bottom = eval_topstrip_shadow_alpha(
            300.0,
            core_b + 17.0,
            core_l,
            core_r,
            core_b,
            rad,
            sigma,
            peak,
        );
        assert!(edge_b > below1 && below1 > below2 && below2 > bottom);
        assert_eq!(bottom, 0.0);

        // Side edges fade to exact 0 at window bounds.
        assert_eq!(
            eval_topstrip_shadow_alpha(0.0, 10.0, core_l, core_r, core_b, rad, sigma, peak),
            0.0
        );
        assert_eq!(
            eval_topstrip_shadow_alpha(
                core_r + 17.0,
                10.0,
                core_l,
                core_r,
                core_b,
                rad,
                sigma,
                peak
            ),
            0.0
        );
    }

    #[test]
    fn hud_visible_target_switch_rejects_old_sample() {
        let a = SampleTarget {
            pid: Some(21),
            hwnd: Some(8),
            preview: false,
            session: 9,
        };
        let rebound = SampleTarget { hwnd: Some(9), ..a };
        assert!(a.same_session(rebound));
        assert!(rebound.accepts(a, 8, 8, false, true));

        for b in [
            SampleTarget { pid: Some(22), ..a },
            SampleTarget { preview: true, ..a },
            SampleTarget { session: 10, ..a },
        ] {
            assert!(!a.same_session(b));
            assert!(!b.accepts(a, 8, 8, false, true)); // before the queued sync
            assert!(!b.accepts(a, 8, 9, false, true));
            assert!(b.accepts(b, 9, 9, false, true));
        }
    }

    #[test]
    fn adaptive_track_interval_matches_window_state() {
        assert_eq!(desired_track_interval_ms(false, false, false, true), 0);
        assert_eq!(desired_track_interval_ms(true, false, false, true), 0);
        assert_eq!(
            desired_track_interval_ms(true, true, true, true),
            TRACK_MINIMIZED_MS
        );
        assert_eq!(
            desired_track_interval_ms(true, true, true, false),
            TRACK_MINIMIZED_MS
        );
        assert_eq!(
            desired_track_interval_ms(true, true, false, true),
            TRACK_ACTIVE_MS
        );
        assert_eq!(
            desired_track_interval_ms(true, true, false, false),
            TRACK_IDLE_MS
        );
    }

    #[test]
    fn hud_sample_acceptance_rejects_stale_or_hidden_samples() {
        assert!(should_accept_hud_sample(5, 5, false, true));
        assert!(!should_accept_hud_sample(4, 5, false, true));
        assert!(!should_accept_hud_sample(6, 5, false, true));
        assert!(!should_accept_hud_sample(5, 5, true, true));
        assert!(!should_accept_hud_sample(5, 5, false, false));
        assert!(!should_accept_hud_sample(4, 5, true, false));
    }
}
