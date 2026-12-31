use crate::native::{win32, wmi};

const INPUT_LENGTH: usize = 64;

#[derive(Debug, Clone)]
pub enum BiosError {
    NotElevated,
    Refused(u8, u64),
    Transport(String),
    ResultUnknown(String),
}

impl std::fmt::Display for BiosError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotElevated => write!(f, "Administrator rights are needed to talk to the laptop BIOS."),
            Self::Refused(code, cmd) => write!(f, "The BIOS refused command 0x{cmd:X} (code {code})."),
            Self::Transport(msg) | Self::ResultUnknown(msg) => write!(f, "{msg}"),
        }
    }
}

pub const fn command(group: u8, cmd: u8, args: &[u8]) -> u64 {
    let mut code = (group as u64) | ((cmd as u64) << 8);
    let mut i = 0;
    while i < args.len() && i < 6 {
        code |= (args[i] as u64) << (16 + 8 * i);
        i += 1;
    }
    code
}

pub fn word(reply: &[u8], offset: usize) -> Option<u16> {
    if reply.len() >= offset + 2 {
        Some(u16::from_le_bytes([reply[offset], reply[offset + 1]]))
    } else {
        None
    }
}

pub fn byte(reply: &[u8], offset: usize) -> Option<u8> {
    reply.get(offset).copied()
}

pub fn run(cmd: u64) -> Result<Vec<u8>, BiosError> {
    run_bytes(&cmd.to_le_bytes())
}

pub fn run_bytes(payload: &[u8]) -> Result<Vec<u8>, BiosError> {
    if !win32::is_elevated() {
        return Err(BiosError::NotElevated);
    }
    if payload.is_empty() || payload.len() > INPUT_LENGTH {
        return Err(BiosError::Transport("Invalid BIOS command length".into()));
    }
    let mut input = [0u8; INPUT_LENGTH];
    input[..payload.len()].copy_from_slice(payload);

    let cmd_tag = {
        let mut b = [0u8; 8];
        let k = payload.len().min(8);
        b[..k].copy_from_slice(&payload[..k]);
        u64::from_le_bytes(b)
    };

    let result = if let Some(name) = dispatch_lock(payload) {
        wmi::invoke_oem_wmi_fun_with_lock(&input, Some(name))
    } else {
        wmi::invoke_oem_wmi_fun(&input)
    };
    decode_reply(cmd_tag, result)
}

// The worker holds these through ExecMethod, even if the calling thread has
// timed out and released its transaction and EC guards.
fn dispatch_lock(payload: &[u8]) -> Option<&'static str> {
    match payload {
        [0x03, 0x10, ..] => Some(r"Global\MagicDeck_ChargeDispatch"),
        // A live mode read must not confirm an old value while a timed-out
        // write in another process is still inside the BIOS provider.
        [0x04, 0x0E | 0x0F, ..] | [0x07, 0x0D, ..] => Some(r"Global\MagicDeck_PerformanceDispatch"),
        [0x04, 0x11, ..] | [0x02, 0x1A, ..] | [0x02, 0x02, 0x2D, ..] => {
            Some(r"Global\MagicDeck_CoolingDispatch")
        }
        _ => None,
    }
}

fn decode_reply(cmd_tag: u64, result: Result<Vec<u8>, String>) -> Result<Vec<u8>, BiosError> {
    let reply = result.map_err(|e| {
        if wmi::is_result_unknown(&e) {
            BiosError::ResultUnknown(format!("BIOS command 0x{cmd_tag:X}: {e}"))
        } else {
            BiosError::Transport(e)
        }
    })?;
    if reply.is_empty() {
        return Err(BiosError::ResultUnknown(wmi::result_unknown(format!(
            "The BIOS gave no answer to command 0x{cmd_tag:X}."
        ))));
    }
    if reply[0] != 0 {
        return Err(BiosError::Refused(reply[0], cmd_tag));
    }
    Ok(reply)
}

/// Lossy convenience for probes. Writes must use run/run_bytes to keep unknown outcomes.
pub fn try_run(cmd: u64) -> Option<Vec<u8>> {
    run(cmd).ok()
}

