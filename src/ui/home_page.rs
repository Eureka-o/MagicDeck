use chrono::Datelike;
use windows_reactor::*;

use super::components::{
    grouped_card, hw_cell, info_row, section_title, tile_grid_2col, QuickTileSpec, UiColors,
};
use super::main_window::{hotkey_label, short_name, MainMsg, MainWindow};
use crate::features::charge_limit;
use crate::i18n::{t, tf};
use crate::state::AppSnapshot;

pub(super) struct HomeContext<'a> {
    pub(super) snap: &'a AppSnapshot,
    pub(super) ram_trimming: bool,
    pub(super) cleaner_summary: String,
    pub(super) security_summary: String,
    pub(super) drivers_summary: String,
}

pub(super) fn render_home(
    hc: HomeContext<'_>,
    ctx: &mut ViewContext<MainWindow>,
    c: UiColors,
) -> Vec<View> {
    let s = hc.snap;
    let pct_txt = s
        .power
        .percent
        .map(|v| format!("{v}%"))
        .unwrap_or_else(|| "—".into());

    let mut battery_line = if s.power.charging {
        t("Charging")
    } else if s.power.plugged_in {
        t("Plugged in")
    } else if let Some(secs) = s.power.seconds_left {
        let total_mins = secs / 60;
        let hrs = total_mins / 60;
        let mins = total_mins % 60;
        if hrs >= 1 {
            let hs = hrs.to_string();
            let ms = mins.to_string();
            tf("On battery · {0} h {1} min left", &[&hs, &ms])
        } else {
            let ms = mins.to_string();
            tf("On battery · {0} min left", &[&ms])
        }
    } else {
        t("On battery")
    };
    if let Some(w) = s.battery_watts {
        if w.abs() >= 0.05 {
            let ws = format!("{:.1}", w.abs());
            battery_line.push_str(" · ");
            battery_line.push_str(&tf("{0:0.0} W", &[&ws]));
        }
    }
    if s.power.plugged_in {
        if s.power.charging {
            if let (Some(cur_pct), Some(bh), Some(w)) =
                (s.power.percent, &s.battery_health, s.battery_watts)
            {
                let target_pct = charge_limit::effective_target_percent(
                    s.charge.once,
                    s.charge.current.as_deref().or(s.charge.chosen.as_deref()),
                    Some(s.charge.custom_end),
                    s.sensors.charge_end,
                );
                if let Some(total_mins) =
                    charge_limit::estimate_charge_minutes(cur_pct, target_pct, bh.full_mwh, w)
                {
                    let target_s = target_pct.to_string();
                    if total_mins >= 60 {
                        let hs = (total_mins / 60).to_string();
                        let ms = (total_mins % 60).to_string();
                        battery_line.push_str(" · ");
                        battery_line
                            .push_str(&tf("{0} h {1} min to {2}%", &[&hs, &ms, &target_s]));
                    } else if total_mins > 0 {
                        let ms = total_mins.to_string();
                        battery_line.push_str(" · ");
                        battery_line.push_str(&tf("{0} min to {1}%", &[&ms, &target_s]));
                    }
                }
            }
        }
        if let Some(cw) = s.sensors.charger_watts {
            let cws = cw.to_string();
            battery_line.push_str(" · ");
            battery_line.push_str(&tf("Charger {0} W", &[&cws]));
        }
    } else if s.power.seconds_left.is_none() {
        if let (Some(cur_pct), Some(bh), Some(w)) = (
            s.power.percent.map(|v| v as f64),
            &s.battery_health,
            s.battery_watts,
        ) {
            let rate_mw = w.abs() * 1000.0;
            if rate_mw >= 1500.0 && bh.full_mwh > 0 {
                let rem_mwh = (bh.full_mwh as f64) * (cur_pct / 100.0);
                let mins = ((rem_mwh / rate_mw) * 60.0).round() as u32;
                if mins >= 60 {
                    let hs = (mins / 60).to_string();
                    let ms = (mins % 60).to_string();
                    battery_line.push_str(" · ");
                    battery_line.push_str(&tf("~{0} h {1} min", &[&hs, &ms]));
                } else if mins > 0 {
                    let ms = mins.to_string();
                    battery_line.push_str(" · ");
                    battery_line.push_str(&tf("~{0} min", &[&ms]));
                }
            }
        }
    }

    let mut limit_line = if s.charge.once {
        t("Charging to 100% once, then the limit")
    } else if let Some(ref p) = s.charge.custom_profile {
        if s.charge.selected_id.as_deref() == Some(p.id.as_str()) {
            format!("{} · {}–{}%", p.name, p.start, p.end)
        } else {
            match s.charge.current.as_deref().or(s.charge.chosen.as_deref()) {
                Some("Off") => t("No charge limit"),
                Some("Home") => tf("Charge limit {0}", &["40–70%"]),
                Some("Office") => tf("Charge limit {0}", &["70–90%"]),
                Some("Travel") => tf("Charge limit {0}", &["95–100%"]),
                Some(raw) => charge_limit::parse_custom_preset(raw)
                    .map(|(cs, ce)| tf("Charge limit {0}", &[&format!("{cs}–{ce}%")]))
                    .unwrap_or_else(|| t("Charge limit not read yet")),
                _ => t("Charge limit not read yet"),
            }
        }
    } else {
        match s.charge.current.as_deref().or(s.charge.chosen.as_deref()) {
            Some("Off") => t("No charge limit"),
            Some("Home") => tf("Charge limit {0}", &["40–70%"]),
            Some("Office") => tf("Charge limit {0}", &["70–90%"]),
            Some("Travel") => tf("Charge limit {0}", &["95–100%"]),
            Some(raw) => {
                if let Some((cs, ce)) = charge_limit::parse_custom_preset(raw) {
                    tf("Charge limit {0}", &[&format!("{cs}–{ce}%")])
                } else {
                    t("Charge limit not read yet")
                }
            }
            _ => t("Charge limit not read yet"),
        }
    };
    let charge_unconfirmed = !s.charge.once && s.charge.current.is_none() && s.charge.chosen.is_some();
    if charge_unconfirmed {
        limit_line.push_str(" · ");
        limit_line.push_str(&t("Unconfirmed"));
    }
    if let Some(bh) = &s.battery_health {
        let wear = 100u32.saturating_sub(bh.health_percent);
        let ws = wear.to_string();
        limit_line.push_str(" · ");
        limit_line.push_str(&tf("wear {0}%", &[&ws]));
    }

    let battery_value = TextBlock::new()
        .text(pct_txt)
        .font_size(17.0)
        .font_weight(FontWeight::SEMI_BOLD)
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center);
    // An absent battery reading is not a measured zero-percent charge.
    let battery_ring = if let Some(pct) = s.power.percent {
        Grid::new().width(76.0).height(76.0).children((
            ProgressRing::new()
                .is_indeterminate(false)
                .minimum(0.0)
                .maximum(100.0)
                .value(pct as f64)
                .width(76.0)
                .height(76.0),
            battery_value,
        ))
    } else {
        Grid::new().width(76.0).height(76.0).children((battery_value,))
    };

    // Two flexible rows avoid squeezing device names and battery data into
    // the same line at the minimum window width or high text scaling.
    let device_card: View = Border::new()
        .background(Brush::Theme(ThemeBrush::CardBackground))
        .border_brush(Brush::Theme(ThemeBrush::CardStroke))
        .border_thickness(Thickness::uniform(1.0))
        .corner_radius(8.0)
        .padding(Thickness::uniform(16.0))
        .content(
            StackPanel::new().spacing(14.0).children((
                Grid::new()
                    .columns([GridLength::Auto, GridLength::Star(1.0)])
                    .column_spacing(12.0)
                    .children((
                        FontIcon::new()
                            .glyph("\u{E7F8}")
                            .font_size(32.0)
                            .foreground(c.accent)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        StackPanel::new().spacing(4.0).grid_column(1).children((
                            TextBlock::new().text(s.specs.laptop_name.clone())
                                .font_size(20.0).font_weight(FontWeight::SEMI_BOLD)
                                .text_wrapping(TextWrapping::Wrap),
                            TextBlock::new().text(s.specs.laptop_details.clone())
                                .font_size(13.0).foreground(c.secondary)
                                .text_wrapping(TextWrapping::Wrap),
                        )),
                    )),
                Border::new().height(1.0).background(c.divider),
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(12.0).children((
                        StackPanel::new().spacing(4.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0).children((
                                TextBlock::new().text(battery_line)
                                    .font_size(14.0).text_wrapping(TextWrapping::Wrap),
                                TextBlock::new().text(limit_line)
                                    .font_size(13.0).foreground(c.secondary)
                                    .text_wrapping(TextWrapping::Wrap),
                            )),
                        Border::new().grid_column(1).content(battery_ring),
                    )),
            ))
        )
        .into();

    // ---- Section 1: Hardware & Mode Quick Settings ----
    let awake_val = if s.keep_awake.remote_mode {
        t("Remote mode")
    } else if !s.keep_awake.active {
        t("Off")
    } else if let Some(iso) = &s.keep_awake.until_iso {
        if iso == "until turned off" {
            t("On")
        } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) {
            let local = dt.with_timezone(&chrono::Local).format("%H:%M").to_string();
            tf("Until {0:t}", &[&local])
        } else {
            t("On")
        }
    } else {
        t("On")
    };
    let kb_val = t(s.keyboard.current.as_deref().unwrap_or("Off"));
    let rate_val = if s.display.auto_rate {
        t("Auto")
    } else if let Some(hz) = s.display.info.as_ref().and_then(|i| i.current_hz) {
        let hzs = hz.to_string();
        tf("{0} Hz", &[&hzs])
    } else {
        "—".to_string()
    };
    let color_val = match s.display.color_mode.as_str() {
        "sRGB" => "sRGB".to_string(),
        "DisplayP3" => "P3".to_string(),
        "AdobeRGB" => "Adobe RGB".to_string(),
        _ => t("Native"),
    };
    let perf_val = match s.performance.honor_mode.as_str() {
        "Performance" => t("Performance§honor"),
        "Hunter" => {
            if s.performance.hunter_supported {
                format!("狂战 {} 档", s.performance.hunter_gear.clamp(1, 5))
            } else {
                t("Hunter")
            }
        }
        "Smart" => t("Balanced§honor"),
        _ => "—".to_string(),
    };
    let fn_is_media = s.hotkeys.fn_mode.as_deref() == Some("Media");
    let fn_val = if fn_is_media {
        t("Media keys")
    } else {
        short_name(&t("Standard F-keys (F5 = reload)"))
    };
    let (hk_tile_title, hk_tile_val) = if s.hotkeys.f11_f12_supported {
        let f12_lbl = hotkey_label(&s.hotkeys.f12_action);
        (t("F10 – F12 keys"), format!("F12: {f12_lbl}"))
    } else {
        let f10_lbl = hotkey_label(&s.hotkeys.f10_action);
        (t("F10 key"), format!("F10: {f10_lbl}"))
    };
    let mut charge_val = if s.charge.once {
        t("100% once")
    } else {
        match s.charge.current.as_deref().or(s.charge.chosen.as_deref()) {
            Some("Home") => t("Home§charge"),
            Some("Office") => t("Office"),
            Some("Travel") => t("Travel"),
            Some("Off") => t("Off"),
            Some(v) => charge_limit::parse_custom_preset(v)
                .map(|(cs, ce)| format!("自定义 {cs}–{ce}%"))
                .unwrap_or_else(|| "—".to_string()),
            None => "—".to_string(),
        }
    };
    if charge_unconfirmed {
        charge_val.push_str(" · ");
        charge_val.push_str(&t("Unconfirmed"));
    }
    let game_val = if let Some(exe) = &s.app_profiles.active_exe {
        format!("运行中 · {exe}")
    } else if s.app_profiles.enabled {
        let rules = s.app_profiles.rules.len();
        if rules > 0 {
            format!("待命 · {rules} 条规则")
        } else if s.app_profiles.config.auto_fullscreen_detect {
            "待命 · 全屏自动识别".into()
        } else {
            "已开启".into()
        }
    } else {
        "已关闭".into()
    };

    let mut quick_tiles: Vec<QuickTileSpec> = vec![
        QuickTileSpec {
            glyph: "\u{EC4A}",
            label: t("Power mode"),
            value: perf_val,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("performance".into()))),
        },
        QuickTileSpec {
            glyph: "\u{E83F}",
            label: t("Charge limit"),
            value: charge_val,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("battery_display".into()))),
        },
    ];
    if s.cooling.supported {
        let cool_val = if s.cooling.fan_full {
            t("Turbo fan")
        } else if s.cooling.custom_curve_enabled {
            t("Custom curve")
        } else {
            t("Auto")
        };
        quick_tiles.push(QuickTileSpec {
            glyph: "\u{E945}",
            label: t("Cooling"),
            value: cool_val,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("cooling".into()))),
        });
    }
    if s.gpu_mux.supported || s.gpu_oc.nvapi_supported {
        let g_val = if s.gpu_mux.supported {
            match s.gpu_mux.effective_mode.as_str() {
                "Smart" => "智能切换".to_string(),
                "Integrated" => "集显模式".to_string(),
                "Discrete" => "独显直连".to_string(),
                "Hybrid" => "双显卡混合".to_string(),
                _ => "—".into(),
            }
        } else {
            // The GPU page can be available for NVAPI tuning alone.
            // Do not display Hybrid for a device with no MUX support.
            "—".into()
        };
        quick_tiles.push(QuickTileSpec {
            glyph: "\u{F211}",
            label: "显卡与超频".into(),
            value: g_val,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("gpu".into()))),
        });
    }
    quick_tiles.push(QuickTileSpec {
        glyph: "\u{E7FC}",
        label: "游戏模式".into(),
        value: game_val,
        is_toggle: false,
        on_click: ctx.message(MainMsg::Navigate(Some("game_mode".into()))),
    });
    if s.keyboard.supported {
        quick_tiles.push(QuickTileSpec {
            glyph: "\u{E765}",
            label: t("Keyboard light"),
            value: kb_val,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("input".into()))),
        });
    }
    quick_tiles.push(QuickTileSpec {
        glyph: "\u{E7F4}",
        label: t("Refresh rate"),
        value: rate_val,
        is_toggle: false,
        on_click: ctx.message(MainMsg::Navigate(Some("battery_display".into()))),
    });
    if s.display.color_supported {
        quick_tiles.push(QuickTileSpec {
            glyph: "\u{E790}",
            label: t("Color mode"),
            value: color_val,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("battery_display".into()))),
        });
    }
    quick_tiles.extend([
        QuickTileSpec {
            glyph: "\u{EC32}",
            label: t("Keep awake"),
            value: awake_val,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("battery_display".into()))),
        },
        QuickTileSpec {
            glyph: "\u{E72E}",
            label: t("Top row keys"),
            value: fn_val,
            is_toggle: true,
            on_click: ctx.message(MainMsg::FnMode(if fn_is_media { "Standard" } else { "Media" })),
        },
        QuickTileSpec {
            glyph: "\u{E8A7}",
            label: hk_tile_title,
            value: hk_tile_val,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("input".into()))),
        },
    ]);
    if s.sound.spatial_supported {
        let is_spatial = s.sound.spatial_audio.unwrap_or(false);
        quick_tiles.push(QuickTileSpec {
            glyph: "\u{E767}",
            label: t("Sound"),
            value: if is_spatial { t("Spatial") } else { t("Stereo") },
            is_toggle: true,
            on_click: ctx.message(MainMsg::SetSpatialAudio(!is_spatial)),
        });
    }
    if s.touchscreen_supported {
        let is_on = !s.touchscreen_off;
        quick_tiles.push(QuickTileSpec {
            glyph: "\u{E7C9}",
            label: t("Touchscreen"),
            value: if is_on { t("On") } else { t("Off") },
            is_toggle: true,
            on_click: ctx.message(MainMsg::ToggleTouchscreen(!is_on)),
        });
    }

    let quick_grid = tile_grid_2col(quick_tiles, c);

    // ---- Section 2: System Maintenance & Protection (balanced 2x2 grid) ----
    let tier_lbl = crate::features::memory_trim::tier_name(s.app.ram_trim_tier);
    let mem_sub = if s.sensors.mem_total_gb > 0.1 {
        let pct = s.sensors.mem_load_pct.map(|v| format!("{v}%"))
            .unwrap_or_else(|| "—".into());
        format!(
            "{pct} · {:.1}/{:.0} GiB · {tier_lbl}",
            s.sensors.mem_used_gb, s.sensors.mem_total_gb
        )
    } else {
        format!("手动点击整理 · {tier_lbl}")
    };
    let tool_tiles = vec![
        QuickTileSpec {
            glyph: "\u{E950}",
            label: if hc.ram_trimming {
                "正在整理内存…".into()
            } else {
                "一键整理内存".into()
            },
            value: mem_sub,
            is_toggle: false,
            on_click: ctx.message(MainMsg::RunRamTrim(s.app.ram_trim_tier)),
        },
        QuickTileSpec {
            glyph: "\u{E74D}",
            label: "磁盘清理".into(),
            value: hc.cleaner_summary,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("cleaner".into()))),
        },
        QuickTileSpec {
            glyph: "\u{EA18}",
            label: t("Security Center"),
            value: hc.security_summary,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("security".into()))),
        },
        QuickTileSpec {
            glyph: "\u{E895}",
            label: "驱动与备份".into(),
            value: hc.drivers_summary,
            is_toggle: false,
            on_click: ctx.message(MainMsg::Navigate(Some("drivers".into()))),
        },
    ];
    let tools_grid = tile_grid_2col(tool_tiles, c);

    // ---- Section 3: Interactive 2x2 Hardware Summary ----
    let cpu_parts: Vec<String> = [
        s.sensors.cpu_temp_c.map(|v| format!("{v}°C")),
        s.sensors.cpu_load_pct.map(|v| format!("{v}%")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let cpu_t = if cpu_parts.is_empty() {
        "—".into()
    } else {
        cpu_parts.join(" · ")
    };
    let fans = fan_rpm_pair(s.sensors.fan1_rpm, s.sensors.fan2_rpm).map(|(a,b)|
        tf("Fans: {0} / {1} rpm", &[&a, &b])
    );
    let gpu_state = s.sensors.dgpu_power_state.as_str();
    let inactive = matches!(gpu_state, "sleeping" | "not_present" | "notpresent");
    let gpu_temp = match gpu_state {
        "sleeping" => Some(t("Sleeping")),
        "not_present" | "notpresent" => Some(t("Discrete GPU not detected")),
        _ => s.sensors.gpu_temp_c.map(|g| format!("{g}°C")),
    };
    let gpu_load = if inactive { None } else {
        s.sensors.gpu_load_pct.map(|v| format!("{v}%"))
    };
    // Explicitly label independent system fans, including a known zero RPM.
    // GPU sleep or absence must never erase a valid fan reading.
    let gpu_parts: Vec<String> = [gpu_temp, gpu_load, fans].into_iter().flatten().collect();
    let gpu_val = if gpu_parts.is_empty() {
        "—".into()
    } else {
        gpu_parts.join(" · ")
    };

    let bat_val = if let Some(bh) = &s.battery_health {
        let hp = bh.health_percent.to_string();
        if let Some(cycles) = bh.cycles {
            let cs = cycles.to_string();
            tf("{0}% · {1} cycles", &[&hp, &cs])
        } else {
            format!("{hp}%")
        }
    } else {
        "—".into()
    };

    let mut mem_parts = Vec::new();
    if let Some(st) = &s.specs.storage_text {
        mem_parts.push(st.clone());
    }
    if s.sensors.mem_total_gb > 0.1 {
        let usage = format!("{:.1}/{:.0} GiB", s.sensors.mem_used_gb, s.sensors.mem_total_gb);
        let load = s.sensors.mem_load_pct.map(|v| format!("{v}%"))
            .unwrap_or_else(|| "—".into());
        mem_parts.push(format!("{usage} · {load}"));
    } else if let Some(ram) = s.specs.ram_gb {
        let rs = ram.to_string();
        mem_parts.push(tf("{0} GB RAM", &[&rs]));
    }
    if let Some(vram) = s.specs.vram_gb {
        let vs = vram.to_string();
        mem_parts.push(tf("{0} GB VRAM", &[&vs]));
    }
    let mem_val = if mem_parts.is_empty() {
        "—".into()
    } else {
        mem_parts.join(" · ")
    };

    let gpu_target = if s.gpu_mux.supported || s.gpu_oc.nvapi_supported {
        "gpu"
    } else if s.cooling.supported {
        "cooling"
    } else {
        "performance"
    };
    let hw_card: View = Grid::new()
        .columns([GridLength::Star(1.0), GridLength::Star(1.0)])
        .rows([GridLength::Auto, GridLength::Auto])
        .column_spacing(10.0)
        .row_spacing(10.0)
        .children((
            hw_cell(
                "\u{E9D9}",
                &s.specs.cpu_name,
                &cpu_t,
                0,
                0,
                c,
                Some(ctx.message(MainMsg::Navigate(Some("performance".into())))),
            ),
            hw_cell(
                "\u{E7F4}",
                &s.specs.gpu_name,
                &gpu_val,
                1,
                0,
                c,
                Some(ctx.message(MainMsg::Navigate(Some(gpu_target.into())))),
            ),
            hw_cell(
                "\u{E83F}",
                &t("Battery health"),
                &bat_val,
                0,
                1,
                c,
                Some(ctx.message(MainMsg::Navigate(Some("battery_display".into())))),
            ),
            hw_cell(
                "\u{E95F}",
                &t("Storage & memory"),
                &mem_val,
                1,
                1,
                c,
                Some(ctx.message(MainMsg::Navigate(Some("cleaner".into())))),
            ),
        ))
        .into();

    let tip_text = home_tip(s);
    let tip_card = grouped_card(vec![info_row(Some("\u{E82F}"), &tip_text, None, None, c)]);

    let mut out = Vec::new();
    if !s.app.elevated {
        out.push(grouped_card(vec![info_row(
            Some("\u{E7BA}"),
            &t("Administrator rights are needed to talk to the laptop BIOS."),
            Some(&t("Restart with admin rights")),
            None,
            c,
        )]));
    } else if !s.bios_wmi_available {
        out.push(grouped_card(vec![info_row(
            Some("\u{E7BA}"),
            &t("BIOS WMI driver (HnOsd / HwOsd) not found."),
            Some(&t("Install the manufacturer's OSD / Hotkey driver from Drivers to enable charge limit, Fn keys and sensors.")),
            None,
            c,
        )]));
    }
    out.extend([
        device_card,
        section_title(&t("Hardware")),
        hw_card,
        section_title(&t("Quick settings")),
        quick_grid,
        section_title(&t("System maintenance & protection")),
        tools_grid,
        tip_card,
    ]);
    out
}

fn fan_rpm_pair(fan1: Option<u16>, fan2: Option<u16>) -> Option<(String, String)> {
    if fan1.is_none() && fan2.is_none() {
        return None;
    }
    let label = |rpm: Option<u16>| rpm.map(|n| n.to_string()).unwrap_or_else(|| "—".into());
    Some((label(fan1), label(fan2)))
}

#[cfg(test)]
mod tests {
    use super::fan_rpm_pair;

    #[test]
    fn known_zero_and_missing_fan_readings_remain_distinct() {
        assert_eq!(fan_rpm_pair(None, None), None);
        assert_eq!(fan_rpm_pair(Some(0), None), Some(("0".into(), "—".into())));
        assert_eq!(fan_rpm_pair(None, Some(2700)), Some(("—".into(), "2700".into())));
        assert_eq!(fan_rpm_pair(Some(0), Some(1500)), Some(("0".into(), "1500".into())));
    }
}

fn home_tip(s: &AppSnapshot) -> String {
    let charge_off = s.charge.current.as_deref().or(s.charge.chosen.as_deref()) == Some("Off");
    if charge_off {
        return t("The charge limit is off. If the laptop is plugged in most of the day, Home (40–70%) is kinder to the battery.");
    }
    if let Some(info) = &s.display.info {
        if !s.power.plugged_in
            && !s.display.auto_rate
            && info.highest_hz > 60
            && info.current_hz == Some(info.highest_hz)
        {
            return t("You're on battery at the highest refresh rate. Auto drops to 60 Hz on battery and saves power.");
        }
    }
    let tips = [
        "Left-click the tray icon for this window, right-click it for the quick menu.",
        "Going to reinstall Windows? Back up your drivers on the Drivers page first.",
        "On Auto, the keyboard light turns on in the dark and off in bright light, by itself.",
        "sRGB shows websites and photos as intended; P3 is wider, for photo and video work.",
        "Knock twice on the touchpad with a knuckle to save a screenshot to Pictures\\Screenshots.",
    ];
    let day = chrono::Local::now().ordinal() as usize;
    t(tips[day % tips.len()])
}
