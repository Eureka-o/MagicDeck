use super::*;

pub fn scan_recycle_bin() -> RecycleBinReport {
    use windows::{
        core::PCWSTR,
        Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO},
    };

    let mut report = RecycleBinReport::default();
    for root in fixed_drive_roots() {
        let mut info = SHQUERYRBINFO {
            cbSize: size_of::<SHQUERYRBINFO>() as u32,
            ..Default::default()
        };
        let name = wide(&root.to_string_lossy());
        if unsafe { SHQueryRecycleBinW(PCWSTR(name.as_ptr()), &mut info) }.is_err() {
            continue;
        }
        let count = info.i64NumItems.max(0) as u64;
        let bytes = info.i64Size.max(0) as u64;
        if count > 0 || bytes > 0 {
            report.drives.push(root.to_string_lossy().to_string());
            report.total_items = report.total_items.saturating_add(count);
            report.total_bytes = report.total_bytes.saturating_add(bytes);
            report.per_drive.push(format!(
                "{} {count} 项 ({})",
                root.display(),
                format_scan_size(bytes)
            ));
        }
    }
    report
}

pub(super) fn push_dism_rule(
    items: &mut Vec<CleanItemReport>,
    seen: &mut HashSet<FileStamp>,
    id: &str,
    category: &str,
    title: &str,
    description: &str,
    requires_admin: bool,
    locked_by: Option<String>,
    side_effect_note: &str,
    checked_by_default: bool,
    action_hint: &str,
    mut status_text: String,
    repair_suggested: bool,
    mut stats: WalkStats,
    paths: Vec<PathBuf>,
    strategy: CleanStrategy,
    on_rule_done: &mut impl FnMut(&CleanItemReport),
) {
    // Finalize totals and preview samples from exactly the files we can execute.
    let regular = matches!(strategy, CleanStrategy::RecyclePaths { .. });
    let mut files = Vec::with_capacity(paths.len());
    if regular {
        stats = WalkStats::default();
    }
    for path in paths {
        let Some((stamp, links)) = file_stamp(&path) else {
            continue;
        };
        if links != 1 {
            stats.hardlink_skipped_bytes = stats.hardlink_skipped_bytes.saturating_add(stamp.size);
            continue;
        }
        if stamp.index != 0 && !seen.insert(stamp) {
            continue;
        }
        if regular {
            stats.file_count += 1;
            stats.reclaimable_bytes = stats.reclaimable_bytes.saturating_add(stamp.size);
            stats.record_sample(stamp.size, &path);
        }
        files.push(ScannedFile { path, stamp });
    }
    if regular && (stats.file_count > 0 || status_text.ends_with('B')) {
        status_text = format_scan_size(stats.reclaimable_bytes);
    }
    stats.finalize_samples();
    let can_run = match &strategy {
        CleanStrategy::DismComponentCleanup { recommended } => *recommended && !repair_suggested,
        CleanStrategy::EmptyRecycleBin { .. } => {
            stats.file_count > 0 || stats.reclaimable_bytes > 0
        }
        CleanStrategy::DeletePnpDrivers { oem_infs } => !oem_infs.is_empty(),
        CleanStrategy::SqliteVacuum | CleanStrategy::RecyclePaths { .. } => !files.is_empty(),
    };
    let target = can_run.then(|| {
        Arc::new(ScannedRuleTargets {
            id: id.to_string(),
            title: title.to_string(),
            requires_admin,
            files,
            strategy,
        })
    });
    let report = CleanItemReport {
        id: id.to_string(),
        category: category.to_string(),
        title: title.to_string(),
        risk_tier: String::new(),
        requires_admin,
        reclaimable_bytes: stats.reclaimable_bytes,
        hardlink_skipped_bytes: stats.hardlink_skipped_bytes,
        file_count: stats.file_count,
        locked_by,
        side_effect_note: side_effect_note.to_string(),
        checked_by_default: CATALOG_SPECS
            .iter()
            .find(|s| s.0 == id)
            .map_or(checked_by_default, |s| s.5),
        action_hint: action_hint.to_string(),
        sample_paths: stats.sample_paths,
        status_text,
        description: description.to_string(),
        scanned: true,
        target,
        repair_suggested,
    };
    on_rule_done(&report);
    items.push(report);
}

