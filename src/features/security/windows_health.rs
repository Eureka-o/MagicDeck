//! WSC adapter, loaded on demand from System32 (no extra runtime service).
//! Keep the raw HRESULT: S_FALSE explicitly means the WSC service is not
//! running, even if the function writes POOR into the output.
//! Microsoft contract:
//! https://learn.microsoft.com/windows/win32/api/wscapi/nf-wscapi-wscgetsecurityproviderhealth
//! https://learn.microsoft.com/windows/win32/api/wscapi/ne-wscapi-wsc_security_provider_health

use super::{AvHealth, QueryError};

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const WSC_FIREWALL: u32 = 0x1;
const WSC_AUTOUPDATE: u32 = 0x2;
const WSC_ANTIVIRUS: u32 = 0x4;
const WSC_ANTISPYWARE: u32 = 0x8;
const WSC_UAC: u32 = 0x20;
const WSC_SERVICE: u32 = 0x40;
const UNKNOWN_HEALTH: i32 = -1;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderHealthSummary {
    pub antivirus: Option<AvHealth>,
    pub antispyware: Option<AvHealth>,
    pub firewall: Option<AvHealth>,
    pub auto_update: Option<AvHealth>,
    pub uac: Option<AvHealth>,
    pub service: Option<AvHealth>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredProduct {
    pub display_name: String,
    pub product_state: u32,
    pub enabled: bool,
    pub defs_up_to_date: bool,
    pub exe_path: String,
}

impl RegisteredProduct {
    pub fn exe_basename(&self) -> Option<String> {
        let raw = self.exe_path.trim();
        if raw.is_empty() || raw.contains("://") {
            return None;
        }
        let name = raw.rsplit(['\\', '/']).next()?.trim();
        if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        }
    }

    pub fn is_windows_defender(&self) -> bool {
        let lower = self.display_name.to_ascii_lowercase();
        lower.contains("windows defender") || lower.contains("microsoft defender")
    }
}

