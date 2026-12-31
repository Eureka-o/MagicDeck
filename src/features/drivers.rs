use crate::native::registry;
use crate::native::win32;
use serde::Serialize;
use std::os::windows::process::CommandExt;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const LAPTOP_BRANCH: &str = "CMCG10000120";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverProfile {
    pub device_name: String,
    pub c_version: String,
    pub product_name: String,
    pub bios_version: String,
    pub identifiers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverPackage {
    pub title: String,
    pub category: String,
    pub version: String,
    pub release_date: Option<String>,
    pub download_url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverCatalogResult {
    pub offering_code: Option<String>,
    pub packages: Vec<DriverPackage>,
}

pub fn read_profile() -> DriverProfile {
    let vendor = crate::hardware::vendor::LaptopVendor::detect();
    let vendor_keys = if vendor.is_huawei() {
        [r"SOFTWARE\Huawei\BIOS", r"SOFTWARE\HONOR\BIOS"]
    } else {
        [r"SOFTWARE\HONOR\BIOS", r"SOFTWARE\Huawei\BIOS"]
    };
    let bios_key = r"HARDWARE\DESCRIPTION\System\BIOS";

    let device_ex = vendor_keys
        .iter()
        .find_map(|k| registry::read_hklm_string(k, "DeviceTypeEx"))
        .unwrap_or_default();
    let c_version = vendor_keys
        .iter()
        .find_map(|k| registry::read_hklm_string(k, "CVersion"))
        .unwrap_or_default();
    let product = registry::read_hklm_string(bios_key, "SystemProductName").unwrap_or_default();
    let family = registry::read_hklm_string(bios_key, "SystemFamily").unwrap_or_default();
    let sku = registry::read_hklm_string(bios_key, "SystemSKU").unwrap_or_default();
    let bios_version = registry::read_hklm_string(bios_key, "BIOSVersion").unwrap_or_default();

    let mut identifiers = Vec::new();
    for raw in [&device_ex, &c_version, &product, &family, &sku] {
        let s = raw.trim();
        if !s.is_empty() && !identifiers.iter().any(|x: &String| x.eq_ignore_ascii_case(s)) {
            identifiers.push(s.to_string());
        }
    }

    let device_name = if !device_ex.trim().is_empty() {
        device_ex.trim().to_string()
    } else if !product.trim().is_empty() {
        product.trim().to_string()
    } else {
        vendor.default_laptop_name().to_string()
    };

    DriverProfile {
        device_name,
        c_version: c_version.trim().to_string(),
        product_name: product.trim().to_string(),
        bios_version: bios_version.trim().to_string(),
        identifiers,
    }
}

pub fn huawei_support_url() -> String {
    match crate::i18n::resolved_lang() {
        "ru" => "https://consumer.huawei.com/ru/support/laptops/".to_string(),
        "zh" => "https://consumer.huawei.com/cn/support/laptops/".to_string(),
        _ => "https://consumer.huawei.com/en/support/laptops/".to_string(),
    }
}

pub fn winhttp_get_text_public(url: &str) -> Result<String, String> {
    winhttp_get_bytes(url).map(|b| String::from_utf8_lossy(&b).to_string())
}

pub fn winhttp_get_bytes_public(url: &str) -> Result<Vec<u8>, String> {
    winhttp_get_bytes(url)
}

fn curl_get(url: &str) -> Result<String, String> {
    winhttp_get_bytes(url).map(|b| String::from_utf8_lossy(&b).to_string())
}

fn winhttp_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    winhttp_get_to_writer(url, &mut bytes, false, None)?;
    Ok(bytes)
}

/// The same validated transport serves small metadata/updater requests and
/// streamed driver packages. The latter additionally enforce the final URL.
fn winhttp_get_to_writer(
    url: &str,
    writer: &mut impl std::io::Write,
    trusted_driver: bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<u64, String> {
    use super::http_body::check_cancelled;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
        WinHttpQueryHeaders, WinHttpQueryOption, WinHttpReadData, WinHttpReceiveResponse,
        WinHttpSendRequest, WinHttpSetTimeouts, URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_FLAG_NUMBER,
        WINHTTP_QUERY_STATUS_CODE, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_OPTION_URL,
    };

    check_cancelled(cancel)?;
    let wurl = HSTRING::from(url);
    let mut host_buf = [0u16; 256];
    let mut path_buf = [0u16; 4096];
    let mut extra_buf = [0u16; 4096];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: windows::core::PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: windows::core::PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        lpszExtraInfo: windows::core::PWSTR(extra_buf.as_mut_ptr()),
        dwExtraInfoLength: extra_buf.len() as u32,
        ..Default::default()
    };

    unsafe {
        WinHttpCrackUrl(wurl.as_wide(), 0, &mut comps)
            .map_err(|e| format!("WinHttpCrackUrl failed: {e}"))?;
    }
    let host = String::from_utf16_lossy(&host_buf[..comps.dwHostNameLength as usize]);
    let mut path = String::from_utf16_lossy(&path_buf[..comps.dwUrlPathLength as usize]);
    if path.is_empty() {
        path.push('/');
    }
    let extra = String::from_utf16_lossy(&extra_buf[..comps.dwExtraInfoLength as usize]);
    path.push_str(extra.split('#').next().unwrap_or(""));
    let is_https = comps.nScheme.0 == 2; // INTERNET_SCHEME_HTTPS

    unsafe {
        let session = WinHttpOpen(
            windows::core::w!("MagicDeck"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        // Cancellation is cooperative and never closes a request from another
        // thread. Bound blocking network phases for all WinHTTP callers.
        if let Err(e) = WinHttpSetTimeouts(session, 15_000, 15_000, 30_000, 30_000) {
            let _ = WinHttpCloseHandle(session);
            return Err(format!("Failed to configure download timeouts: {e}"));
        }

        let whost = HSTRING::from(host);
        let conn = WinHttpConnect(session, &whost, comps.nPort, 0);
        if conn.is_null() {
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpConnect failed".into());
        }

        let wpath = HSTRING::from(path);
        let flags = if is_https {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
        let req = WinHttpOpenRequest(
            conn,
            windows::core::w!("GET"),
            &wpath,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        );
        if req.is_null() {
            let _ = WinHttpCloseHandle(conn);
            let _ = WinHttpCloseHandle(session);
            return Err("WinHttpOpenRequest failed".into());
        }

        let result = (|| {
            check_cancelled(cancel)?;
            let sent = WinHttpSendRequest(req, None, None, 0, 0, 0);
            check_cancelled(cancel)?;
            sent.map_err(|e| format!("HTTP request failed: {e}"))?;
            let received = WinHttpReceiveResponse(req, std::ptr::null_mut());
            check_cancelled(cancel)?;
            received.map_err(|e| format!("HTTP response failed: {e}"))?;
            let mut status_code = 0u32;
            let mut status_len = std::mem::size_of::<u32>() as u32;
            WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status_code as *mut u32 as *mut _),
                &mut status_len,
                std::ptr::null_mut(),
            )
            .map_err(|e| format!("HTTP status query failed: {e}"))?;
            // This function requests entire objects; an unrequested 206 is not success.
            if !(200..300).contains(&status_code) || status_code == 206 {
                return Err(format!("HTTP {status_code}"));
            }

            if trusted_driver {
                // WinHTTP normally follows redirects. Re-check where this package
                // actually comes from before receiving any of its body.
                let mut final_url = vec![0u16; 8192];
                let mut size = std::mem::size_of_val(final_url.as_slice()) as u32;
                WinHttpQueryOption(
                    req,
                    WINHTTP_OPTION_URL,
                    Some(final_url.as_mut_ptr() as *mut _),
                    &mut size,
                )
                .map_err(|e| format!("Final driver URL query failed: {e}"))?;
                let end = final_url.iter().position(|&c| c == 0).unwrap_or(final_url.len());
                if !is_trusted_driver_url(&String::from_utf16_lossy(&final_url[..end])) {
                    return Err("Refused untrusted driver redirect.".into());
                }
            }

            // Content-Length is not required by HTTP (e.g. chunked responses),
            // but an actual header query error must not masquerade as absence.
            // Use the decimal string rather than NUMBER (which is only u32).
            let mut content_length = [0u16; 64];
            let mut length_bytes = std::mem::size_of_val(&content_length) as u32;
            let expected = match WinHttpQueryHeaders(
                req,
                WINHTTP_QUERY_CONTENT_LENGTH,
                PCWSTR::null(),
                Some(content_length.as_mut_ptr() as *mut _),
                &mut length_bytes,
                std::ptr::null_mut(),
            ) {
                Ok(()) => {
                    let end = content_length.iter().position(|&c| c == 0).unwrap_or(content_length.len());
                    Some(String::from_utf16_lossy(&content_length[..end]).trim().parse::<u64>()
                        .map_err(|_| "Invalid HTTP Content-Length".to_string())?)
                }
                // HRESULT_FROM_WIN32(ERROR_WINHTTP_HEADER_NOT_FOUND = 12150).
                Err(e) if e.code().0 as u32 == 0x8007_2f76 => None,
                Err(e) => return Err(format!("HTTP Content-Length query failed: {e}")),
            };

            super::http_body::copy_http_body(writer, expected, |buffer| {
                check_cancelled(cancel)?;
                let mut read = 0u32;
                let result = WinHttpReadData(req, buffer.as_mut_ptr() as *mut _, buffer.len() as u32, &mut read);
                check_cancelled(cancel)?;
                result.map_err(|e| format!("HTTP body read failed: {e}"))?;
                Ok(read as usize)
            })
        })();
        let _ = WinHttpCloseHandle(req);
        let _ = WinHttpCloseHandle(conn);
        let _ = WinHttpCloseHandle(session);
        result
    }
}

fn unwrap_jsonp(text: &str) -> Result<serde_json::Value, String> {
    let open = text.find('(').ok_or_else(|| "Invalid JSONP response".to_string())?;
    let close = text.rfind(')').ok_or_else(|| "Invalid JSONP response".to_string())?;
    if close <= open {
        return Err("Invalid JSONP bounds".into());
    }
    serde_json::from_str(&text[open + 1..close]).map_err(|e| format!("JSON parse error: {e}"))
}

fn url_enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn support_get(
    host: &str,
    area: &str,
    lang: &str,
    site: &str,
    short: bool,
    path: &str,
    params: &[(&str, &str)],
) -> Result<serde_json::Value, String> {
    let mut query: Vec<(&str, &str)> = params.to_vec();
    query.push(("areaCode", area));
    query.push(("langCode", lang));
    if !short {
        query.push(("channelCode", "HONOR"));
        query.push(("countryCode", area));
        query.push(("country", area));
        query.push(("language", lang));
        query.push(("siteCode", site));
    }
    query.push(("jsonp", "callback"));
    let qs: Vec<String> = query
        .iter()
        .map(|(k, v)| format!("{}={}", url_enc(k), url_enc(v)))
        .collect();
    let url = format!(
        "https://{host}/ccpcmd/services/dispatch/secured/CCPC/EN{path}?{}",
        qs.join("&")
    );
    let body = curl_get(&url)?;
    unwrap_jsonp(&body)
}

fn has_whole_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = haystack[start..].find(needle) {
        let idx = start + pos;
        let end = idx + n.len();
        let left_ok = idx == 0 || !h[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == h.len() || !h[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

fn matches_driver_token(haystack_upper: &str, token_upper: &str) -> bool {
    if token_upper.len() <= 4 && token_upper.bytes().all(|b| b.is_ascii_alphanumeric()) {
        has_whole_word(haystack_upper, token_upper)
    } else {
        haystack_upper.contains(token_upper)
    }
}

fn find_offering(profile: &DriverProfile) -> Option<String> {
    let regions = [
        ("selfservice-ap.honor.com", "UZ", "ru", "ru_UZ_X"),
        ("selfservice-eu.honor.com", "GB", "en", "en_GB_X"),
        ("selfservice-cn.honor.com", "CN", "zh_cn", "zh_CN_X"),
    ];

    let tokens: Vec<String> = profile
        .identifiers
        .iter()
        .flat_map(|s| s.split(|c: char| !c.is_ascii_alphanumeric()))
        .filter(|t| t.len() >= 3)
        .map(|t| t.to_ascii_uppercase())
        .collect();

    for (host, area, lang, site) in regions {
        let Ok(lv3) = support_get(
            host,
            area,
            lang,
            site,
            false,
            "/ccpc/queryNewCommodityList/1000",
            &[("productLevel", "lv3"), ("productId", LAPTOP_BRANCH)],
        ) else {
            continue;
        };

        let Some(series_arr) = lv3
            .get("responseData")
            .and_then(|d| d.get("productList"))
            .and_then(|l| l.as_array())
        else {
            continue;
        };

        let mut best_score = 0usize;
        let mut best_code: Option<String> = None;

        for s in series_arr {
            let Some(sid) = s.get("productId").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(lv5) = support_get(
                host,
                area,
                lang,
                site,
                false,
                "/ccpc/queryNewCommodityList/1000",
                &[("productLevel", "lv5"), ("productId", sid)],
            ) else {
                continue;
            };
            let Some(models) = lv5
                .get("responseData")
                .and_then(|d| d.get("productList"))
                .and_then(|l| l.as_array())
            else {
                continue;
            };

            for m in models {
                let code = m
                    .get("offeringCode")
                    .or_else(|| m.get("productId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if code.is_empty() {
                    continue;
                }
                let hay = ["displayName", "productName", "backName", "keyword"]
                    .iter()
                    .filter_map(|k| m.get(*k).and_then(|v| v.as_str()))
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_uppercase();

                let score = tokens
                    .iter()
                    .filter(|tok| matches_driver_token(&hay, tok))
                    .count();
                if score > best_score {
                    best_score = score;
                    best_code = Some(code.to_string());
                }
            }
        }

        if best_code.is_some() {
            return best_code;
        }
    }
    None
}

fn parse_version_tuple(raw: &str) -> Vec<u32> {
    let mut best: Vec<u32> = Vec::new();
    let mut cur: Vec<u32> = Vec::new();
    let mut num = String::new();
    let flush_num = |num: &mut String, cur: &mut Vec<u32>| {
        if !num.is_empty() {
            if let Ok(v) = num.parse::<u32>() {
                cur.push(v);
            }
            num.clear();
        }
    };
    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            num.push(ch);
        } else if ch == '.' {
            flush_num(&mut num, &mut cur);
        } else {
            flush_num(&mut num, &mut cur);
            if cur.len() > best.len() {
                best = cur.clone();
            }
            cur.clear();
        }
    }
    flush_num(&mut num, &mut cur);
    if cur.len() > best.len() {
        best = cur;
    }
    best
}

fn is_newer_version(remote: &str, installed: &str) -> bool {
    let r = parse_version_tuple(remote);
    let i = parse_version_tuple(installed);
    if r.is_empty() || i.is_empty() {
        return true;
    }
    let len = r.len().max(i.len());
    for idx in 0..len {
        let rv = *r.get(idx).unwrap_or(&0);
        let iv = *i.get(idx).unwrap_or(&0);
        if rv != iv {
            return rv > iv;
        }
    }
    false
}

fn read_installed_driver_versions() -> Vec<Vec<u32>> {
    let mut versions = Vec::new();
    let base = r"SYSTEM\CurrentControlSet\Control\Class";
    for class_guid in registry::list_hklm_subkeys(base) {
        let class_path = format!(r"{base}\{class_guid}");
        for sub in registry::list_hklm_subkeys(&class_path) {
            if sub.len() == 4 && sub.chars().all(|c| c.is_ascii_digit()) {
                let dev_path = format!(r"{class_path}\{sub}");
                if let Some(ver) = registry::read_hklm_string(&dev_path, "DriverVersion") {
                    let parsed = parse_version_tuple(&ver);
                    if parsed.len() >= 2 {
                        versions.push(parsed);
                    }
                }
            }
        }
    }
    versions
}

fn is_already_installed_driver(remote: &str, installed_versions: &[Vec<u32>]) -> bool {
    let r = parse_version_tuple(remote);
    if r.len() < 2 {
        return false;
    }
    installed_versions.iter().any(|inst| {
        if *inst == r {
            return true;
        }
        // Same major.minor.build family with installed >= remote (typical for 4-part Windows driver versions)
        if r.len() >= 4 && inst.len() >= 4 && inst[0] == r[0] && inst[1] == r[1] && inst[2] == r[2] {
            return inst[3] >= r[3];
        }
        false
    })
}

fn is_excluded_driver_entry(category: &str, title: &str) -> bool {
    let cat_l = category.to_ascii_lowercase();
    let title_l = title.to_ascii_lowercase();
    let has_pc_mgr = |s: &str| {
        s.contains("pc manager")
            || s.contains("pcmanager")
            || s.contains("gamemanager")
            || s.contains("huntercamp")
            || s.contains("hunter camp")
            || s.contains("电脑管家")
    };
    let has_osd = |s: &str| {
        s.contains("osdserver")
            || s.contains("osddaemon")
            || s.contains("osdservice")
            || s.contains("osd_daemon")
            || s.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|tok| tok == "osd")
    };
    has_pc_mgr(&cat_l) || has_pc_mgr(&title_l) || has_osd(&cat_l) || has_osd(&title_l)
}

pub fn fetch_catalog() -> Result<DriverCatalogResult, String> {
    if crate::hardware::vendor::LaptopVendor::detect().is_huawei() {
        return Ok(DriverCatalogResult {
            offering_code: None,
            packages: Vec::new(),
        });
    }
    let profile = read_profile();
    let offering = find_offering(&profile);
    let Some(code) = offering.clone() else {
        return Ok(DriverCatalogResult {
            offering_code: None,
            packages: Vec::new(),
        });
    };

    let catalog = support_get(
        "selfservice-ap.honor.com",
        "UZ",
        "ru",
        "ru_UZ_X",
        false,
        "/knowledgeBase/getKnowCatalog/1000",
        &[
            ("knowTypeId", "63"),
            ("orderType", "1"),
            ("page", "1"),
            ("pageSize", "100"),
            ("offeringCode", &code),
            ("cflag", "1"),
        ],
    )?;

    let cats = catalog
        .get("responseData")
        .and_then(|d| d.get("catalogList"))
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();

    let installed_drivers = read_installed_driver_versions();
    let mut packages = Vec::new();
    for cat in cats {
        let cat_id = cat.get("knowTypeId").and_then(|v| v.as_str()).unwrap_or("");
        let cat_name = cat
            .get("knowTypeName")
            .and_then(|v| v.as_str())
            .unwrap_or("Driver");
        if cat_id.is_empty() || is_excluded_driver_entry(cat_name, "") {
            continue;
        }
        let Ok(policy) = support_get(
            "selfservice-cn.honor.com",
            "CN",
            "zh-cn",
            "",
            true,
            "/knowledgeBase/getServicePolicy/1000",
            &[
                ("knowTypeId", cat_id),
                ("orderType", "1"),
                ("page", "1"),
                ("pageSize", "999"),
                ("offeringCode", &code),
                ("driverDown", "true"),
                ("cflag", "1"),
            ],
        ) else {
            continue;
        };

        if let Some(details) = policy
            .get("responseData")
            .and_then(|d| d.get("detailList"))
            .and_then(|l| l.as_array())
        {
            for item in details {
                let title = item
                    .get("resourceTitle")
                    .and_then(|v| v.as_str())
                    .unwrap_or(cat_name)
                    .trim()
                    .to_string();
                let version = item
                    .get("versionNumber")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let url = item
                    .get("downloadUrl")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let release_date = item
                    .get("updateTime")
                    .and_then(|v| v.as_str())
                    .map(|s| s.split(' ').next().unwrap_or(s).to_string());
                let is_bios = cat_name.eq_ignore_ascii_case("BIOS")
                    || title.to_ascii_uppercase().starts_with("BIOS");
                let already_up_to_date = if is_bios {
                    !is_newer_version(&version, &profile.bios_version)
                } else {
                    is_already_installed_driver(&version, &installed_drivers)
                };
                if !version.is_empty()
                    && !url.is_empty()
                    && !is_excluded_driver_entry(cat_name, &title)
                    && !already_up_to_date
                {
                    packages.push(DriverPackage {
                        title,
                        category: cat_name.to_string(),
                        version,
                        release_date,
                        download_url: url,
                    });
                }
            }
        }
    }

    Ok(DriverCatalogResult {
        offering_code: Some(code),
        packages,
    })
}

fn is_trusted_driver_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains(['@', '\\'])
        || authority.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return false;
    }
    let host = match authority.split_once(':') {
        Some((host, "443")) => host,
        Some(_) => return false,
        None => authority,
    }.to_ascii_lowercase();
    const ALLOWED_SUFFIXES: &[&str] = &[
        ".hihonor.com",
        ".hihonorcloud.com",
        ".honor.com",
        ".huawei.com",
        ".hicloud.com",
        ".dbankcdn.com",
        ".dbankcloud.com",
        ".dbankcloud.cn",
    ];
    !host.is_empty()
        && ALLOWED_SUFFIXES.iter().any(|s| {
            host == &s[1..] || host.ends_with(s)
        })
}