pub(super) fn format_scan_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub(super) type RuleSpec = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    bool,
    bool,
);

pub(super) const EXTRA_CACHE_SPECS: &[RuleSpec] = &[
    ("firefox_cache", "浏览器与应用", "Firefox 网页缓存", "扫描本地 Firefox 各配置中的 cache2 目录。", "保留书签、密码、历史与离线站点数据。", true, false),
    ("thunderbird_cache", "浏览器与应用", "Thunderbird 网页缓存", "扫描本地邮件客户端的网页资源缓存。", "仅处理 cache2，保留邮箱、附件和账户配置。", true, false),
    ("opera_cache", "浏览器与应用", "Opera 与 Opera GX", "扫描稳定版及 GX 的网页、代码和图形缓存。", "保留站点数据与浏览器配置。", true, false),
    ("chat_cache", "浏览器与应用", "Discord、Slack 与 Teams", "扫描桌面客户端的静态资源、代码和图形缓存。", "保留聊天库、下载、登录态与本地存储。", true, false),
    ("epic_cache", "浏览器与应用", "Epic 启动器网页缓存", "扫描启动器 webcache 中的网页、代码和图形缓存。", "保留游戏文件、存档和安装清单。", false, false),
    ("browser_crash", "浏览器与应用", "浏览器崩溃报告", "扫描 Chrome、Edge 和 Brave 一周前的 Crashpad 转储。", "仅处理 .dmp 文件，排查浏览器崩溃时请保留。", false, false),
    ("dev_cargo", "开发工具", "Rust Cargo 下载归档", "扫描本地 registry/cache 下超过 30 天的 .crate 压缩包。", "保留源码、索引和工具。离线构建可能需要这些归档。", false, false),
    ("dev_gradle", "开发工具", "Gradle 构建缓存", "扫描 build-cache-1 下超过 30 天的哈希命名构建产物。", "保留依赖仓库、包装器和锁文件，首次构建可能变慢。", false, false),
    ("quark_cache", "浏览器与应用", "夸克浏览器", "扫描各浏览器配置中的网页、脚本、图形及扩展下载缓存。", "保留网盘文件、书签、账号与扩展本体。", true, false),
    ("notion_cache", "桌面软件", "Notion 桌面端", "清理 Notion 的网页、脚本与图形缓存。", "保留工作区数据库、登录信息和离线站点数据。", true, false),
    ("ai_desktop", "桌面软件", "Codex、Claude 与 AI 客户端", "清理 Codex、Claude、Cherry Studio、DeepSeek 的渲染缓存。", "不清理会话、知识库、模型、MCP 配置或运行环境。", true, false),
    ("editor_web", "开发工具", "编辑器渲染缓存", "清理 VS Code、Cursor、Antigravity、Windsurf 等的网页与图形缓存。", "保留所有插件、工作区、未保存文件备份和会话数据。", true, false),
    ("cloud_web", "桌面软件", "网盘客户端渲染缓存", "清理百度网盘、夸克网盘桌面端的代码和图形缓存。", "不清理同步目录、离线文件、上传或下载任务。", true, false),
    ("qq_web", "桌面软件", "QQ 桌面端网页缓存", "处理新版 QQ 桌面外壳的 Cache、Code Cache 与 GPUCache。", "保留聊天数据库、图片、视频和接收文件。", true, false),
    ("ding_web", "桌面软件", "钉钉网页与图形缓存", "扫描钉钉不同版本的网页缓存及渲染缓存。", "不会清理聊天附件、文档和会议录制。", true, false),
    ("desktop_logs", "桌面软件", "客户端历史日志", "清理钉钉、QQ、Cherry Studio、夸克网盘等一周前的日志。", "只处理日志目录中的 .log、.old 和 .etl 文件。", false, false),
    ("desktop_crash", "桌面软件", "应用崩溃转储", "清理常用桌面应用 Crashpad 下超过 7 天的 .dmp 文件。", "如需向开发者反馈崩溃问题，请保留转储。", false, false),
    ("win_web_cache", "系统相关", "Windows Internet 临时缓存", "清理当前用户 INetCache 下的 IE 静态资源。", "保留 Office 附件临时目录、浏览历史和 Cookie。", true, false),
    ("store_web_cache", "系统相关", "商店应用 WebView2 缓存", "清理应用包中 WebView2 默认配置的网页与图形缓存。", "保留应用数据、用户设置和登录态。", true, false),
    ("dev_pnpm_meta", "开发工具", "pnpm 元数据缓存", "清理 pnpm-cache 各版本超过 7 天的包元数据。", "不删除 pnpm 命令、工具、项目依赖或内容寻址存储。", false, false),
    ("dev_electron_builder", "开发工具", "Electron Builder 下载缓存", "清理 electron-builder 缓存中超过 30 天的压缩安装资源。", "下次打包可能重新下载工具。", false, false),
    ("dev_conda", "开发工具", "Conda 下载归档", "仅清理常见 Conda 包缓存顶层超过 30 天的 .conda 与 .tar.bz2 归档。", "保留环境、已解压包、索引和配置。离线安装可能受影响。", false, false),
    ("nvidia_compute", "游戏与创作", "NVIDIA CUDA 与 OptiX 缓存", "清理 CUDA ComputeCache 及 OptixCache 中一周前的编译结果。", "下次运行计算或渲染任务可能重新编译。", false, false),
    ("unreal_ddc", "游戏与创作", "Unreal Engine 本地衍生数据", "仅处理公共 DerivedDataCache 中超过 30 天的 .udd 文件。", "重建耗时可能较长。保留引擎、工程和素材。", false, false),
    ("adobe_media", "游戏与创作", "Adobe 媒体缓存", "清理超过 30 天的音频符合文件和波形缓存（.cfa、.pek）。", "保留项目、原始媒体和自动保存。再次打开项目时会重建。", false, false),
    ("ea_web", "游戏与创作", "EA 客户端缓存", "清理 EA 桌面启动器中的 QML 和网页渲染缓存。", "保留游戏安装文件、存档与配置。", true, false),
];

