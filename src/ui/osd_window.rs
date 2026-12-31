use super::d2d::{monitor_dpi_scale, Canvas, D2dContext};
use super::theme::{palette, Rgba};
use crate::state::read_appearance;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::sync::Mutex;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DCRenderTarget, ID2D1RenderTarget, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_LAYER_OPTIONS_NONE,
    D2D1_LAYER_PARAMETERS, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, KillTimer, LoadCursorW, RegisterClassW,
    SetWindowDisplayAffinity, SetTimer, SetWindowPos, ShowWindow, UpdateLayeredWindow,
    HWND_TOPMOST, IDC_ARROW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE,
    ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_DESTROY, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

const PILL_HEIGHT_DIP: f32 = 48.0;
const STACKED_PILL_HEIGHT_DIP: f32 = 58.0;
const SHADOW_PAD_DIP: f32 = 1.0;
const TIMER_HIDE: usize = 1;
const TIMER_LIVE_BLUR: usize = 2;
const TIMER_RELEASE: usize = 3;

const ICON_MASK_SIZE: u32 = 48;
const BALANCE_MASK: &[u8] = include_bytes!("../../assets/osd/balance.alpha");
const PERFORMANCE_MASK: &[u8] = include_bytes!("../../assets/osd/performance.alpha");
const HUNTER_MASK: &[u8] = include_bytes!("../../assets/osd/hunter.alpha");
const OPENFAIL_MASK: &[u8] = include_bytes!("../../assets/osd/openfail.alpha");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PopupIcon {
    Info,
    Warning,
    Done,
    Copied,
    KeyboardLight,
    KeyboardLightOff,
    Microphone,
    MicrophoneOff,
    Camera,
    CameraOff,
    Touchpad,
    TouchpadOff,
    Wifi,
    WifiOff,
    Screenshot,
    Battery,
    BatteryCharging,
    AwakeEnded,
    RefreshRate,
    MemoryTrim,
    GameMode,
    PowerBalanced,
    PowerPerformance,
    PowerHunter,
    PowerFail,
}

impl PopupIcon {
    fn glyph(self) -> &'static str {
        match self {
            Self::Warning => "\u{E7BA}",
            Self::Done => "\u{E73E}",
            Self::Copied => "\u{E77F}",
            Self::KeyboardLight | Self::KeyboardLightOff => "\u{E765}",
            Self::Microphone => "\u{E720}",
            Self::MicrophoneOff => "\u{F781}",
            Self::Camera | Self::CameraOff => "\u{E714}",
            Self::Touchpad | Self::TouchpadOff => "\u{EFA5}",
            Self::Wifi | Self::WifiOff => "\u{E701}",
            Self::Screenshot => "\u{E91B}",
            Self::Battery => "\u{E83F}",
            Self::BatteryCharging => "\u{EA93}",
            Self::AwakeEnded => "\u{E708}",
            Self::RefreshRate => "\u{E7F4}",
            Self::MemoryTrim => "\u{E950}",
            Self::GameMode => "\u{E7FC}",
            Self::PowerBalanced
            | Self::PowerPerformance
            | Self::PowerHunter
            | Self::PowerFail
            | Self::Info => "\u{E946}",
        }
    }

    pub(crate) fn alpha_mask(self) -> Option<&'static [u8]> {
        match self {
            Self::PowerBalanced => Some(BALANCE_MASK),
            Self::PowerPerformance => Some(PERFORMANCE_MASK),
            Self::PowerHunter => Some(HUNTER_MASK),
            Self::PowerFail => Some(OPENFAIL_MASK),
            _ => None,
        }
    }

    fn is_off(self) -> bool {
        matches!(
            self,
            Self::KeyboardLightOff
                | Self::MicrophoneOff
                | Self::CameraOff
                | Self::TouchpadOff
                | Self::WifiOff
                | Self::AwakeEnded
                | Self::Info
        )
    }

    fn is_slashed(self) -> bool {
        matches!(
            self,
            Self::KeyboardLightOff | Self::CameraOff | Self::TouchpadOff | Self::WifiOff
        )
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PendingOsd {
    pub icon: PopupIcon,
    pub title: String,
    pub subtitle: Option<String>,
    pub level: Option<f32>,
    pub dots: Option<(u8, u8)>,
    pub min_width: Option<f32>,
}

static PENDING: Mutex<Option<PendingOsd>> = Mutex::new(None);

struct CachedBlur {
    rect: (i32, i32, i32, i32),
    backdrop: String,
    raw_hash: u64,
    bgra: Vec<u8>,
}

struct OsdState {
    hwnd: HWND,
    visible: bool,
    icon: PopupIcon,
    title: String,
    subtitle: Option<String>,
    level: Option<f32>,
    dots: Option<(u8, u8)>,
    width_dip: f32,
    win_rect: (i32, i32, i32, i32),
    pill_rect: (i32, i32, i32, i32),
    scale: f32,
    d2d: Option<D2dContext>,
    dc_rt: Option<ID2D1DCRenderTarget>,
    cached_blur: Option<CachedBlur>,
}

thread_local! {
    static OSD: RefCell<Option<OsdState>> = const { RefCell::new(None) };
    static REGISTERED: RefCell<bool> = const { RefCell::new(false) };
}

/// Safe to call from any thread (including WMI hotkey threads).
pub fn post_popup(
    icon: PopupIcon,
    title: impl Into<String>,
    subtitle: Option<String>,
    level: Option<f32>,
) {
    post_popup_sized(icon, title, subtitle, level, None);
}

pub fn post_popup_sized(
    icon: PopupIcon,
    title: impl Into<String>,
    subtitle: Option<String>,
    level: Option<f32>,
    min_width: Option<f32>,
) {
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingOsd {
        icon,
        title: title.into(),
        subtitle,
        level,
        dots: None,
        min_width,
    });
    crate::reactor::notify_osd();
}