/// Orders registered products so enabled third-party suites come before disabled entries
/// and before passive Windows Defender (matching Windows Security Center takeover order).
pub(crate) fn sort_products(products: &mut [RegisteredProduct]) {
    products.sort_by_key(|p| (!p.enabled, p.is_windows_defender()));
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegisteredSecurityProducts {
    pub antivirus: Vec<RegisteredProduct>,
    pub firewall: Vec<RegisteredProduct>,
}

/// Decodes `root\SecurityCenter2` `productState` bitmask into `(enabled, defs_up_to_date)`.
/// Verified against Windows Defender `397568` (`0x061100`): enabled = true, up_to_date = true.
pub fn decode_product_state(state: u32) -> (bool, bool) {
    let enabled = (state & 0x1000) != 0;
    let defs_up_to_date = (state & 0x0010) == 0;
    (enabled, defs_up_to_date)
}

/// Classify a Windows error without ever promoting an unknown HRESULT to
/// success. Common service and provider failures get a stable UI category.
fn classify_error(hr: i32) -> QueryError {
    match hr as u32 {
        0x8007_0005 => QueryError::AccessDenied,
        0x8007_0422 | 0x8007_0426 | 0x8007_06ba => QueryError::ServiceUnavailable,
        0x8007_05b4 | 0x8007_0102 => QueryError::Timeout,
        0x8000_4001 | 0x8007_0032 | 0x8007_007e | 0x8007_007f | 0x8007_0002 => {
            QueryError::Unsupported
        }
        _ => QueryError::Other,
    }
}

fn interpret_health(hr: i32, health: i32) -> Result<AvHealth, QueryError> {
    match hr {
        S_OK => match health {
            0 => Ok(AvHealth::Good),
            1 => Ok(AvHealth::NotMonitored),
            2 => Ok(AvHealth::Poor),
            3 => Ok(AvHealth::Snoozed),
            _ => Err(QueryError::Other),
        },
        S_FALSE => Err(QueryError::ServiceUnavailable),
        other => Err(classify_error(other)),
    }
}

#[cfg(windows)]
fn with_wsc_fn<R>(
    f: impl FnOnce(unsafe extern "system" fn(u32, *mut i32) -> i32) -> R,
) -> Result<R, QueryError> {
    use windows::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    struct Module(HMODULE);
    impl Drop for Module {
        fn drop(&mut self) {
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }

    let module = Module(
        unsafe {
            LoadLibraryExW(
                windows::core::w!("wscapi.dll"),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|error| classify_error(error.code().0))?,
    );

    let address = unsafe {
        GetProcAddress(module.0, windows::core::s!("WscGetSecurityProviderHealth"))
    }
    .ok_or(QueryError::Unsupported)?;

    let query: unsafe extern "system" fn(u32, *mut i32) -> i32 =
        unsafe { std::mem::transmute(address) };
    Ok(f(query))
}

#[cfg(windows)]
pub fn query_av_health() -> Result<AvHealth, QueryError> {
    with_wsc_fn(|query| {
        let mut health = UNKNOWN_HEALTH;
        let hr = unsafe { query(WSC_ANTIVIRUS, &mut health) };
        interpret_health(hr, health)
    })?
}

#[cfg(not(windows))]
pub fn query_av_health() -> Result<AvHealth, QueryError> {
    Err(QueryError::Unsupported)
}

#[cfg(windows)]
pub fn query_all_providers() -> Result<ProviderHealthSummary, QueryError> {
    with_wsc_fn(|query| {
        let ask = |mask: u32| -> Option<AvHealth> {
            let mut h = UNKNOWN_HEALTH;
            let hr = unsafe { query(mask, &mut h) };
            interpret_health(hr, h).ok()
        };
        ProviderHealthSummary {
            antivirus: ask(WSC_ANTIVIRUS),
            antispyware: ask(WSC_ANTISPYWARE),
            firewall: ask(WSC_FIREWALL),
            auto_update: ask(WSC_AUTOUPDATE),
            uac: ask(WSC_UAC),
            service: ask(WSC_SERVICE),
        }
    })
}

#[cfg(not(windows))]
pub fn query_all_providers() -> Result<ProviderHealthSummary, QueryError> {
    Err(QueryError::Unsupported)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvSummaryTone {
    Healthy,
    Warning,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvSummary {
    pub title: String,
    pub detail: Option<String>,
    pub tone: AvSummaryTone,
}

/// Shared protection summary used by Home, Security Hero, and Overview.
/// Never invents a Defender label when products are missing, ambiguous, or unavailable.
pub fn summarize_av_status(
    overall: Result<AvHealth, QueryError>,
    products: &[RegisteredProduct],
    defender_passive: Option<bool>,
) -> AvSummary {
    let enabled: Vec<&RegisteredProduct> = products
        .iter()
        .filter(|p| p.enabled && !p.display_name.trim().is_empty())
        .collect();
    let unique_name = (enabled.len() == 1).then(|| enabled[0].display_name.trim());
    let unique_is_defender = enabled.len() == 1 && enabled[0].is_windows_defender();
    let passive_note = (defender_passive == Some(true) && !unique_is_defender)
        .then(|| "Windows Defender 处于被动模式".to_string());

    match overall {
        Ok(AvHealth::Good) => match unique_name {
            Some(name) => AvSummary {
                title: format!("{name}正在保护"),
                detail: passive_note,
                tone: AvSummaryTone::Healthy,
            },
            None => AvSummary {
                title: "防护状态正常 · 提供方待确认".into(),
                detail: None,
                tone: AvSummaryTone::Healthy,
            },
        },
        Ok(AvHealth::Poor) => AvSummary {
            title: match unique_name {
                Some(name) => format!("{name} · 需要处理"),
                None => "防病毒保护需要处理".into(),
            },
            detail: passive_note,
            tone: AvSummaryTone::Warning,
        },
        Ok(AvHealth::Snoozed) => AvSummary {
            title: match unique_name {
                Some(name) => format!("{name} · 保护已暂停"),
                None => "防病毒保护已暂停".into(),
            },
            detail: passive_note,
            tone: AvSummaryTone::Warning,
        },
        Ok(AvHealth::NotMonitored) => AvSummary {
            title: "Windows 未监视防病毒状态".into(),
            detail: None,
            tone: AvSummaryTone::Unknown,
        },
        Err(_) => AvSummary {
            title: "暂时无法确认".into(),
            detail: None,
            tone: AvSummaryTone::Unknown,
        },
    }
}

#[cfg(windows)]
fn query_wsc_product_list(
    provider: windows::Win32::System::SecurityCenter::WSC_SECURITY_PROVIDER,
) -> Option<Vec<RegisteredProduct>> {
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::SecurityCenter::{
        IWSCProductList, WSCProductList, WSC_SECURITY_PRODUCT_STATE_ON,
        WSC_SECURITY_PRODUCT_UP_TO_DATE,
    };

    unsafe {
        let init_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let need_uninit = init_hr.is_ok();
        // RPC_E_CHANGED_MODE (0x80010106) means COM is already initialized on this thread.
        if init_hr.is_err() && init_hr.0 as u32 != 0x8001_0106 {
            return None;
        }
        let result = (|| -> windows::core::Result<Vec<RegisteredProduct>> {
            let list: IWSCProductList =
                CoCreateInstance(&WSCProductList, None, CLSCTX_INPROC_SERVER)?;
            list.Initialize(provider)?;
            let count = list.Count()?.max(0) as u32;
            let mut out = Vec::with_capacity(count as usize);
            for idx in 0..count {
                let Ok(item) = list.get_Item(idx) else {
                    continue;
                };
                let name = item.ProductName().map(|b| b.to_string()).unwrap_or_default();
                if name.trim().is_empty() {
                    continue;
                }
                let state = item.ProductState().map(|s| s.0).unwrap_or(-1);
                let enabled = state == WSC_SECURITY_PRODUCT_STATE_ON.0;
                let defs_up_to_date = item
                    .SignatureStatus()
                    .map(|s| s == WSC_SECURITY_PRODUCT_UP_TO_DATE)
                    .unwrap_or(false);
                let exe_path = item
                    .RemediationPath()
                    .map(|b| b.to_string())
                    .unwrap_or_default();
                out.push(RegisteredProduct {
                    display_name: name,
                    product_state: state as u32,
                    enabled,
                    defs_up_to_date,
                    exe_path,
                });
            }
            sort_products(&mut out);
            Ok(out)
        })();
        if need_uninit {
            CoUninitialize();
        }
        result.ok()
    }
}

#[cfg(windows)]
pub fn query_registered_products() -> RegisteredSecurityProducts {
    use windows::Win32::System::SecurityCenter::{
        WSC_SECURITY_PROVIDER_ANTIVIRUS, WSC_SECURITY_PROVIDER_FIREWALL,
    };
    let antivirus = query_wsc_product_list(WSC_SECURITY_PROVIDER_ANTIVIRUS).unwrap_or_default();
    let firewall = query_wsc_product_list(WSC_SECURITY_PROVIDER_FIREWALL).unwrap_or_default();
    RegisteredSecurityProducts {
        antivirus,
        firewall,
    }
}

#[cfg(not(windows))]
pub fn query_registered_products() -> RegisteredSecurityProducts {
    RegisteredSecurityProducts::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_successful_health_enum_values() {
        assert_eq!(WSC_ANTIVIRUS, 4);
        assert_eq!(interpret_health(S_OK, 0), Ok(AvHealth::Good));
        assert_eq!(interpret_health(S_OK, 1), Ok(AvHealth::NotMonitored));
        assert_eq!(interpret_health(S_OK, 2), Ok(AvHealth::Poor));
        assert_eq!(interpret_health(S_OK, 3), Ok(AvHealth::Snoozed));
    }

    #[test]
    fn undefined_output_never_indicates_protection() {
        for value in [UNKNOWN_HEALTH, 4, i32::MIN, i32::MAX] {
            assert_eq!(interpret_health(S_OK, value), Err(QueryError::Other));
        }
    }

    #[test]
    fn service_unavailable_ignores_the_output() {
        for output in [UNKNOWN_HEALTH, 0, 1, 2, 3] {
            assert_eq!(
                interpret_health(S_FALSE, output),
                Err(QueryError::ServiceUnavailable)
            );
        }
    }

    #[test]
    fn failed_or_unknown_hresult_ignores_the_output() {
        for (hr, error) in [
            (0x8007_0005u32 as i32, QueryError::AccessDenied),
            (0x8007_0426u32 as i32, QueryError::ServiceUnavailable),
            (0x8007_05b4u32 as i32, QueryError::Timeout),
            (0x8007_007eu32 as i32, QueryError::Unsupported),
            (0x8000_4005u32 as i32, QueryError::Other),
            (2, QueryError::Other),
        ] {
            for output in [UNKNOWN_HEALTH, 0, 2] {
                assert_eq!(interpret_health(hr, output), Err(error));
            }
        }
    }

    #[test]
    fn decodes_defender_product_state_bits() {
        assert_eq!(decode_product_state(397_568), (true, true));
        assert_eq!(decode_product_state(397_584), (true, false));
        assert_eq!(decode_product_state(393_472), (false, true));
        assert_eq!(decode_product_state(266_240), (true, true));
    }

    #[test]
    fn sorts_enabled_third_party_av_first() {
        let mut list = vec![
            RegisteredProduct {
                display_name: "Windows Defender".into(),
                product_state: 393_472,
                enabled: false,
                defs_up_to_date: true,
                exe_path: "windowsdefender://".into(),
            },
            RegisteredProduct {
                display_name: "火绒安全软件".into(),
                product_state: 266_240,
                enabled: true,
                defs_up_to_date: true,
                exe_path: r"D:\Program Files\Huorong\Sysdiag\bin\wsctrlsvc.exe".into(),
            },
        ];
        sort_products(&mut list);
        assert_eq!(list[0].display_name, "火绒安全软件");
        assert!(list[0].enabled);
    }

    #[test]
    fn summarizes_huorong_defender_multi_av_and_unavailable_states() {
        let huorong = RegisteredProduct {
            display_name: "火绒安全软件".into(),
            product_state: 0,
            enabled: true,
            defs_up_to_date: true,
            exe_path: r"D:\Program Files\Huorong\Sysdiag\bin\wsctrlsvc.exe".into(),
        };
        let defender_off = RegisteredProduct {
            display_name: "Windows Defender".into(),
            product_state: 1,
            enabled: false,
            defs_up_to_date: true,
            exe_path: "windowsdefender://".into(),
        };
        let defender_on = RegisteredProduct {
            display_name: "Windows Defender".into(),
            product_state: 0,
            enabled: true,
            defs_up_to_date: true,
            exe_path: "windowsdefender://".into(),
        };

        // 1. Huorong active + Defender passive
        let s1 = summarize_av_status(Ok(AvHealth::Good), &[huorong.clone(), defender_off], Some(true));
        assert_eq!(s1.title, "火绒安全软件正在保护");
        assert_eq!(s1.detail.as_deref(), Some("Windows Defender 处于被动模式"));
        assert_eq!(s1.tone, AvSummaryTone::Healthy);

        // 2. Defender only (no passive note)
        let s2 = summarize_av_status(Ok(AvHealth::Good), &[defender_on.clone()], Some(true));
        assert_eq!(s2.title, "Windows Defender正在保护");
        assert_eq!(s2.detail, None);

        // 3. Multiple AV enabled (ambiguous) -> never guess a name
        let s3 = summarize_av_status(Ok(AvHealth::Good), &[huorong, defender_on], None);
        assert_eq!(s3.title, "防护状态正常 · 提供方待确认");
        assert_eq!(s3.tone, AvSummaryTone::Healthy);

        // 4. Service unavailable / timeout -> never default to Defender
        let s4 = summarize_av_status(Err(QueryError::ServiceUnavailable), &[], None);
        assert_eq!(s4.title, "暂时无法确认");
        assert_eq!(s4.tone, AvSummaryTone::Unknown);
        assert!(!s4.title.contains("Defender"));

        // 5. Missing products while overall healthy -> provider pending
        let s5 = summarize_av_status(Ok(AvHealth::Good), &[], None);
        assert_eq!(s5.title, "防护状态正常 · 提供方待确认");
        assert!(!s5.title.contains("Defender"));
    }
}
