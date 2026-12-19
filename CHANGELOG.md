# Changelog

所有正式版本变更均通过 `Cargo.toml` 单一版本源与编译期 Git 信息关联区分。

## [v0.6.0] - 2026-12-20
- 后台瘦身与生命周期收紧：将托盘与窗口进程各自 4 个命名事件等待线程合并为单个 `WaitForMultipleObjects` 线程并统一释放句柄；为 `OemWMIEvent`、`app_profiles`（含 `UnhookWinEvent`）与触控板 HID 监听（`OVERLAPPED` 异步 I/O）补齐停止协议与按需启停；移除空的周期更新检查调用。
- 启动一次性批处理 helper：新增 `--apply-startup` 提权子进程，将充电阈值、性能模式、刷新率、电源策略切换、风扇曲线、GPU OC、键盘灯探测与主题/计划应用、触控板回写、自启迁移与 OEM 接管检查移出托盘常驻进程，完成后立即退出释放 COM/WMI/NVAPI/堆内存。
- 取消常态 60 s 轮询与按需遥测：`TIMER_SCHEDULE` 改为整点边界一次性定时器（关闭即停）；电量提醒改由 `GUID_BATTERY_PERCENTAGE_REMAINING` 通知驱动；托盘菜单增加脏标记，仅在悬停或打开菜单时按需读取传感器并懒启动后台 worker。
- 内存与 DLL 句柄优化：为 `powrprof.dll`、`iphlpapi.dll`、`mscms.dll`、`wintrust.dll` 与 `nvapi64.dll` 补齐 `LibGuard` 所有权（`NvApiSession` 统一持有模块句柄与函数指针），`nvml.dll` 支持 120 s 空闲卸载；软化闲置修剪阈值（24 MiB，高负载 16 MiB）与 60 s 冷却，内存整理档位移除全局 `cmd=2` 并加 24 MiB 门槛；`sensors::read_all()` 增加短 TTL 缓存。
- GPU 超频交互修复与优化：每次 `apply_clocks()` 显式写入核心与显存两个域并记录 NVAPI 错误码；主窗口新增「应用超频」按钮与草稿态，调节 `−/+` 仅修改草稿，点击应用才下发并保存，与「回滚到原厂预设」/「重置」分离。
- 磁盘清理引擎拆分与操作优化：将原单文件 `cleaner.rs` 拆分为 9 个子模块（`mod.rs`、`policy.rs`、`catalog.rs`、`scan.rs`、`winsxs.rs`、`system_ops.rs`、`space.rs`、`execute.rs`、`tests.rs`），保持全部执行前安全复核与对外接口不变；新增智能增量「补扫新增」（保留已扫结果，仅扫新增勾选项）、「选可清」一键勾选可执行且非手动维护项（永不自动勾选回收站）、以及详情面板「定位首位样本」。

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
