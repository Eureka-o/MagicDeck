//! Sensor telemetry row formatting for the Windows native tray tooltip and native WinUI flyout.
use crate::hardware::sensors;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rows(pub [[String; 4]; 2]);

impl Rows {
    pub fn from_sensor_snapshot(s: &sensors::SensorSnapshot) -> Self {
        let missing = || "---".to_owned();
        let cpu_row = [
            "CPU".to_owned(),
            s.cpu_load_pct
                .filter(|&v| v <= 100)
                .map_or_else(|| "--".to_owned(), |v| format!("{v}%")),
            s.cpu_temp_c
                .filter(|&v| v > 0 && v < 130)
                .map_or_else(missing, |v| format!("{v}°C")),
            s.fan1_rpm
                .filter(|&v| v < u16::MAX)
                .map_or_else(missing, |v| format!("{v} RPM")),
        ];
        let gpu_inactive = s.dgpu_power_state.eq_ignore_ascii_case("sleeping")
            || s.dgpu_power_state.eq_ignore_ascii_case("notpresent")
            || s.dgpu_power_state.eq_ignore_ascii_case("not_present");
        let (gpu_load, gpu_temp) = if gpu_inactive {
            (missing(), missing())
        } else {
            (
                s.gpu_load_pct
                    .filter(|&v| v <= 100)
                    .map_or_else(missing, |v| format!("{v}%")),
                s.gpu_temp_c
                    .filter(|&v| v > 0 && v < 130)
                    .map_or_else(missing, |v| format!("{v}°C")),
            )
        };
        let gpu_row = [
            "GPU".to_owned(),
            gpu_load,
            gpu_temp,
            s.fan2_rpm
                .filter(|&v| v < u16::MAX)
                .map_or_else(missing, |v| format!("{v} RPM")),
        ];
        Self([cpu_row, gpu_row])
    }

    pub fn format_native_tooltip(s: &sensors::SensorSnapshot) -> String {
        let rows = Self::from_sensor_snapshot(s);
        let meas = TooltipFontMeasurer::open();
        let aligned = format_aligned_lines(&rows.0[0], &rows.0[1], meas.as_ref());
        let compact = format_aligned_lines(&rows.0[0], &rows.0[1], None);
        fit_tooltip(&aligned, &compact, &format_memory_info(s))
    }
}

pub fn format_memory_info(s: &sensors::SensorSnapshot) -> String {
    let pct = s.mem_load_pct.filter(|&v| v <= 100);
    if s.mem_total_gb.is_finite()
        && s.mem_total_gb > 0.1
        && s.mem_total_gb < 1_000_000.0
        && s.mem_used_gb.is_finite()
        && s.mem_used_gb >= 0.0
        && s.mem_used_gb <= s.mem_total_gb
    {
        let number = |v: f32| {
            let text = format!("{v:.1}");
            text.strip_suffix(".0").unwrap_or(&text).to_owned()
        };
        let usage = format!("{}G/{}G", number(s.mem_used_gb), number(s.mem_total_gb));
        match pct {
            Some(pct) => format!("内存  {usage}（{pct}%）"),
            None => format!("内存  {usage}（--%）"),
        }
    } else {
        pct.map_or_else(
            || "内存  --".to_owned(),
            |pct| format!("内存  --（{pct}%）"),
        )
    }
}

fn fit_tooltip(aligned: &str, compact: &str, memory: &str) -> String {
    let aligned_tip = format!("{aligned}\n{memory}");
    if aligned_tip.encode_utf16().count() <= 127 {
        aligned_tip
    } else {
        format!("{compact}\n{memory}")
    }
}

struct TooltipFontMeasurer {
    hdc: windows::Win32::Graphics::Gdi::HDC,
    hfont: windows::Win32::Graphics::Gdi::HFONT,
    old_obj: windows::Win32::Graphics::Gdi::HGDIOBJ,
    space_w: i32,
    padding: Vec<(char, i32)>,
}

