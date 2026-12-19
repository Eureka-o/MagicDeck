use super::*;

pub fn parse_dism_recommend_cleanup(output: &str) -> bool {
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if (lower.contains("component store cleanup recommended") || line.contains("组件存储清理"))
            && (lower.contains("yes") || line.contains("是"))
        {
            return true;
        }
    }
    false
}

#[derive(Default)]
pub(super) struct WinsxsAnalysis {
    pub(super) status_text: String,
    pub(super) recommended: bool,
    pub(super) repair_suggested: bool,
    pub(super) reclaimable_bytes: u64,
    pub(super) file_count: u64,
    pub(super) note: String,
    pub(super) sample_paths: Vec<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct DismAnalyzeInfo {
    pub recommended: bool,
    pub recommendation_known: bool,
    pub reclaimable_bytes: u64,
    pub reclaimable_packages: u64,
}

pub fn parse_dism_size_bytes(raw: &str) -> Option<u64> {
    let clean = raw.trim();
    let num_end = clean
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != ',')
        .unwrap_or(clean.len());
    let num_str: String = clean[..num_end].chars().filter(|&c| c != ',').collect();
    let val = num_str.parse::<f64>().ok()?;
    let unit = clean[num_end..].trim().to_ascii_uppercase();
    let mult = if unit.starts_with("GB") || unit.starts_with("GIB") {
        1024.0 * 1024.0 * 1024.0
    } else if unit.starts_with("MB") || unit.starts_with("MIB") {
        1024.0 * 1024.0
    } else if unit.starts_with("KB") || unit.starts_with("KIB") {
        1024.0
    } else {
        1.0
    };
    Some((val * mult).round().max(0.0) as u64)
}

pub fn parse_dism_analyze_report(output: &str) -> DismAnalyzeInfo {
    let mut info = DismAnalyzeInfo::default();
    info.recommended = parse_dism_recommend_cleanup(output);
    for line in output.lines() {
        let Some((lhs, rhs)) = line.split_once(':').or_else(|| line.split_once('：')) else {
            continue;
        };
        let key = lhs.trim().to_ascii_lowercase();
        let val = rhs.trim();
        if key.contains("component store cleanup recommended") || lhs.contains("组件存储清理")
        {
            info.recommendation_known = matches!(
                val.to_ascii_lowercase().as_str(),
                "yes" | "no" | "是" | "否"
            );
        } else if key.contains("backups and disabled features")
            || key.contains("cache and temporary data")
            || lhs.contains("备份与已禁用的功能")
            || lhs.contains("缓存与临时数据")
        {
            if let Some(b) = parse_dism_size_bytes(val) {
                info.reclaimable_bytes = info.reclaimable_bytes.saturating_add(b);
            }
        } else if key.contains("number of reclaimable packages") || lhs.contains("可回收的软件包数") {
            if let Ok(cnt) = val.split_whitespace().next().unwrap_or("0").parse::<u64>() {
                info.reclaimable_packages = cnt;
            }
        }
    }
    info
}

pub(super) fn servicing_pending() -> bool {
    registry::hklm_key_exists(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
    ) || registry::hklm_key_exists(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\PackagesPending",
    )
}

pub(super) fn component_corruption_flag() -> bool {
    registry::get_hklm_dword(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\SideBySide\CorruptionFlags",
        "Flags",
    )
    .unwrap_or(0)
        != 0
}

pub(super) fn dism_path_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    [
        "scratch",
        "0x00000002",
        "0x00000003",
        "0x80070002",
        "0x80070003",
        "0x8007007b",
    ]
    .iter()
    .any(|code| lower.contains(code))
}

pub(super) fn dism_hint(error: &str) -> &'static str {
    let lower = error.to_ascii_lowercase();
    if lower.contains("0x800f081f") || lower.contains("0x800f0906") {
        "找不到修复源，请检查 Windows 更新连接或使用匹配的系统安装源。"
    } else if lower.contains("0x800f0831")
        || lower.contains("0x80073712")
        || lower.contains("0x80070490")
    {
        "组件清单可能缺失，请先检查并修复组件存储。"
    } else if lower.contains("0x800f082f") {
        "有待完成的系统维护，请重启后再试。"
    } else if dism_path_error(&lower) {
        "系统文件或路径缺失，请检查 CBS 日志和系统临时目录。"
    } else {
        "请查看 Windows 的 DISM 和 CBS 日志。"
    }
}

