//! Process elevation checks, per-call privilege enabling, and UAC one-shot delegation.

use std::sync::OnceLock;

static ELEVATED: OnceLock<bool> = OnceLock::new();

pub fn is_elevated() -> bool {
    *ELEVATED.get_or_init(|| {
        #[cfg(windows)]
        unsafe {
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            use windows::Win32::Security::{
                GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
            };
            use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elev = TOKEN_ELEVATION::default();
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elev as *mut _ as *mut _),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elev.TokenIsElevated != 0
        }
        #[cfg(not(windows))]
        {
            false
        }
    })
}

/// Runs `f` with every privilege held by the process token enabled on the current thread.
#[cfg(windows)]
pub fn with_all_enabled<T>(f: impl FnOnce() -> T) -> T {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, GetTokenInformation, ImpersonateSelf, RevertToSelf,
        SecurityImpersonation, TokenPrivileges, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_IMPERSONATE, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, OpenThreadToken};

    unsafe {
        let mut proc_token = HANDLE::default();
        if windows::Win32::System::Threading::OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY,
            &mut proc_token,
        )
        .is_err()
        {
            return f();
        }
        let mut needed = 0u32;
        let _ = GetTokenInformation(proc_token, TokenPrivileges, None, 0, &mut needed);
        if needed == 0 {
            let _ = CloseHandle(proc_token);
            return f();
        }
        let mut buf = vec![0u8; needed as usize];
        if GetTokenInformation(
            proc_token,
            TokenPrivileges,
            Some(buf.as_mut_ptr() as *mut _),
            needed,
            &mut needed,
        )
        .is_err()
        {
            let _ = CloseHandle(proc_token);
            return f();
        }
        let _ = CloseHandle(proc_token);

        let tp = &mut *(buf.as_mut_ptr() as *mut TOKEN_PRIVILEGES);
        let count = tp.PrivilegeCount as usize;
        let slice = std::slice::from_raw_parts_mut(tp.Privileges.as_mut_ptr(), count);
        for item in slice {
            item.Attributes = LUID_AND_ATTRIBUTES {
                Luid: item.Luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }
            .Attributes;
        }

        let mut had_thread_token = false;
        let mut thread_token = HANDLE::default();
        if OpenThreadToken(
            GetCurrentThread(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY | TOKEN_IMPERSONATE,
            true,
            &mut thread_token,
        )
        .is_ok()
        {
            had_thread_token = true;
        } else if ImpersonateSelf(SecurityImpersonation).is_ok() {
            let _ = OpenThreadToken(
                GetCurrentThread(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY | TOKEN_IMPERSONATE,
                true,
                &mut thread_token,
            );
        }

        if !thread_token.is_invalid() {
            let _ = AdjustTokenPrivileges(thread_token, false, Some(tp), 0, None, None);
            let out = f();
            let _ = CloseHandle(thread_token);
            if !had_thread_token {
                let _ = RevertToSelf();
            }
            out
        } else {
            f()
        }
    }
}

/// Launches the current executable elevated via UAC (`ShellExecuteW("runas")`) for a `--set-*` change.
#[cfg(windows)]
pub fn run_elevated_copy(name: &str, value: &str, lang_arg: Option<&str>) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::Win32::Foundation::CloseHandle;

    let exe = std::env::current_exe().map_err(|e| format!("Executable path unknown: {e}"))?;
    let mut args = format!("--set-{name} \"{value}\"");
    if let Some(lang) = lang_arg {
        args.push(' ');
        args.push_str(lang);
    }

    let to_wide = |s: &std::ffi::OsStr| -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    };
    let verb = to_wide(std::ffi::OsStr::new("runas"));
    let file = to_wide(exe.as_os_str());
    let params = to_wide(std::ffi::OsStr::new(&args));

    unsafe {
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if ShellExecuteExW(&mut sei).is_err() {
            return Err("UAC prompt was cancelled or failed.".to_string());
        }
        if sei.hProcess.is_invalid() {
            return Err("Elevated helper process did not start.".to_string());
        }
        WaitForSingleObject(sei.hProcess, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(sei.hProcess, &mut code);
        let _ = CloseHandle(sei.hProcess);
        match code {
            0 => Ok(()),
            2 => Err(format!("Unknown setting or value: {name}={value}")),
            _ => Err(format!("Elevated operation failed (exit code {code}).")),
        }
    }
}
