use crate::features::drivers;
use crate::maintenance::logger;
use crate::native::registry;
use std::time::{SystemTime, UNIX_EPOCH};

pub const GITHUB_RELEASES_API: &str =
    "https://api.github.com/repos/Eureka-o/MagicDeck/releases/latest";
pub const GITHUB_RELEASES_PAGE: &str =
    "https://github.com/Eureka-o/MagicDeck/releases/latest";

const WEEKLY_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCheck {
    pub latest_tag: String,
    pub release_url: String,
    pub is_newer: bool,
}

fn parse_release_version(raw: &str) -> Option<semver::Version> {
    let trimmed = raw.trim();
    let normalized = trimmed.strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V')).unwrap_or(trimmed);
    semver::Version::parse(normalized).ok()
}

fn stable_release_version(raw: &str) -> Option<semver::Version> {
    let version = parse_release_version(raw)?;
    version.pre.is_empty().then_some(version)
}

/// The updater stays on the existing stable release channel (/releases/latest).
/// A prerelease current version can upgrade to a stable version of the same core.
/// Beta-to-beta updates require a deliberate manual download, not implicit opt-in.
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_release_version(current), stable_release_version(candidate)) {
        (Some(cur), Some(cand)) => cand.cmp_precedence(&cur).is_gt(),
        _ => false,
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn extract_tag_from_releases_html(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let needle = "/eureka-o/magicdeck/releases/tag/";
    let mut offset = 0usize;
    while let Some(pos) = lower[offset..].find(needle) {
        let start = offset + pos + needle.len();
        let rest = &html[start..];
        let end = rest
            .find(|c: char| matches!(c, '"' | '\'' | '?' | '#' | '/' | '<' | '>' | ' ' | '\r' | '\n'))
            .unwrap_or(rest.len());
        let candidate = rest[..end].trim();
        if stable_release_version(candidate).is_some() {
            return Some(candidate.to_string());
        }
        offset = start;
    }
    None
}

/// Fetches `(latest_tag, release_url, exe_download_url, sha256sums_url)`.
/// Uses GitHub REST API first, and falls back to `github.com/.../releases/latest`
/// when the API returns HTTP 403 (unauthenticated 60 req/hr rate limit) or fails.
fn fetch_latest_release_info() -> Result<(String, String, Option<String>, Option<String>), String> {
    if let Ok(body) = drivers::winhttp_get_text_public(GITHUB_RELEASES_API) {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&body) {
            if let Some(latest_tag) = parsed["tag_name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                // The stable endpoint should never offer a draft/prerelease.
                // Reject an inconsistent response rather than opting into a beta.
                if parsed["draft"].as_bool() != Some(false)
                    || parsed["prerelease"].as_bool() != Some(false)
                    || stable_release_version(latest_tag).is_none()
                {
                    return Err("Latest release endpoint did not return a published stable release".into());
                }
                let release_url = parsed["html_url"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| is_safe_release_page_url(s))
                    .unwrap_or(GITHUB_RELEASES_PAGE)
                    .to_string();
                let mut exe_url = None;
                let mut sums_url = None;
                if let Some(assets) = parsed["assets"].as_array() {
                    for asset in assets {
                        let name = asset["name"].as_str().unwrap_or("");
                        let url = asset["browser_download_url"].as_str().unwrap_or("");
                        if !is_safe_release_url(url) {
                            continue;
                        }
                        if name.eq_ignore_ascii_case("MagicDeck.exe") {
                            exe_url = Some(url.to_string());
                        } else if name.eq_ignore_ascii_case("SHA256SUMS.txt") {
                            sums_url = Some(url.to_string());
                        }
                    }
                }
                return Ok((latest_tag.to_string(), release_url, exe_url, sums_url));
            }
        }
    }

    logger::warn("GitHub API unavailable (e.g. HTTP 403 rate limit); falling back to releases/latest page");
    let html = drivers::winhttp_get_text_public(GITHUB_RELEASES_PAGE)?;
    let latest_tag = extract_tag_from_releases_html(&html)
        .ok_or_else(|| "Could not determine latest release tag from GitHub".to_string())?;
    let release_url = format!("https://github.com/Eureka-o/MagicDeck/releases/tag/{latest_tag}");
    let exe_url = Some(format!(
        "https://github.com/Eureka-o/MagicDeck/releases/download/{latest_tag}/MagicDeck.exe"
    ));
    let sums_url = Some(format!(
        "https://github.com/Eureka-o/MagicDeck/releases/download/{latest_tag}/SHA256SUMS.txt"
    ));
    Ok((latest_tag, release_url, exe_url, sums_url))
}

