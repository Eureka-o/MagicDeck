use crate::features::{display, gpu_mux, keep_awake, performance_mode};
use crate::hardware::sensors;
use crate::i18n::{t, tf};
use crate::maintenance::autostart;
use crate::native::{registry, win32};
use crate::state::read_appearance;
use crate::ui::tray_tooltip::{format_memory_info, Rows};
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{w, PCSTR, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, PostMessageW, SetForegroundWindow,
    TrackPopupMenuEx, HMENU, MF_CHECKED, MF_DISABLED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_NULL,
};

#[derive(Debug, Clone)]
pub enum TrayEntry {
    Info(String),
    Item {
        key: String,
        label: String,
        checked: bool,
    },
    Submenu {
        key: &'static str,
        label: String,
        items: Vec<TrayEntry>,
    },
    Separator(&'static str),
}

const TRAY_HIDDEN_KEY: &str = "App.TrayHidden";
const TRAY_MORE_KEY: &str = "App.TrayMore";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPlacement {
    Main,
    More,
    Hidden,
}

fn read_id_list(key: &str) -> Vec<String> {
    registry::read_hkcu_string(registry::H_SUPER_KEY, key)
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn write_id_list(key: &str, items: &[String]) {
    let joined = items.join(",");
    let _ = registry::write_hkcu_string(
        registry::H_SUPER_KEY,
        key,
        if joined.is_empty() {
            None
        } else {
            Some(joined.as_str())
        },
    );
}

pub fn item_placement(id: &str) -> TrayPlacement {
    if read_id_list(TRAY_HIDDEN_KEY).iter().any(|s| s == id) {
        TrayPlacement::Hidden
    } else if read_id_list(TRAY_MORE_KEY).iter().any(|s| s == id) {
        TrayPlacement::More
    } else {
        TrayPlacement::Main
    }
}

pub fn set_item_placement(id: &str, placement: TrayPlacement) {
    let mut hidden = read_id_list(TRAY_HIDDEN_KEY);
    let mut more = read_id_list(TRAY_MORE_KEY);
    hidden.retain(|s| s != id);
    more.retain(|s| s != id);
    match placement {
        TrayPlacement::Main => {}
        TrayPlacement::More => more.push(id.to_string()),
        TrayPlacement::Hidden => hidden.push(id.to_string()),
    }
    write_id_list(TRAY_HIDDEN_KEY, &hidden);
    write_id_list(TRAY_MORE_KEY, &more);
}

pub fn is_item_visible(id: &str) -> bool {
    item_placement(id) != TrayPlacement::Hidden
}

pub fn set_item_visible(id: &str, visible: bool) {
    set_item_placement(
        id,
        if visible {
            TrayPlacement::Main
        } else {
            TrayPlacement::Hidden
        },
    );
}

// The menu and tooltip use the same sample. Never poll firmware in TrackPopupMenu's thread.
static MENU: std::sync::Mutex<Vec<TrayEntry>> = std::sync::Mutex::new(Vec::new());
static MENU_DIRTY: AtomicBool = AtomicBool::new(true);

pub fn mark_dirty() {
    MENU_DIRTY.store(true, Ordering::Release);
}

pub fn is_dirty() -> bool {
    MENU_DIRTY.load(Ordering::Acquire)
}

pub fn refresh_entries(sens: &sensors::SensorSnapshot) {
    let entries = collect_entries(sens);
    *MENU.lock().unwrap() = entries;
    MENU_DIRTY.store(false, Ordering::Release);
}

fn menu_snapshot() -> Vec<TrayEntry> {
    let entries = MENU.lock().unwrap();
    if !entries.is_empty() {
        return entries.clone();
    }
    let item = |key: &str, label: &str| TrayEntry::Item {
        key: key.to_owned(),
        label: label.to_owned(),
        checked: false,
    };
    vec![
        TrayEntry::Info("正在读取设备状态…".into()),
        item("ram_trim", "一键整理内存"),
        item("settings", "打开主界面"),
        TrayEntry::Separator("sep_bot"),
        item("exit", &t("Exit")),
    ]
}

fn collect_entries(sens: &sensors::SensorSnapshot) -> Vec<TrayEntry> {
    let tel_rows = Rows::from_sensor_snapshot(sens);
    let ka = keep_awake::snapshot();
    let chg_cur = registry::read_hkcu_string(registry::H_SUPER_KEY, "Charge.Current")
        .or_else(|| registry::read_hkcu_string(registry::H_SUPER_KEY, "Charge.Chosen"));
    let chg_once =
        registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false);
    let perf_cur = performance_mode::current_stored_state();
    let cur_gear = performance_mode::current_hunter_gear().clamp(1, 5);
    let disp_state = display::read_state();
    let highest_hz = disp_state.info.as_ref().map(|i| i.highest_hz).unwrap_or(120);
    let cur_hz = disp_state.info.as_ref().and_then(|i| i.current_hz);

    let item = |key: &str, label: String, checked: bool| TrayEntry::Item {
        key: key.to_string(),
        label,
        checked,
    };

    let mut entries = Vec::new();
    if !win32::is_elevated() {
        entries.push(item("admin", t("Restart with admin rights"), false));
        entries.push(TrayEntry::Separator("sep_admin"));
    }

    entries.push(TrayEntry::Info(format!(
        "CPU  {} · {} · {}",
        tel_rows.0[0][1], tel_rows.0[0][2], tel_rows.0[0][3]
    )));
    entries.push(TrayEntry::Info(format!(
        "GPU  {} · {} · {}",
        tel_rows.0[1][1], tel_rows.0[1][2], tel_rows.0[1][3]
    )));
    entries.push(TrayEntry::Info(format_memory_info(sens)));
    entries.push(item("ram_trim", "一键整理内存".into(), false));
    entries.push(TrayEntry::Separator("sep_tel"));

    entries.push(item("settings", "打开主界面".into(), false));
    entries.push(TrayEntry::Separator("sep_main"));

    if is_item_visible("performance") {
        let perf_tag = match perf_cur.as_str() {
            "Hunter" => {
                if performance_mode::is_hunter_supported() {
                    format!("狂战 {cur_gear} 档")
                } else {
                    "狂战".into()
                }
            }
            "Performance" => "高能".into(),
            _ => "智能".into(),
        };
        let mut perf_items = vec![
            item("perf_smart", t("Balanced§honor"), perf_cur == "Smart"),
            item("perf_perf", t("Performance§honor"), perf_cur == "Performance"),
        ];
        if performance_mode::is_hunter_supported() {
            perf_items.push(item("perf_hunter", t("Hunter"), perf_cur == "Hunter"));
            perf_items.push(TrayEntry::Separator("sep_gear"));
            for g in 1..=5u8 {
                perf_items.push(item(
                    &format!("perf_gear_{g}"),
                    format!("狂战 {g} 档 · {}", performance_mode::hunter_gear_label(g)),
                    perf_cur == "Hunter" && cur_gear == g,
                ));
            }
        }
        entries.push(TrayEntry::Submenu {
            key: "sub_perf",
            label: format!("{} · {perf_tag}", t("Power mode")),
            items: perf_items,
        });
    }

    if gpu_mux::is_supported() && is_item_visible("gpu") {
        let gpu = gpu_mux::read_status();
        let gpu_tag = match gpu.effective_mode.as_str() {
            "Hybrid" => "双显混合",
            "Integrated" => "仅集显",
            "Discrete" => "仅独显",
            _ => "智能",
        };
        entries.push(TrayEntry::Submenu {
            key: "sub_gpu",
            label: format!("{} · {gpu_tag}", t("Graphics")),
            items: vec![
                item("gpu_smart", "智能模式".into(), gpu.effective_mode == "Smart"),
                item(
                    "gpu_hybrid",
                    t("Dual GPU mode"),
                    gpu.effective_mode == "Hybrid",
                ),
                item(
                    "gpu_integrated",
                    t("Integrated GPU only"),
                    gpu.effective_mode == "Integrated",
                ),
                item(
                    "gpu_discrete",
                    t("Discrete GPU only"),
                    gpu.effective_mode == "Discrete",
                ),
            ],
        });
    }

    if is_item_visible("charge") {
        let (cs, ce) = crate::features::charge_limit::saved_custom_range();
        let is_custom = chg_cur.as_deref().is_some_and(|v| v.starts_with("Custom:"));
        let chg_tag = match chg_cur.as_deref() {
            Some("Home") => "家用 40–70%".into(),
            Some("Office") => "办公 70–90%".into(),
            Some("Travel") => "差旅 95–100%".into(),
            Some("Off") => "不限 100%".into(),
            Some(v) => crate::features::charge_limit::parse_custom_preset(v)
                .map(|(a, b)| format!("自定义 {a}–{b}%"))
                .unwrap_or_else(|| "未读取".into()),
            None => "未读取".into(),
        };
        entries.push(TrayEntry::Submenu {
            key: "sub_chg",
            label: format!("{} · {chg_tag}", t("Charge limit")),
            items: vec![
                item(
                    "chg_home",
                    t("Home · 40–70%"),
                    chg_cur.as_deref() == Some("Home"),
                ),
                item(
                    "chg_office",
                    t("Office · 70–90%"),
                    chg_cur.as_deref() == Some("Office"),
                ),
                item(
                    "chg_travel",
                    t("Travel · 95–100%"),
                    chg_cur.as_deref() == Some("Travel"),
                ),
                item("chg_custom", format!("自定义 · {cs}–{ce}%"), is_custom),
                item(
                    "chg_off",
                    t("Off · always 100%"),
                    chg_cur.as_deref() == Some("Off"),
                ),
                TrayEntry::Separator("sep_chg"),
                item("chg_once", t("Charge to 100% once"), chg_once),
            ],
        });
    }

    if is_item_visible("refresh_rate") {
        let mut rates = disp_state
            .info
            .as_ref()
            .map(|i| i.available_hz.clone())
            .unwrap_or_default();
        if rates.is_empty() {
            rates = vec![highest_hz, 60];
            rates.sort_unstable_by(|a, b| b.cmp(a));
            rates.dedup();
        }
        let mut disp_items: Vec<TrayEntry> = rates
            .into_iter()
            .map(|hz| {
                let hzs = hz.to_string();
                TrayEntry::Item {
                    key: format!("disp_hz_{hz}"),
                    label: tf("{0} Hz", &[&hzs]),
                    checked: !disp_state.auto_rate && cur_hz == Some(hz),
                }
            })
            .collect();
        disp_items.push(TrayEntry::Separator("sep_disp_auto"));
        disp_items.push(item(
            "disp_auto",
            t("Auto: max on charger, 60 Hz on battery"),
            disp_state.auto_rate,
        ));
        let hz_tag = cur_hz
            .map(|hz| format!("{hz} Hz"))
            .unwrap_or_else(|| "默认".into());
        entries.push(TrayEntry::Submenu {
            key: "sub_refresh",
            label: format!("屏幕刷新率 · {hz_tag}"),
            items: disp_items,
        });
    }

    if is_item_visible("black_curtain") {
        entries.push(item(
            "disp_curtain",
            "黑屏幕布".into(),
            display::is_black_curtain_active(),
        ));
    }

    if is_item_visible("keep_awake") {
        entries.push(TrayEntry::Submenu {
            key: "sub_ka",
            label: t("Keep awake"),
            items: vec![
                item("ka_off", t("Off"), !ka.active),
                item(
                    "ka_30",
                    t("30 minutes"),
                    ka.active && !ka.remote_mode && ka.chosen_minutes == Some(30),
                ),
                item(
                    "ka_60",
                    t("1 hour"),
                    ka.active && !ka.remote_mode && ka.chosen_minutes == Some(60),
                ),
                item(
                    "ka_indef",
                    t("Until turned off"),
                    ka.active && !ka.remote_mode && ka.chosen_minutes.is_none(),
                ),
                TrayEntry::Separator("sep_ka"),
                item("ka_remote", t("Remote mode"), ka.remote_mode),
            ],
        });
    }

    let pb = crate::features::popup_blocker::status_snapshot();
    if is_item_visible("popup_blocker") && (pb.enabled || pb.total_rule_count > 0 || pb.record_enabled) {
        let pb_tag = if pb.paused {
            "已暂停"
        } else if pb.enabled {
            "运行中"
        } else {
            "已关闭"
        };
        entries.push(TrayEntry::Submenu {
            key: "sub_popup",
            label: format!("弹窗拦截 · {pb_tag}"),
            items: vec![
                item("popup_toggle", "启用弹窗拦截".into(), pb.enabled),
                item("popup_pause", "暂停 1 小时".into(), pb.paused),
                TrayEntry::Separator("sep_popup"),
                item("popup_open", "管理规则与记录".into(), false),
            ],
        });
    }

    entries.push(TrayEntry::Separator("sep_bot"));
    if is_item_visible("startup") {
        entries.push(item(
            "startup",
            t("Start with Windows"),
            autostart::is_enabled(),
        ));
    }
    entries.push(item("exit", t("Exit"), false));
    entries
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn apply_win32_menu_theme(hwnd: HWND) {
    let (_, _, dark) = read_appearance();
    // PreferredAppMode: 2 = ForceDark, 3 = ForceLight
    let mode: i32 = if dark { 2 } else { 3 };
    unsafe {
        if let Ok(ux) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) {
            if let Some(p) = GetProcAddress(ux, PCSTR(135usize as *const u8)) {
                type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
                let f: SetPreferredAppModeFn = std::mem::transmute(p);
                let _ = f(mode);
            }
            if !hwnd.0.is_null() {
                if let Some(p) = GetProcAddress(ux, PCSTR(133usize as *const u8)) {
                    type AllowDarkModeForWindowFn = unsafe extern "system" fn(HWND, i32) -> i32;
                    let f: AllowDarkModeForWindowFn = std::mem::transmute(p);
                    let _ = f(hwnd, if dark { 1 } else { 0 });
                }
            }
            if let Some(p) = GetProcAddress(ux, PCSTR(136usize as *const u8)) {
                type FlushMenuThemesFn = unsafe extern "system" fn();
                let f: FlushMenuThemesFn = std::mem::transmute(p);
                f();
            }
        }
    }
}

fn populate_hmenu(hmenu: HMENU, entries: &[TrayEntry], id_to_key: &mut Vec<String>) {
    const BASE_ID: usize = 1000;
    for entry in entries {
        match entry {
            TrayEntry::Separator(_) => unsafe {
                let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
            },
            TrayEntry::Info(text) => {
                let wtxt = to_wide(text);
                unsafe {
                    let _ = AppendMenuW(
                        hmenu,
                        MF_STRING | MF_DISABLED | MF_GRAYED,
                        0,
                        PCWSTR(wtxt.as_ptr()),
                    );
                }
            }
            TrayEntry::Item {
                key,
                label,
                checked,
            } => {
                let cmd_id = BASE_ID + id_to_key.len();
                id_to_key.push(key.clone());
                let wtxt = to_wide(label);
                let flags = MF_STRING | if *checked { MF_CHECKED } else { MF_UNCHECKED };
                unsafe {
                    let _ = AppendMenuW(hmenu, flags, cmd_id, PCWSTR(wtxt.as_ptr()));
                }
            }
            TrayEntry::Submenu { label, items, .. } => {
                if let Ok(sub) = unsafe { CreatePopupMenu() } {
                    populate_hmenu(sub, items, id_to_key);
                    let wtxt = to_wide(label);
                    unsafe {
                        let _ = AppendMenuW(
                            hmenu,
                            MF_STRING | MF_POPUP,
                            sub.0 as usize,
                            PCWSTR(wtxt.as_ptr()),
                        );
                    }
                }
            }
        }
    }
}

/// Shows a native Windows 11 themed right-click tray menu at the cursor position and returns
/// the selected item's key (if any). Immediately destroys the `HMENU` after dismissal.
pub fn show_win32_context_menu(hwnd: HWND) -> Option<String> {
    apply_win32_menu_theme(hwnd);
    let entries = menu_snapshot();
    let hmenu = unsafe { CreatePopupMenu() }.ok()?;
    let mut id_to_key = Vec::new();
    populate_hmenu(hmenu, &entries, &mut id_to_key);

    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
    }
    let cmd = unsafe {
        TrackPopupMenuEx(
            hmenu,
            (TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY).0,
            pt.x,
            pt.y,
            hwnd,
            None,
        )
    };
    unsafe {
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(hmenu);
    }
    let idx = cmd.0;
    if idx >= 1000 {
        id_to_key.get((idx - 1000) as usize).cloned()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn collect_keys<'a>(items: &'a [TrayEntry], seen: &mut HashSet<&'a str>) {
        for entry in items {
            match entry {
                TrayEntry::Info(_) => {}
                TrayEntry::Item { key, .. } => {
                    assert!(seen.insert(key.as_str()), "duplicate menu key: {key}");
                }
                TrayEntry::Separator(key) => {
                    assert!(seen.insert(*key), "duplicate menu separator: {key}");
                }
                TrayEntry::Submenu { key, items, .. } => {
                    assert!(seen.insert(*key), "duplicate menu submenu key: {key}");
                    collect_keys(items, seen);
                }
            }
        }
    }

    #[test]
    fn menu_has_essential_actions_while_waiting_for_hardware() {
        let entries = menu_snapshot();
        let mut keys = HashSet::new();
        collect_keys(&entries, &mut keys);
        assert!(keys.contains("settings") && keys.contains("exit") && keys.contains("ram_trim"));
    }

    #[test]
    fn reactor_menu_entries_have_unique_keys_and_stay_compact() {
        let entries = collect_entries(&sensors::SensorSnapshot::default());
        let mut keys = HashSet::new();
        collect_keys(&entries, &mut keys);
        assert!(entries.len() <= 20, "tray menu should stay concise: {}", entries.len());
        assert!(keys.contains("settings"));
        assert!(keys.contains("ram_trim"));
        assert!(keys.contains("disp_curtain"));
        assert!(keys.contains("exit"));
    }
}
