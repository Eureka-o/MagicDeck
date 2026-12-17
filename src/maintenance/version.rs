//! Single-source version identity (`Cargo.toml` SemVer + build-time Git commit & date).

pub const SEMVER: &str = env!("CARGO_PKG_VERSION");
pub const GIT_HASH: &str = env!("MAGICDECK_GIT_HASH");
pub const GIT_DIRTY: bool = match option_env!("MAGICDECK_GIT_DIRTY") {
    Some(s) => matches!(s.as_bytes(), b"1"),
    None => false,
};
pub const BUILD_DATE: &str = env!("MAGICDECK_BUILD_DATE");

/// Returns the leading-`v` release tag matching `Cargo.toml`, e.g. `v0.3.1`.
pub fn tag() -> String {
    format!("v{SEMVER}")
}

/// Returns the short git commit identifier, appending `-dirty` when built from uncommitted edits.
pub fn commit_suffix() -> String {
    if GIT_HASH.is_empty() || GIT_HASH == "unknown" {
        return if GIT_DIRTY {
            "dirty".to_string()
        } else {
            "dev".to_string()
        };
    }
    if GIT_DIRTY {
        format!("{GIT_HASH}-dirty")
    } else {
        GIT_HASH.to_string()
    }
}

/// Returns the full human-readable version string shown in Settings, CLI `--version`, logs, and diagnostics.
pub fn display_version() -> String {
    format!("v{SEMVER} ({} · {BUILD_DATE})", commit_suffix())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_has_three_numeric_components() {
        let parts: Vec<&str> = SEMVER.split('.').collect();
        assert_eq!(parts.len(), 3, "CARGO_PKG_VERSION should be X.Y.Z");
        for p in parts {
            assert!(p.parse::<u16>().is_ok(), "non-numeric SemVer segment: {p}");
        }
    }

    #[test]
    fn display_version_contains_tag_and_build_date() {
        let text = display_version();
        assert!(text.starts_with(&tag()));
        assert!(text.contains(BUILD_DATE));
    }

    #[test]
    fn rc_manifest_and_installer_match_cargo_version() {
        let mut parts = SEMVER.split('.');
        let maj = parts.next().unwrap();
        let min = parts.next().unwrap();
        let pat = parts.next().unwrap();
        let dot4 = format!("{SEMVER}.0");
        let comma4 = format!("{maj},{min},{pat},0");

        let rc = include_str!("../../app.rc");
        assert!(rc.contains(&format!("FILEVERSION {comma4}")));
        assert!(rc.contains(&format!("PRODUCTVERSION {comma4}")));
        assert!(rc.contains(&format!("\"FileVersion\", \"{dot4}\\0\"")));
        assert!(rc.contains(&format!("\"ProductVersion\", \"{SEMVER}\\0\"")));

        let manifest = include_str!("../../app.manifest");
        assert!(manifest.contains(&format!("version=\"{dot4}\"")));

        let nsi = include_str!("../../installer/MagicDeck.nsi");
        assert!(nsi.contains(&format!("!define APP_VERSION \"{SEMVER}\"")));
    }
}
