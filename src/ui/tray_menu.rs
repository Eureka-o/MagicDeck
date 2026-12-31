use crate::features::{
    charge_limit, display, gpu_mux, keep_awake, performance_mode, popup_blocker,
};
use crate::i18n::{t, tf};
use crate::maintenance::autostart;
use crate::native::{registry, win32};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::core::{w, PCSTR, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, SetForegroundWindow, TrackPopupMenuEx,
    HMENU, MF_CHECKED, MF_DISABLED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON,
};

#[derive(Debug, Clone, PartialEq, Eq)]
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

const TRAY_MAIN_KEY: &str = "App.TrayMain";
const TRAY_MORE_KEY: &str = "App.TrayMore";
const TRAY_HIDDEN_KEY: &str = "App.TrayHidden";
const TRAY_LAYOUT_V2_KEY: &str = "App.TrayLayoutV2";

pub const ALL_CONFIGURABLE_IDS: &[&str] = &[
    "performance",
    "charge",
    "gpu",
    "refresh_rate",
    "black_curtain",
    "keep_awake",
    "popup_blocker",
    "startup",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayPlacement {
    Main,
    More,
    Hidden,
}

fn read_id_list(key: &str) -> Option<Vec<String>> {
    registry::read_hkcu_string(registry::H_SUPER_KEY, key).map(|raw| {
        raw.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    })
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

pub fn default_item_placement(id: &str) -> TrayPlacement {
    match id {
        "performance" | "charge" => TrayPlacement::Main,
        "refresh_rate" | "keep_awake" | "popup_blocker" => TrayPlacement::More,
        "gpu" | "black_curtain" | "startup" => TrayPlacement::Hidden,
        _ => TrayPlacement::More,
    }
}

/// Pure resolver used for unit tests and live lookups. Hidden always wins over More/Main.
fn resolve_placement(
    id: &str,
    main: Option<&[String]>,
    more: Option<&[String]>,
    hidden: Option<&[String]>,
    layout_v2: bool,
) -> TrayPlacement {
    if hidden.is_some_and(|list| list.iter().any(|s| s == id)) {
        return TrayPlacement::Hidden;
    }
    if more.is_some_and(|list| list.iter().any(|s| s == id)) {
        return TrayPlacement::More;
    }
    if main.is_some_and(|list| list.iter().any(|s| s == id)) {
        return TrayPlacement::Main;
    }
    // Preserve legacy upgrades that actually configured at least one current ID,
    // but do not dump every item onto Main when only obsolete legacy IDs exist.
    let has_known = |list: Option<&[String]>| {
        list.is_some_and(|items| {
            items
                .iter()
                .any(|s| ALL_CONFIGURABLE_IDS.contains(&s.as_str()))
        })
    };
    if !layout_v2 && (has_known(hidden) || has_known(more)) {
        return TrayPlacement::Main;
    }
    default_item_placement(id)
}

pub fn item_placement(id: &str) -> TrayPlacement {
    let main = read_id_list(TRAY_MAIN_KEY);
    let more = read_id_list(TRAY_MORE_KEY);
    let hidden = read_id_list(TRAY_HIDDEN_KEY);
    let v2 = registry::read_hkcu_dword(registry::H_SUPER_KEY, TRAY_LAYOUT_V2_KEY).unwrap_or(0) == 1;
    resolve_placement(id, main.as_deref(), more.as_deref(), hidden.as_deref(), v2)
}

pub fn set_item_placement(id: &str, placement: TrayPlacement) {
    let mut main = read_id_list(TRAY_MAIN_KEY).unwrap_or_default();
    let mut more = read_id_list(TRAY_MORE_KEY).unwrap_or_default();
    let mut hidden = read_id_list(TRAY_HIDDEN_KEY).unwrap_or_default();
    let v2 = registry::read_hkcu_dword(registry::H_SUPER_KEY, TRAY_LAYOUT_V2_KEY).unwrap_or(0) == 1;
    if !v2 {
        // Materialize current effective positions before mutating so upgrade choices stay intact.
        for known in ALL_CONFIGURABLE_IDS {
            let eff = resolve_placement(known, Some(&main), Some(&more), Some(&hidden), false);
            main.retain(|s| s != known);
            more.retain(|s| s != known);
            hidden.retain(|s| s != known);
            match eff {
                TrayPlacement::Main => main.push((*known).to_string()),
                TrayPlacement::More => more.push((*known).to_string()),
                TrayPlacement::Hidden => hidden.push((*known).to_string()),
            }
        }
    }
    main.retain(|s| s != id);
    more.retain(|s| s != id);
    hidden.retain(|s| s != id);
    match placement {
        TrayPlacement::Main => main.push(id.to_string()),
        TrayPlacement::More => more.push(id.to_string()),
        TrayPlacement::Hidden => hidden.push(id.to_string()),
    }
    write_id_list(TRAY_MAIN_KEY, &main);
    write_id_list(TRAY_MORE_KEY, &more);
    write_id_list(TRAY_HIDDEN_KEY, &hidden);
    let _ = registry::write_hkcu_dword(registry::H_SUPER_KEY, TRAY_LAYOUT_V2_KEY, Some(1));
    mark_dirty();
}

/// Applies the Beta 5 compact layout without dropping any unknown IDs saved by older builds.
pub fn apply_compact_layout() {
    let mut main: Vec<String> = Vec::new();
    let mut more: Vec<String> = Vec::new();
    let mut hidden: Vec<String> = Vec::new();
    let old_main = read_id_list(TRAY_MAIN_KEY).unwrap_or_default();
    let old_more = read_id_list(TRAY_MORE_KEY).unwrap_or_default();
    let old_hidden = read_id_list(TRAY_HIDDEN_KEY).unwrap_or_default();
    for id in ALL_CONFIGURABLE_IDS {
        match default_item_placement(id) {
            TrayPlacement::Main => main.push((*id).to_string()),
            TrayPlacement::More => more.push((*id).to_string()),
            TrayPlacement::Hidden => hidden.push((*id).to_string()),
        }
    }
    // Preserve unknown IDs in their previous lists (hidden wins).
    for id in old_hidden {
        if !ALL_CONFIGURABLE_IDS.contains(&id.as_str()) && !hidden.contains(&id) {
            hidden.push(id);
        }
    }
    for id in old_more {
        if !ALL_CONFIGURABLE_IDS.contains(&id.as_str())
            && !hidden.contains(&id)
            && !more.contains(&id)
        {
            more.push(id);
        }
    }
    for id in old_main {
        if !ALL_CONFIGURABLE_IDS.contains(&id.as_str())
            && !hidden.contains(&id)
            && !more.contains(&id)
            && !main.contains(&id)
        {
            main.push(id);
        }
    }
    write_id_list(TRAY_MAIN_KEY, &main);
    write_id_list(TRAY_MORE_KEY, &more);
    write_id_list(TRAY_HIDDEN_KEY, &hidden);
    let _ = registry::write_hkcu_dword(registry::H_SUPER_KEY, TRAY_LAYOUT_V2_KEY, Some(1));
    mark_dirty();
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

static MENU: std::sync::Mutex<(u64, Vec<TrayEntry>)> = std::sync::Mutex::new((0, Vec::new()));
static MENU_DIRTY_GEN: AtomicU64 = AtomicU64::new(1);
static MENU_BUILT_GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default)]
struct RefreshRateMenuState {
    info: Option<win32::DisplayInfo>,
    auto_rate: bool,
}

fn read_refresh_rate_menu_state() -> RefreshRateMenuState {
    RefreshRateMenuState {
        info: win32::get_built_in_display_info(),
        auto_rate: registry::read_hkcu_flag(registry::H_SUPER_KEY, "Display.AutoRate")
            .unwrap_or(false),
    }
}

pub fn mark_dirty() {
    MENU_DIRTY_GEN.fetch_add(1, Ordering::AcqRel);
}

pub fn is_dirty() -> bool {
    MENU_DIRTY_GEN.load(Ordering::Acquire) != MENU_BUILT_GEN.load(Ordering::Acquire)
}

/// Rebuilds the cached menu entries from already-available state (no WMI/EC/history reads).
/// Uses monotonic dirty generations so concurrent `mark_dirty()` calls during a rebuild are
/// never lost and older rebuilds cannot overwrite newer snapshots.
pub fn refresh_entries() {
    let target_gen = MENU_DIRTY_GEN.load(Ordering::Acquire);
    let entries = collect_entries();
    let mut guard = MENU.lock().unwrap_or_else(|e| e.into_inner());
    if target_gen >= guard.0 {
        guard.0 = target_gen;
        guard.1 = entries;
        MENU_BUILT_GEN.store(target_gen, Ordering::Release);
    }
}

pub fn menu_snapshot() -> Vec<TrayEntry> {
    let entries = MENU.lock().unwrap_or_else(|e| e.into_inner());
    if !entries.1.is_empty() {
        return entries.1.clone();
    }
    minimal_menu()
}

/// Syncs Windows 11 native dark/light theme for Classic Win32 `TrackPopupMenuEx` menus
/// via `uxtheme.dll` ordinals 135 (`SetPreferredAppMode`) and 136 (`FlushMenuThemes`).
pub fn sync_classic_menu_theme() {
    type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
    type FlushMenuThemesFn = unsafe extern "system" fn();

    let mode = match registry::read_hkcu_string(registry::H_SUPER_KEY, "App.Theme").as_deref() {
        Some("dark") => 2,  // PreferredAppMode::ForceDark
        Some("light") => 3, // PreferredAppMode::ForceLight
        _ => 1,             // PreferredAppMode::AllowDark (follow system)
    };
    unsafe {
        let Ok(hmod) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return;
        };
        let lib = win32::LibGuard(hmod);
        if let Some(p) = GetProcAddress(lib.as_raw(), PCSTR(135usize as *const u8)) {
            let set_mode: SetPreferredAppModeFn = std::mem::transmute(p);
            let _ = set_mode(mode);
        }
        if let Some(p) = GetProcAddress(lib.as_raw(), PCSTR(136usize as *const u8)) {
            let flush: FlushMenuThemesFn = std::mem::transmute(p);
            flush();
        }
    }
}