pub(super) fn classify_winsxs(
    result: Result<(String, bool), String>,
    pending: bool,
    corrupt: bool,
) -> WinsxsAnalysis {
    if pending || matches!(&result, Ok((_, true))) {
        return WinsxsAnalysis {
            status_text: "待重启".into(),
            note: "Windows 有尚未完成的维护，请重启后重新扫描。".into(),
            ..Default::default()
        };
    }
    match result {
        Err(error) => {
            let lower = error.to_ascii_lowercase();
            let repair = corrupt
                || ["0x800f0831", "0x800f081f", "0x80073712", "corrupt"]
                    .iter()
                    .any(|key| lower.contains(key));
            WinsxsAnalysis {
                status_text: if repair {
                    "建议修复"
                } else {
                    "分析失败"
                }
                .into(),
                note: format!("分析未完成。{} {error}", dism_hint(&error)),
                repair_suggested: repair,
                ..Default::default()
            }
        }
        Ok((out, _)) => {
            let parsed = parse_dism_analyze_report(&out);
            let count = parsed.reclaimable_packages;
            if corrupt {
                return WinsxsAnalysis {
                    status_text: "建议修复".into(),
                    note: "Windows 记录了组件存储异常。请先修复，再重新扫描。".into(),
                    repair_suggested: true,
                    ..Default::default()
                };
            }
            if !parsed.recommendation_known && count == 0 {
                return WinsxsAnalysis {
                    status_text: "分析不完整".into(),
                    note: "未识别到 DISM 的组件清理建议，请重新扫描。".into(),
                    ..Default::default()
                };
            }
            // Backups / disabled features and temporary data are overhead, not guaranteed savings.
            let recommended = parsed.recommended || count > 0;
            WinsxsAnalysis {
                status_text: if count > 0 {
                    format!("{count} 个旧包")
                } else if recommended { "建议清理".into() } else { "无需清理".into() },
                recommended,
                file_count: count,
                note: format!(
                    "DISM 报告备份、已禁用功能及缓存共 {}。实际可释放量取决于系统维护结果。仅调用组件清理，不重置更新基线。",
                    format_scan_size(parsed.reclaimable_bytes)
                ),
                ..Default::default()
            }
        }
    }
}

pub(super) fn analyze_winsxs_state(sys_root: &Path, is_elevated: bool) -> WinsxsAnalysis {
    if !is_elevated {
        return WinsxsAnalysis {
            status_text: "需管理员分析".into(),
            note: "请以管理员身份运行后重新扫描组件存储。".into(),
            ..Default::default()
        };
    }
    if servicing_pending() {
        return classify_winsxs(Ok((String::new(), false)), true, false);
    }
    let mut result = run_dism_command_with_progress("/AnalyzeComponentStore", &[], |_| {});
    if result.as_ref().is_err_and(|e| dism_path_error(e)) {
        // Retry read-only analysis once with the existing system temp directory.
        let scratch = sys_root.join("Temp");
        if scratch.is_dir() && !is_reparse_point(&scratch) {
            let arg = format!("/ScratchDir:{}", scratch.display());
            let log = format!("/LogPath:{}", scratch.join("MagicDeck-DISM.log").display());
            result =
                run_dism_command_with_progress("/AnalyzeComponentStore", &[&arg, &log], |_| {});
        }
    }
    if let Err(error) = &result {
        crate::maintenance::logger::warn(&format!("WinSxS AnalyzeComponentStore: {error}"));
    }
    classify_winsxs(result, servicing_pending(), component_corruption_flag())
}

