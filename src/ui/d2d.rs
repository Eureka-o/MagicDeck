use super::theme::Rgba;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BEZIER_SEGMENT,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
    D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1RenderTarget,
    ID2D1SolidColorBrush, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_HWND_RENDER_TARGET_PROPERTIES,
    D2D1_PRESENT_OPTIONS_NONE, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

#[allow(dead_code)]
pub fn dpi_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi > 0 {
        (dpi as f32 / 96.0).max(1.0)
    } else {
        1.0
    }
}

/// Returns the effective DPI scale for the monitor containing `(x, y)`.
/// Unlike `GetDpiForWindow` on a hidden window or `GetDpiForSystem`, this always
/// reflects the live monitor DPI right after a resolution or scaling change.
pub fn monitor_dpi_scale(x: i32, y: i32) -> f32 {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let hmon = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTOPRIMARY) };
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
        && dpi_x > 0
    {
        (dpi_x as f32 / 96.0).max(1.0)
    } else {
        1.0
    }
}

const FORMAT_CACHE_LIMIT: usize = 64;
const WIDTH_CACHE_LIMIT: usize = 128;
const WIDTH_CACHE_MAX_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum HorizontalAlignment {
    Leading,
    Center,
    Trailing,
}

/// Each immutable cached format is keyed by all style properties that affect
/// it. Font family is selected by icon, locale is constant (system fallback),
/// and size is in DIPs, so DPI does not affect the text-format object itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TextFormatKey {
    size_bits: u32,
    semibold: bool,
    horizontal: HorizontalAlignment,
    center_v: bool,
    wrap: bool,
    ellipsis: bool,
    icon: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WidthCacheKey {
    text: String,
    size_bits: u32,
    semibold: bool,
}

fn cache_width_insert(cache: &mut HashMap<WidthCacheKey, f32>, key: WidthCacheKey, width: f32) {
    if cache.len() >= WIDTH_CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(key, width);
}

#[derive(Clone)]
pub struct D2dContext {
    pub factory: ID2D1Factory,
    pub dwrite: IDWriteFactory,
    formats: Arc<Mutex<HashMap<TextFormatKey, IDWriteTextFormat>>>,
    widths: Arc<Mutex<HashMap<WidthCacheKey, f32>>>,
}