pub fn post_popup_dots(
    icon: PopupIcon,
    title: impl Into<String>,
    subtitle: Option<String>,
    dots: (u8, u8),
    min_width: Option<f32>,
) {
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingOsd {
        icon,
        title: title.into(),
        subtitle,
        level: None,
        dots: Some(dots),
        min_width,
    });
    crate::reactor::notify_osd();
}

pub fn take_pending_json() -> Option<Vec<u8>> {
    let req = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    serde_json::to_vec(&req).ok()
}

pub fn enqueue_pending_json(bytes: &[u8]) -> bool {
    let Ok(req) = serde_json::from_slice::<PendingOsd>(bytes) else {
        return false;
    };
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(req);
    true
}

pub fn restore_pending_json(bytes: &[u8]) {
    if let Ok(req) = serde_json::from_slice::<PendingOsd>(bytes) {
        // A more recent local hotkey wins over a failed forward.
        PENDING.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(req);
    }
}

/// Called on the UI thread when `WM_APP_SHOW_OSD` arrives.
pub fn flush_pending() {
    let req = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(r) = req {
        show_popup_on_ui_with_dots(
            r.icon,
            &r.title,
            r.subtitle.as_deref(),
            r.level,
            r.dots,
            r.min_width,
        );
    }
}

pub fn show(title: &str, subtitle: Option<&str>) {
    show_popup_on_ui(PopupIcon::Info, title, subtitle, None, None);
}

pub fn show_with_icon(glyph: &str, title: &str, subtitle: Option<&str>) {
    let icon = match glyph {
        "\u{E77F}" => PopupIcon::Copied,
        "\u{E7BA}" => PopupIcon::Warning,
        _ => PopupIcon::Info,
    };
    show_popup_on_ui(icon, title, subtitle, None, None);
}

fn is_capture_mode() -> bool {
    std::env::var_os("MAGICDECK_OSD_CAPTURE").is_some()
        || std::env::var_os("HSUPER_OSD_CAPTURE").is_some()
}

pub fn is_osd_enabled() -> bool {
    crate::native::registry::read_hkcu_flag(
        crate::native::registry::H_SUPER_KEY,
        "App.OsdEnabled",
    )
    .unwrap_or(true)
}

pub fn show_popup_on_ui(
    icon: PopupIcon,
    title: &str,
    subtitle: Option<&str>,
    level: Option<f32>,
    min_width: Option<f32>,
) {
    show_popup_on_ui_with_dots(icon, title, subtitle, level, None, min_width);
}