pub(super) const CATALOG_SPECS: &[RuleSpec] = &[
    // (id, category, title, description, side_effect, default_checked, requires_admin)
    ("win_winsxs", "系统维护", "被取代的 WinSxS 组件", "分析并清理 Windows 更新后被新版本取代的历史系统组件与旧驱动备份。", "需管理员权限。使用 DISM 维护已被替代的组件，不重置更新基线。", false, true),
    ("win_old_drivers", "过期文件", "旧版驱动安装包缓存", "清理 NVIDIA 下载器与系统 DriverStore\\Temp 中的旧安装缓存。", "不影响当前已安装驱动正常运行。", true, true),
    ("app_old_addons", "过期文件", "办公、编辑器与插件旧版本", "清理 WPS 插件池旧版、微信 xplugin 冗余旧版、编辑器升级 .old 备份及旧版扩展。", "严格保留最新版本插件与扩展，不动文档、聊天库与配置。", true, false),
    ("app_updaters", "过期文件", "应用更新器重复安装包", "清理 LocalAppData 中已过期或重复的本地 *-updater 更新包、prepared.msix 与 Wix 工具缓存。", "仅保留新于或等于本地版本的组件，已安装程序正常使用。", true, false),
    ("oem_leftovers", "过期文件", "已停用品牌管家残留", "清理 ProgramData\\HONOR / Huawei 中品牌管家停止服务后的日志、崩溃转储与缓存。", "若官方电脑管家仍在运行将提示跳过活跃占用文件。", false, true),
    ("win_wer", "系统相关", "Windows 报告", "清理 Windows 错误报告归档（WER ReportArchive / ReportQueue / Temp）。", "不影响系统崩溃排查与运行。", true, true),
    ("win_cbs_logs", "系统相关", "Windows 事件与安装日志", "清理系统安装、CBS、DISM、Panther 及更新服务的历史归档日志。", "自动跳过当前被占用的活动日志文件。", true, true),
    ("win_dumps", "系统相关", "系统错误转储与内存快照", "清理系统蓝屏 Minidump、MEMORY.DMP 及用户程序 CrashDumps。", "历史报错分析完成后可安全释放。", true, true),
    ("win_update_dl", "系统维护", "Windows 下载缓存", "清理 SoftwareDistribution\\Download 中已下载的更新安装包。", "保留更新索引。更新服务正在运行或状态未知时跳过。", false, true),
    ("win_delivery_opt", "系统相关", "传递优化缓存", "清理 Windows 更新传递优化 P2P 下载缓存文件。", "后续如需重新下载系统更新将按需获取。", true, true),
    ("win_retail_demo", "系统相关", "零售演示离线内容", "清理系统中未使用的 RetailDemo 离线演示媒体缓存。", "仅对普通用户电脑无影响。", true, true),
    ("dev_toolchains", "开发工具", "NuGet / 开发包管理缓存", "跨联接清理 NuGet、pip、npm、pnpm、uv、Go build 与 Electron 下载缓存。", "保留软链外层与 uv/tools、npm/node_modules 等已安装 CLI；清理后重建项目将按需拉取。", false, false),
    ("win_thumb_cache", "缓存文件", "系统缩略图与图标缓存", "清理资源管理器缩略图与图标本地缓存数据库。", "清理后打开图片目录将按需自动重建缩略图。", true, false),
    ("chromium_webcache", "缓存文件", "浏览器与 WebView2 缓存", "跨联接清理 Edge、Chrome、Chromium 与 Electron / WebView2 静态资源缓存。", "严格排除账号密码、Cookie、登录态、书签与本地存储。", true, false),
    ("wechat_qq_caches", "缓存文件", "微信与 QQ 可再生缓存", "跨联接清理微信 4.x 日志与内嵌网页安全缓存、QQNT STemp 与腾讯会议日志。", "绝不触碰微信聊天记录、联系人数据库、Local Storage 与登录凭证。", true, false),
    ("ide_app_caches", "缓存文件", "编辑器与 AI 工具应用缓存", "清理 VS Code、Cursor、Antigravity、Windsurf、Codex 及 Gemini 客户端可再生缓存与日志。", "绝不触碰 AI 会话历史、用户代码与工作区配置。", true, false),
    ("wps_adobe_caches", "缓存文件", "WPS 与 Adobe 可再生缓存", "清理 WPS Office 缓存日志、Adobe 遥测与安装临时目录。", "严格排除 WPS Cloud Files 与用户个人文档目录。", true, false),
    ("steam_caches", "游戏与创作", "Steam 下载与网页缓存", "清理 Steam 更新残留包、日志、appcache 与内置浏览器缓存。", "严格保留 steamapps\\common 游戏本体及 userdata 存档。", false, false),
    ("gpu_shaders", "游戏与创作", "DirectX / NVIDIA / AMD / Intel 着色器缓存", "清理显卡驱动与系统 DirectX 编译的图形着色器缓存。", "默认不勾选；清理后首次进入游戏可能会重新编译着色器。", false, false),
    ("win_user_temp", "临时文件", "用户临时文件", "清理当前用户临时目录 (%TEMP%) 中的过期安装与解包残留。", "自动保护近 10 分钟内正在使用的热文件。", true, false),
    ("win_sys_temp", "临时文件", "系统临时文件", "清理 Windows 系统临时目录 (%SystemRoot%\\Temp) 过期文件。", "自动跳过运行中锁定的系统临时文件。", true, true),
    ("win_uwp_temp", "临时文件", "UWP 应用临时状态目录", "清理已安装微软商店应用 Packages\\*\\TempState 与 AC\\Temp 临时缓存。", "不影响任何应用账号数据与本地存档。", true, false),
    ("win_recycle_bin", "临时文件", "回收站", "清空所有本地固定磁盘中的 Windows 回收站文件。", "默认不勾选；选中后点击清理将直接彻底删除回收站内容。", false, false),
    ("win_old_pnp_drivers", "深度优化与驱动", "冗余第三方驱动包 (DriverStore)", "利用 pnputil 识别旧版本且未被任何设备使用的多余 OEM 驱动包。", "绝不使用 /force，现役及曾连接设备所用驱动均受系统保护跳过。", false, true),
    ("app_sqlite_vacuum", "深度优化与驱动", "数据库空洞整理 (SQLite VACUUM)", "使用系统内置 winsqlite3 压缩 Edge/Chrome 历史库与编辑器 state.vscdb 碎片空洞。", "无损紧缩数据库不删记录；若应用运行中出现锁定将自动跳过。", false, false),
    ("win_windows_old", "深度优化与驱动", "Windows.old 旧系统备份", "检测系统盘根目录中系统大版本升级遗留的 Windows.old 目录。", "清理后将无法通过系统设置回滚到上一个 Windows 版本。", false, true),
];