pub fn check_latest_release() -> Result<ReleaseCheck, String> {
    let (latest_tag, release_url, _, _) = fetch_latest_release_info()?;

    let current = env!("CARGO_PKG_VERSION");
    let is_newer = is_newer_version(current, &latest_tag);

    let _ = registry::write_hkcu_string(
        registry::H_SUPER_KEY,
        "App.LastUpdateCheck",
        Some(&now_unix_secs().to_string()),
    );
    if is_newer {
        let _ = registry::write_hkcu_string(
            registry::H_SUPER_KEY,
            "App.LatestReleaseTag",
            Some(&latest_tag),
        );
        let _ = registry::write_hkcu_string(
            registry::H_SUPER_KEY,
            "App.LatestReleaseUrl",
            Some(&release_url),
        );
    } else {
        let _ = registry::write_hkcu_string(registry::H_SUPER_KEY, "App.LatestReleaseTag", None);
        let _ = registry::write_hkcu_string(registry::H_SUPER_KEY, "App.LatestReleaseUrl", None);
    }

    Ok(ReleaseCheck {
        latest_tag,
        release_url,
        is_newer,
    })
}

pub fn cached_available_update() -> Option<(String, String)> {
    let tag = registry::read_hkcu_string(registry::H_SUPER_KEY, "App.LatestReleaseTag")?;
    if !is_newer_version(env!("CARGO_PKG_VERSION"), &tag) {
        return None;
    }
    let url = registry::read_hkcu_string(registry::H_SUPER_KEY, "App.LatestReleaseUrl")
        .filter(|s| is_safe_release_page_url(s))
        .unwrap_or_else(|| GITHUB_RELEASES_PAGE.to_string());
    Some((tag, url))
}

pub fn maybe_check_weekly_in_background() {
    // Background update polling is opt-in only once official release tags are published.
    let _ = WEEKLY_INTERVAL_SECS;
}

fn is_safe_release_page_url(url: &str) -> bool {
    url.starts_with("https://github.com/Eureka-o/MagicDeck/")
}

pub fn is_safe_release_url(url: &str) -> bool {
    url.starts_with("https://github.com/")
        || url.starts_with("https://api.github.com/")
        || url.starts_with("https://objects.githubusercontent.com/")
}