pub fn show_popup_on_ui_with_dots(
    icon: PopupIcon,
    title: &str,
    subtitle: Option<&str>,
    level: Option<f32>,
    dots: Option<(u8, u8)>,
    min_width: Option<f32>,
) {
    if !is_osd_enabled() {
        return;
    }
    let hwnd = ensure_window();
    if hwnd.0.is_null() {
        return;
    }

    let d2d = OSD.with(|cell| {
        let mut guard = cell.borrow_mut();
        let st = guard.as_mut()?;
        if st.d2d.is_none() {
            st.d2d = D2dContext::new().ok();
        }
        st.d2d.clone()
    });

    let dots_width = dots
        .filter(|&(_, tot)| tot > 0)
        .map(|(_, tot)| (tot.saturating_sub(1) as f32) * 12.5 + 8.0)
        .unwrap_or(0.0);

    let stacked = icon == PopupIcon::GameMode
        && dots_width == 0.0
        && level.is_none()
        && subtitle.is_some_and(|s| !s.is_empty());

    // Layout: Pad=18, IconBox=20, Gap=12, Between=28, BarWidth=96, Min=220, Max=560
    let (title_w, right_w) = if let Some(ctx) = &d2d {
        let tw = ctx.measure_width(title, 14.0, true);
        let rw = if dots_width > 0.0 {
            dots_width
        } else if level.is_some() {
            96.0
        } else if let Some(sub) = subtitle {
            if !sub.is_empty() {
                ctx.measure_width(sub, if stacked { 11.5 } else { 12.0 }, false)
            } else {
                0.0
            }
        } else {
            0.0
        };
        (tw, rw)
    } else {
        (
            (title.chars().count() as f32) * 8.0,
            if dots_width > 0.0 {
                dots_width
            } else {
                subtitle.map(|s| (s.chars().count() as f32) * 7.0).unwrap_or(0.0)
            },
        )
    };

    let floor = min_width.unwrap_or(220.0);
    let pill_w_dip = if stacked {
        (18.0 + 20.0 + 14.0 + title_w.max(right_w) + 22.0).clamp(floor, 480.0)
    } else {
        (18.0 + 20.0 + 12.0 + title_w + if right_w > 0.0 { 28.0 + right_w } else { 0.0 } + 18.0)
            .clamp(floor, 560.0)
    };
    let pill_h_dip = if stacked {
        STACKED_PILL_HEIGHT_DIP
    } else {
        PILL_HEIGHT_DIP
    };

    let (sx, sy, sw, sh) = work_area_rect();
    let scale = monitor_dpi_scale(sx + sw / 2, sy + sh / 2);
    let pad_px = (SHADOW_PAD_DIP * scale).round() as i32;
    let pill_w_px = (pill_w_dip * scale).round() as i32;
    let pill_h_px = (pill_h_dip * scale).round() as i32;
    let win_w_px = pill_w_px + pad_px * 2;
    let win_h_px = pill_h_px + pad_px * 2;

    let above_taskbar = (112.0 * scale).round() as i32;
    let pill_x = sx + (sw - pill_w_px) / 2;
    let pill_y = sy + sh - pill_h_px - above_taskbar;
    let win_x = pill_x - pad_px;
    let win_y = pill_y - pad_px;

    let (_, backdrop, dark) = read_appearance();

    OSD.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.icon = icon;
            st.title = title.to_string();
            st.subtitle = subtitle.map(str::to_string);
            st.level = level;
            st.dots = dots;
            st.width_dip = pill_w_dip;
            st.win_rect = (win_x, win_y, win_w_px, win_h_px);
            st.pill_rect = (pill_x, pill_y, pill_w_px, pill_h_px);
            st.scale = scale;

            let capture_mode = is_capture_mode();
            if capture_mode && st.visible {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            // Capture and blur the screen behind the pill (WDA_EXCLUDEFROMCAPTURE sees right through OSD)
            if backdrop != "none" {
                let target_rect = (pill_x, pill_y, pill_w_px, pill_h_px);
                if let Some(mut bgra) = capture_screen_bgra(pill_x, pill_y, pill_w_px, pill_h_px) {
                    let hash = quick_sample_hash(&bgra);
                    let same = st.cached_blur.as_ref().is_some_and(|c| {
                        c.rect == target_rect && c.backdrop == backdrop && c.raw_hash == hash
                    });
                    if !same {
                        let radius = if backdrop == "mica" {
                            (28.0 * scale).round() as usize
                        } else {
                            (14.0 * scale).round() as usize
                        }
                        .max(4);
                        blur_bgra_3pass(&mut bgra, pill_w_px as usize, pill_h_px as usize, radius);
                        st.cached_blur = Some(CachedBlur {
                            rect: target_rect,
                            backdrop: backdrop.clone(),
                            raw_hash: hash,
                            bgra,
                        });
                    }
                } else {
                    st.cached_blur = None;
                }
            } else {
                st.cached_blur = None;
            }

            render_layered(st, win_x, win_y, win_w_px, win_h_px, scale, &backdrop, dark);
            st.visible = true;
        }
    });

    let capture_mode = is_capture_mode();
    unsafe {
        let _ = KillTimer(hwnd, TIMER_RELEASE);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetTimer(
            hwnd,
            TIMER_HIDE,
            if capture_mode { 4_500 } else { 2200 },
            None,
        );
        if backdrop != "none" && !capture_mode {
            let _ = SetTimer(hwnd, TIMER_LIVE_BLUR, 33, None);
        } else {
            let _ = KillTimer(hwnd, TIMER_LIVE_BLUR);
        }
    }
}

/// Fast strided FNV-1a hash of the captured BGRA pixels (~5µs) to skip redundant blurs when static.
fn quick_sample_hash(bgra: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let step = (bgra.len() / 512).max(4) & !3;
    let mut i = 0;
    while i + 3 < bgra.len() {
        let px = u32::from_le_bytes([bgra[i], bgra[i + 1], bgra[i + 2], bgra[i + 3]]) as u64;
        h ^= px;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += step;
    }
    h
}

pub(crate) fn capture_screen_bgra(x: i32, y: i32, w: i32, h: i32) -> Option<Vec<u8>> {
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            return None;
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
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(hbmp);
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return None;
        }
        let old = SelectObject(mem_dc, hbmp);
        let ok = BitBlt(mem_dc, 0, 0, w, h, screen_dc, x, y, SRCCOPY).is_ok();
        let out = if ok {
            let byte_len = (w as usize) * (h as usize) * 4;
            let slice = core::slice::from_raw_parts(bits as *const u8, byte_len);
            let mut v = slice.to_vec();
            // Ensure opaque alpha = 255 in captured desktop pixels
            for px in v.chunks_exact_mut(4) {
                px[3] = 255;
            }
            Some(v)
        } else {
            None
        };
        SelectObject(mem_dc, old);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        out
    }
}

/// Fast O(1)-per-pixel 3-pass separable box blur (~Gaussian) on a BGRA buffer.
pub(crate) fn blur_bgra_3pass(bgra: &mut [u8], w: usize, h: usize, radius: usize) {
    if w == 0 || h == 0 || radius == 0 {
        return;
    }
    let r = radius.min(w.max(h));
    let mut tmp = vec![0u8; bgra.len()];
    for _ in 0..3 {
        box_blur_h(bgra, &mut tmp, w, h, r);
        box_blur_v(&tmp, bgra, w, h, r);
    }
}

fn box_blur_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    let div = (2 * r + 1) as u32;
    let wm = w - 1;
    for y in 0..h {
        let row = y * w * 4;
        let mut sb = src[row] as u32 * (r as u32 + 1);
        let mut sg = src[row + 1] as u32 * (r as u32 + 1);
        let mut sr = src[row + 2] as u32 * (r as u32 + 1);
        for i in 1..=r {
            let p = row + i.min(wm) * 4;
            sb += src[p] as u32;
            sg += src[p + 1] as u32;
            sr += src[p + 2] as u32;
        }
        for x in 0..w {
            let out = row + x * 4;
            dst[out] = (sb / div) as u8;
            dst[out + 1] = (sg / div) as u8;
            dst[out + 2] = (sr / div) as u8;
            dst[out + 3] = 255;

            let add_x = (x + r + 1).min(wm);
            let sub_x = x.saturating_sub(r);
            let pa = row + add_x * 4;
            let ps = row + sub_x * 4;
            sb = sb + src[pa] as u32 - src[ps] as u32;
            sg = sg + src[pa + 1] as u32 - src[ps + 1] as u32;
            sr = sr + src[pa + 2] as u32 - src[ps + 2] as u32;
        }
    }
}

