# Changelog

所有正式版本变更均通过 `Cargo.toml` 单一版本源与编译期 Git 信息关联区分。

## [0.9.1] - 2027-01-01
- **电源切换串行化与显示刷新率稳定性**：新增跨进程 `Local\MagicDeckPowerTransition` 互斥锁，统一串行化电源叠加层切换、睿频/核显电源/自适应亮度写入、刷新率变更与智能显卡热插拔；`set_display_refresh_rate_with_flags` 在几何尺寸/位深大于 0 时显式附带 `DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL`；`apply_refresh_for_power_source` 仅在当前刷新率不同于目标值时触发并增加一次 500 ms 重试；会话解锁（`WTS_SESSION_UNLOCK`）在离电且未受游戏模式保护时等待 400 ms 后重新对齐刷新率。
- **智能显卡（Smart GPU）与冷启动/恢复时序**：新增 `sync_for_power_source_sync` 与 `note_deferred_power_unplug`，在 `apply_mode("Smart")` 与 AC/DC 切换后待拓扑稳定再重新对齐刷新率，并在游戏模式期间安全延后离电独显断电；冷启动 `--apply-startup` 解耦插电与离电路径，离电启动优先完成显卡与刷新率对齐再执行 WMI 充电与性能模式查询；`md-startup-wait` 线程启动失败时回退至内联等待。
- **狂战与性能模式写入校验及队列化**：`write_bios_mode_verified` 增加 BIOS 读回校验与单次 120 ms 重试（已处于目标模式时提前返回且不污染临时写入时间戳），切入狂战后等待 180 ms 再下发 SPPM 档位并将档位失败向上抛出；Fn+P 切入狂战（插电）时异步补发已保存档位；AC 恢复改为仅在报错时最多重试 3 次；主窗口将性能模式与狂战档位写入合并为顺序队列（`md-perf-write`），托盘与主窗口仅在写入确认成功后显示对应 OSD，失败时弹出 `PowerFail` OSD 并丢弃主窗口紧随其后的待发档位写入。
- **Win32 与 PnP 通用增强**：新增直接调用 `PowerReadFriendlyName` 的 S0ix 安全查询函数 `read_power_scheme_name` 与 `power_scheme_exists`；`set_class_devices_by_friendly_name` 同步匹配 `SPDRP_FRIENDLYNAME` 与 `SPDRP_DEVICEDESC`。
- **Power Transition Serialization & Refresh Rate Stability**: Added the cross-process `Local\MagicDeckPowerTransition` mutex across power overlay changes, turbo/iGPU/adaptive-brightness writes, display refresh-rate switches, and Smart GPU hot-plug transitions; included `DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL` alongside `DM_DISPLAYFREQUENCY` when geometry/bpp > 0; added a target mismatch check and single 500 ms retry to `apply_refresh_for_power_source`; reconciled DC refresh rate 400 ms after `WTS_SESSION_UNLOCK` when unprotected by Game Mode.
- **Smart GPU & Startup/Resume Ordering**: Added `sync_for_power_source_sync` and `note_deferred_power_unplug`, reconciled refresh rate after Smart GPU settle on both AC and DC, deferred dGPU unplug cleanly during Game Mode, decoupled AC and DC paths in `--apply-startup` (aligning dGPU/refresh before slow WMI reads on battery), and added an inline wait fallback when spawning `md-startup-wait` fails.
- **Performance & Hunter Mode Verification and Queueing**: Added BIOS readback verification with a single 120 ms retry in `write_bios_mode_verified` (early-returning when already live without touching ephemeral write tracking), waited 180 ms before Hunter SPPM gear writes and propagated gear errors, reapplied saved Hunter gear on Fn+P AC Hunter switches, bounded AC restore retries (up to 3 attempts on error), serialized UI mode and Hunter gear writes in a single `md-perf-write` queue (dropping trailing gear writes on Hunter mode failure), and showed success or `PowerFail` OSD accurately in both tray and UI.
- **Win32 & PnP Helpers**: Added S0ix-safe `read_power_scheme_name` and `power_scheme_exists` helpers via `PowerReadFriendlyName`, and matched `SPDRP_DEVICEDESC` alongside `SPDRP_FRIENDLYNAME` in `set_class_devices_by_friendly_name`.

