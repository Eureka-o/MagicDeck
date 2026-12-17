//! Process-level DLL and path hardening applied before loading optional libraries.

#[cfg(windows)]
pub fn apply(is_elevated: bool) -> Vec<&'static str> {
    use windows::Win32::System::LibraryLoader::{
        SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    use windows::Win32::System::Threading::{
        SetProcessMitigationPolicy, ProcessImageLoadPolicy, ProcessRedirectionTrustPolicy,
    };

    #[repr(C)]
    struct MitigationFlags {
        flags: u32,
    }

    let mut applied = Vec::new();
    unsafe {
        if SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32).is_ok() {
            applied.push("System32-only DLLs");
        }
        if is_elevated {
            // Bit 2 = PreferSystem32Images
            let img = MitigationFlags { flags: 0x4 };
            if SetProcessMitigationPolicy(
                ProcessImageLoadPolicy,
                &img as *const _ as *const _,
                std::mem::size_of::<MitigationFlags>(),
            )
            .is_ok()
            {
                applied.push("System32 images first");
            }

            // Bit 0 = EnforceRedirectionTrust
            let trust = MitigationFlags { flags: 0x1 };
            if SetProcessMitigationPolicy(
                ProcessRedirectionTrustPolicy,
                &trust as *const _ as *const _,
                std::mem::size_of::<MitigationFlags>(),
            )
            .is_ok()
            {
                applied.push("redirection trust");
            }
        }
    }
    applied
}

#[cfg(not(windows))]
pub fn apply(_is_elevated: bool) -> Vec<&'static str> {
    Vec::new()
}