fn box_blur_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    let div = (2 * r + 1) as u32;
    let hm = h - 1;
    let stride = w * 4;
    for x in 0..w {
        let col = x * 4;
        let mut sb = src[col] as u32 * (r as u32 + 1);
        let mut sg = src[col + 1] as u32 * (r as u32 + 1);
        let mut sr = src[col + 2] as u32 * (r as u32 + 1);
        for i in 1..=r {
            let p = i.min(hm) * stride + col;
            sb += src[p] as u32;
            sg += src[p + 1] as u32;
            sr += src[p + 2] as u32;
        }
        for y in 0..h {
            let out = y * stride + col;
            dst[out] = (sb / div) as u8;
            dst[out + 1] = (sg / div) as u8;
            dst[out + 2] = (sr / div) as u8;
            dst[out + 3] = 255;

            let add_y = (y + r + 1).min(hm);
            let sub_y = y.saturating_sub(r);
            let pa = add_y * stride + col;
            let ps = sub_y * stride + col;
            sb = sb + src[pa] as u32 - src[ps] as u32;
            sg = sg + src[pa + 1] as u32 - src[ps + 1] as u32;
            sr = sr + src[pa + 2] as u32 - src[ps + 2] as u32;
        }
    }
}

fn render_layered(
    st: &mut OsdState,
    win_x: i32,
    win_y: i32,
    win_w_px: i32,
    win_h_px: i32,
    scale: f32,
    backdrop: &str,
    dark: bool,
) {
    if st.d2d.is_none() {
        st.d2d = D2dContext::new().ok();
    }
    let Some(d2d) = st.d2d.clone() else {
        return;
    };
    if st.dc_rt.is_none() {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0 * scale,
            dpiY: 96.0 * scale,
            ..Default::default()
        };
        st.dc_rt = unsafe { d2d.factory.CreateDCRenderTarget(&props) }.ok();
    }
    let Some(dc_rt) = st.dc_rt.clone() else {
        return;
    };

    unsafe {
        let screen_dc = GetDC(None);
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: win_w_px,
                biHeight: -win_h_px,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let Ok(hbmp) = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            return;
        };
        let old = SelectObject(mem_dc, hbmp);
        let rc = RECT {
            left: 0,
            top: 0,
            right: win_w_px,
            bottom: win_h_px,
        };
        if dc_rt.BindDC(mem_dc, &rc).is_ok() {
            dc_rt.SetDpi(96.0 * scale, 96.0 * scale);
            let rt: &ID2D1RenderTarget = &dc_rt;
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

            let pal = palette(dark, backdrop);
            let pad = SHADOW_PAD_DIP;
            let w = st.width_dip;
            let stacked_game_osd = st.icon == PopupIcon::GameMode
                && st.dots.is_none()
                && st.level.is_none()
                && st.subtitle.as_deref().is_some_and(|s| !s.is_empty());
            let h = if stacked_game_osd {
                STACKED_PILL_HEIGHT_DIP
            } else {
                PILL_HEIGHT_DIP
            };
            let r = h / 2.0;

            let solid_bg = if dark {
                Rgba::new(0x20, 0x20, 0x20, 1.0)
            } else {
                Rgba::new(0xF6, 0xF6, 0xF6, 1.0)
            };
            let tint = if backdrop == "mica" {
                if dark {
                    Rgba::new(0x22, 0x22, 0x22, 0.74)
                } else {
                    Rgba::new(0xF4, 0xF4, 0xF4, 0.78)
                }
            } else if dark {
                Rgba::new(0x1C, 0x1C, 0x1C, 0.48)
            } else {
                Rgba::new(0xF6, 0xF6, 0xF6, 0.58)
            };
            let primary = pal.text;
            let secondary = pal.text_secondary;
            let mode_accent = match st.icon {
                PopupIcon::PowerBalanced => Some(if dark {
                    Rgba::new(0x38, 0xBD, 0xF8, 1.0)
                } else {
                    Rgba::new(0x02, 0x84, 0xC7, 1.0)
                }),
                PopupIcon::PowerPerformance => Some(if dark {
                    Rgba::new(0xFB, 0xBF, 0x24, 1.0)
                } else {
                    Rgba::new(0xD9, 0x77, 0x06, 1.0)
                }),
                PopupIcon::PowerHunter => Some(if dark {
                    Rgba::new(0xFB, 0x71, 0x85, 1.0)
                } else {
                    Rgba::new(0xE1, 0x1D, 0x48, 1.0)
                }),
                PopupIcon::PowerFail => Some(if dark {
                    Rgba::new(0xF8, 0x71, 0x71, 1.0)
                } else {
                    Rgba::new(0xDC, 0x26, 0x26, 1.0)
                }),
                PopupIcon::Done | PopupIcon::MemoryTrim => Some(if dark {
                    Rgba::new(0x34, 0xD3, 0x99, 1.0)
                } else {
                    Rgba::new(0x05, 0x96, 0x69, 1.0)
                }),
                PopupIcon::RefreshRate => Some(if dark {
                    Rgba::new(0x38, 0xBD, 0xF8, 1.0)
                } else {
                    Rgba::new(0x02, 0x84, 0xC7, 1.0)
                }),
                PopupIcon::GameMode => Some(if dark {
                    Rgba::new(0x60, 0xA5, 0xFA, 1.0)
                } else {
                    Rgba::new(0x25, 0x63, 0xEB, 1.0)
                }),
                _ => None,
            };
            let accent = mode_accent.unwrap_or(pal.accent);
            let edge = if let Some(ma) = mode_accent {
                Rgba::new(
                    (ma.r * 255.0) as u8,
                    (ma.g * 255.0) as u8,
                    (ma.b * 255.0) as u8,
                    if dark { 0.45 } else { 0.42 },
                )
            } else if dark {
                Rgba::new(0xFF, 0xFF, 0xFF, 0.14)
            } else {
                Rgba::new(0x00, 0x00, 0x00, 0.11)
            };
            let icon_color = if st.icon == PopupIcon::Warning {
                if dark {
                    Rgba::new(0xFC, 0xE1, 0x00, 1.0)
                } else {
                    Rgba::new(0x9D, 0x5D, 0x00, 1.0)
                }
            } else if let Some(ma) = mode_accent {
                ma
            } else if st.icon.is_off() {
                secondary
            } else {
                primary
            };

            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            if let Ok(c) = Canvas::new(&d2d, rt) {
                // Pill background: blurred desktop (Acrylic/Mica) clipped to anti-aliased 24px pill, or Solid
                let mut drew_blurred = false;
                if let Some(blur) = &st.cached_blur {
                    let bw = blur.rect.2 as u32;
                    let bh = blur.rect.3 as u32;
                    let bmp_props = D2D1_BITMAP_PROPERTIES {
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        dpiX: 96.0 * scale,
                        dpiY: 96.0 * scale,
                    };
                    if let Ok(bmp) = rt.CreateBitmap(
                        D2D_SIZE_U {
                            width: bw,
                            height: bh,
                        },
                        Some(blur.bgra.as_ptr() as *const _),
                        bw * 4,
                        &bmp_props,
                    ) {
                        let pill_rr = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: pad,
                                top: pad,
                                right: pad + w,
                                bottom: pad + h,
                            },
                            radiusX: r,
                            radiusY: r,
                        };
                        if let (Ok(geom), Ok(layer)) = (
                            d2d.factory.CreateRoundedRectangleGeometry(&pill_rr),
                            rt.CreateLayer(None),
                        ) {
                            let layer_params = D2D1_LAYER_PARAMETERS {
                                contentBounds: pill_rr.rect,
                                geometricMask: std::mem::ManuallyDrop::new(Some(geom.into())),
                                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                                maskTransform: windows::Foundation::Numerics::Matrix3x2::identity(),
                                opacity: 1.0,
                                opacityBrush: std::mem::ManuallyDrop::new(None),
                                layerOptions: D2D1_LAYER_OPTIONS_NONE,
                            };
                            rt.PushLayer(&layer_params, &layer);
                            rt.DrawBitmap(
                                &bmp,
                                Some(&pill_rr.rect),
                                1.0,
                                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                None,
                            );
                            c.fill_rect(pad, pad, w, h, tint);
                            rt.PopLayer();
                            let _ = std::mem::ManuallyDrop::into_inner(layer_params.geometricMask);
                            drew_blurred = true;
                        }
                    }
                }
                if !drew_blurred {
                    c.fill_round_rect(pad, pad, w, h, r, solid_bg);
                }
                if matches!(
                    st.icon,
                    PopupIcon::PowerBalanced
                        | PopupIcon::PowerPerformance
                        | PopupIcon::PowerHunter
                        | PopupIcon::PowerFail
                        | PopupIcon::MemoryTrim
                        | PopupIcon::GameMode
                ) {
                    let glow = Rgba::new(
                        (accent.r * 255.0) as u8,
                        (accent.g * 255.0) as u8,
                        (accent.b * 255.0) as u8,
                        if dark { 0.12 } else { 0.08 },
                    );
                    c.fill_round_rect(pad, pad, w, h, r, glow);
                }

                // Crisp anti-aliased 1px Fluent border
                c.stroke_round_rect(pad + 0.5, pad + 0.5, w - 1.0, h - 1.0, r - 0.5, 1.0, edge);

                let has_right = st.level.is_some()
                    || st.dots.is_some_and(|(_, tot)| tot > 0)
                    || st.subtitle.as_deref().is_some_and(|s| !s.is_empty());
                let icon_w = if st.icon == PopupIcon::RefreshRate { 24.0 } else { 20.0 };
                let (icon_left, text_left) = if !has_right {
                    let tw = d2d.measure_width(&st.title, 14.0, true).min((w - 68.0).max(40.0));
                    let group_w = icon_w + 12.0 + tw;
                    let start = pad + ((w - group_w) / 2.0).max(18.0);
                    (start, start + icon_w + 12.0)
                } else {
                    (
                        pad + if st.icon == PopupIcon::RefreshRate { 16.0 } else { 18.0 },
                        pad + 50.0,
                    )
                };

                // Icon on left (or centered together with title when there is no right-hand content)
                if let Some(mask) = st.icon.alpha_mask() {
                    let bgra = tint_alpha_mask(mask, icon_color);
                    let bmp_props = D2D1_BITMAP_PROPERTIES {
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        dpiX: 96.0 * scale,
                        dpiY: 96.0 * scale,
                    };
                    if let Ok(bmp) = rt.CreateBitmap(
                        D2D_SIZE_U {
                            width: ICON_MASK_SIZE,
                            height: ICON_MASK_SIZE,
                        },
                        Some(bgra.as_ptr() as *const _),
                        ICON_MASK_SIZE * 4,
                        &bmp_props,
                    ) {
                        let sz = 22.0;
                        let ix = icon_left - 1.0;
                        let iy = pad + (h - sz) / 2.0;
                        let dst = D2D_RECT_F {
                            left: ix,
                            top: iy,
                            right: ix + sz,
                            bottom: iy + sz,
                        };
                        rt.DrawBitmap(
                            &bmp,
                            Some(&dst),
                            1.0,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                } else if st.icon == PopupIcon::RefreshRate {
                    let ix = icon_left;
                    let iy = pad + (h - 20.0) / 2.0;
                    c.stroke_round_rect(ix, iy, 24.0, 16.0, 3.0, 1.8, icon_color);
                    c.fill_round_rect(ix + 5.5, iy + 18.2, 13.0, 2.0, 1.0, icon_color);
                    c.draw_text_center("Hz", ix, iy - 0.5, 24.0, 16.5, 9.5, true, icon_color);
                } else {
                    c.draw_icon(st.icon.glyph(), icon_left, pad, 20.0, h, 16.0, icon_color);
                    if st.icon.is_slashed() {
                        let cx = icon_left + 10.0;
                        let cy = pad + h / 2.0;
                        let half = 6.7;
                        c.draw_line(cx - half, cy - half, cx + half, cy + half, 1.6, icon_color);
                    }
                }

                let end = pad + w - 18.0;
                if let Some((filled, total)) = st.dots.filter(|&(_, tot)| tot > 0) {
                    let span = (total.saturating_sub(1) as f32) * 12.5 + 8.0;
                    let title_w = (end - span - 24.0 - text_left).max(40.0);
                    c.draw_text_ellipsis(
                        &st.title, text_left, pad, title_w, h, 14.0, true, primary, false, true,
                    );
                    let first_cx = end - span + 4.0;
                    let cy = pad + h / 2.0;
                    let empty_dot = if dark {
                        Rgba::new(255, 255, 255, 0.25)
                    } else {
                        Rgba::new(0, 0, 0, 0.22)
                    };
                    for i in 0..total {
                        let cx = first_cx + (i as f32) * 12.5;
                        if i < filled {
                            c.fill_circle(cx, cy, 3.8, accent);
                        } else {
                            c.fill_circle(cx, cy, 3.0, empty_dot);
                        }
                    }
                } else if let Some(lvl) = st.level {
                    let bar_w = 96.0;
                    let bar_h = 4.0;
                    let title_w = (end - bar_w - 28.0 - text_left).max(40.0);
                    c.draw_text_ellipsis(
                        &st.title, text_left, pad, title_w, h, 14.0, true, primary, false, true,
                    );
                    let bx = end - bar_w;
                    let by = pad + (h - bar_h) / 2.0;
                    let track = if dark {
                        Rgba::new(255, 255, 255, 0.45)
                    } else {
                        Rgba::new(0, 0, 0, 0.35)
                    };
                    c.fill_round_rect(bx, by, bar_w, bar_h, 2.0, track);
                    let filled = lvl.clamp(0.0, 1.0) * bar_w;
                    if filled > 0.0 {
                        c.fill_round_rect(bx, by, filled.max(bar_h), bar_h, 2.0, accent);
                    }
                } else if let Some(sub) = &st.subtitle {
                    if stacked_game_osd {
                        let text_w = (end - text_left).max(60.0);
                        c.draw_text_ellipsis(
                            &st.title,
                            text_left,
                            pad + 8.0,
                            text_w,
                            22.0,
                            14.0,
                            true,
                            primary,
                            false,
                            true,
                        );
                        c.draw_text_ellipsis(
                            sub,
                            text_left,
                            pad + 30.0,
                            text_w,
                            18.0,
                            11.5,
                            false,
                            secondary,
                            false,
                            true,
                        );
                    } else {
                        let title_w_meas = d2d.measure_width(&st.title, 14.0, true);
                        let sub_w_meas = d2d.measure_width(sub, 12.0, false);
                        let avail = (end - text_left - 28.0).max(60.0);
                        let right_w = sub_w_meas.min((avail - title_w_meas).max(avail * 0.42));
                        let title_w = (avail - right_w).max(40.0);
                        c.draw_text_ellipsis(
                            &st.title, text_left, pad, title_w, h, 14.0, true, primary, false, true,
                        );
                        c.draw_text_ellipsis(
                            sub,
                            end - right_w,
                            pad,
                            right_w,
                            h,
                            12.0,
                            false,
                            secondary,
                            true,
                            true,
                        );
                    }
                } else {
                    c.draw_text_ellipsis(
                        &st.title,
                        text_left,
                        pad,
                        (end - text_left).max(60.0),
                        h,
                        14.0,
                        true,
                        primary,
                        false,
                        true,
                    );
                }
            }
            let _ = rt.EndDraw(None, None);
        }

        let pt_dst = POINT { x: win_x, y: win_y };
        let sz = SIZE {
            cx: win_w_px,
            cy: win_h_px,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            st.hwnd,
            screen_dc,
            Some(&pt_dst),
            Some(&sz),
            mem_dc,
            Some(&pt_src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );

        SelectObject(mem_dc, old);
        let _ = DeleteObject(hbmp);
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }
}

