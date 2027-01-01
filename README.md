**简体中文** | [English](README_EN.md)

# MagicDeck

![Version](https://img.shields.io/badge/version-0.9.1-blue)
![License](https://img.shields.io/badge/license-GPL--3.0-orange)
![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D4)
![Stack](https://img.shields.io/badge/built%20with-Rust%20%2B%20WinUI%203%20%2F%20Direct2D-DEA584)

<p align="center">
  <img src="docs/poster.jpg" alt="MagicDeck v0.5.0 Poster" width="100%" />
</p>

轻量、原生的荣耀（HONOR）与华为（HUAWEI）笔记本 Windows 硬件控制中心，基于纯 Rust + WinUI 3 / Direct2D 构建。

无需安装庞大的官方电脑管家与后台服务群，通过单个纯 Rust 原生二进制文件（零 .NET、Electron 或 WebView2 运行时依赖）即可接管核心硬件调节与系统维护功能，支持随系统启动并静默驻留托盘（极低内存占用）。

> **重要提示**：本工具涉及 BIOS/WMI 功耗上限、风扇曲线、GPU 超频、系统清理及官方管家服务接管，请务必先阅读文末的 [安全与免责声明](#安全与免责声明)。

---

## 界面预览

<p align="center">
  <img src="docs/preview.jpg" alt="MagicDeck 界面预览示意图（主窗口、胶囊 OSD 与托盘菜单）" width="100%" />
</p>

<sub>注：上图为界面布局与特性示意预览（包含 Fluent Dark Mica 主窗口、Direct2D 悬浮胶囊 OSD 及系统托盘快捷菜单）。</sub>

---

## 功能逐项介绍

### 1. 主页概览（Home）
- 集中展示本机规格、当前插电/电池功率与电池健康度、CPU/GPU 实时温度与风扇转速、当前性能模式与显卡输出状态。
- 提供常用控制的一键入口与状态提示，减少跨页来回查找。

### 2. 性能模式、狂战挡位调节与电源策略（Performance & Power）
- **硬件性能模式与狂战 5 档调节**：支持切换 **智能（Smart / Balanced）**、**性能（Performance）** 与 **狂战（Hunter）**；在狂战模式下支持 **1–5 档 SPPM 硬件功耗释放挡位调节**（`1 档静音` / `2 档凉爽` / `3 档均衡` / `4 档激进` / `5 档满血`，映射 BIOS 接口 `0x07 0x0D` 索引 `0..=4`），支持 Fn+P 快捷键联动、插电自动恢复偏好模式，并在未接通高功率原装电源或电量低于 20% 时给出明确提示。
- **Windows 电源模式**：支持按接通电源与使用电池分别记忆和切换 **Windows 11 三档电源模式（最佳能效 / 平衡 / 最佳性能）**（切换前自动确保系统处于标准「平衡」基础方案以保证叠加层生效）。
- **CPU 睿频与核显调优**：内置 `Full` / `Gaming ≤ 3.6 GHz` / `Efficient` / `Off` 四档睿频策略、Intel/AMD 核显电源模式（节能 / 平衡 / 性能）、环境光自适应亮度开关，以及电池休眠超时、Windows 节电阈值和扩展自动省电。
- **按应用自动切换（App Profiles）**：可根据前台运行的游戏或应用（`.exe`）自动联动性能模式、CPU 睿频策略与刷新率。

### 3. 显卡切换与 NVIDIA 超频（GPU & OC）
- **显卡工作模式（GPU MUX）**：支持切换智能、双显混合、仅集显（热卸载独显）或仅独显输出（通过 `MNDevice` IOCTL 与 BIOS 接口，依机型硬件支持情况可用）。
- **NVIDIA 显卡调节（NVAPI）**：支持核心频率偏移（`0..200 MHz`）、显存频率偏移（`0..500 MHz`）、GPU TGP 功耗上限（`60..115 W`）、温度上限（`75..87 °C`）、CPU 功耗上限（`30..160 W`）、驱动级帧率上限（`30`–`240 FPS`）以及开机自动应用。

### 4. 散热监控与自定义风扇曲线（Cooling）
- **实时监测**：读取 CPU / GPU 温度与双风扇转速，支持一键强冷与风扇除尘模式（依机型 BIOS 支持）。
- **自定义温控曲线**：提供 `Default`、`Quiet`、`Cool` 与 `Custom` 四类预设，支持围绕 10 段温度网格（`74°C`–`101°C`）微调风扇转速，并保留硬件安全下限防止散热不足。

### 5. 电池养护与充电保护（Battery Guard）
- **充电区间预设**：内置 **居家（`40–70%`）**、**办公（`70–90%`）**、**差旅（`95–100%`）**、**不限制（`0–100%`）** 以及自定义起充/停充阈值。
- **临时满充与快充**：支持「单次充满 100%」临时覆盖，以及支持机型上的 `Charge Turbo` 快充开关与电池健康度查询。

### 6. 屏幕显示与防休眠辅助（Display & Vision）
- **刷新率控制**：支持快速切换内置屏幕刷新率，或启用「插电高刷、离电自动降为 60 Hz」。
- **色彩与护眼**：在支持 Intel `ControlLib.dll` 且非独显直连模式下提供 `Native`、`sRGB`、`Display P3`、`AdobeRGB` 色彩模式切换、暗部提亮（`Shadow Boost`）与自定义 ICC 配置文件加载。
- **黑屏幕布与防休眠（Keep Awake）**：提供一键黑屏熄屏幕布（不切断后台任务）与防系统休眠开关。

### 7. 键盘背光、快捷键与外设（Input & Hotkeys）
- **键盘背光**：支持关闭 / 微亮 / 高亮 / 自动感应（`Auto`）、空闲熄灭时长（15s–300s）、按时间段自动调度、跟随系统深浅色联动，以及锁屏/低电量自动熄灯（兼容新老 MateBook / MagicBook WMI 命令）。
- **功能键与自定义动作**：支持 Fn 锁开关，以及自定义 `F10`、`F11`、`F12` 快捷键行为。
- **触控板与音视频外设**：支持触控板开关（含外接鼠标自动禁用）、边缘亮度/音量滑动手势、指关节截屏、摄像头、麦克风静音、Wi-Fi 开关与空间音频开关。

### 8. 官方电脑管家兼容与 Direct2D 胶囊 OSD（OEM Compat & OSD）
- **三种接管策略**：支持 **完全接管（`full`）**、**自动让权（`auto`）** 与 **始终让权（`yield`）**；完全接管模式下可停用官方控制/OSD/更新服务并在登录后复查延迟启动进程。
- **原生胶囊 OSD**：采用 Direct2D 分层窗口绘制悬浮胶囊提示，实时响应 Fn 快捷键、性能模式切换、背光变化、充电器功率异常及系统操作反馈。

### 9. 磁盘清理与空间分析（Disk Cleaner）
- 覆盖 52 项常见系统缓存、浏览器、开发工具与常用桌面应用缓存（保留勾选状态，执行前复核文件身份，跳过近期写入与锁文件）。
- 支持 Windows **WinSxS 组件分析与 DISM 修复诊断**、冗余第三方驱动清理、回收站单独确认以及大文件空间占用分析。

### 10. 内存整理（Memory Trim）
- 采用参考 Mem Reduct 架构以纯 Rust 实现的 **8 区域 Windows NT 内核清理管线**，提供轻量、标准、深度三档手动清理（可选在托盘菜单绑定鼠标中键快捷触发）。
- 内置关键系统与反作弊进程排除保护，并在游戏期间手动整理时自动保护当前游戏进程树；清理前后在主窗口与胶囊 OSD 中展示精确已用内存、可用量及占用率变化。

### 11. 自动深浅主题切换（Auto Theme / SolarSwitch P5）
- 支持本机日出/日落计算（结合 WinRT 地理定位）与固定时间调度自动切换 Windows 浅色/深色主题。
- 支持推迟 1 小时、跳过本次、重置默认及随深浅模式自动切换鼠标光标方案；支持简体中文、英文与俄文。

### 12. Windows 安全中心（Security Center）
- 按需查询 Windows Security Center、Microsoft Defender 与防火墙健康状态，提供常用安全设置快捷入口，不捆绑第三方杀毒引擎，不常驻后台轮询守护。

### 13. 游戏模式与增强监控悬浮窗（Game Mode）
- 采用 `GameBoost > GameThrottle` 进程租约仲裁，支持游戏内手动改动识别与退出时有序恢复基线，并支持仅在游戏模式期间生效的 NVIDIA P0 超频读回校验与安全卸载。
- 无注入 ETW + Direct2D 监控悬浮窗支持实时 FPS、1% Low 帧、加权 CPU 频率及系统统计指标，兼容窗口化客户区吸附与热重绑。

### 14. 驱动备份与自检维护（Drivers & Maintenance）
- 读取本机 BIOS / 机型 / 驱动摘要，提供官方支持页面入口与本机驱动一键备份。
- 支持配置备份/导入（兼容旧版 `H-Super` 备份格式）、内置只读自检（`--self-test`）与版本构建信息核对（`--version`）。

### 15. 外观主题、多语言与托盘控制（Settings & Tray）
- 基于原生 WinUI 3 控件（含动态宽度 `ComboBox` 与统一圆角反馈），支持 `Mica` / `Acrylic` / `Solid` 窗口材质与跟随系统/浅色/深色主题。
- 核心设置与自动切换主题页面支持简体中文、英文与俄文；较新的 WinUI 页面（安全中心、磁盘清理、弹窗拦截、游戏模式）当前以简体中文为主。
- 支持自定义托盘右键菜单展示项并优化打开响应速度与开机自启可靠性。

---

## 安装与使用

### 安装与运行
1. 从 [Releases](https://github.com/Eureka-o/MagicDeck/releases) 下载单文件 `MagicDeck.exe`（可配合 `SHA256SUMS.txt` 校验完整性）。
2. `MagicDeck.exe` 内置原生自安装、升级与卸载向导（与 H-Super 选项一致）：直接运行即可将程序部署至 `%ProgramFiles%\MagicDeck`、配置开机自启并在托盘静默驻留（无需额外安装包）。

### 常用命令行参数

| 参数 | 说明 |
| --- | --- |
| `--version` / `-V` | 输出当前版本号、Git 短提交号与构建日期 |
| `--tray` | 以托盘后台守护模式启动 |
| `--window [page]` | 打开主窗口（可指定页面：`home`、`performance`、`gpu`、`cooling`、`game_mode`、`battery_display`、`auto_theme`、`input`、`cleaner`、`security`、`popup_blocker`、`drivers`、`system`） |
| `--self-test` | 执行只读硬件与渲染自检（不修改任何系统或硬件配置） |
| `--takeover-oem` / `--restore-oem` | 接管或恢复官方电脑管家 / OSD 服务 |
| `--install [opts]` / `--uninstall [opts]` | 执行安装或卸载流程 |

---

## 从源码构建

环境要求：Windows 10/11 x64、Rust 工具链（`2021` edition）。

```powershell
# 运行单元测试（默认特性包含 ui-winui 与 auto-theme-p5）
cargo test --locked

# 编译 Release 单文件（target\release\MagicDeck.exe）
cargo build --locked --release
```

---

## 安全与免责声明

1. **非官方独立项目声明**：MagicDeck 为独立开源项目，与荣耀（HONOR）、华为（HUAWEI）、Microsoft、NVIDIA、Intel 或其他硬件厂商没有任何隶属、授权或背书关系。
2. **硬件与超频风险**：性能模式（含狂战 5 档）、CPU/GPU 功耗与温度上限调节、NVIDIA 核心/显存超频、自定义风扇曲线及核显/独显切换均通过底层 BIOS/WMI、IOCTL 或驱动 API 执行。错误或激进的设置可能导致系统蓝屏死机、过热降频、缩短硬件寿命，或在厂商条款下影响保修资格，请务必在设备散热能力范围内谨慎调整。
3. **系统清理与维护风险**：磁盘清理（含 WinSxS 修复、冗余驱动移除、应用缓存清理）与内存整理会直接修改或删除本地文件、注册表项与驱动状态。清理前请确保重要数据已备份，系统维护项与回收站清理需自行核对后再确认执行。
4. **官方服务接管与恢复**：启用「完全接管」模式（或执行 `--takeover-oem`）会停用或接管部分官方电脑管家、OSD 及更新服务以消除快捷键与模式冲突；如需恢复原厂状态，可在设置中一键回退或运行 `MagicDeck.exe --restore-oem`（卸载前也需先完成原厂回退）。
5. **无担保条款（AS-IS）**：本项目按 **GNU General Public License v3.0 only (`GPL-3.0-only`)** 的「按现状（AS-IS）」条款提供，不附带任何明示或默示担保（包括但不限于适销性、特定用途适用性或无故障保证）。因使用、误配置或未授权修改本软件所引起的任何直接或间接硬件损坏、数据丢失或业务中断，作者及贡献者均不承担任何责任。

---

## 致谢与许可证

MagicDeck 在开发与协议探索过程中借鉴或沿用了以下开源项目的工作，特此向原作者与贡献者致谢：

- **[H-Super](https://github.com/gregsuper/H-Super)**（`GPL-3.0-only`）—— 本项目基于 H-Super 的纯 Rust Win32 / Direct2D 架构、HONOR/HUAWEI ACPI WMI 与 HID 通信实现、Direct2D 胶囊 OSD、自定义风扇曲线、显示控制、多语言框架与自安装流程演进而来。
- **[art14-helper](https://github.com/hrach-gevorgyan/art14-helper)**（by `hrach-gevorgyan`，`GPL-3.0`）—— 早期荣耀笔记本 ACPI-WMI 与 Goodix 触控板 HID 协议研究与开源工具灵感来源。
- **[G-Helper](https://github.com/seerge/g-helper)**（by `seerge`，`GPL-3.0`）—— 轻量化单文件笔电控制中心设计哲学、电池充电区间保护预设与托盘交互参考。
- **[SolarSwitch](https://github.com/Eureka-o/SolarSwitch)**（by `Eureka-o`，`MIT`，commit `0485897df21e01a13334a5274c844890be425dee`）—— 自动深浅主题切换的太阳位置算法、Personalize 切换与鼠标光标方案逻辑，详见 `src/features/auto_theme/SOLARSWITCH-LICENSE.txt`。
- **[Mem Reduct](https://github.com/henrypp/memreduct)**（by `Henry++`，`GPL-3.0`）—— 8 区域 Windows NT 内核内存清理管线架构参考（由 MagicDeck 以纯 Rust 独立实现）。
- **Rust 开源生态**：`windows`、`windows-sys`、`windows-reactor`、`semver`、`serde`、`serde_json`、`chrono`、`embed-resource`。

本项目采用 **GNU General Public License v3.0 only (`GPL-3.0-only`)** 开源，完整条款见 [LICENSE](LICENSE)，第三方组件详细声明见 [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md)，代码签名策略见 [SIGNING.md](SIGNING.md)。