/// Checks once whether the HONOR/HUAWEI ACPI WMI driver (`OemWMIMethod` in `root\wmi`) is present.
/// Works even without admin privileges.
pub fn is_wmi_present() -> bool {
    static PRESENT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *PRESENT.get_or_init(|| {
        wmi::query_first_string(
            r"root\wmi",
            "SELECT InstanceName FROM OemWMIMethod",
            "InstanceName",
        )
        .is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_command_like_original_honor_super() {
        assert_eq!(command(0x03, 0x11, &[]), 0x1103);
        assert_eq!(command(0x03, 0x10, &[40, 70]), 0x46281003);
        assert_eq!(command(0x04, 0x07, &[1]), 0x010704);
        assert_eq!(command(0x06, 0x3A, &[1, 0]), 0x00013A06);
        // Full 6 argument bytes fit into u64 little-endian
        assert_eq!(
            command(0x02, 0x1A, &[0x02, 0x01, 0x02, 0x02, 0xAA, 0x55]),
            0x55AA_0202_0102_1A02
        );
        // Extra bytes beyond 6 are safely ignored
        assert_eq!(
            command(0x01, 0x02, &[3, 4, 5, 6, 7, 8, 9, 10]),
            command(0x01, 0x02, &[3, 4, 5, 6, 7, 8])
        );
    }

    #[test]
    fn decodes_word_and_byte() {
        let reply = [0x00, 0x34, 0x12, 0x78];
        assert_eq!(byte(&reply, 0), Some(0x00));
        assert_eq!(byte(&reply, 3), Some(0x78));
        assert_eq!(byte(&reply, 4), None);
        assert_eq!(word(&reply, 0), Some(0x3400));
        assert_eq!(word(&reply, 1), Some(0x1234));
        assert_eq!(word(&reply, 2), Some(0x7812));
        assert_eq!(word(&reply, 3), None);
        assert_eq!(word(&[], 0), None);
    }

    #[test]
    fn formats_bios_errors_clearly() {
        assert!(BiosError::NotElevated.to_string().contains("Administrator"));
        let refused = BiosError::Refused(1, 0x1A02).to_string();
        assert!(refused.contains("0x1A02") && refused.contains("code 1"));
        assert_eq!(BiosError::Transport("timeout".into()).to_string(), "timeout");
    }

    #[test]
    fn distinguishes_refusals_and_pre_dispatch_errors_from_ambiguous_writes() {
        for result in [Ok(vec![]), Err(wmi::result_unknown("timed out"))] {
            let err = decode_reply(0x1104, result).unwrap_err();
            assert!(matches!(&err, BiosError::ResultUnknown(_)));
            assert!(wmi::is_result_unknown(&format!("fan write: {err}")));
            assert!(err.to_string().contains("0x1104"));
        }
        let refused = decode_reply(0x1104, Ok(vec![1])).unwrap_err();
        assert!(matches!(refused, BiosError::Refused(1, 0x1104)));
        assert!(!wmi::is_result_unknown(&refused.to_string()));
        let expired = decode_reply(0x1104, Err("expired before dispatch".into())).unwrap_err();
        assert!(!wmi::is_result_unknown(&expired.to_string()));
        assert_eq!(decode_reply(0x1104, Ok(vec![0, 7])).unwrap(), vec![0, 7]);
    }

    #[test]
    fn protects_curve_and_mode_writes_without_locking_telemetry() {
        let cooling = Some(r"Global\MagicDeck_CoolingDispatch");
        assert_eq!(dispatch_lock(&[4, 0x11, 1, 10, 20]), cooling);
        assert_eq!(dispatch_lock(&command(2, 0x1A, &[2, 1, 2, 2]).to_le_bytes()), cooling);
        assert_eq!(dispatch_lock(&command(2, 2, &[0x2D, 0]).to_le_bytes()), cooling);
        assert_eq!(dispatch_lock(&command(2, 2, &[0x0E]).to_le_bytes()), None);
        assert_eq!(dispatch_lock(&command(2, 8, &[1]).to_le_bytes()), None);
    }

    #[test]
    fn charge_dispatch_covers_both_off_steps_and_custom_windows_only() {
        for bounds in [[0, 0], [0, 100], [40, 70]] {
            let input = command(0x03, 0x10, &bounds).to_le_bytes();
            assert_eq!(dispatch_lock(&input), Some(r"Global\MagicDeck_ChargeDispatch"));
        }
        assert_eq!(dispatch_lock(&command(0x03, 0x11, &[]).to_le_bytes()), None);
        assert_eq!(dispatch_lock(&command(0x03, 0x17, &[0xFF]).to_le_bytes()), None);
    }
}