fn ensure_window() -> HWND {
    let existing = OSD.with(|c| c.borrow().as_ref().map(|s| s.hwnd));
    if let Some(h) = existing {
        if !h.0.is_null() {
            return h;
        }
    }

    let cls = w!("MagicDeckNativeOsd");
    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    REGISTERED.with(|r| {
        if !*r.borrow() {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst.into(),
                hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
                lpszClassName: cls,
                ..Default::default()
            };
            unsafe {
                RegisterClassW(&wc);
            }
            *r.borrow_mut() = true;
        }
    });

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            cls,
            w!("MagicDeckOSD"),
            WS_POPUP,
            0,
            0,
            300,
            76,
            None,
            None,
            hinst,
            None,
        )
    }
    .unwrap_or_default();

    // Exclude OSD from BitBlt screen capture so live backdrop blur sees straight through it with zero flicker
    if !hwnd.0.is_null() && !is_capture_mode() {
        unsafe {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }
    }

    OSD.with(|c| {
        *c.borrow_mut() = Some(OsdState {
            hwnd,
            visible: false,
            icon: PopupIcon::Info,
            title: String::new(),
            subtitle: None,
            level: None,
            dots: None,
            width_dip: 300.0,
            win_rect: (0, 0, 300, 76),
            pill_rect: (0, 0, 300, 48),
            scale: 1.0,
            d2d: None,
            dc_rt: None,
            cached_blur: None,
        });
    });
    hwnd
}