pub fn minimal_menu() -> Vec<TrayEntry> {
    let item = |key: &str, label: &str| TrayEntry::Item {
        key: key.to_owned(),
        label: label.to_owned(),
        checked: false,
    };
    vec![
        item("settings", "打开主界面"),
        item("ram_trim", "一键整理内存"),
        TrayEntry::Separator("sep_bot"),
        item("exit", &t("Exit")),
    ]
}

fn compact_separators(items: Vec<TrayEntry>) -> Vec<TrayEntry> {
    let mut out = Vec::with_capacity(items.len());
    for entry in items {
        let cleaned = match entry {
            TrayEntry::Submenu { key, label, items } => {
                let inner = compact_separators(items);
                if inner.is_empty() {
                    continue;
                }
                TrayEntry::Submenu {
                    key,
                    label,
                    items: inner,
                }
            }
            TrayEntry::Separator(_) => {
                if out.is_empty() || matches!(out.last(), Some(TrayEntry::Separator(_))) {
                    continue;
                }
                entry
            }
            other => other,
        };
        out.push(cleaned);
    }
    while matches!(out.last(), Some(TrayEntry::Separator(_))) {
        out.pop();
    }
    out
}

fn build_item_entry(
    id: &str,
    perf_cur: &str,
    cur_gear: u8,
    chg_sel: Option<&str>,
    custom_profiles: &[charge_limit::CustomChargeProfile],
    chg_once: bool,
    disp_state: &RefreshRateMenuState,
    ka: &keep_awake::KeepAwakeState,
    popup_summary: popup_blocker::PopupBehaviorStatus,
) -> Option<TrayEntry> {
    let item = |key: &str, label: String, checked: bool| TrayEntry::Item {
        key: key.to_string(),
        label,
        checked,
    };
    match id {
        "performance" => {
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
            Some(TrayEntry::Submenu {
                key: "sub_perf",
                label: t("Power mode"),
                items: perf_items,
            })
        }
        "charge" => {
            let mut chg_items = vec![
                item("chg_home", t("Home · 40–70%"), !chg_once && chg_sel == Some("Home")),
                item("chg_office", t("Office · 70–90%"), !chg_once && chg_sel == Some("Office")),
                item("chg_travel", t("Travel · 95–100%"), !chg_once && chg_sel == Some("Travel")),
            ];
            for p in custom_profiles {
                let key = if p.id == charge_limit::CUSTOM_PROFILE_ID {
                    "chg_custom".to_string()
                } else {
                    format!("chg_custom:{}", p.id)
                };
                chg_items.push(item(
                    &key,
                    format!("{} · {}–{}%", p.name, p.start, p.end),
                    !chg_once && chg_sel == Some(p.id.as_str()),
                ));
            }
            chg_items.push(item(
                "chg_off",
                t("Off · always 100%"),
                !chg_once && chg_sel == Some("Off"),
            ));
            chg_items.push(TrayEntry::Separator("sep_chg"));
            chg_items.push(item("chg_once", t("Charge to 100% once"), chg_once));
            Some(TrayEntry::Submenu {
                key: "sub_chg",
                label: t("Charge limit"),
                items: chg_items,
            })
        }
        "gpu" if gpu_mux::is_supported() => {
            let gpu = gpu_mux::read_status();
            Some(TrayEntry::Submenu {
                key: "sub_gpu",
                label: t("Graphics"),
                items: vec![
                    item("gpu_smart", "智能模式".into(), gpu.effective_mode == "Smart"),
                    item("gpu_hybrid", t("Dual GPU mode"), gpu.effective_mode == "Hybrid"),
                    item("gpu_integrated", t("Integrated GPU only"), gpu.effective_mode == "Integrated"),
                    item("gpu_discrete", t("Discrete GPU only"), gpu.effective_mode == "Discrete"),
                ],
            })
        }
        "refresh_rate" => {
            let highest_hz = disp_state.info.as_ref().map(|i| i.highest_hz).unwrap_or(120);
            let cur_hz = disp_state.info.as_ref().and_then(|i| i.current_hz);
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
            Some(TrayEntry::Submenu {
                key: "sub_refresh",
                label: "屏幕刷新率".into(),
                items: disp_items,
            })
        }
        "black_curtain" => Some(item(
            "disp_curtain",
            "黑屏幕布".into(),
            display::is_black_curtain_active(),
        )),
        "keep_awake" => Some(TrayEntry::Submenu {
            key: "sub_ka",
            label: t("Keep awake"),
            items: vec![
                item("ka_off", t("Off"), !ka.active),
                item("ka_30", t("30 minutes"), ka.active && !ka.remote_mode && ka.chosen_minutes == Some(30)),
                item("ka_60", t("1 hour"), ka.active && !ka.remote_mode && ka.chosen_minutes == Some(60)),
                item("ka_indef", t("Until turned off"), ka.active && !ka.remote_mode && ka.chosen_minutes.is_none()),
                TrayEntry::Separator("sep_ka"),
                item("ka_remote", t("Remote mode"), ka.remote_mode),
            ],
        }),
        "popup_blocker" => {
            let mut pb_items = vec![
                item("popup_pick", "选取弹窗".into(), false),
                item("popup_open", "管理规则与记录".into(), false),
            ];
            if popup_summary.enabled && popup_summary.actionable_rule_count > 0 {
                let pause_lbl = if popup_summary.paused {
                    "立即恢复"
                } else {
                    "暂停 1 小时"
                };
                pb_items.push(item("popup_pause", pause_lbl.into(), false));
            }
            Some(TrayEntry::Submenu {
                key: "sub_popup",
                label: "弹窗拦截".into(),
                items: pb_items,
            })
        }
        "startup" => Some(item("startup", t("Start with Windows"), autostart::is_enabled())),
        _ => None,
    }
}