fn safe_package_filename(title: &str, url: &str) -> String {
    let safe_name: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let stem = safe_name.trim_matches('_');
    let stem = if stem.is_empty() { "driver" } else { stem };
    let ext = url
        .split('?')
        .next()
        .and_then(|p| p.rsplit('.').next())
        .map(|e| e.to_ascii_lowercase())
        .filter(|e| matches!(e.as_str(), "exe" | "zip" | "msi" | "cab"))
        .unwrap_or_else(|| "exe".to_string());
    format!("{stem}.{ext}")
}

/// Verifies Authenticode digital signature on a downloaded executable/MSI/CAB via `wintrust.dll!WinVerifyTrust`.
pub fn verify_authenticode_signature(path: &std::path::Path) -> Result<(), String> {
    use windows::core::GUID;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    #[repr(C)]
    struct WintrustFileInfo {
        cb_struct: u32,
        pcwsz_file_path: *const u16,
        h_file: isize,
        pg_known_subject: *const GUID,
    }

    #[repr(C)]
    struct WintrustData {
        cb_struct: u32,
        p_policy_callback_data: usize,
        p_sip_client_data: usize,
        dw_ui_choice: u32,
        fdw_revocation_checks: u32,
        dw_union_choice: u32,
        p_file: *mut WintrustFileInfo,
        dw_state_action: u32,
        h_wvt_state_data: isize,
        pwsz_url_reference: *const u16,
        dw_prov_flags: u32,
        dw_ui_context: u32,
        p_signature_settings: usize,
    }

    const WTD_UI_NONE: u32 = 2;
    const WTD_REVOKE_NONE: u32 = 0;
    const WTD_CHOICE_FILE: u32 = 1;
    const WTD_STATEACTION_VERIFY: u32 = 1;
    const WTD_STATEACTION_CLOSE: u32 = 2;
    const WINTRUST_ACTION_GENERIC_VERIFY_V2: GUID =
        GUID::from_u128(0x00AAC56B_CD44_11D0_8CC2_00C04FC295EE);

    type WinVerifyTrustFn = unsafe extern "system" fn(HWND, *const GUID, *mut WintrustData) -> i32;

    let path_w: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(Some(0))
        .collect();

    unsafe {
        let lib = win32::LibGuard(
            LoadLibraryExW(
                windows::core::w!("wintrust.dll"),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
            .map_err(|e| format!("wintrust.dll unavailable: {e}"))?,
        );
        let proc_addr = GetProcAddress(lib.as_raw(), windows::core::s!("WinVerifyTrust"))
            .ok_or_else(|| "WinVerifyTrust export missing".to_string())?;
        let win_verify_trust: WinVerifyTrustFn = std::mem::transmute(proc_addr);

        let mut file_info = WintrustFileInfo {
            cb_struct: std::mem::size_of::<WintrustFileInfo>() as u32,
            pcwsz_file_path: path_w.as_ptr(),
            h_file: 0,
            pg_known_subject: std::ptr::null(),
        };
        let mut data = WintrustData {
            cb_struct: std::mem::size_of::<WintrustData>() as u32,
            p_policy_callback_data: 0,
            p_sip_client_data: 0,
            dw_ui_choice: WTD_UI_NONE,
            fdw_revocation_checks: WTD_REVOKE_NONE,
            dw_union_choice: WTD_CHOICE_FILE,
            p_file: &mut file_info,
            dw_state_action: WTD_STATEACTION_VERIFY,
            h_wvt_state_data: 0,
            pwsz_url_reference: std::ptr::null(),
            dw_prov_flags: 0,
            dw_ui_context: 0,
            p_signature_settings: 0,
        };
        let status = win_verify_trust(HWND::default(), &WINTRUST_ACTION_GENERIC_VERIFY_V2, &mut data);
        data.dw_state_action = WTD_STATEACTION_CLOSE;
        let _ = win_verify_trust(HWND::default(), &WINTRUST_ACTION_GENERIC_VERIFY_V2, &mut data);

        if status != 0 {
            return Err(format!("Authenticode signature verification failed (0x{:08X})", status as u32));
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub fn download_package(url: &str, title: &str) -> Result<String, String> {
    download_package_cancelable(url, title, &std::sync::atomic::AtomicBool::new(false))
}

pub fn download_package_cancelable(
    url: &str,
    title: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<String, String> {
    let target = stage_driver_download(url, title, cancel)?;
    let target_str = target.to_string_lossy().to_string();
    super::http_body::check_cancelled(Some(cancel))
        .map_err(|e| format!("{e}; package saved at {target_str} without opening"))?;
    win32::open_shell_target(&target_str)
        .map_err(|err| format!("Driver package saved at {target_str}, but could not open: {err}"))?;
    Ok(target_str)
}

/// Complete the existing HTTPS/trusted-host, byte count, disk flush, and
/// Authenticode (non-ZIP) transaction before any detection event or opening.
fn stage_driver_download(
    url: &str,
    title: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<std::path::PathBuf, String> {
    super::http_body::check_cancelled(Some(cancel))?;
    if !is_trusted_driver_url(url) {
        return Err("Refused untrusted driver download URL.".to_string());
    }
    let filename = safe_package_filename(title, url);
    // Retain the existing MagicDeckDrivers parent so the built-in uninstall
    // cleanup still covers completed downloads. Refuse a substituted junction
    // or symlink rather than writing driver packages through it.
    let dir = std::env::temp_dir().join("MagicDeckDrivers");
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("Failed to create driver download directory: {e}")),
    }
    let meta = std::fs::symlink_metadata(&dir)
        .map_err(|e| format!("Failed to inspect driver download directory: {e}"))?;
    if !meta.is_dir() || crate::native::fs_safe::is_reparse_meta(&meta) {
        return Err("Unsafe driver download directory".into());
    }
    super::http_body::stage_verified_download_cancelable(
        &dir,
        &filename,
        cancel,
        |file| winhttp_get_to_writer(url, file, true, Some(cancel)),
        |path| {
            if filename.ends_with(".zip") {
                // Preserve the existing ZIP policy; it has no Authenticode check.
                // The trusted HTTPS source and completed-body checks still apply.
                Ok(())
            } else {
                verify_authenticode_signature(path)
            }
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStatus {
    Opened,
    /// No match in the limited loaded rules, not a security verdict.
    OpenedAfterRuleCheck,
    SavedCancelled,
    SavedDeferred,
    SavedOptOut,
    SavedAlreadyAttempted,
    SavedScanIncomplete,
    SavedRuleMatch,
    SavedFileChanged,
    SavedOpenFailed,
}

#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub path: String,
    pub status: DownloadStatus,
}

// Only use this for our freshly published target, never a path from a watcher,
// IPC input or untrusted settings. Reject UNC/device and reparse ancestry.
fn safe_final_path(path: &std::path::Path) -> bool {
    use std::path::{Component, Prefix};
    if !path.is_absolute()
        || !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return false;
    }
    path.ancestors().all(|part| {
        std::fs::symlink_metadata(part).is_ok_and(|meta|
            !crate::native::fs_safe::is_reparse_meta(&meta)
                && if part == path { meta.is_file() } else { meta.is_dir() })
    })
}

// Hold the real ancestor directories until shell-open returns. Reject reparse
// metadata from each opened handle and deny DELETE sharing (rename/swap).
fn lock_download_ancestors(path: &std::path::Path) -> Option<Vec<std::fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let mut ancestors: Vec<_> = path.ancestors().skip(1)
        .filter(|p| p.has_root() && p.parent().is_some()).collect();
    ancestors.reverse();
    let mut held = Vec::with_capacity(ancestors.len());
    for dir in ancestors {
        let guard = std::fs::OpenOptions::new().read(true).access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir).ok()?;
        let meta = guard.metadata().ok()?;
        if !meta.is_dir() || crate::native::fs_safe::is_reparse_meta(&meta) {
            return None;
        }
        held.push(guard);
    }
    Some(held)
}

fn lock_download_file(target: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
    std::fs::OpenOptions::new().read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(target)
}

/// Explicitly opt-in Defender scan of the file completed by a user-requested download.
/// No bundled rule engine, directory watcher, timer or resident scans. Deferred/failed
/// checks leave the verified package saved; they never trigger later launch.
pub fn download_package_with_detection(
    url: &str,
    title: &str,
    cancel: &std::sync::atomic::AtomicBool,
    enabled: &std::sync::atomic::AtomicBool,
) -> Result<DownloadOutcome, String> {
    use std::sync::atomic::Ordering;
    let enabled_at_start = enabled.load(Ordering::Acquire);
    let target = stage_driver_download(url, title, cancel)?;
    let path = target.to_str().ok_or("Driver package saved but path is not representable")?.to_owned();
    let status = if cancel.load(Ordering::Acquire) {
        DownloadStatus::SavedCancelled
    } else if enabled.load(Ordering::Acquire) {
        detect_then_open(&target, &path, cancel, enabled)
    } else if enabled_at_start {
        // Opt-out during a transfer doesn't bypass a requested check and launch.
        DownloadStatus::SavedOptOut
    } else if win32::open_shell_target(&path).is_ok() {
        // Default off: existing trusted download behavior remains unchanged.
        DownloadStatus::Opened
    } else {
        DownloadStatus::SavedOpenFailed
    };
    Ok(DownloadOutcome { path, status })
}

fn detect_then_open(
    target: &std::path::Path,
    path: &str,
    cancel: &std::sync::atomic::AtomicBool,
    enabled: &std::sync::atomic::AtomicBool,
) -> DownloadStatus {
    use super::security::defender::{scan_file_sync, ScanOutcome};
    use std::sync::atomic::Ordering;
    use DownloadStatus::*;

    if !safe_final_path(target) {
        return SavedFileChanged;
    }
    let Some(_ancestor_guards) = lock_download_ancestors(target) else {
        return SavedFileChanged;
    };
    let lock = match lock_download_file(target) {
        Ok(file) => file,
        Err(_) => return SavedFileChanged,
    };
    let meta = match lock.metadata() {
        Ok(meta) if meta.is_file() && !crate::native::fs_safe::is_reparse_meta(&meta) => meta,
        _ => return SavedFileChanged,
    };
    let Some((_identity_handle, stamp, 1)) =
        crate::native::fs_safe::open_regular_file(target, false) else { return SavedFileChanged };
    if stamp.size != meta.len() {
        return SavedFileChanged;
    }
    // Re-verify the signed file under the read-only lock, closing the gap
    // between the staging verification and the final path. ZIP deliberately
    // retains the existing separate "no Authenticode check" policy.
    if !path.to_ascii_lowercase().ends_with(".zip") && verify_authenticode_signature(target).is_err() {
        return SavedScanIncomplete;
    }

    let status = match scan_file_sync(target, cancel) {
        ScanOutcome::Clean { .. } => OpenedAfterRuleCheck,
        ScanOutcome::ThreatsFound { .. } => return SavedRuleMatch,
        ScanOutcome::Cancelled { .. } => return SavedCancelled,
        ScanOutcome::Unavailable(_) | ScanOutcome::Failed(_) => SavedScanIncomplete,
    };
    if cancel.load(Ordering::Acquire) { return SavedCancelled; }
    if !enabled.load(Ordering::Acquire) { return SavedOptOut; }
    if status != OpenedAfterRuleCheck { return status; }
    if !safe_final_path(target)
        || crate::native::fs_safe::open_regular_file(target, false)
            .is_none_or(|(_, current, links)| current != stamp || links != 1)
        || lock.metadata().is_err()
    {
        return SavedFileChanged;
    }
    if win32::open_shell_target(path).is_ok() { OpenedAfterRuleCheck } else { SavedOpenFailed }
}

/// Restores backed-up drivers from `backup_dir` using `pnputil.exe /add-driver <dir>\*.inf /subdirs /install`.
/// Returns `(inf_count, reboot_required)`.
pub fn restore_drivers_from_dir(backup_dir: &std::path::Path) -> Result<(usize, bool), String> {
    if !backup_dir.is_dir() {
        return Err("Selected folder does not exist.".to_string());
    }
    let mut inf_count = 0usize;
    let mut stack = vec![backup_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&p) else {
                    continue;
                };
                if crate::native::fs_safe::is_reparse_meta(&meta) {
                    continue;
                }
                if meta.is_dir() {
                    stack.push(p);
                } else if meta.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("inf"))
                {
                    inf_count += 1;
                }
            }
        }
    }
    if inf_count == 0 {
        return Err("No .inf driver packages found in the selected folder.".to_string());
    }
    let pattern = backup_dir.join("*.inf");
    let out = std::process::Command::new(win32::system32_exe("pnputil.exe"))
        .args([
            "/add-driver",
            &pattern.to_string_lossy(),
            "/subdirs",
            "/install",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("pnputil failed: {e}"))?;
    let code = out.status.code().unwrap_or(-1);
    // 0 = success, 3010 (ERROR_SUCCESS_REBOOT_REQUIRED) = success, reboot needed
    if code == 0 || code == 3010 {
        Ok((inf_count, code == 3010))
    } else {
        let msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Err(if msg.is_empty() {
            format!("pnputil exited with code {code}")
        } else {
            msg
        })
    }
}