impl D2dContext {
    pub fn new() -> Result<Self, String> {
        let factory: ID2D1Factory = unsafe {
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
        }
        .map_err(|e| format!("D2D1CreateFactory failed: {e}"))?;

        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
            .map_err(|e| format!("DWriteCreateFactory failed: {e}"))?;

        Ok(Self {
            factory,
            dwrite,
            formats: Arc::new(Mutex::new(HashMap::new())),
            widths: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    #[allow(dead_code)]
    pub fn create_target(&self, hwnd: HWND) -> Result<ID2D1HwndRenderTarget, String> {
        let mut rc = RECT::default();
        unsafe { let _ = GetClientRect(hwnd, &mut rc); }
        let width = (rc.right - rc.left).max(1) as u32;
        let height = (rc.bottom - rc.top).max(1) as u32;

        let dpi = dpi_scale(hwnd) * 96.0;
        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi,
            dpiY: dpi,
            ..Default::default()
        };
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U { width, height },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        unsafe { self.factory.CreateHwndRenderTarget(&rt_props, &hwnd_props) }
            .map_err(|e| format!("CreateHwndRenderTarget failed: {e}"))
    }

    // Treat format setters as construction-only. A later ellipsis/right-align
    // draw cannot mutate a format that is already used by a normal text draw.
    fn styled_format(&self, key: TextFormatKey) -> Result<IDWriteTextFormat, String> {
        if let Ok(cache) = self.formats.lock() {
            if let Some(fmt) = cache.get(&key) {
                return Ok(fmt.clone());
            }
        }
        let weight: DWRITE_FONT_WEIGHT = if key.semibold {
            DWRITE_FONT_WEIGHT_SEMI_BOLD
        } else {
            DWRITE_FONT_WEIGHT_NORMAL
        };
        let family = if key.icon {
            windows::core::w!("Segoe Fluent Icons")
        } else {
            windows::core::w!("Segoe UI Variable Text")
        };
        let fmt = unsafe {
            self.dwrite.CreateTextFormat(
                family,
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                f32::from_bits(key.size_bits),
                windows::core::w!(""),
            )
        }
        .map_err(|e| format!("CreateTextFormat failed: {e}"))?;

        unsafe {
            fmt.SetWordWrapping(if key.wrap {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            })
            .map_err(|e| format!("SetWordWrapping failed: {e}"))?;
            fmt.SetTextAlignment(match key.horizontal {
                HorizontalAlignment::Leading => DWRITE_TEXT_ALIGNMENT_LEADING,
                HorizontalAlignment::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                HorizontalAlignment::Trailing => DWRITE_TEXT_ALIGNMENT_TRAILING,
            })
            .map_err(|e| format!("SetTextAlignment failed: {e}"))?;
            fmt.SetParagraphAlignment(if key.center_v {
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER
            } else {
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR
            })
            .map_err(|e| format!("SetParagraphAlignment failed: {e}"))?;
            if key.ellipsis {
                let ellipsis = self.dwrite.CreateEllipsisTrimmingSign(&fmt)
                    .map_err(|e| format!("CreateEllipsisTrimmingSign failed: {e}"))?;
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                fmt.SetTrimming(&trimming, &ellipsis)
                    .map_err(|e| format!("SetTrimming failed: {e}"))?;
            }
        }
        if let Ok(mut cache) = self.formats.lock() {
            if cache.len() >= FORMAT_CACHE_LIMIT {
                cache.clear();
            }
            cache.insert(key, fmt.clone());
        }
        Ok(fmt)
    }

    fn text_format(
        &self,
        size: f32,
        semibold: bool,
        horizontal: HorizontalAlignment,
        center_v: bool,
        wrap: bool,
        ellipsis: bool,
    ) -> Result<IDWriteTextFormat, String> {
        self.styled_format(TextFormatKey {
            size_bits: size.to_bits(),
            semibold,
            horizontal,
            center_v,
            wrap,
            ellipsis,
            icon: false,
        })
    }

    pub fn text_layout(
        &self,
        text: &str,
        fmt: &IDWriteTextFormat,
        max_w: f32,
        max_h: f32,
    ) -> Option<IDWriteTextLayout> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            self.dwrite
                .CreateTextLayout(&wide, fmt, max_w.max(1.0), max_h.max(1.0))
                .ok()
        }
    }

    fn icon_format(&self, size: f32) -> Result<IDWriteTextFormat, String> {
        self.styled_format(TextFormatKey {
            size_bits: size.to_bits(),
            semibold: false,
            horizontal: HorizontalAlignment::Center,
            center_v: true,
            wrap: false,
            ellipsis: false,
            icon: true,
        })
    }

    pub fn measure_width(&self, text: &str, size: f32, semibold: bool) -> f32 {
        let cacheable = text.len() <= WIDTH_CACHE_MAX_BYTES;
        if cacheable {
            let key = WidthCacheKey {
                text: text.to_owned(),
                size_bits: size.to_bits(),
                semibold,
            };
            if let Ok(cache) = self.widths.lock() {
                if let Some(&w) = cache.get(&key) {
                    return w;
                }
            }
        }
        let Ok(fmt) = self.text_format(size, semibold, HorizontalAlignment::Leading, false, false, false) else {
            return (text.chars().count() as f32) * size * 0.55;
        };
        let Some(layout) = self.text_layout(text, &fmt, 2000.0, size * 2.0) else {
            return (text.chars().count() as f32) * size * 0.55;
        };
        let mut metrics = Default::default();
        if unsafe { layout.GetMetrics(&mut metrics) }.is_ok() {
            let width = metrics.widthIncludingTrailingWhitespace.ceil();
            if cacheable {
                if let Ok(mut cache) = self.widths.lock() {
                    cache_width_insert(
                        &mut cache,
                        WidthCacheKey {
                            text: text.to_owned(),
                            size_bits: size.to_bits(),
                            semibold,
                        },
                        width,
                    );
                }
            }
            width
        } else {
            (text.chars().count() as f32) * size * 0.55
        }
    }

