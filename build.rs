use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn parse_semver(raw: &str) -> (u16, u16, u16) {
    let mut parts = raw.trim().split('.');
    let parse_part = |name: &str, v: Option<&str>| -> u16 {
        v.and_then(|s| s.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("Invalid CARGO_PKG_VERSION '{raw}': bad {name} component"))
    };
    let major = parse_part("major", parts.next());
    let minor = parse_part("minor", parts.next());
    let patch = parse_part("patch", parts.next());
    if parts.next().is_some() {
        panic!("Invalid CARGO_PKG_VERSION '{raw}': expected strictly X.Y.Z SemVer");
    }
    (major, minor, patch)
}

fn verify_version_sync(major: u16, minor: u16, patch: u16) {
    let dot3 = format!("{major}.{minor}.{patch}");
    let dot4 = format!("{dot3}.0");
    let comma4 = format!("{major},{minor},{patch},0");

    if let Ok(rc) = std::fs::read_to_string("app.rc") {
        let rc_ok = rc.contains(&format!("FILEVERSION {comma4}"))
            && rc.contains(&format!("PRODUCTVERSION {comma4}"))
            && rc.contains(&format!("\"FileVersion\", \"{dot4}\\0\""))
            && rc.contains(&format!("\"ProductVersion\", \"{dot3}\\0\""));
        assert!(
            rc_ok,
            "Version drift in app.rc (expected {dot3}/{dot4}). Run scripts/bump-version.ps1 -Version {dot3}"
        );
    }

    if let Ok(manifest) = std::fs::read_to_string("app.manifest") {
        assert!(
            manifest.contains(&format!("version=\"{dot4}\"")),
            "Version drift in app.manifest (expected {dot4}). Run scripts/bump-version.ps1 -Version {dot3}"
        );
    }

    if let Ok(nsi) = std::fs::read_to_string("installer/MagicDeck.nsi") {
        assert!(
            nsi.contains(&format!("!define APP_VERSION \"{dot3}\"")),
            "Version drift in installer/MagicDeck.nsi (expected {dot3}). Run scripts/bump-version.ps1 -Version {dot3}"
        );
    }
}

fn read_git_metadata() -> (String, bool) {
    let hash = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty());

    (hash, dirty)
}

fn local_build_date_utc8() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + 8 * 3600;
    let z = secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}")
}

fn watch_git_files() {
    for rel in [".git/HEAD", ".git/index"] {
        if Path::new(rel).exists() {
            println!("cargo:rerun-if-changed={rel}");
        }
    }
    if let Ok(head) = std::fs::read_to_string(".git/HEAD") {
        if let Some(ref_path) = head.trim().strip_prefix("ref: ") {
            let full = format!(".git/{ref_path}");
            if Path::new(&full).exists() {
                println!("cargo:rerun-if-changed={full}");
            }
        }
    }
}

fn main() {
    let pkg_ver = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION missing");
    let (major, minor, patch) = parse_semver(&pkg_ver);
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=installer/MagicDeck.nsi");
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    watch_git_files();

    verify_version_sync(major, minor, patch);

    let (git_hash, git_dirty) = read_git_metadata();
    println!("cargo:rustc-env=MAGICDECK_GIT_HASH={git_hash}");
    println!(
        "cargo:rustc-env=MAGICDECK_GIT_DIRTY={}",
        if git_dirty { "1" } else { "0" }
    );
    println!("cargo:rustc-env=MAGICDECK_BUILD_DATE={}", local_build_date_utc8());

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let _ = embed_resource::compile("app.rc", embed_resource::NONE);
    }
}