pub fn run_backup_local(dest_dir: &str) -> Result<(), String> {
    std::fs::create_dir_all(dest_dir).map_err(|e| format!("Create dir failed: {e}"))?;
    let status = std::process::Command::new(win32::system32_exe("pnputil.exe"))
        .args(["/export-driver", "*", dest_dir])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("pnputil failed: {e}"))?;
    if !status.success() {
        return Err(format!("pnputil exited with code {:?}", status.code()));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub enum DriverBackupStatus {
    Idle,
    Running {
        exported: usize,
        total: usize,
        current_name: String,
        eta_seconds: Option<u64>,
    },
    Done {
        dir: String,
        exported: usize,
    },
    Error(String),
}

static BACKUP_STATUS: std::sync::Mutex<DriverBackupStatus> =
    std::sync::Mutex::new(DriverBackupStatus::Idle);

pub fn backup_status() -> DriverBackupStatus {
    BACKUP_STATUS
        .lock()
        .map(|g| g.clone())
        .unwrap_or(DriverBackupStatus::Idle)
}

pub fn is_backup_running() -> bool {
    matches!(backup_status(), DriverBackupStatus::Running { .. })
}

/// Extracts `(oem_inf_lower, optional_original_inf)` from a pnputil output line,
/// e.g. `"Exporting driver package:   oem120.inf (applekis.inf)"` -> `("oem120.inf", Some("applekis.inf"))`.
/// Works regardless of Windows UI language or console codepage.
fn extract_oem_inf(line: &str) -> Option<(String, Option<String>)> {
    let mut oem_token: Option<String> = None;
    let mut orig_token: Option<String> = None;
    for raw in line.split_whitespace() {
        let cleaned = raw.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | ':' | '"'));
        let lower = cleaned.to_ascii_lowercase();
        if oem_token.is_none()
            && lower.starts_with("oem")
            && lower.ends_with(".inf")
            && lower.len() > 7
            && lower[3..lower.len() - 4]
                .bytes()
                .all(|b| b.is_ascii_digit())
        {
            oem_token = Some(lower);
        } else if oem_token.is_some()
            && orig_token.is_none()
            && lower.ends_with(".inf")
            && cleaned.len() > 4
        {
            orig_token = Some(cleaned.to_string());
        }
    }
    oem_token.map(|o| (o, orig_token))
}