    pub fn measure_height(&self, text: &str, max_w: f32, size: f32, semibold: bool) -> f32 {
        let Ok(fmt) = self.text_format(size, semibold, HorizontalAlignment::Leading, false, true, false) else {
            return size * 1.4;
        };
        let Some(layout) = self.text_layout(text, &fmt, max_w, 2000.0) else {
            return size * 1.4;
        };
        let mut metrics = Default::default();
        if unsafe { layout.GetMetrics(&mut metrics) }.is_ok() {
            metrics.height.ceil()
        } else {
            size * 1.4
        }
    }
}

pub struct Canvas<'a> {
    pub ctx: &'a D2dContext,
    pub rt: &'a ID2D1RenderTarget,
    pub brush: ID2D1SolidColorBrush,
}

impl<'a> Canvas<'a> {
    pub fn new(ctx: &'a D2dContext, rt: &'a ID2D1RenderTarget) -> Result<Self, String> {
        let brush = unsafe { rt.CreateSolidColorBrush(&Rgba::new(255, 255, 255, 1.0).to_d2d(), None) }
            .map_err(|e| format!("CreateSolidColorBrush failed: {e}"))?;
        Ok(Self { ctx, rt, brush })
    }

    fn set_color(&self, color: Rgba) {
        unsafe {
            self.brush.SetColor(&color.to_d2d());
        }
    }

    pub fn fill_rect(&self, x: f32, y: f32, w: f32, h: f32, color: Rgba) {
        self.set_color(color);
        let r = D2D_RECT_F {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        unsafe { self.rt.FillRectangle(&r, &self.brush) };
    }

    pub fn fill_round_rect(&self, x: f32, y: f32, w: f32, h: f32, radius: f32, color: Rgba) {
        self.set_color(color);
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            },
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { self.rt.FillRoundedRectangle(&rr, &self.brush) };
    }

