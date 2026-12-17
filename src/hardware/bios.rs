use crate::native::{win32, wmi};

const INPUT_LENGTH: usize = 64;

#[derive(Debug, Clone)]
pub enum BiosError {
    NotElevated,
    Refused(u8, u64),
    Transport(String),
}

impl std::fmt::Display for BiosError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotElevated => write!(f, "Administrator rights are needed to talk to the laptop BIOS."),
            Self::Refused(code, cmd) => write!(f, "The BIOS refused command 0x{cmd:X} (code {code})."),
            Self::Transport(msg) => write!(f, "{msg}"),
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
    let mut input = [0u8; INPUT_LENGTH];
    let n = payload.len().min(INPUT_LENGTH);
    input[..n].copy_from_slice(&payload[..n]);

    let cmd_tag = {
        let mut b = [0u8; 8];
        let k = payload.len().min(8);
        b[..k].copy_from_slice(&payload[..k]);
        u64::from_le_bytes(b)
    };

    let reply = wmi::invoke_oem_wmi_fun(&input).map_err(BiosError::Transport)?;
    if reply.is_empty() {
        return Err(BiosError::Transport(format!(
            "The BIOS gave no answer to command 0x{cmd_tag:X}."
        )));
    }
    if reply[0] != 0 {
        return Err(BiosError::Refused(reply[0], cmd_tag));
    }
    Ok(reply)
}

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
}