fn count_oem_drivers() -> usize {
    let Ok(out) = std::process::Command::new(win32::system32_exe("pnputil.exe"))
        .args(["/enum-drivers"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return 0;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        if let Some((oem, _)) = extract_oem_inf(line) {
            seen.insert(oem);
        }
    }
    seen.len()
}

fn ensure_writable_backup_dir(preferred: std::path::PathBuf) -> Result<std::path::PathBuf, String> {
    let try_dir = |dir: &std::path::Path| -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let probe = dir.join(".honor_super_write_test");
        std::fs::write(&probe, b"ok")?;
        let _ = std::fs::remove_file(&probe);
        Ok(())
    };
    if try_dir(&preferred).is_ok() {
        return Ok(preferred);
    }
    let fallback = std::env::var("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("MagicDeck")
        .join("Backups")
        .join("Drivers");
    try_dir(&fallback).map_err(|e| format!("Failed to prepare backup folder: {e}"))?;
    Ok(fallback)
}

/// Starts driver backup asynchronously with live per-driver progress and ETA.
/// Returns `true` if a new backup was started, `false` if one is already running.
pub fn start_backup_async(preferred_dir: std::path::PathBuf) -> bool {
    {
        let mut guard = BACKUP_STATUS.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*guard, DriverBackupStatus::Running { .. }) {
            return false;
        }
        *guard = DriverBackupStatus::Running {
            exported: 0,
            total: 0,
            current_name: String::new(),
            eta_seconds: None,
        };
    }

    if !crate::native::win32::spawn_bg("md-drv-backup", move || {
        let result = run_backup_streaming(preferred_dir);
        {
            let mut guard = BACKUP_STATUS.lock().unwrap_or_else(|e| e.into_inner());
            *guard = match result {
                Ok((dir, exported)) => DriverBackupStatus::Done { dir, exported },
                Err(e) => DriverBackupStatus::Error(e),
            };
        }
        crate::reactor::notify_refresh();
    }) {
        let mut guard = BACKUP_STATUS.lock().unwrap_or_else(|e| e.into_inner());
        *guard = DriverBackupStatus::Error("Failed to start driver backup worker thread".into());
        return false;
    }
    true
}