    pub fn stroke_round_rect(
        &self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        stroke: f32,
        color: Rgba,
    ) {
        self.set_color(color);
        let rr = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: x,
                top: y,
                right: x + w,
                bottom: y + h,
            },
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { self.rt.DrawRoundedRectangle(&rr, &self.brush, stroke, None) };
    }

    pub fn draw_line(&self, x1: f32, y1: f32, x2: f32, y2: f32, stroke: f32, color: Rgba) {
        self.set_color(color);
        unsafe {
            self.rt.DrawLine(
                D2D_POINT_2F { x: x1, y: y1 },
                D2D_POINT_2F { x: x2, y: y2 },
                &self.brush,
                stroke,
                None,
            );
        }
    }

    pub fn fill_circle(&self, cx: f32, cy: f32, r: f32, color: Rgba) {
        self.set_color(color);
        let ell = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
            point: D2D_POINT_2F { x: cx, y: cy },
            radiusX: r,
            radiusY: r,
        };
        unsafe { self.rt.FillEllipse(&ell, &self.brush) };
    }

    pub fn stroke_circle(&self, cx: f32, cy: f32, r: f32, stroke: f32, color: Rgba) {
        self.set_color(color);
        let ell = windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
            point: D2D_POINT_2F { x: cx, y: cy },
            radiusX: r,
            radiusY: r,
        };
        unsafe { self.rt.DrawEllipse(&ell, &self.brush, stroke, None) };
    }

    pub fn draw_ring_arc(
        &self,
        cx: f32,
        cy: f32,
        r: f32,
        percent: f32,
        stroke: f32,
        track_color: Rgba,
        fill_color: Rgba,
    ) {
        self.stroke_circle(cx, cy, r, stroke, track_color);
        let clamped = percent.clamp(0.0, 100.0);
        if clamped <= 0.5 {
            return;
        }
        if clamped >= 99.5 {
            self.stroke_circle(cx, cy, r, stroke, fill_color);
            return;
        }
        let Ok(geo) = (unsafe { self.ctx.factory.CreatePathGeometry() }) else {
            return;
        };
        let Ok(sink) = (unsafe { geo.Open() }) else {
            return;
        };
        let total_rad = std::f32::consts::TAU * (clamped / 100.0);
        let steps = 40;
        let start_angle = -std::f32::consts::FRAC_PI_2;
        unsafe {
            let p0 = D2D_POINT_2F {
                x: cx + r * start_angle.cos(),
                y: cy + r * start_angle.sin(),
            };
            sink.BeginFigure(p0, D2D1_FIGURE_BEGIN_HOLLOW);
            for i in 1..=steps {
                let a = start_angle + total_rad * (i as f32 / steps as f32);
                sink.AddLine(D2D_POINT_2F {
                    x: cx + r * a.cos(),
                    y: cy + r * a.sin(),
                });
            }
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            let _ = sink.Close();
        }
        self.set_color(fill_color);
        unsafe { self.rt.DrawGeometry(&geo, &self.brush, stroke, None) };
    }

    pub fn draw_bgra_bitmap(
        &self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    ) {
        if src_w == 0 || src_h == 0 || bgra.len() < (src_w as usize) * (src_h as usize) * 4 {
            return;
        }
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let Ok(bmp) = (unsafe {
            self.rt.CreateBitmap(
                D2D_SIZE_U {
                    width: src_w,
                    height: src_h,
                },
                Some(bgra.as_ptr() as *const _),
                src_w * 4,
                &props,
            )
        }) else {
            return;
        };
        // Aspect-fit inside (x, y, w, h)
        let scale = (w / src_w as f32).min(h / src_h as f32);
        let dw = src_w as f32 * scale;
        let dh = src_h as f32 * scale;
        let dx = x + (w - dw) * 0.5;
        let dy = y + (h - dh) * 0.5;
        let dst = D2D_RECT_F {
            left: dx,
            top: dy,
            right: dx + dw,
            bottom: dy + dh,
        };
        unsafe {
            self.rt.DrawBitmap(
                &bmp,
                Some(&dst),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
    }

    pub fn draw_icon(&self, glyph: &str, x: f32, y: f32, w: f32, h: f32, size: f32, color: Rgba) {
        let Ok(fmt) = self.ctx.icon_format(size) else {
            return;
        };
        let Some(layout) = self.ctx.text_layout(glyph, &fmt, w, h) else {
            return;
        };
        self.set_color(color);
        unsafe {
            self.rt.DrawTextLayout(
                D2D_POINT_2F { x, y },
                &layout,
                &self.brush,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
        }
    }

    pub fn draw_text_ellipsis(
        &self,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        size: f32,
        semibold: bool,
        color: Rgba,
        right: bool,
        center_v: bool,
    ) {
        let horizontal = if right { HorizontalAlignment::Trailing } else { HorizontalAlignment::Leading };
        let Ok(fmt) = self.ctx.text_format(size, semibold, horizontal, center_v, false, true) else {
            return;
        };
        let Some(layout) = self.ctx.text_layout(text, &fmt, w, h) else {
            return;
        };
        self.set_color(color);
        unsafe {
            self.rt.DrawTextLayout(
                D2D_POINT_2F { x, y },
                &layout,
                &self.brush,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP,
            );
        }
    }

    pub fn draw_text(
        &self,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        size: f32,
        semibold: bool,
        color: Rgba,
    ) {
        self.draw_text_aligned(text, x, y, w, h, size, semibold, color, false, false, false);
    }

    pub fn draw_text_right(
        &self,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        size: f32,
        semibold: bool,
        color: Rgba,
    ) {
        self.draw_text_aligned(text, x, y, w, h, size, semibold, color, false, true, true);
    }

    #[allow(dead_code)]
    pub fn draw_text_vcenter(
        &self,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        size: f32,
        semibold: bool,
        color: Rgba,
    ) {
        self.draw_text_aligned(text, x, y, w, h, size, semibold, color, false, true, false);
    }

    pub fn draw_text_center(
        &self,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        size: f32,
        semibold: bool,
        color: Rgba,
    ) {
        self.draw_text_aligned(text, x, y, w, h, size, semibold, color, true, true, false);
    }

    fn draw_text_aligned(
        &self,
        text: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        size: f32,
        semibold: bool,
        color: Rgba,
        center_h: bool,
        center_v: bool,
        right: bool,
    ) {
        let horizontal = if right {
            HorizontalAlignment::Trailing
        } else if center_h {
            HorizontalAlignment::Center
        } else {
            HorizontalAlignment::Leading
        };
        let Ok(fmt) = self.ctx.text_format(size, semibold, horizontal, center_v, true, false) else {
            return;
        };
        let Some(layout) = self.ctx.text_layout(text, &fmt, w, h) else {
            return;
        };
        self.set_color(color);
        unsafe {
            self.rt.DrawTextLayout(
                D2D_POINT_2F { x, y },
                &layout,
                &self.brush,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
        }
    }

    #[allow(dead_code)]
    pub fn unused_bezier_helper(&self) -> Option<D2D1_BEZIER_SEGMENT> {
        let _ = HSTRING::new();
        let _ = PCWSTR::null();
        let _ = DWRITE_MEASURING_MODE_NATURAL;
        None
    }
}


#[cfg(test)]
mod format_cache_tests {
    use super::*;
    use windows::core::Interface;

    #[test]
    fn formats_reuse_identical_keys_but_do_not_mutate_other_styles() {
        let ctx = D2dContext::new().expect("DirectWrite factory");
        let normal = ctx.text_format(14.0, false, HorizontalAlignment::Leading, false, true, false).unwrap();
        let repeated = ctx.text_format(14.0, false, HorizontalAlignment::Leading, false, true, false).unwrap();
        assert_eq!(normal.as_raw(), repeated.as_raw());
        let ellipsized = ctx.text_format(14.0, false, HorizontalAlignment::Trailing, true, false, true).unwrap();
        assert_ne!(normal.as_raw(), ellipsized.as_raw());
        unsafe {
            assert_eq!(normal.GetTextAlignment(), DWRITE_TEXT_ALIGNMENT_LEADING);
            assert_eq!(normal.GetWordWrapping(), DWRITE_WORD_WRAPPING_WRAP);
            assert_eq!(ellipsized.GetTextAlignment(), DWRITE_TEXT_ALIGNMENT_TRAILING);
            assert_eq!(ellipsized.GetWordWrapping(), DWRITE_WORD_WRAPPING_NO_WRAP);
        }
        for i in 1..=(FORMAT_CACHE_LIMIT + 9) {
            ctx.text_format(10.0 + i as f32 * 0.1, true, HorizontalAlignment::Center, true, true, false).unwrap();
        }
        assert!(ctx.formats.lock().unwrap().len() <= FORMAT_CACHE_LIMIT);
    }

    #[test]
    fn width_cache_respects_limit_and_keys() {
        let mut cache = HashMap::new();
        let k1 = WidthCacheKey { text: "CPU".into(), size_bits: 12.0f32.to_bits(), semibold: true };
        let k2 = WidthCacheKey { text: "CPU".into(), size_bits: 12.0f32.to_bits(), semibold: false };
        cache_width_insert(&mut cache, k1.clone(), 28.0);
        cache_width_insert(&mut cache, k2.clone(), 25.0);
        assert_eq!(cache.get(&k1), Some(&28.0));
        assert_eq!(cache.get(&k2), Some(&25.0));
        for i in 0..=(WIDTH_CACHE_LIMIT + 5) {
            cache_width_insert(
                &mut cache,
                WidthCacheKey { text: format!("L{i}"), size_bits: 11.0f32.to_bits(), semibold: false },
                i as f32,
            );
        }
        assert!(cache.len() <= WIDTH_CACHE_LIMIT);
    }
}