## [0.9.0] - 2027-01-01
- **自动深浅主题切换（SolarSwitch P5）**：新增 `auto_theme` 页面与调度后端，支持本机日出/日落计算（结合 WinRT 定位）与固定时间调度、推迟 1 小时 / 跳过本次 / 重置默认、鼠标光标随深浅模式自动切换，支持简中 / English / Русский；修复 `Hold` 期间 `manual_pending` 跨周期泄漏、瞬态定位错误误降级权限及长光标方案截断问题。
- **Windows 安全中心集成**：新增 `security` 页面，按需查询 WSC / Microsoft Defender / 防火墙健康状态并提供快捷入口，不捆绑第三方杀毒引擎或后台轮询守护；修复 `MpCmdRun.exe` 管道死锁、非 UTF-8 输出乱码与排除项边界校验。
- **8 区域 NT 内存清理引擎**：参考 Mem Reduct 架构以纯 Rust 重写 8 区域 Windows NT 内核清理管线，补齐关键系统与反作弊进程排除保护，并在游戏期间手动整理时自动保护当前游戏进程树。
- **游戏模式后端仲裁与悬浮窗增强**：引入 `GameBoost > GameThrottle` 进程租约仲裁、游戏内手动改动识别与退出有序恢复、仅游戏模式生效的 NVIDIA P0 超频读回校验与 `NvAPI_Unload` 安全卸载、支持加权 CPU 频率与系统统计的增强型悬浮窗（热重绑与 32 位测试帧过滤），以及可逆且崩溃可恢复的 Xbox 按需捕获基线。
- **WinUI 3 与发布前稳定性加固**：统一原生动态宽度 `ComboBox`、补全动态 `Accent` 按钮圆角重建；优化托盘菜单打开速度与开机自启可靠性；修复双显 MUX 电源切换并发竞态、离电 HDMI 占用漏检与 NVML 恢复、`list_power_schemes()` 内存对齐 UB、电源策略恢复前误清快照、同质多 CCD CPU 误判 LP-E、单次满充持久化与 `WMI` 无限超时；加固弹窗拦截通配符防绕过与 30s PID 复用校验、安装覆盖失败自动回滚 `.old`、安装目录前缀防误杀及配置备份大小写无关过滤。
- **Auto Theme (SolarSwitch P5)**: Added the `auto_theme` page and scheduler with local sunrise/sunset calculation (via WinRT geolocation), fixed schedules, 1-hour postpone / skip-once / reset controls, light/dark cursor scheme switching, and EN/ZH/RU localization. Fixed `manual_pending` carryover across `Hold` cycles, transient geolocation permission downgrades, and long cursor scheme truncation.
- **Windows Security Center**: Added the on-demand `security` page for WSC / Defender / Firewall health checks and quick links with no bundled AV engine or background polling daemon. Fixed `MpCmdRun.exe` pipe deadlocks, non-UTF-8 output decoding, and exclusion path validation.
- **8-Region NT Memory Cleaner**: Reimplemented an 8-region Windows NT kernel purge pipeline in Rust (inspired by Mem Reduct) with system/anti-cheat exclusions and active game-tree protection during in-game manual trims.
- **Game Mode Arbitration & Enhanced HUD**: Added `GameBoost > GameThrottle` lease arbitration, in-game manual override detection, ordered exit recovery, game-mode-only NVIDIA P0 OC with readback verification and safe `NvAPI_Unload`, enhanced HUD telemetry (weighted CPU frequency, system stats, hot rebind, 32-bit test-frame filtering), and crash-recoverable Xbox capture toggles.
- **WinUI 3 & Pre-GA Hardening**: Standardized native dynamic-width `ComboBox` controls and dynamic `Accent` button corner radii; improved tray menu latency and autostart reliability; fixed GPU MUX concurrency races, DC HDMI detection, NVML recovery, `list_power_schemes()` alignment UB, premature power-policy snapshot clears, homogeneous multi-CCD LP-E misdetection, one-time full-charge persistence, WMI timeouts, popup wildcard/PID-reuse checks, installer `.old` rollback, install-dir prefix safety, and case-insensitive backup filtering.

