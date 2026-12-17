use crate::hardware::bios;
use crate::native::registry::{self, H_SUPER_KEY};

const SET_COMMAND: u64 = 0x0704;

pub fn canonical_mode(mode: &str) -> Result<&'static str, String> {
    match mode.to_ascii_lowercase().as_str() {
        "standard" => Ok("Standard"),
        "media" => Ok("Media"),
        _ => Err(format!("Unknown Fn lock mode: {mode}")),
    }
}

pub fn set_mode(mode: &str) -> Result<(), String> {
    let canonical = canonical_mode(mode)?;
    let val: u64 = if canonical == "Media" { 2 } else { 1 };
    bios::run(SET_COMMAND | (val << 16)).map_err(|e| e.to_string())?;
    let _ = registry::write_hkcu_string(H_SUPER_KEY, "Keys.FnMode", Some(canonical));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_fn_lock_modes_and_rejects_unknown() {
        assert_eq!(canonical_mode("standard").unwrap(), "Standard");
        assert_eq!(canonical_mode("STANDARD").unwrap(), "Standard");
        assert_eq!(canonical_mode("media").unwrap(), "Media");
        assert_eq!(canonical_mode("Media").unwrap(), "Media");
        assert!(canonical_mode("fn").is_err());
        assert!(canonical_mode("").is_err());
    }
}