pub fn work_area_rect() -> (i32, i32, i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA};
    let mut rc = RECT::default();
    if unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rc as *mut _ as *mut _),
            Default::default(),
        )
    }
    .is_ok()
    {
        (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top)
    } else {
        (0, 0, 1440, 860)
    }
}

pub fn invalidate_display_cache() {
    OSD.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.cached_blur = None;
            st.dc_rt = None;
        }
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CenteredPlacement {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

#[cfg(feature = "ui-winui")]
impl From<CenteredPlacement> for windows_reactor::WindowPlacement {
    fn from(value: CenteredPlacement) -> Self {
        Self { x: value.x, y: value.y, width: value.width, height: value.height, maximized: value.maximized }
    }
}

pub fn centered_placement(dip_w: f64, dip_h: f64) -> CenteredPlacement {
    let (wx, wy, ww, wh) = work_area_rect();
    let scale = monitor_dpi_scale(wx + ww / 2, wy + wh / 2) as f64;
    centered_in_work_area((wx, wy, ww, wh), scale, dip_w, dip_h)
}

fn centered_in_work_area((wx, wy, ww, wh): (i32, i32, i32, i32), scale: f64, dip_w: f64, dip_h: f64) -> CenteredPlacement {
    let phys_w = ((dip_w * scale).round() as i32)
        .min((ww as f64 * 0.92) as i32)
        .max(200);
    let phys_h = ((dip_h * scale).round() as i32)
        .min((wh as f64 * 0.92) as i32)
        .max(200);
    CenteredPlacement {
        x: wx + (ww - phys_w) / 2,
        y: wy + (wh - phys_h) / 2,
        width: phys_w,
        height: phys_h,
        maximized: false,
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            let _ = KillTimer(hwnd, TIMER_HIDE);
            let _ = KillTimer(hwnd, TIMER_LIVE_BLUR);
            let _ = ShowWindow(hwnd, SW_HIDE);
            OSD.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.visible = false;
                    st.cached_blur = None;
                }
            });
            // OSD is thread-local. Only its window thread can tell if a new popup appeared.
            let _ = SetTimer(hwnd, TIMER_RELEASE, 600, None);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_RELEASE => {
            let _ = KillTimer(hwnd, TIMER_RELEASE);
            let idle = OSD.with(|cell| {
                let mut guard = cell.borrow_mut();
                let Some(st) = guard.as_mut().filter(|st| !st.visible) else {
                    return false;
                };
                st.dc_rt = None;
                st.d2d = None;
                true
            });
            if idle && !crate::runtime::window_state::main_open() {
                std::thread::spawn(crate::native::win32::trim_idle_memory);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_LIVE_BLUR => {
            OSD.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    if !st.visible {
                        let _ = KillTimer(hwnd, TIMER_LIVE_BLUR);
                        return;
                    }
                    let (_, backdrop, dark) = read_appearance();
                    if backdrop == "none" {
                        let _ = KillTimer(hwnd, TIMER_LIVE_BLUR);
                        return;
                    }
                    let (px, py, pw, ph) = st.pill_rect;
                    if let Some(mut bgra) = capture_screen_bgra(px, py, pw, ph) {
                        let hash = quick_sample_hash(&bgra);
                        let unchanged = st.cached_blur.as_ref().is_some_and(|c| {
                            c.rect == st.pill_rect && c.backdrop == backdrop && c.raw_hash == hash
                        });
                        if !unchanged {
                            let radius = if backdrop == "mica" {
                                (28.0 * st.scale).round() as usize
                            } else {
                                (14.0 * st.scale).round() as usize
                            }
                            .max(4);
                            blur_bgra_3pass(&mut bgra, pw as usize, ph as usize, radius);
                            st.cached_blur = Some(CachedBlur {
                                rect: st.pill_rect,
                                backdrop: backdrop.clone(),
                                raw_hash: hash,
                                bgra,
                            });
                            let (wx, wy, ww, wh) = st.win_rect;
                            let sc = st.scale;
                            render_layered(st, wx, wy, ww, wh, sc, &backdrop, dark);
                        }
                    }
                }
            });
            LRESULT(0)
        }
        0x007E /* WM_DISPLAYCHANGE */ | 0x02E0 /* WM_DPICHANGED */ => {
            invalidate_display_cache();
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub(crate) fn tint_alpha_mask(mask: &[u8], color: Rgba) -> Vec<u8> {
    let mut bgra = Vec::with_capacity(mask.len() * 4);
    let r = (color.r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (color.g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (color.b.clamp(0.0, 1.0) * 255.0).round() as u32;
    for &a in mask {
        let au = a as u32;
        bgra.push(((b * au + 127) / 255) as u8);
        bgra.push(((g * au + 127) / 255) as u8);
        bgra.push(((r * au + 127) / 255) as u8);
        bgra.push(a);
    }
    bgra
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_forward_keeps_the_memory_subtitle_without_replacing_newer_popups() {
        use crate::features::memory_trim::{format_trim_osd_subtitle, MemoryTrimReport};
        let report = MemoryTrimReport {
            after_total_mib: Some(32768.0),
            after_avail_mib: 12800.0,
            reclaimed_mib: 1280.0,
            ..Default::default()
        };
        let mut popup = PendingOsd {
            icon: PopupIcon::MemoryTrim,
            title: "内存清理完成".into(),
            subtitle: Some(format_trim_osd_subtitle(&report)),
            level: None,
            dots: None,
            min_width: Some(300.0),
        };
        let original = serde_json::to_vec(&popup).unwrap();
        restore_pending_json(&original);
        let sent: PendingOsd = serde_json::from_slice(&take_pending_json().unwrap()).unwrap();
        assert_eq!(sent.subtitle.as_deref(), Some("已清理 1.25 GB · 已用 19.5 GB（61%）"));
        popup.title = "新提示".into();
        assert!(enqueue_pending_json(&serde_json::to_vec(&popup).unwrap()));
        restore_pending_json(&original);
        let latest: PendingOsd = serde_json::from_slice(&take_pending_json().unwrap()).unwrap();
        assert_eq!(latest.title, "新提示");
    }

    #[test]
    fn embedded_power_icon_masks_are_valid_48x48() {
        let expected_len = (ICON_MASK_SIZE * ICON_MASK_SIZE) as usize;
        for icon in [
            PopupIcon::PowerBalanced,
            PopupIcon::PowerPerformance,
            PopupIcon::PowerHunter,
            PopupIcon::PowerFail,
        ] {
            let mask = icon.alpha_mask().expect("power icon must have alpha mask");
            assert_eq!(mask.len(), expected_len);
            assert!(mask.iter().any(|&a| a == 0), "mask should have transparent pixels");
            assert!(mask.iter().any(|&a| a > 200), "mask should have opaque pixels");
        }
        assert!(PopupIcon::Camera.alpha_mask().is_none());
        assert!(PopupIcon::RefreshRate.alpha_mask().is_none());
    }

    #[test]
    fn tint_alpha_mask_produces_premultiplied_bgra_in_full_0_255_range() {
        let white = Rgba::new(255, 255, 255, 0.96);
        let bgra = tint_alpha_mask(&[0, 128, 255], white);
        assert_eq!(&bgra[0..4], &[0, 0, 0, 0]);
        assert_eq!(&bgra[4..8], &[128, 128, 128, 128]);
        assert_eq!(&bgra[8..12], &[255, 255, 255, 255]);

        // Verify BGR channel ordering (not RGB)
        let red = Rgba::new(255, 0, 0, 1.0);
        let bgra_red = tint_alpha_mask(&[255], red);
        assert_eq!(&bgra_red[0..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn blur_preserves_uniform_image_and_handles_small_sizes() {
        let mut buf = vec![0u8; 16 * 16 * 4];
        for px in buf.chunks_exact_mut(4) {
            px.copy_from_slice(&[0x80, 0x80, 0x80, 0xFF]);
        }
        blur_bgra_3pass(&mut buf, 16, 16, 4);
        assert!(buf.chunks_exact(4).all(|px| px == [0x80, 0x80, 0x80, 0xFF]));

        let mut tiny = vec![0x40, 0x40, 0x40, 0xFF];
        blur_bgra_3pass(&mut tiny, 1, 1, 2);
        assert_eq!(tiny, vec![0x40, 0x40, 0x40, 0xFF]);
    }
}


#[cfg(test)]
mod placement_tests {
    use super::*;
    #[test] fn centered_geometry_at_100_150_200_percent_dpi() {
        assert_eq!(centered_in_work_area((0,0,1920,1080),1.0,560.0,400.0),
            CenteredPlacement{x:680,y:340,width:560,height:400,maximized:false});
        assert_eq!(centered_in_work_area((-1920,0,1920,1080),1.5,560.0,400.0),
            CenteredPlacement{x:-1380,y:240,width:840,height:600,maximized:false});
        assert_eq!(centered_in_work_area((0,0,1920,1080),2.0,560.0,400.0),
            CenteredPlacement{x:400,y:140,width:1120,height:800,maximized:false});
    }
    #[test] fn centered_geometry_clamps_to_existing_work_area_policy() {
        assert_eq!(centered_in_work_area((100,200,1000,800),2.0,1040.0,740.0),
            CenteredPlacement{x:140,y:232,width:920,height:736,maximized:false});
    }
}