fn collect_entries() -> Vec<TrayEntry> {
    let cfg_main = read_id_list(TRAY_MAIN_KEY);
    let cfg_more = read_id_list(TRAY_MORE_KEY);
    let cfg_hidden = read_id_list(TRAY_HIDDEN_KEY);
    let cfg_v2 =
        registry::read_hkcu_dword(registry::H_SUPER_KEY, TRAY_LAYOUT_V2_KEY).unwrap_or(0) == 1;
    let placement_of = |id: &str| {
        resolve_placement(
            id,
            cfg_main.as_deref(),
            cfg_more.as_deref(),
            cfg_hidden.as_deref(),
            cfg_v2,
        )
    };
    let is_shown = |id: &str| placement_of(id) != TrayPlacement::Hidden;

    let (perf_cur, cur_gear) = if is_shown("performance") {
        (
            performance_mode::current_stored_state(),
            performance_mode::current_hunter_gear().clamp(1, 5),
        )
    } else {
        (String::new(), 1)
    };
    let (custom_profiles, chg_sel, chg_once) = if is_shown("charge") {
        (
            charge_limit::list_custom_profiles(),
            charge_limit::selected_profile_id(),
            registry::read_hkcu_flag(registry::H_SUPER_KEY, "Charge.Once").unwrap_or(false),
        )
    } else {
        (Vec::new(), None, false)
    };
    let disp_state = if is_shown("refresh_rate") {
        read_refresh_rate_menu_state()
    } else {
        RefreshRateMenuState::default()
    };
    let ka = if is_shown("keep_awake") {
        keep_awake::snapshot()
    } else {
        keep_awake::KeepAwakeState {
            active: false,
            until_iso: None,
            chosen_minutes: None,
            keep_screen_on: false,
            keep_apps_active: false,
            remote_mode: false,
        }
    };
    let popup_summary = if is_shown("popup_blocker") {
        popup_blocker::cached_behavior_status()
    } else {
        popup_blocker::PopupBehaviorStatus::default()
    };
    let elevated = win32::is_elevated();

    let mut entries = Vec::new();
    entries.push(TrayEntry::Item {
        key: "settings".to_string(),
        label: "打开主界面".to_string(),
        checked: false,
    });

    let mut more_items = Vec::new();
    for id in ALL_CONFIGURABLE_IDS {
        let placement = placement_of(id);
        if placement == TrayPlacement::Hidden {
            continue;
        }
        if matches!(*id, "performance" | "charge" | "gpu" | "black_curtain" | "startup") {
            if let Some(entry) = build_item_entry(
                id,
                &perf_cur,
                cur_gear,
                chg_sel.as_deref(),
                &custom_profiles,
                chg_once,
                &disp_state,
                &ka,
                popup_summary,
            ) {
                match placement {
                    TrayPlacement::Main => entries.push(entry),
                    TrayPlacement::More => more_items.push(entry),
                    TrayPlacement::Hidden => {}
                }
            }
        }
    }

    entries.push(TrayEntry::Item {
        key: "ram_trim".to_string(),
        label: "一键整理内存".to_string(),
        checked: false,
    });

    for id in ["refresh_rate", "keep_awake", "popup_blocker"] {
        let placement = placement_of(id);
        if placement == TrayPlacement::Hidden {
            continue;
        }
        if let Some(entry) = build_item_entry(
            id,
            &perf_cur,
            cur_gear,
            chg_sel.as_deref(),
            &custom_profiles,
            chg_once,
            &disp_state,
            &ka,
            popup_summary,
        ) {
            match placement {
                TrayPlacement::Main => {
                    let insert_at = entries.len().saturating_sub(1);
                    entries.insert(insert_at, entry);
                }
                TrayPlacement::More => more_items.push(entry),
                TrayPlacement::Hidden => {}
            }
        }
    }

    if !elevated {
        more_items.push(TrayEntry::Separator("sep_admin"));
        more_items.push(TrayEntry::Item {
            key: "admin".to_string(),
            label: t("Restart with admin rights"),
            checked: false,
        });
    }

    let more_items = compact_separators(more_items);
    if !more_items.is_empty() {
        entries.push(TrayEntry::Submenu {
            key: "sub_more",
            label: "更多".to_string(),
            items: more_items,
        });
    }

    entries.push(TrayEntry::Separator("sep_bot"));
    entries.push(TrayEntry::Item {
        key: "exit".to_string(),
        label: t("Exit"),
        checked: false,
    });

    compact_separators(entries)
}

