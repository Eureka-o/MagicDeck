//! Windows Security Center & Microsoft Defender control adapters.
//! Zero bundled antivirus engine, zero background polling daemons.
//! All reads/writes run on demand via WSC API, native WMI COM, netsh, and
//! `%ProgramFiles%\Windows Defender\MpCmdRun.exe`.

pub mod defender;
pub mod firewall;
mod windows_health;

pub use windows_health::{
    decode_product_state, query_all_providers, query_av_health, query_registered_products,
    summarize_av_status, AvSummary, AvSummaryTone, ProviderHealthSummary, RegisteredProduct,
    RegisteredSecurityProducts,
};

pub const WINDOWS_SECURITY_URI: &str = "windowsdefender:";
pub const URI_THREAT: &str = "windowsdefender://threat/";
pub const URI_NETWORK: &str = "windowsdefender://network/";
pub const URI_APPBROWSER: &str = "windowsdefender://appbrowser/";
pub const URI_HISTORY: &str = "windowsdefender://history/";
pub const URI_EXCLUSIONS: &str = "windowsdefender://exclusions/";
pub const URI_SETTINGS: &str = "windowsdefender://settings/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvHealth {
    Good,
    NotMonitored,
    Poor,
    Snoozed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryError {
    ServiceUnavailable,
    AccessDenied,
    Timeout,
    Unsupported,
    Other,
}

/// Opens a Windows Security Center sub-page, falling back to the root URI if the
/// OS build rejects a deep link. Only pass trusted `windowsdefender:` constants.
#[cfg(windows)]
pub fn open_security_page(uri: &str) -> Result<(), String> {
    if crate::native::win32::open_shell_target(uri).is_ok() {
        Ok(())
    } else if uri != WINDOWS_SECURITY_URI {
        crate::native::win32::open_shell_target(WINDOWS_SECURITY_URI)
    } else {
        Err("Could not open Windows Security".into())
    }
}
