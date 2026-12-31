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
    fn semver_has_valid_pe_numeric_core() {
        let v = semver::Version::parse(SEMVER).expect("valid Cargo SemVer");
        assert!(v.build.is_empty());
        assert!(u16::try_from(v.major).is_ok());
        assert!(u16::try_from(v.minor).is_ok());
        assert!(u16::try_from(v.patch).is_ok());
    }

    #[test]
    fn display_version_contains_tag_and_build_date() {
        let text = display_version();
        assert!(text.starts_with(&tag()));
        assert!(text.contains(BUILD_DATE));
    }

    #[test]
    fn rc_manifest_match_cargo_version() {
        let v = semver::Version::parse(SEMVER).unwrap();
        let dot4 = format!("{}.{}.{}.0", v.major, v.minor, v.patch);
        let comma4 = format!("{},{},{},0", v.major, v.minor, v.patch);
        let rc = include_str!("../../app.rc");
        assert!(rc.contains(&format!("FILEVERSION {comma4}")));
        assert!(rc.contains(&format!("PRODUCTVERSION {comma4}")));
        assert!(rc.contains(&format!("\"FileVersion\", \"{dot4}\\0\"")));
        assert!(rc.contains(&format!("\"ProductVersion\", \"{SEMVER}\\0\"")));
        let manifest = include_str!("../../app.manifest");
        assert!(manifest.contains(&format!("version=\"{dot4}\"")));
    }
}