fn run_backup_streaming(preferred_dir: std::path::PathBuf) -> Result<(String, usize), String> {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let total = count_oem_drivers();
    {
        let mut guard = BACKUP_STATUS.lock().unwrap_or_else(|e| e.into_inner());
        if let DriverBackupStatus::Running { total: ref mut t, .. } = *guard {
            *t = total;
        }
    }

    let dest = ensure_writable_backup_dir(preferred_dir)?;
    let dest_str = dest.to_string_lossy().to_string();

    let mut child = std::process::Command::new(win32::system32_exe("pnputil.exe"))
        .args(["/export-driver", "*", &dest_str])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("pnputil failed: {e}"))?;

    let start = std::time::Instant::now();
    let mut seen = std::collections::HashSet::new();
    let mut exported = 0usize;

    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        while reader.read_until(b'\n', &mut buf).unwrap_or(0) > 0 {
            let line = String::from_utf8_lossy(&buf);
            if let Some((oem, orig)) = extract_oem_inf(&line) {
                if seen.insert(oem.clone()) {
                    exported += 1;
                    let eff_total = total.max(exported);
                    let elapsed = start.elapsed().as_secs_f64();
                    let eta_seconds = if exported >= 2 && eff_total > exported && elapsed >= 0.8 {
                        let rate = exported as f64 / elapsed;
                        Some(((eff_total - exported) as f64 / rate).ceil() as u64)
                    } else {
                        None
                    };
                    let display_name = orig.unwrap_or(oem);
                    if let Ok(mut guard) = BACKUP_STATUS.lock() {
                        *guard = DriverBackupStatus::Running {
                            exported,
                            total: eff_total,
                            current_name: display_name,
                            eta_seconds,
                        };
                    }
                }
            }
            buf.clear();
        }
    }

    let status = child.wait().map_err(|e| format!("pnputil wait failed: {e}"))?;
    if !status.success() {
        return Err(format!("pnputil exited with code {:?}", status.code()));
    }
    Ok((dest_str, exported.max(total)))
}

