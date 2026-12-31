use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn parse_semver(raw: &str) -> (u16, u16, u16) {
    let v = semver::Version::parse(raw)
        .unwrap_or_else(|e| panic!("Invalid CARGO_PKG_VERSION '{raw}': {e}"));
    assert!(v.build.is_empty(), "Release identity uses Cargo SemVer without build metadata; Git/date are separate");
    let numeric = |n: u64| u16::try_from(n)
        .unwrap_or_else(|_| panic!("CARGO_PKG_VERSION '{raw}' does not fit PE numeric version fields"));
    (numeric(v.major), numeric(v.minor), numeric(v.patch))
}

fn verify_version_sync(full: &str, major: u16, minor: u16, patch: u16) {
    let dot3 = format!("{major}.{minor}.{patch}");
    let dot4 = format!("{dot3}.0");
    let comma4 = format!("{major},{minor},{patch},0");

    let rc = std::fs::read_to_string("app.rc").expect("app.rc missing");
    let rc_ok = rc.contains(&format!("FILEVERSION {comma4}"))
        && rc.contains(&format!("PRODUCTVERSION {comma4}"))
        && rc.contains(&format!("\"FileVersion\", \"{dot4}\\0\""))
        && rc.contains(&format!("\"ProductVersion\", \"{full}\\0\""));
    assert!(rc_ok,
        "Version drift in app.rc (expected ProductVersion {full}, numeric/FileVersion {dot4}). Run scripts/bump-version.ps1 -Version {full}");

    let manifest = std::fs::read_to_string("app.manifest").expect("app.manifest missing");
    assert!(manifest.contains(&format!("version=\"{dot4}\"")),
        "Version drift in app.manifest (expected {dot4}). Run scripts/bump-version.ps1 -Version {full}");
    // installer/MagicDeck.nsi is a historical fallback only, not an active
    // product artifact. Its old version must not block the raw-EXE build.
}

fn read_git_metadata() -> (String, bool) {
    // Optional exact source commit for a verified archive without .git.
    // A real Git checkout always takes precedence.
    let source_commit = std::env::var("MAGICDECK_SOURCE_COMMIT").ok()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    let hash = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| source_commit.as_deref().map(|sha| sha[..7].to_ascii_lowercase())
            .unwrap_or_else(|| "unknown".to_string()));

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
    println!("cargo:rerun-if-env-changed=MAGICDECK_SOURCE_COMMIT");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    watch_git_files();

    verify_version_sync(&pkg_ver, major, minor, patch);

    let (git_hash, git_dirty) = read_git_metadata();
    println!("cargo:rustc-env=MAGICDECK_GIT_HASH={git_hash}");
    println!(
        "cargo:rustc-env=MAGICDECK_GIT_DIRTY={}",
        if git_dirty { "1" } else { "0" }
    );
    println!("cargo:rustc-env=MAGICDECK_BUILD_DATE={}", local_build_date_utc8());

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("app.rc", embed_resource::NONE)
            .manifest_required()
            .expect("embed MagicDeck resources");
    }
}