/// Returns the initial checklist immediately on opening Disk Cleanup,
/// displaying `"未扫描"` until the user selects items and runs a scan.
pub fn preset_catalog_skeleton() -> DiskCleanScanReport {
    let sys_drive = std::env::var_os("SystemDrive")
        .map(|s| PathBuf::from(format!("{}\\", s.to_string_lossy().trim_end_matches('\\'))))
        .unwrap_or_else(|| PathBuf::from(r"C:\"));
    preset_catalog_from_free_bytes(drive_free_bytes(&sys_drive))
}

/// Pure static catalog; no filesystem, environment or capability probes.
pub(crate) fn preset_catalog_from_free_bytes(system_drive_free_bytes:u64) -> DiskCleanScanReport {
    let items = CATALOG_SPECS
        .iter()
        .chain(EXTRA_CACHE_SPECS)
        .map(
            |(id, cat, title, desc, note, def_on, req_admin)| CleanItemReport {
                id: (*id).to_string(),
                category: (*cat).to_string(),
                title: (*title).to_string(),
                risk_tier: String::new(),
                requires_admin: *req_admin,
                reclaimable_bytes: 0,
                hardlink_skipped_bytes: 0,
                file_count: 0,
                locked_by: None,
                side_effect_note: (*note).to_string(),
                checked_by_default: *def_on,
                action_hint: (*desc).to_string(),
                sample_paths: Vec::new(),
                status_text: "未扫描".to_string(),
                description: (*desc).to_string(),
                scanned: false,
                target: None,
                repair_suggested: false,
            },
        )
        .collect();
    DiskCleanScanReport {
        items,
        recycle_bin: RecycleBinReport::default(),
        system_drive_free_bytes,
        scan_ms: 0,
    }
}

pub fn scan_disk_cleanup(is_elevated: bool) -> DiskCleanScanReport {
    scan_disk_cleanup_with_progress(is_elevated, |_, _| {})
}

pub fn scan_disk_cleanup_with_progress(
    is_elevated: bool,
    on_progress: impl FnMut(u8, &str),
) -> DiskCleanScanReport {
    let all_ids: Vec<String> = CATALOG_SPECS
        .iter()
        .chain(EXTRA_CACHE_SPECS)
        .map(|s| s.0.to_string())
        .collect();
    scan_selected_disk_cleanup_with_progress(is_elevated, &all_ids, on_progress, |_| {})
}

pub(super) fn profile_dirs(root: &Path, accept: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    if !is_local_subpath(root) || is_reparse_point(root) {
        return Vec::new();
    }
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| accept(&e.file_name().to_string_lossy()))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && !is_reparse_point(&e.path()))
        .map(|e| e.path())
        .collect()
}