pub(super) fn parse_dism_percent_token(chunk: &str) -> Option<u8> {
    let pct_pos = chunk.rfind('%')?;
    let before = chunk[..pct_pos].trim_end();
    let num_start = before
        .rfind(|c: char| !c.is_ascii_digit() && c != '.')
        .map(|i| i + before[i..].chars().next().map_or(0, char::len_utf8))
        .unwrap_or(0);
    let val = before[num_start..].parse::<f64>().ok()?;
    Some(val.round().clamp(0.0, 100.0) as u8)
}

pub(super) fn run_dism_command_with_progress(
    arg: &str,
    extra_args: &[&str],
    mut on_pct: impl FnMut(u8),
) -> Result<(String, bool), String> {
    let sys32 = std::env::var_os("SystemRoot")
        .map(|s| PathBuf::from(s).join(r"System32\Dism.exe"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\Dism.exe"));
    let mut cmd = Command::new(&sys32);
    cmd.args(["/English", "/Online", "/NoRestart", "/Cleanup-Image", arg]);
    if extra_args.is_empty() {
        if let Some(root) = sys32.parent().and_then(Path::parent) {
            let temp = root.join("Temp");
            if temp.is_dir() && !is_reparse_point(&temp) {
                if !root.join(r"Logs\DISM").is_dir() {
                    cmd.arg(format!(
                        "/LogPath:{}",
                        temp.join("MagicDeck-DISM.log").display()
                    ));
                }
                if arg != "/AnalyzeComponentStore" {
                    cmd.arg(format!("/ScratchDir:{}", temp.display()));
                }
            }
        }
    }
    if !extra_args.is_empty() {
        cmd.args(extra_args);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动 DISM 失败: {e}"))?;

    let err_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut ebuf = Vec::new();
            let _ = stderr.read_to_end(&mut ebuf);
            ebuf
        })
    });

    let mut all_out = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        let mut buf = [0u8; 512];
        let mut line_acc = String::new();
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 {
                break;
            }
            all_out.extend_from_slice(&buf[..n]);
            let piece = decode_windows_bytes(&buf[..n]);
            for ch in piece.chars() {
                if ch == '\r' || ch == '\n' {
                    if let Some(p) = parse_dism_percent_token(&line_acc) {
                        on_pct(p);
                    }
                    line_acc.clear();
                } else {
                    line_acc.push(ch);
                    if ch == '%' {
                        if let Some(p) = parse_dism_percent_token(&line_acc) {
                            on_pct(p);
                        }
                    }
                }
            }
        }
    }
    let status = child.wait().map_err(|e| format!("等待 DISM 结束失败: {e}"))?;
    let err_bytes = err_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stdout_txt = decode_windows_bytes(&all_out);
    let stderr_txt = decode_windows_bytes(&err_bytes);
    let combined = if stderr_txt.trim().is_empty() {
        stdout_txt
    } else {
        format!("{stdout_txt}\n{stderr_txt}")
    };

    let code = status.code().unwrap_or(-1);
    if code == 0 || code == 3010 {
        return Ok((combined, code == 3010));
    }

    let detail = combined
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && (l.starts_with("Error:") || l.contains("0x")))
        .take(3)
        .collect::<Vec<_>>()
        .join(" | ");
    let snippet = if !detail.is_empty() {
        detail
    } else {
        combined.trim().chars().take(180).collect::<String>()
    };
    Err(format!("退出码 {code} (0x{:08X}): {snippet}", code as u32))
}

pub(super) fn run_dism_command(arg: &str) -> Result<String, String> {
    let (txt, _) = run_dism_command_with_progress(arg, &[], |_| {})?;
    Ok(txt)
}

pub(super) fn windows_update_idle() -> bool {
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
        SERVICE_QUERY_STATUS, SERVICE_STATUS, SERVICE_STOPPED,
    };
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let service = OpenServiceW(scm, w!("wuauserv"), SERVICE_QUERY_STATUS);
        CloseServiceHandle(scm);
        if service.is_null() {
            return false;
        }
        let mut status = std::mem::zeroed::<SERVICE_STATUS>();
        let ok = QueryServiceStatus(service, &mut status);
        CloseServiceHandle(service);
        ok != 0 && status.dwCurrentState == SERVICE_STOPPED
    }
}