impl TooltipFontMeasurer {
    fn open() -> Option<Self> {
        use std::ffi::c_void;
        use windows::Win32::Graphics::Gdi::{
            CreateFontIndirectW, GetDC, GetGlyphIndicesW, GetTextExtentPoint32W, SelectObject,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            SystemParametersInfoW, NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS,
        };

        unsafe {
            let mut ncm = NONCLIENTMETRICSW {
                cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
                ..Default::default()
            };
            if SystemParametersInfoW(
                SPI_GETNONCLIENTMETRICS,
                ncm.cbSize,
                Some(&mut ncm as *mut _ as *mut c_void),
                Default::default(),
            )
            .is_err()
            {
                return None;
            }
            let hdc = GetDC(None);
            if hdc.is_invalid() {
                return None;
            }
            let hfont = CreateFontIndirectW(&ncm.lfStatusFont);
            if hfont.is_invalid() {
                windows::Win32::Graphics::Gdi::ReleaseDC(None, hdc);
                return None;
            }
            let old_obj = SelectObject(hdc, hfont);
            let mut sw = windows::Win32::Foundation::SIZE::default();
            let sp = [0x0020u16];
            let _ = GetTextExtentPoint32W(hdc, &sp, &mut sw);
            let space_w = sw.cx.max(2);

            // Use only actual, nonzero glyph advances. A missing glyph can otherwise
            // be measured as a replacement box and shift every subsequent column.
            let mut padding = vec![(' ', space_w)];
            for ch in ['\u{2007}', '\u{2009}', '\u{200A}', '\u{2006}', '\u{2005}'] {
                let glyph = [ch as u16];
                let mut index = 0xffffu16;
                let found =
                    GetGlyphIndicesW(hdc, windows::core::PCWSTR(glyph.as_ptr()), 1, &mut index, 1);
                if found == u32::MAX || index == 0xffff || index == 0 {
                    continue;
                }
                let mut size = windows::Win32::Foundation::SIZE::default();
                if GetTextExtentPoint32W(hdc, &glyph, &mut size).as_bool()
                    && size.cx > 0
                    && !padding.iter().any(|&(_, w)| w == size.cx)
                {
                    padding.push((ch, size.cx));
                }
            }

            Some(Self {
                hdc,
                hfont,
                old_obj,
                space_w,
                padding,
            })
        }
    }

    fn text_px(&self, txt: &str) -> i32 {
        let wide: Vec<u16> = txt.encode_utf16().collect();
        if wide.is_empty() {
            return 0;
        }
        let mut sz = windows::Win32::Foundation::SIZE::default();
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::GetTextExtentPoint32W(
                self.hdc, &wide, &mut sz,
            );
        }
        sz.cx.max(0)
    }
}

impl Drop for TooltipFontMeasurer {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::SelectObject(self.hdc, self.old_obj);
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(self.hfont);
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, self.hdc);
        }
    }
}

// Plan padding for both rows together. Rounding down each row independently
// used to leave a small but visible gap between the two separators.
fn padding_table(glyphs: &[(char, i32)], max: usize) -> Vec<Option<String>> {
    let mut choices = vec![None; max + 1];
    choices[0] = Some(String::new());
    for width in 1..=max {
        for &(ch, advance) in glyphs {
            let Some(prev) = width.checked_sub(advance as usize) else {
                continue;
            };
            let Some(base) = choices[prev].as_ref() else {
                continue;
            };
            let count = base.chars().count() + 1;
            if choices[width]
                .as_ref()
                .is_none_or(|old| old.chars().count() > count)
            {
                let mut pad = base.clone();
                pad.push(ch);
                choices[width] = Some(pad);
            }
        }
    }
    choices
}