/// Pure-Rust SHA-256 (FIPS 180-4) returning lowercase 64-char hex digest.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let compress = |h: &mut [u32; 8], chunk: &[u8]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    };

    let mut chunks = data.chunks_exact(64);
    for chunk in &mut chunks {
        compress(&mut h, chunk);
    }
    let rem = chunks.remainder();
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let tail_len = if rem.len() < 56 { 64 } else { 128 };
    tail[tail_len - 8..tail_len].copy_from_slice(&bit_len.to_be_bytes());
    for block in tail[..tail_len].chunks_exact(64) {
        compress(&mut h, block);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

/// Parses a `SHA256SUMS.txt` file and extracts the 64-char hex digest for `target_filename`.
pub fn parse_sha256sums_for(text: &str, target_filename: &str) -> Option<String> {
    let target_lower = target_filename.to_ascii_lowercase();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
            && base.eq_ignore_ascii_case(&target_lower)
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn verify_release_sha256(
    exe_bytes: &[u8],
    sums_text: Option<&str>,
    target_filename: &str,
) -> Result<String, String> {
    let sums = sums_text.ok_or_else(|| {
        "Release is missing SHA256SUMS.txt; refusing to run unverified update".to_string()
    })?;
    let expected = parse_sha256sums_for(sums, target_filename).ok_or_else(|| {
        format!("SHA256SUMS.txt does not contain a valid digest for {target_filename}")
    })?;
    let actual = sha256_hex(exe_bytes);
    if actual != expected {
        return Err(format!(
            "SHA-256 verification failed (expected {expected}, got {actual})"
        ));
    }
    Ok(actual)
}

/// Downloads the latest `MagicDeck.exe` from GitHub Releases, strictly verifies it against
/// `SHA256SUMS.txt` (fail-closed), stages it in a fresh private directory, and launches update.
pub fn download_and_apply_update() -> Result<String, String> {
    let (latest_tag, _, exe_url, sums_url) = fetch_latest_release_info()?;

    if !is_newer_version(env!("CARGO_PKG_VERSION"), &latest_tag) {
        return Err(format!("Already up to date ({latest_tag})."));
    }

    let exe_url = exe_url.ok_or_else(|| "MagicDeck.exe asset not found in release".to_string())?;
    let s_url = sums_url
        .ok_or_else(|| "SHA256SUMS.txt asset not found in release; update aborted".to_string())?;
    logger::info(&format!("Downloading update {latest_tag} from {exe_url}"));
    let exe_bytes = drivers::winhttp_get_bytes_public(&exe_url)?;
    if exe_bytes.len() < 1024 || &exe_bytes[..2] != b"MZ" {
        return Err("Downloaded file is not a valid Windows executable".into());
    }

    let sums_text = drivers::winhttp_get_text_public(&s_url)?;
    let actual = verify_release_sha256(&exe_bytes, Some(&sums_text), "MagicDeck.exe")?;
    logger::info(&format!("Update SHA-256 verified: {actual}"));

    let safe_tag: String = latest_tag
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stage_dir = std::env::temp_dir().join(format!(
        "MagicDeck-update-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir(&stage_dir)
        .map_err(|e| format!("Failed to create staging directory: {e}"))?;
    struct StageDirGuard(Option<std::path::PathBuf>);
    impl Drop for StageDirGuard {
        fn drop(&mut self) {
            if let Some(dir) = self.0.take() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
    let mut stage_guard = StageDirGuard(Some(stage_dir.clone()));
    let tmp_exe = stage_dir.join(format!("MagicDeck-update-{safe_tag}.exe"));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_exe)
            .map_err(|e| format!("Failed to create update file: {e}"))?;
        f.write_all(&exe_bytes)
            .map_err(|e| format!("Failed to write update file: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("Failed to flush update file: {e}"))?;
    }

    let autostart_flag = if crate::maintenance::autostart::is_enabled() {
        "1"
    } else {
        "0"
    };
    let arg = format!("--install {autostart_flag},0");
    let exe_w: Vec<u16> = tmp_exe
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let arg_w: Vec<u16> = arg.encode_utf16().chain(std::iter::once(0)).collect();
    let verb_w: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let hinst = windows::Win32::UI::Shell::ShellExecuteW(
            None,
            windows::core::PCWSTR(verb_w.as_ptr()),
            windows::core::PCWSTR(exe_w.as_ptr()),
            windows::core::PCWSTR(arg_w.as_ptr()),
            windows::core::PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
        if (hinst.0 as usize) <= 32 {
            return Err("Could not launch downloaded installer".into());
        }
    }
    // Keep staging dir alive so the elevated installer process can execute from it.
    stage_guard.0 = None;
    Ok(latest_tag)
}

pub fn open_url(url: &str) {
    if !is_safe_release_url(url) {
        return;
    }
    let verb_w: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
    let url_w: Vec<u16> = url.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = windows::Win32::UI::Shell::ShellExecuteW(
            None,
            windows::core::PCWSTR(verb_w.as_ptr()),
            windows::core::PCWSTR(url_w.as_ptr()),
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_tags_accurately() {
        assert!(is_newer_version("0.1.0", "v1.0.0"));
        assert!(is_newer_version("1.0.0", "v1.0.1"));
        assert!(is_newer_version("1.0.9", "1.1.0"));
        assert!(!is_newer_version("1.0.0", "v1.2.0-beta.1"));
        assert!(!is_newer_version("1.0.0", "v1.0.0"));
        assert!(!is_newer_version("1.2.0", "v1.1.9"));
        assert!(!is_newer_version("1.0.0", "latest"));
        assert!(!is_newer_version("1.0.0", ""));
        assert!(is_newer_version("0.9.0-beta.3", "v0.9.0"));
        assert!(!is_newer_version("0.9.0-beta.3", "v0.9.0-beta.4"));
        assert!(!is_newer_version("0.9.0", "v0.9.1-beta.3"));
        assert!(!is_newer_version("0.9.0-beta.3", "v0.8.0"));
        assert!(!is_newer_version("0.9.0+one", "v0.9.0+two"));
        assert!(!is_newer_version("0.9.0", "v0.10"));
        assert!(!is_newer_version("0.9.0", "v0.10.0-malformed_1"));
    }

    #[test]
    fn validates_release_urls_strictly_https_github() {
        assert!(is_safe_release_url(GITHUB_RELEASES_PAGE));
        assert!(is_safe_release_url(GITHUB_RELEASES_API));
        assert!(is_safe_release_url("https://github.com/Eureka-o/MagicDeck/releases/tag/v0.5.0"));
        assert!(!is_safe_release_url("http://github.com/Eureka-o/MagicDeck/releases/latest"));
        assert!(!is_safe_release_url("file:///C:/Windows/System32/calc.exe"));
        assert!(!is_safe_release_url("javascript:alert(1)"));
        assert!(!is_safe_release_url("https://evil.example.com/MagicDeck.exe"));
        assert!(!is_safe_release_url(""));
        assert!(is_safe_release_page_url(GITHUB_RELEASES_PAGE));
        assert!(is_safe_release_page_url(
            "https://github.com/Eureka-o/MagicDeck/releases/tag/v0.9.0"
        ));
        assert!(!is_safe_release_page_url(
            "https://github.com/other/repo/releases/latest"
        ));
    }

    #[test]
    fn computes_sha256_and_parses_sha256sums() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 56-byte boundary triggers the two-block padding path in streaming SHA-256.
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Exact 64-byte block boundary.
        let b64 = [b'a'; 64];
        assert_eq!(
            sha256_hex(&b64),
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"
        );
        let sums = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  *MagicDeck.exe\n";
        assert_eq!(
            parse_sha256sums_for(sums, "MagicDeck.exe").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        let prefixed = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  evil-MagicDeck.exe\n";
        assert_eq!(parse_sha256sums_for(prefixed, "MagicDeck.exe"), None);
        assert_eq!(parse_sha256sums_for(sums, "other.exe"), None);
        assert!(verify_release_sha256(b"abc", None, "MagicDeck.exe").is_err());
        assert!(verify_release_sha256(b"abc", Some(sums), "MagicDeck.exe").is_err());
        let good = format!("{}  dist/MagicDeck.exe\n", sha256_hex(b"abc"));
        assert!(verify_release_sha256(b"abc", Some(&good), "MagicDeck.exe").is_ok());
    }

    #[test]
    fn extracts_latest_tag_from_github_releases_html() {
        let html = r#"<a href="/Eureka-o/MagicDeck/releases/tag/v0.5.0">v0.5.0</a>"#;
        assert_eq!(extract_tag_from_releases_html(html).as_deref(), Some("v0.5.0"));
        let canonical = r#"<link rel="canonical" href="https://github.com/Eureka-o/MagicDeck/releases/tag/v0.5.1">"#;
        assert_eq!(extract_tag_from_releases_html(canonical).as_deref(), Some("v0.5.1"));
        assert_eq!(extract_tag_from_releases_html("<html>no tag</html>"), None);
        let prerelease = r#"<a href="/Eureka-o/MagicDeck/releases/tag/v1.0.0-beta.3">beta</a><a href="/Eureka-o/MagicDeck/releases/tag/v0.9.0">stable</a>"#;
        assert_eq!(extract_tag_from_releases_html(prerelease).as_deref(), Some("v0.9.0"));
        assert_eq!(extract_tag_from_releases_html(r#"<a href="/Eureka-o/MagicDeck/releases/tag/v1.0.0-beta.3">beta</a>"#), None);
    }
}