pub(super) fn chromium_profiles(root: &Path) -> Vec<PathBuf> {
    let mut profiles = vec![root.to_path_buf(), root.join("Default")];
    profiles.extend(profile_dirs(root, |s| {
        s.strip_prefix("Profile ")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
    }));
    profiles
}

pub(super) fn cache_roots(id: &str, local: &Path, roaming: &Path, home: &Path) -> Vec<PathBuf> {
    let mut bases = Vec::new();
    match id {
        "firefox_cache" | "thunderbird_cache" => {
            let root = if id == "firefox_cache" {
                r"Mozilla\Firefox\Profiles"
            } else {
                r"Thunderbird\Profiles"
            };
            return profile_dirs(&local.join(root), |_| true)
                .into_iter()
                .map(|p| p.join("cache2"))
                .collect();
        }
        "opera_cache" => {
            for dir in [
                r"Opera Software\Opera Stable",
                r"Opera Software\Opera GX Stable",
            ] {
                for parent in [local, roaming] {
                    bases.extend(chromium_profiles(&parent.join(dir)));
                }
            }
        }
        "chat_cache" => {
            bases.extend(
                [
                    "discord",
                    "discordcanary",
                    "discordptb",
                    "Slack",
                    r"Microsoft\Teams",
                ]
                .map(|p| roaming.join(p)),
            );
            bases.push(local.join(
                r"Packages\MSTeams_8wekyb3d8bbwe\LocalCache\Microsoft\MSTeams\EBWebView\Default",
            ));
        }
        "quark_cache" => bases.extend(chromium_profiles(&local.join(r"Quark\User Data"))),
        "notion_cache" => bases.push(roaming.join("Notion")),
        "ai_desktop" => {
            bases.extend(
                ["Codex", "Claude", "CherryStudio", "deepseek"].map(|app| roaming.join(app)),
            );
            bases.push(local.join(r"Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Roaming\Codex"));
        }
        "editor_web" => bases.extend(
            [
                "Code",
                "Code - Insiders",
                "Cursor",
                "Antigravity",
                "Windsurf",
                "VSCodium",
            ]
            .map(|app| roaming.join(app)),
        ),
        "cloud_web" => {
            bases.extend(["BaiduNetdisk", "quark-cloud-drive"].map(|app| roaming.join(app)))
        }
        "qq_web" => bases.push(roaming.join("QQ")),
        "ding_web" => {
            for root in profile_dirs(local, |s| {
                s == "DingTalk"
                    || s.strip_prefix("DingTalk_")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
            }) {
                bases.extend(chromium_profiles(&root));
            }
        }
        "desktop_logs" => {
            return [
                r"DingTalk\log",
                r"DingTalk\holmeslogs",
                r"DingTalk\updaterlogs",
                r"QQ\log",
                r"CherryStudio\logs",
                r"quark-cloud-drive\logs",
                r"Notion\logs",
            ]
            .map(|p| roaming.join(p))
            .to_vec()
        }
        "desktop_crash" => {
            return [
                "Codex",
                "Claude",
                "QQ",
                "CherryStudio",
                "Notion",
                "BaiduNetdisk",
                "Discord",
                "Slack",
            ]
            .map(|p| roaming.join(p).join(r"Crashpad\reports"))
            .to_vec()
        }
        "win_web_cache" => return vec![local.join(r"Microsoft\Windows\INetCache\IE")],
        "store_web_cache" => {
            for package in profile_dirs(&local.join("Packages"), |_| true) {
                for sub in [
                    r"LocalCache\Local\EBWebView\Default",
                    r"LocalState\EBWebView\Default",
                ] {
                    let base = package.join(sub);
                    if base.is_dir() && !is_reparse_point(&base) {
                        bases.push(base);
                    }
                }
            }
        }
        "dev_pnpm_meta" => {
            return profile_dirs(&local.join("pnpm-cache"), |s| {
                s.strip_prefix('v')
                    .is_some_and(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
            })
            .into_iter()
            .flat_map(|v| [v.join("metadata"), v.join("metadata-full")])
            .collect();
        }
        "dev_electron_builder" => return vec![local.join(r"electron-builder\Cache")],
        "dev_conda" => {
            let mut roots = vec![home.join(r".conda\pkgs")];
            for base in [
                home.to_path_buf(),
                local.to_path_buf(),
                home.join("AppData").join("Local").join("Programs"),
            ] {
                roots.extend(
                    [r"miniconda3\pkgs", r"anaconda3\pkgs", r"miniforge3\pkgs"]
                        .map(|p| base.join(p)),
                );
            }
            for disk in fixed_drive_roots() {
                for distro in ["miniconda3", "anaconda3", "miniforge3"] {
                    let base = disk.join(distro);
                    if base.join(r"conda-meta\history").is_file() {
                        roots.push(base.join("pkgs"));
                    }
                }
            }
            return roots;
        }
        "nvidia_compute" => {
            return vec![
                roaming.join(r"NVIDIA\ComputeCache"),
                local.join(r"NVIDIA\OptixCache"),
            ]
        }
        "unreal_ddc" => return vec![local.join(r"UnrealEngine\Common\DerivedDataCache")],
        "adobe_media" => return vec![roaming.join(r"Adobe\Common\Media Cache Files")],
        "ea_web" => {
            let base = local.join(r"EADesktop\cache");
            return vec![
                base.join("qmlcache"),
                base.join("QtWebEngine").join("Default").join("Cache"),
            ];
        }
        "epic_cache" => {
            bases = profile_dirs(&local.join(r"EpicGamesLauncher\Saved"), |s| {
                s == "webcache"
                    || s.strip_prefix("webcache_")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
            });
        }
        "browser_crash" => {
            return [
                r"Microsoft\Edge",
                r"Google\Chrome",
                r"BraveSoftware\Brave-Browser",
            ]
            .map(|p| local.join(p).join(r"User Data\Crashpad\reports"))
            .to_vec();
        }
        "dev_cargo" => return vec![home.join(r".cargo\registry\cache")],
        "dev_gradle" => return vec![home.join(r".gradle\caches\build-cache-1")],
        _ => return Vec::new(),
    }
    let mut dirs = vec![
        "Code Cache",
        "GPUCache",
        "DawnGraphiteCache",
        "DawnWebGPUCache",
        "GPUPersistentCache",
        "GrShaderCache",
        "ShaderCache",
    ];
    if id != "cloud_web" {
        dirs.push("Cache");
    }
    if matches!(id, "ding_web" | "quark_cache") {
        dirs.extend(["component_crx_cache", "extensions_crx_cache"]);
    }
    bases
        .iter()
        .flat_map(|p| dirs.iter().map(move |sub| p.join(sub)))
        .collect()
}

pub(super) fn extra_cache_files(id: &str, local: &Path, roaming: &Path, home: &Path) -> Vec<PathBuf> {
    let (age, extensions, depth): (_, Option<&[&str]>, _) = match id {
        "dev_cargo" => (30 * 86400, Some(&["crate"]), 1),
        "dev_gradle" => (30 * 86400, None, 0),
        "browser_crash" | "desktop_crash" => (7 * 86400, Some(&["dmp"]), 0),
        "desktop_logs" => (7 * 86400, Some(&["log", "old", "etl"]), 3),
        "dev_pnpm_meta" | "nvidia_compute" => (7 * 86400, None, 5),
        "dev_electron_builder" => (30 * 86400, Some(&["7z", "zip", "gz"]), 2),
        "dev_conda" => (30 * 86400, Some(&["conda", "bz2"]), 0),
        "adobe_media" => (30 * 86400, Some(&["pek", "cfa"]), 4),
        "unreal_ddc" => (30 * 86400, Some(&["udd"]), 5),
        _ => (MIN_AGE_SECS, None, 5),
    };
    let mut paths = Vec::new();
    for dir in cache_roots(id, local, roaming, home) {
        if !is_local_subpath(&dir) || !dir.is_dir() {
            continue;
        }
        if dir.ancestors().any(is_reparse_point) {
            continue;
        }
        collect_tree_stats(&dir, age, extensions, depth, &mut paths);
    }
    if id == "dev_conda" {
        paths.retain(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".conda") || n.ends_with(".tar.bz2"))
        });
    }
    if id == "dev_gradle" {
        paths.retain(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                matches!(n.len(), 32 | 64) && n.bytes().all(|c| c.is_ascii_hexdigit())
            })
        });
    }
    paths
}