fn format_aligned_lines(
    r0: &[String; 4],
    r1: &[String; 4],
    meas: Option<&TooltipFontMeasurer>,
) -> String {
    let Some(m) = meas else {
        let line = |r: &[String; 4]| format!("{} {:>4} | {:>5} | {:>8}", r[0], r[1], r[2], r[3]);
        return format!("{}\n{}", line(r0), line(r1));
    };
    let mut a = r0[0].clone();
    let mut b = r1[0].clone();
    let pads = padding_table(&m.padding, (m.space_w * 24).clamp(80, 512) as usize);
    for col in 1..4 {
        let gap = if col == 1 { "   " } else { " | " };
        a.push_str(gap);
        b.push_str(gap);
        let end_a = m.text_px(&format!("{a}{}", r0[col]));
        let end_b = m.text_px(&format!("{b}{}", r1[col]));
        let target = end_a.max(end_b);
        let mut best = None;
        // The next reachable common width may require a little space on both sides.
        for extra in 0..=m.space_w * 2 {
            let pad = |end| {
                pads.get((target + extra - end) as usize)
                    .and_then(Option::as_ref)
            };
            let (Some(pa), Some(pb)) = (pad(end_a), pad(end_b)) else {
                continue;
            };
            let left = format!("{a}{pa}{}", r0[col]);
            let right = format!("{b}{pb}{}", r1[col]);
            let delta = (m.text_px(&left) - m.text_px(&right)).abs();
            if best.as_ref().is_none_or(|(d, _, _)| delta < *d) {
                best = Some((delta, left, right));
            }
            if delta == 0 {
                break;
            }
        }
        if let Some((_, left, right)) = best {
            a = left;
            b = right;
        } else {
            let nearest = |end: i32| {
                pads.iter()
                    .enumerate()
                    .filter_map(|(w, pad)| Some(((end + w as i32 - target).abs(), pad.as_deref()?)))
                    .min_by_key(|&(delta, _)| delta)
                    .map_or("", |(_, pad)| pad)
            };
            a.push_str(nearest(end_a));
            b.push_str(nearest(end_b));
            a.push_str(&r0[col]);
            b.push_str(&r1[col]);
        }
    }
    format!("{a}\n{b}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_omit_battery_and_show_hyphens_when_gpu_inactive() {
        let s = sensors::SensorSnapshot {
            cpu_load_pct: Some(7),
            cpu_temp_c: Some(58),
            fan1_rpm: Some(0),
            gpu_load_pct: Some(0),
            gpu_temp_c: Some(55),
            fan2_rpm: Some(1860),
            dgpu_power_state: "Sleeping".into(),
            mem_used_gb: 12.9,
            mem_total_gb: 32.0,
            mem_load_pct: Some(39),
            ..Default::default()
        };
        let rows = Rows::from_sensor_snapshot(&s);
        assert_eq!(rows.0[0], ["CPU", "7%", "58°C", "0 RPM"]);
        assert_eq!(rows.0[1], ["GPU", "---", "---", "1860 RPM"]);
        let tip = Rows::format_native_tooltip(&s);
        assert!(tip.contains("CPU"));
        assert!(tip.contains("---"));
        assert!(tip.contains("内存  12.9G/32G（39%）"));
        assert!(!tip.contains("未启用"));
        assert!(tip.encode_utf16().count() < 128);
        if let Some(m) = TooltipFontMeasurer::open() {
            let lines: Vec<&str> = tip.lines().collect();
            assert_eq!(lines.len(), 3);
            let measured = format_aligned_lines(&rows.0[0], &rows.0[1], Some(&m));
            if format!("{measured}\n{}", format_memory_info(&s))
                .encode_utf16()
                .count()
                > 127
            {
                return;
            }
            let p1_a = lines[0].find('|').unwrap();
            let p1_b = lines[1].find('|').unwrap();
            assert!(
                (m.text_px(&lines[0][..p1_a]) - m.text_px(&lines[1][..p1_b])).abs() <= 2,
                "First separator misaligned: {} vs {}",
                m.text_px(&lines[0][..p1_a]),
                m.text_px(&lines[1][..p1_b])
            );
            let p2_a = lines[0].rfind('|').unwrap();
            let p2_b = lines[1].rfind('|').unwrap();
            assert!(
                (m.text_px(&lines[0][..p2_a]) - m.text_px(&lines[1][..p2_b])).abs() <= 2,
                "Second separator misaligned: {} vs {}",
                m.text_px(&lines[0][..p2_a]),
                m.text_px(&lines[1][..p2_b])
            );
        }
    }

    #[test]
    fn screenshot_columns_align_in_the_windows_status_font() {
        let Some(m) = TooltipFontMeasurer::open() else {
            return;
        };
        for (cpu, gpu) in [
            (
                ["CPU", "40%", "64°C", "1320 RPM"],
                ["GPU", "0%", "42°C", "1560 RPM"],
            ),
            (
                ["CPU", "100%", "105°C", "999 RPM"],
                ["GPU", "7%", "42°C", "15600 RPM"],
            ),
        ] {
            let tip =
                format_aligned_lines(&cpu.map(String::from), &gpu.map(String::from), Some(&m));
            let (a, b) = tip.split_once('\n').unwrap();
            let anchors = |line: &str| {
                [
                    m.text_px(&line[..line.find('%').unwrap()]),
                    m.text_px(&line[..line.find('|').unwrap()]),
                    m.text_px(&line[..line.rfind('|').unwrap()]),
                    m.text_px(&line[..line.find("RPM").unwrap()]),
                ]
            };
            println!("CPU {:?} GPU {:?}", anchors(a), anchors(b));
            for (x, y) in anchors(a).into_iter().zip(anchors(b)) {
                assert!((x - y).abs() <= 1, "{tip}");
            }
        }
    }

    #[test]
    fn memory_display_handles_missing_and_invalid_samples() {
        let mut s = sensors::SensorSnapshot::default();
        assert_eq!(format_memory_info(&s), "内存  --");
        s.mem_load_pct = Some(39);
        assert_eq!(format_memory_info(&s), "内存  --（39%）");
        s.mem_total_gb = 32.0;
        s.mem_used_gb = 12.9;
        s.mem_load_pct = None;
        assert_eq!(format_memory_info(&s), "内存  12.9G/32G（--%）");
        s.mem_used_gb = f32::NAN;
        assert_eq!(format_memory_info(&s), "内存  --");
    }

    #[test]
    fn tooltip_falls_back_before_exceeding_windows_limit() {
        let aligned = format!("CPU {}\nGPU {}", " ".repeat(55), " ".repeat(55));
        let compact = "CPU   100% | 129°C | 65534 RPM\nGPU   100% | 129°C | 65534 RPM";
        let memory = "内存  999999G/999999G (100%)";
        let tip = fit_tooltip(&aligned, compact, memory);
        assert_eq!(tip, format!("{compact}\n{memory}"));
        assert!(tip.encode_utf16().count() <= 127);
    }
}