#[cfg(test)]
mod backup_tests {
    use super::*;

    #[test]
    fn parses_oem_and_original_inf() {
        assert_eq!(
            extract_oem_inf("Exporting driver package:   oem120.inf (applekis.inf)"),
            Some(("oem120.inf".into(), Some("applekis.inf".into())))
        );
        assert_eq!(
            extract_oem_inf("Опубликованное имя:     oem83.inf"),
            Some(("oem83.inf".into(), None))
        );
        assert_eq!(extract_oem_inf("Driver package exported successfully."), None);
    }

    #[test]
    fn unwraps_jsonp_and_rejects_invalid_payloads() {
        let v = unwrap_jsonp("callback123({\"ok\":true,\"n\":42});").unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["n"], 42);

        assert!(unwrap_jsonp("{\"a\":\"b\"}").is_err());
        assert!(unwrap_jsonp("not json at all").is_err());
    }

    #[test]
    fn encodes_url_query_parameters() {
        assert_eq!(url_enc("DRB-P 16"), "DRB-P%2016");
        assert_eq!(url_enc("a&b=c"), "a%26b%3Dc");
        assert_eq!(url_enc("abc_123-x.y"), "abc_123-x.y");
    }

    #[test]
    fn compares_driver_and_bios_versions_accurately() {
        assert_eq!(parse_version_tuple("V3.04"), vec![3, 4]);
        assert_eq!(parse_version_tuple("31.0.101.5590"), vec![31, 0, 101, 5590]);
        assert!(is_newer_version("3.05", "3.04"));
        assert!(is_newer_version("31.0.101.5600", "31.0.101.5590"));
        assert!(!is_newer_version("3.04", "3.04"));
        assert!(!is_newer_version("3.03", "3.04"));

        let installed = vec![vec![31, 0, 101, 5590], vec![23, 40, 0, 4]];
        assert!(is_already_installed_driver("31.0.101.5590", &installed));
        assert!(!is_already_installed_driver("31.0.101.5600", &installed));
    }

    #[test]
    fn excludes_oem_pc_manager_bloatware_entries() {
        assert!(is_excluded_driver_entry("Software", "HONOR PC Manager"));
        assert!(is_excluded_driver_entry("OSD", "Honor OSD Service"));
        assert!(!is_excluded_driver_entry("BIOS", "BIOS Update 3.05"));
        assert!(!is_excluded_driver_entry("Graphics", "Intel Arc Graphics Driver"));
    }

    #[test]
    fn validates_trusted_driver_download_domains_only() {
        assert!(is_trusted_driver_url("https://update.platform.hihonorcloud.com/pkg/bios.exe"));
        assert!(is_trusted_driver_url("https://consumer-tkbdownload.huawei.com/driver.zip"));
        assert!(is_trusted_driver_url("https://update.dbankcdn.com/download/chipset.exe"));
        assert!(!is_trusted_driver_url("http://update.platform.hihonorcloud.com/pkg/bios.exe"));
        assert!(!is_trusted_driver_url("https://evil-hihonor.com/malware.exe"));
        assert!(!is_trusted_driver_url("https://honor.com:pw@evil.example/malware.exe"));
        assert!(!is_trusted_driver_url("https://honor.com\\@evil.example/malware.exe"));
        assert!(!is_trusted_driver_url("https://honor.com:80/malware.exe"));
        assert!(is_trusted_driver_url("https://update.dbankcdn.com:443/driver.exe"));
        assert!(!is_trusted_driver_url("file:///C:/Windows/System32/cmd.exe"));
        assert!(!is_trusted_driver_url(""));
    }

    #[test]
    fn sanitizes_driver_package_filenames_against_path_traversal() {
        let f = safe_package_filename(
            r"..\..\Windows\System32\evil",
            "https://update.dbankcdn.com/pkg/bios.ZIP?token=1",
        );
        assert!(!f.contains(".."));
        assert!(!f.contains('\\'));
        assert!(!f.contains('/'));
        assert!(f.ends_with(".zip"));

        assert_eq!(
            safe_package_filename("///", "https://update.dbankcdn.com/a.bat"),
            "driver.exe"
        );
    }

    #[test]
    fn matches_short_driver_tokens_only_as_whole_words() {
        assert!(matches_driver_token("INTEL AI BOOST NPU DRIVER", "NPU"));
        assert!(!matches_driver_token("MICROSOFT INPUT CONFIGURATION DEVICE", "NPU"));
        assert!(matches_driver_token("MAGICBOOK PRO 16", "MAGICBOOK"));
    }

    #[test]
    fn restore_drivers_rejects_missing_and_empty_folders() {
        let missing = std::env::temp_dir().join("hsuper_missing_drivers_dir_12345");
        assert!(restore_drivers_from_dir(&missing).is_err());

        let empty = std::env::temp_dir().join(format!("hsuper_empty_drv_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&empty);
        assert!(restore_drivers_from_dir(&empty).is_err());
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn rule_check_lock_allows_read_but_denies_write_delete_and_rename() {
        // Harmless fixture, never a downloaded executable or opened with ShellExecute.
        // Unique private temporary directory; fixture cleanup runs on panic as well.
        use std::io::Read;
        use std::time::{SystemTime, UNIX_EPOCH};

        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
        }

        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!(
            "md-driver-rule-lock-{}-{nonce}", std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        let fixture = Fixture(root);
        let nested = fixture.0.join("download");
        std::fs::create_dir(&nested).unwrap();
        let target = nested.join("sample.txt");
        std::fs::write(&target, b"harmless synthetic fixture").unwrap();
        assert!(safe_final_path(&target));
        let moved = nested.join("rename.txt");
        let renamed_parent = fixture.0.join("rename-download");

        {
            let _guards = lock_download_ancestors(&target).expect("lock real local ancestors");
            let _lock = lock_download_file(&target).expect("lock completed file");

            let mut reader = lock_download_file(&target).expect("scanner read sharing compatible");
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"harmless synthetic fixture");

            assert!(std::fs::OpenOptions::new().write(true).open(&target).is_err());
            assert!(std::fs::rename(&target, &moved).is_err());
            assert!(std::fs::remove_file(&target).is_err());
            assert!(std::fs::rename(&nested, &renamed_parent).is_err());
            assert!(target.is_file());
            assert!(!moved.exists());
            assert!(!renamed_parent.exists());
        }

        // Lock release proves failures above are not permissions/filesystem artifacts.
        std::fs::write(&target, b"new contents").unwrap();
        std::fs::rename(&target, &moved).unwrap();
        std::fs::remove_file(&moved).unwrap();
        std::fs::rename(&nested, &renamed_parent).unwrap();
    }

    #[test]
    fn verify_authenticode_rejects_unsigned_temp_file() {
        let tmp = std::env::temp_dir().join(format!("hsuper_unsigned_{}.exe", std::process::id()));
        std::fs::write(&tmp, b"MZnot-signed").unwrap();
        assert!(verify_authenticode_signature(&tmp).is_err());
        let _ = std::fs::remove_file(&tmp);
    }
}