#[cfg(feature = "ui-winui")]
fn convert_entries_recursive(
    entries: &[TrayEntry],
    info_seq: &mut usize,
) -> Vec<windows_reactor::MenuItem> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            TrayEntry::Info(text) => {
                *info_seq += 1;
                out.push(windows_reactor::MenuItem::disabled(
                    format!("info_{info_seq}"),
                    text.clone(),
                ));
            }
            TrayEntry::Item {
                key,
                label,
                checked,
            } => {
                let text = if *checked {
                    format!("✓ {label}")
                } else {
                    label.clone()
                };
                out.push(windows_reactor::MenuItem::item(key.clone(), text));
            }
            TrayEntry::Separator(key) => {
                out.push(windows_reactor::MenuItem::separator(*key));
            }
            TrayEntry::Submenu { key, label, items } => {
                let children = convert_entries_recursive(items, info_seq);
                if !children.is_empty() {
                    out.push(windows_reactor::MenuItem::submenu(*key, label.clone(), children));
                }
            }
        }
    }
    out
}

#[cfg(feature = "ui-winui")]
pub fn to_reactor_menu_items(entries: &[TrayEntry]) -> Vec<windows_reactor::MenuItem> {
    let mut seq = 0usize;
    convert_entries_recursive(&compact_separators(entries.to_vec()), &mut seq)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

unsafe fn populate_hmenu(
    menu: HMENU,
    entries: &[TrayEntry],
    next_id: &mut usize,
    key_map: &mut HashMap<usize, String>,
    owned_submenus: &mut Vec<HMENU>,
) {
    for entry in entries {
        match entry {
            TrayEntry::Separator(_) => {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
            TrayEntry::Info(text) => {
                let w = wide(text);
                let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED | MF_DISABLED, 0, PCWSTR(w.as_ptr()));
            }
            TrayEntry::Item {
                key,
                label,
                checked,
            } => {
                let id = *next_id;
                *next_id += 1;
                key_map.insert(id, key.clone());
                let flags = if *checked {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let w = wide(label);
                let _ = AppendMenuW(menu, flags, id, PCWSTR(w.as_ptr()));
            }
            TrayEntry::Submenu { label, items, .. } => {
                if items.is_empty() {
                    continue;
                }
                let Ok(sub) = CreatePopupMenu() else {
                    continue;
                };
                populate_hmenu(sub, items, next_id, key_map, owned_submenus);
                let w = wide(label);
                if AppendMenuW(menu, MF_POPUP, sub.0 as usize, PCWSTR(w.as_ptr())).is_ok() {
                    owned_submenus.push(sub);
                } else {
                    let _ = DestroyMenu(sub);
                }
            }
        }
    }
}

/// Classic Win32 compatibility menu using `TrackPopupMenuEx` from the exact same `TrayEntry` tree.
pub fn show_classic_context_menu(owner_hwnd: HWND) -> Option<String> {
    let entries = compact_separators(menu_snapshot());
    if entries.is_empty() {
        return None;
    }
    let Ok(root) = (unsafe { CreatePopupMenu() }) else {
        return None;
    };
    let mut next_id = 1usize;
    let mut key_map = HashMap::new();
    let mut owned_submenus = Vec::new();
    let chosen = unsafe {
        populate_hmenu(root, &entries, &mut next_id, &mut key_map, &mut owned_submenus);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(owner_hwnd);
        let cmd = TrackPopupMenuEx(
            root,
            (TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON).0,
            pt.x,
            pt.y,
            owner_hwnd,
            None,
        );
        let _ = DestroyMenu(root);
        let id = cmd.0 as usize;
        if id > 0 {
            key_map.remove(&id)
        } else {
            None
        }
    };
    let _ = owned_submenus;
    chosen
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
        let entries = minimal_menu();
        let mut keys = HashSet::new();
        collect_keys(&entries, &mut keys);
        assert!(keys.contains("settings"));
        assert!(keys.contains("ram_trim"));
        assert!(keys.contains("exit"));
        assert!(!entries.iter().any(|e| matches!(e, TrayEntry::Info(_))));
    }

    #[test]
    fn placement_honors_hidden_priority_and_legacy_upgrades() {
        let hidden = vec!["charge".to_string(), "legacy_unknown".to_string()];
        let more = vec!["charge".to_string(), "keep_awake".to_string()];
        assert_eq!(
            resolve_placement("charge", None, Some(&more), Some(&hidden), false),
            TrayPlacement::Hidden
        );
        assert_eq!(
            resolve_placement("keep_awake", None, Some(&more), Some(&hidden), false),
            TrayPlacement::More
        );
        // Upgraded user without TrayMain keeps unconfigured items on Main.
        assert_eq!(
            resolve_placement("gpu", None, Some(&more), Some(&hidden), false),
            TrayPlacement::Main
        );
        // Fresh install uses compact defaults.
        assert_eq!(resolve_placement("performance", None, None, None, false), TrayPlacement::Main);
        assert_eq!(resolve_placement("charge", None, None, None, false), TrayPlacement::Main);
        assert_eq!(resolve_placement("refresh_rate", None, None, None, false), TrayPlacement::More);
        assert_eq!(resolve_placement("keep_awake", None, None, None, false), TrayPlacement::More);
        assert_eq!(resolve_placement("popup_blocker", None, None, None, false), TrayPlacement::More);
        assert_eq!(resolve_placement("gpu", None, None, None, false), TrayPlacement::Hidden);
        assert_eq!(resolve_placement("black_curtain", None, None, None, false), TrayPlacement::Hidden);
        assert_eq!(resolve_placement("startup", None, None, None, false), TrayPlacement::Hidden);
        // Obsolete Beta 4 hidden IDs alone must not dump all current submenus onto Main.
        let legacy_only: Vec<String> = [
            "display",
            "shadow_boost",
            "external_only",
            "keyboard",
            "fn",
            "sound",
            "drivers",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(
            resolve_placement("performance", None, None, Some(&legacy_only), false),
            TrayPlacement::Main
        );
        assert_eq!(
            resolve_placement("refresh_rate", None, None, Some(&legacy_only), false),
            TrayPlacement::More
        );
        assert_eq!(
            resolve_placement("gpu", None, None, Some(&legacy_only), false),
            TrayPlacement::Hidden
        );
        assert_eq!(
            resolve_placement("startup", None, None, Some(&legacy_only), false),
            TrayPlacement::Hidden
        );
    }

    #[test]
    fn compact_separators_removes_duplicates_edges_and_empty_submenus() {
        let raw = vec![
            TrayEntry::Separator("s1"),
            TrayEntry::Submenu {
                key: "empty",
                label: "Empty".into(),
                items: vec![TrayEntry::Separator("s2")],
            },
            TrayEntry::Item {
                key: "a".into(),
                label: "A".into(),
                checked: false,
            },
            TrayEntry::Separator("s3"),
            TrayEntry::Separator("s4"),
            TrayEntry::Item {
                key: "b".into(),
                label: "B".into(),
                checked: false,
            },
            TrayEntry::Separator("s5"),
        ];
        let out = compact_separators(raw);
        assert_eq!(out.len(), 3);
        assert!(matches!(&out[0], TrayEntry::Item { key, .. } if key == "a"));
        assert!(matches!(&out[1], TrayEntry::Separator("s3")));
        assert!(matches!(&out[2], TrayEntry::Item { key, .. } if key == "b"));
    }

    #[test]
    fn popup_submenu_omits_pause_without_actionable_rules() {
        let disp = RefreshRateMenuState::default();
        let ka = keep_awake::KeepAwakeState {
            active: false,
            until_iso: None,
            chosen_minutes: None,
            keep_screen_on: false,
            keep_apps_active: false,
            remote_mode: false,
        };
        let entry_zero = build_item_entry(
            "popup_blocker",
            "Smart",
            1,
            Some("Home"),
            &[],
            false,
            &disp,
            &ka,
            popup_blocker::PopupBehaviorStatus {
                actionable_rule_count: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let TrayEntry::Submenu { items, .. } = entry_zero else {
            panic!("expected submenu");
        };
        assert!(!items.iter().any(|e| matches!(e, TrayEntry::Item { key, .. } if key == "popup_pause")));
        assert!(items.iter().any(|e| matches!(e, TrayEntry::Item { key, .. } if key == "popup_pick")));
        assert!(items.iter().any(|e| matches!(e, TrayEntry::Item { key, .. } if key == "popup_open")));

        let entry_active = build_item_entry(
            "popup_blocker",
            "Smart",
            1,
            Some("Home"),
            &[],
            false,
            &disp,
            &ka,
            popup_blocker::PopupBehaviorStatus {
                enabled: true,
                paused: true,
                actionable_rule_count: 2,
                ..Default::default()
            },
        )
        .unwrap();
        let TrayEntry::Submenu { items, .. } = entry_active else {
            panic!("expected submenu");
        };
        assert!(items.iter().any(|e| matches!(e, TrayEntry::Item { key, label, .. } if key == "popup_pause" && label == "立即恢复")));

        let entry_disabled = build_item_entry(
            "popup_blocker",
            "Smart",
            1,
            Some("Home"),
            &[],
            false,
            &disp,
            &ka,
            popup_blocker::PopupBehaviorStatus {
                enabled: false,
                actionable_rule_count: 2,
                ..Default::default()
            },
        )
        .unwrap();
        let TrayEntry::Submenu { items, .. } = entry_disabled else {
            panic!("expected submenu");
        };
        assert!(!items.iter().any(|e| matches!(e, TrayEntry::Item { key, .. } if key == "popup_pause")));
    }

    #[test]
    fn charge_submenu_shows_named_custom_profile_only_when_saved() {
        let disp = RefreshRateMenuState::default();
        let ka = keep_awake::KeepAwakeState {
            active: false,
            until_iso: None,
            chosen_minutes: None,
            keep_screen_on: false,
            keep_apps_active: false,
            remote_mode: false,
        };
        let pb = popup_blocker::PopupBehaviorStatus::default();
        let no_custom = build_item_entry("charge", "Smart", 1, Some("Home"), &[], false, &disp, &ka, pb).unwrap();
        let TrayEntry::Submenu { items, .. } = no_custom else { panic!() };
        assert!(!items.iter().any(|e| matches!(e, TrayEntry::Item { key, .. } if key == "chg_custom")));

        let profile = charge_limit::CustomChargeProfile {
            id: "custom_1".into(),
            name: "工位常插电".into(),
            start: 50,
            end: 80,
        };
        let with_custom = build_item_entry("charge", "Smart", 1, Some("custom_1"), &[profile], false, &disp, &ka, pb).unwrap();
        let TrayEntry::Submenu { items, .. } = with_custom else { panic!() };
        assert!(items.iter().any(|e| matches!(e, TrayEntry::Item { key, label, checked } if key == "chg_custom" && label.contains("工位常插电") && *checked)));
    }

    #[test]
    fn dirty_generation_remains_dirty_when_marked_during_build() {
        mark_dirty();
        let captured = MENU_DIRTY_GEN.load(Ordering::Acquire);
        mark_dirty();
        assert!(MENU_DIRTY_GEN.load(Ordering::Acquire) > captured);
        MENU_BUILT_GEN.store(captured, Ordering::Release);
        assert!(is_dirty());
    }
}
