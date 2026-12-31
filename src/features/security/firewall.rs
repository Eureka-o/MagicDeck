//! Windows Defender Firewall profile status and toggling.
//! Reads via native WMI COM (`root\StandardCimv2`), writes via System32 `netsh.exe`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirewallProfile {
    Domain,
    Private,
    Public,
}

impl FirewallProfile {
    fn netsh_name(self) -> &'static str {
        match self {
            Self::Domain => "domainprofile",
            Self::Private => "privateprofile",
            Self::Public => "publicprofile",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FirewallStatus {
    pub domain: Option<bool>,
    pub private: Option<bool>,
    pub public: Option<bool>,
    pub error: Option<String>,
}

impl FirewallStatus {
    pub fn all_on(&self) -> bool {
        matches!((self.domain, self.private, self.public), (Some(true), Some(true), Some(true)))
    }

    pub fn any_known(&self) -> bool {
        self.domain.is_some() || self.private.is_some() || self.public.is_some()
    }

    pub fn enabled_count(&self) -> usize {
        [self.domain, self.private, self.public]
            .into_iter()
            .filter(|v| *v == Some(true))
            .count()
    }
}

#[cfg(windows)]
pub fn query_status() -> FirewallStatus {
    use crate::native::wmi;
    let rows = match wmi::query_rows(
        r"root\StandardCimv2",
        "SELECT Name, Enabled FROM MSFT_NetFirewallProfile",
        2500,
        8,
    ) {
        Ok(r) => r,
        Err(e) => {
            return FirewallStatus {
                error: Some(e),
                ..Default::default()
            };
        }
    };
    let mut st = FirewallStatus::default();
    for row in rows {
        let Some(name) = row.string("Name") else {
            continue;
        };
        let enabled = row.u32("Enabled").map(|v| v != 0).or_else(|| row.bool("Enabled"));
        match name.to_ascii_lowercase().as_str() {
            "domain" => st.domain = enabled,
            "private" => st.private = enabled,
            "public" => st.public = enabled,
            _ => {}
        }
    }
    st
}

#[cfg(not(windows))]
pub fn query_status() -> FirewallStatus {
    FirewallStatus::default()
}

#[cfg(windows)]
pub fn set_profile_enabled(profile: FirewallProfile, enabled: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let state = if enabled { "on" } else { "off" };
    let out = std::process::Command::new(crate::native::win32::system32_exe("netsh.exe"))
        .args(["advfirewall", "set", profile.netsh_name(), "state", state])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to invoke netsh.exe: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let msg = super::defender::decode_windows_bytes(&out.stdout).trim().to_string();
        let err = super::defender::decode_windows_bytes(&out.stderr).trim().to_string();
        let detail = if !err.is_empty() { err } else { msg };
        Err(if detail.is_empty() {
            format!("netsh exited with {:?}", out.status.code())
        } else {
            detail
        })
    }
}

#[cfg(not(windows))]
pub fn set_profile_enabled(_profile: FirewallProfile, _enabled: bool) -> Result<(), String> {
    Err("Unsupported platform".into())
}