## [v0.8.0] - 2026-12-22
- 新增独立「弹窗拦截」侧栏页面（紧跟「磁盘清理」之后）：基于 `SetWinEventHook(EVENT_OBJECT_SHOW)` 的零轮询独立监听与异步工作线程（`md-popup-blocker` / `md-popup-worker`），按需启停、零新增第三方依赖；不捆绑第三方闭源规则库，规则与记录以原子 JSON 持久化在 `%LOCALAPPDATA%\MagicDeck\popup_blocker\`。
- 分组规则管理与防误杀保护：支持按软件名折叠分组、总开关 / 组开关 / 单条开关、弹窗位置识别（任意 / 右下 / 左下 / 右上 / 左上 / 中间）、标题匹配（包含 / 精确 / 通配符）、尺寸上限保护、弹窗/置顶/工具窗/无边框样式约束、拦截动作（关闭 / 隐藏 / 仅记录）、隐藏未触发规则、手动增改删、JSON 导入导出、暂停 1 小时以及托盘菜单快捷开关与管理入口；内置 22 项系统核心进程硬保护名单并支持自定义追加保护进程。
- 窗口记录与截图抓窗拦截：「窗口记录」默认关闭以节省开销，开启后自动捕获小于工作区 70% 的可疑弹窗并去重计数，支持 `1 / 3 / 7 / 14 / 30` 天自动清理、搜索、单条或批量转入拦截规则；「截图拦截」采用轻量跨屏半透明覆盖层 + `HRGN` 高亮框 + 浮窗信息卡（`EnumWindows` Z 序命中，绕过覆盖层自身遮挡），左键锁定并预填规则草稿，右键或 `Esc` 取消。
- 界面架构与首页布局重构：抽取共享 Fluent 组件库（`components.rs`）与独立首页模块（`home_page.rs`），首页拆分为「快捷设置」「系统维护与防护」（公开版适配为 一键整理内存 / 磁盘清理 / 弹窗拦截 / 驱动与备份 2×2 平衡卡片）与可点击跳转的 2×2「硬件」概览，彻底消除奇数磁贴居中孤立排版；统一并去重磁盘清理与内存整理通知（在清理页内仅页内反馈，切离清理页才显示右下角后台进度浮层；开启桌面 OSD 时不再叠加重复页内 Toast）。
- 游戏监控悬浮窗修复：开启「平均 FPS + Low 1% 同时预警」时，1% Low 帧与平均 FPS 共用同一套阈值并在达到或高于最高档预警阈值时同步显示绿色（此前回落为固定金色）。

## [v0.7.0] - 2026-12-22
- 新增独立「游戏模式」侧栏页面与四分页管理：整合「策略与名单」「方案管理」「外观与采样」「显示项与排序」，支持白名单/黑名单、自动识别无边框/全屏游戏、仅记录曾触发过悬浮窗的进程历史，以及单进程绑定默认方案或自定义优化方案。
- 无注入游戏性能监控悬浮窗（ETW + Direct2D）：通过系统 ETW 采集实时 FPS、1% Low 帧与帧时间，零 DLL 注入、零反作弊风险；支持 5 种原生样式（顶部通栏/游戏加加风格、顶部贴边条、角落竖排卡片、无框纯文字、经典悬浮胶囊），顶部通栏支持监控栏背后边缘模糊渐变阴影与 0%–100% 浓度调节；支持窗口内客户区吸附与 Z 序层级跟随，窗口化游戏亦可直接在画面内显示；支持字体/字号/采样间隔/动效阻尼调节、分区显隐与自定义排序、CPU 温度/功耗源切换、CPU 电压（PawnIO MSR）、显存占用与频率读取，以及温度与帧率分级报警阈值。
- 可定制游戏性能优化方案与无感恢复：内置平衡/3A/电竞等方案及自定义方案，在游戏进程启动时立即应用狂战模式（可选跟随默认或自选 1–5 档）、进程提权与混合架构 P 核软亲和、系统/后台噪声进程三档可逆限流（EcoQoS、CPU/内存/磁盘 I/O 降级与 E 核软亲和）、定时计时器分辨率（0.5 ms）、进游戏自动内存清理（OSD 实时显示释放量）、ISLC 风格后台备用内存守护、自动切换英文输入法、锁 Win 键与屏蔽系统通知，退出游戏后自动恢复基线；启动 OSD 改为进程拉起即弹，悬浮窗与 ETW 采样可配置等待全屏后拉起。
- 界面交互与清理页整理：主窗口错误与提示通知改为右下角浮层 Toast（3.5 s 自动收起且不挤压正文排版），磁盘清理页统计总量上移至顶部操作区，修复多处状态切换按钮圆角丢失。

## [v0.6.0] - 2026-12-20
- 后台瘦身与生命周期收紧：将托盘与窗口进程各自 4 个命名事件等待线程合并为单个 `WaitForMultipleObjects` 线程并统一释放句柄；为 `OemWMIEvent`、`app_profiles`（含 `UnhookWinEvent`）与触控板 HID 监听（`OVERLAPPED` 异步 I/O）补齐停止协议与按需启停；移除空的周期更新检查调用。
- 启动一次性批处理 helper：新增 `--apply-startup` 提权子进程，将充电阈值、性能模式、刷新率、电源策略切换、风扇曲线、GPU OC、键盘灯探测与主题/计划应用、触控板回写、自启迁移与 OEM 接管检查移出托盘常驻进程，完成后立即退出释放 COM/WMI/NVAPI/堆内存。
- 取消常态 60 s 轮询与按需遥测：`TIMER_SCHEDULE` 改为整点边界一次性定时器（关闭即停）；电量提醒改由 `GUID_BATTERY_PERCENTAGE_REMAINING` 通知驱动；托盘菜单增加脏标记，仅在悬停或打开菜单时按需读取传感器并懒启动后台 worker。
- 内存与 DLL 句柄优化：为 `powrprof.dll`、`iphlpapi.dll`、`mscms.dll`、`wintrust.dll` 与 `nvapi64.dll` 补齐 `LibGuard` 所有权（`NvApiSession` 统一持有模块句柄与函数指针），`nvml.dll` 支持 120 s 空闲卸载；软化闲置修剪阈值（24 MiB，高负载 16 MiB）与 60 s 冷却，内存整理档位移除全局 `cmd=2` 并加 24 MiB 门槛；`sensors::read_all()` 增加短 TTL 缓存。
- GPU 超频交互修复与优化：每次 `apply_clocks()` 显式写入核心与显存两个域并记录 NVAPI 错误码；主窗口新增「应用超频」按钮与草稿态，调节 `−/+` 仅修改草稿，点击应用才下发并保存，与「回滚到原厂预设」/「重置」分离。
- 磁盘清理引擎拆分与界面重构：将原单文件 `cleaner.rs` 拆分为 9 个子模块（`mod.rs`、`policy.rs`、`catalog.rs`、`scan.rs`、`winsxs.rs`、`system_ops.rs`、`space.rs`、`execute.rs`、`tests.rs`），保持全部执行前安全复核与对外接口不变；清理页聚焦垃圾清理功能，顶部展示各固定盘符空间占用卡片，工具栏整合为「更多操作」下拉菜单、「移入回收站」选项与主操作按钮（支持智能增量「补扫新增」），底部统一汇总可清理总量与已选/可执行项数；修复 `系统维护` 部分勾选半选态与状态切换后按钮圆角丢失，补充前台勿关提示与跨页面后台扫描/清理通知，详情面板支持「定位首位样本」。
- 侧栏折叠与标题栏布局优化：在标题栏增加侧栏折叠/展开按钮并记忆开关状态（`Ui.NavPaneOpen`），品牌图标与版本徽标移至标题栏左侧，展开宽度收紧为 `228 px` 并适当缩减内容区留白，提升默认窗口（`1040×740`）可用空间。

## [v0.5.1] - 2026-12-19
- 安全与稳健性加固：自动更新改为 SHA-256 强制校验（fail-closed）、精确文件名匹配、无整文件副本流式哈希与独立随机暂存目录；`winsqlite3.dll` 改用 `LOAD_LIBRARY_SEARCH_SYSTEM32`、RAII `FreeLibrary` 与 `busy_timeout = 3000`；回收站 `IFileOperation` 检查返回错误与中止状态；磁盘清理与空间分析新增协作式取消按钮，关窗退出前等待在途写入/数据库压缩收尾。
- 共享原生安全原语与去子进程化：新增 `src/native/fs_safe.rs` 复用重解析点判定与句柄级安全删除；新增 `src/native/pnp.rs`（SetupAPI / CfgMgr32）替换触控板 PowerShell 调用，触控板亮度回退复用 `src/native/wmi.rs`。
- 后台与 CI 收敛：托盘定时任务与提示刷新合并到单一常驻 worker 线程，退出时注销并释放 `wtsapi32.dll`；`.github/workflows/build.yml` 补充 `pull_request` 触发、tag 版本一致性校验与 `--self-test` 冒烟步骤。

## [v0.5.0] - 2026-12-17
- 公开开源版清理：移除与个人本机环境强耦合的电源方案调优校准（自定义 AC 高性能与 DC 极简省电/LPE 绑核列表）及个人内存盘缓存功能，Windows 电源模式与 EXE 安装器选项与上游 H-Super 保持一致，保留狂战 5 档（SPPM）、CPU 睿频、核显电源与通用硬件控制。
- 磁盘清理现有 52 个项目，新增 26 项，覆盖 Firefox、夸克、Notion、Codex、钉钉、网盘客户端、商店应用 WebView2、开发工具、游戏与创作软件等。全面扫描保留当前勾选，扫描后按类别展示候选文件及预估大小。
- 自动保存清理选项和删除方式。清空回收站需单独确认，系统维护和部分重建成本高的缓存需手动勾选。执行前复核文件身份和状态，分项显示已处理和跳过数量。
- 改进 WinSxS 的分析和错误提示。区分无需清理、等待重启、建议修复和分析失败。系统组件仅交给 DISM 维护，修复前需单独确认。
- 托盘设置新增鼠标中键清理内存开关，默认关闭。悬浮提示新增已用内存、总量与占用率，优化 CPU、GPU 各列对齐。
- 内存清理后，屏幕提示和主窗口统一显示清理量、当前已用内存及占用率，并区分完成、部分完成和失败。
- 完全接管模式在登录后复查迟启动的官方进程，分别显示官方 OSD、管家控制服务和自动更新服务的状态。
- 托盘右键菜单复用后台采样，减少打开菜单时的等待。主窗口合并并发刷新，托盘忙碌时可在主窗口进程显示屏幕提示。

## [v0.3.1] - 2026-12-16
- 引入统一版本机制：`Cargo.toml` 单一版本源，编译期自动注入 Git 短提交号与构建日期，并校验 `app.rc`、`app.manifest`、`installer/MagicDeck.nsi` 同步；新增 `--version` / `-V` CLI 输出、日志与诊断头版本标识、侧边栏版本号徽标与 `scripts/bump-version.ps1` 升版脚本。
- 优化磁盘清理页：支持先选后扫、WinSxS 组件清理与健康诊断回退、空间分析大文件管理与安全护栏。
- 巩固开机自启与电源模式状态同步，避免与官方更新/电源服务并发时的策略冲突。

## [v0.3.0] - 2026-12-16
- 重构为单二进制纯 Rust Win32/Direct2D 控制中心，内置原生托盘、OSD 弹窗、自定义充电阈值、狂战 5 档、显卡超频与 NSIS 安装器。
