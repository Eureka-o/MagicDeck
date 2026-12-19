//! Shared reparse-point, handle-verified deletion, drive-letter, and native NTFS junction helpers.
use crate::native::sys_util::{wide, Handle};
use std::fs::{self, Metadata};
use std::mem::size_of;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FileDispositionInfo, GetFileInformationByHandle, SetFileInformationByHandle,
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

/// `(FILE_DEVICE_FILE_SYSTEM << 16) | (FILE_ANY_ACCESS << 14) | (41 << 2) | METHOD_BUFFERED`
const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const GENERIC_WRITE: u32 = 0x4000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub volume: u32,
    pub index: u64,
    pub size: u64,
    pub write_time: u64,
    pub created: u64,
}

#[inline]
pub fn is_reparse_meta(meta: &Metadata) -> bool {
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

pub fn is_reparse_path(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| is_reparse_meta(&m))
        .unwrap_or(false)
}

pub fn validate_drive_letter(raw: &str) -> Result<char, String> {
    let trimmed = raw.trim().trim_end_matches('\\').trim_end_matches(':');
    let mut chars = trimmed.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch.is_ascii_alphabetic() => Ok(ch.to_ascii_uppercase()),
        _ => Err(format!("无效盘符：{raw}")),
    }
}

/// Rejects shell control and expansion metacharacters when invoking `.cmd`/`.bat` hooks.
pub fn is_safe_cmd_script_path(path: &str) -> bool {
    !path.is_empty()
        && !path
            .chars()
            .any(|c| matches!(c, '\0' | '\r' | '\n' | '&' | '|' | '<' | '>' | '^' | '"' | '%' | '!'))
}

/// Opens a regular non-reparse file without following symlinks/junctions and captures its identity.
/// When `deleting` is true, requests exclusive `DELETE` access so validation and unlink share one handle.
pub(crate) fn open_regular_file(path: &Path, deleting: bool) -> Option<(Handle, FileStamp, u32)> {
    let name = wide(path.to_str()?);
    unsafe {
        let h = CreateFileW(
            name.as_ptr(),
            if deleting {
                FILE_READ_ATTRIBUTES | DELETE
            } else {
                FILE_READ_ATTRIBUTES
            },
            if deleting {
                0
            } else {
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
            },
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        );
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return None;
        }
        let handle = Handle(h);
        let mut info = std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>();
        let ok = GetFileInformationByHandle(handle.0, &raw mut info);
        if ok == 0
            || info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)
                != 0
        {
            return None;
        }
        let combine = |hi: u32, lo: u32| (u64::from(hi) << 32) | u64::from(lo);
        let write = info.ftLastWriteTime;
        let created = info.ftCreationTime;
        Some((
            handle,
            FileStamp {
                volume: info.dwVolumeSerialNumber,
                index: combine(info.nFileIndexHigh, info.nFileIndexLow),
                size: combine(info.nFileSizeHigh, info.nFileSizeLow),
                write_time: combine(write.dwHighDateTime, write.dwLowDateTime),
                created: combine(created.dwHighDateTime, created.dwLowDateTime),
            },
            info.nNumberOfLinks,
        ))
    }
}

/// Deletes a single non-reparse regular file with link count 1 via its exclusive validated handle.
/// If `expected` is provided, refuses deletion if the file identity or metadata changed since scan.
pub fn delete_file_verified(path: &Path, expected: Option<FileStamp>) -> bool {
    let Some((handle, stamp, 1)) = open_regular_file(path, true) else {
        return false;
    };
    if let Some(exp) = expected {
        if stamp != exp {
            return false;
        }
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    unsafe {
        SetFileInformationByHandle(
            handle.0,
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        ) != 0
    }
}

/// Deletes a single non-reparse regular file (ignoring hardlink count > 1 only when `allow_hardlinks`
/// is true — used strictly for cache buckets where temp blobs should still not be reparse points).
pub fn delete_cache_file_safe(path: &Path) -> bool {
    let Some((handle, _, _)) = open_regular_file(path, true) else {
        return false;
    };
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    unsafe {
        SetFileInformationByHandle(
            handle.0,
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        ) != 0
    }
}

fn normalize_nt_target(target: &Path) -> Result<(String, String), String> {
    let raw = target
        .to_string_lossy()
        .replace('/', "\\");
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let b = stripped.as_bytes();
    let is_drive_abs = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && b[2] == b'\\';
    if !is_drive_abs {
        return Err(format!("联接目标必须是绝对本地路径：{stripped}"));
    }
    let print_name = stripped.to_string();
    let substitute_name = format!(r"\??\{stripped}");
    Ok((substitute_name, print_name))
}

fn build_junction_buffer(substitute_name: &str, print_name: &str) -> Result<Vec<u8>, String> {
    let sub_u16: Vec<u16> = substitute_name.encode_utf16().collect();
    let print_u16: Vec<u16> = print_name.encode_utf16().collect();
    let sub_bytes_len = sub_u16
        .len()
        .checked_mul(2)
        .ok_or_else(|| "联接目标过长".to_string())?;
    let print_bytes_len = print_u16
        .len()
        .checked_mul(2)
        .ok_or_else(|| "联接目标过长".to_string())?;
    let reparse_data_len = 8usize
        .checked_add(sub_bytes_len)
        .and_then(|v| v.checked_add(2))
        .and_then(|v| v.checked_add(print_bytes_len))
        .and_then(|v| v.checked_add(2))
        .ok_or_else(|| "联接缓冲区溢出".to_string())?;
    if reparse_data_len > u16::MAX as usize {
        return Err("联接目标路径超出 NTFS 重解析点上限".into());
    }
    let mut buf = Vec::with_capacity(8 + reparse_data_len);
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&(reparse_data_len as u16).to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&(sub_bytes_len as u16).to_le_bytes());
    buf.extend_from_slice(&((sub_bytes_len + 2) as u16).to_le_bytes()); // PrintNameOffset
    buf.extend_from_slice(&(print_bytes_len as u16).to_le_bytes());
    for unit in sub_u16 {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    for unit in print_u16 {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    Ok(buf)
}

/// Creates an NTFS directory junction natively via `FSCTL_SET_REPARSE_POINT` without spawning `cmd.exe`.
pub fn create_junction(link: &Path, target: &Path) -> Result<(), String> {
    let (sub_name, print_name) = normalize_nt_target(target)?;
    let buf = build_junction_buffer(&sub_name, &print_name)?;
    fs::create_dir(link).map_err(|e| format!("创建联接目录失败（{}）：{e}", link.display()))?;

    let link_w = wide(
        link.to_str()
            .ok_or_else(|| format!("联接路径包含非法 UTF-16：{}", link.display()))?,
    );
    let h = unsafe {
        CreateFileW(
            link_w.as_ptr(),
            GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_dir(link);
        return Err(format!("打开联接目录句柄失败：{err}"));
    }
    let handle = Handle(h);
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle.0,
            FSCTL_SET_REPARSE_POINT,
            buf.as_ptr().cast(),
            buf.len() as u32,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        drop(handle);
        let _ = fs::remove_dir(link);
        return Err(format!("FSCTL_SET_REPARSE_POINT 失败：{err}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_drive_letter_strictly() {
        assert_eq!(validate_drive_letter("r").unwrap(), 'R');
        assert_eq!(validate_drive_letter("R:\\").unwrap(), 'R');
        assert_eq!(validate_drive_letter("c:").unwrap(), 'C');
        assert!(validate_drive_letter("R';calc").is_err());
        assert!(validate_drive_letter("1:").is_err());
        assert!(validate_drive_letter("").is_err());
    }

    #[test]
    fn rejects_cmd_metacharacters() {
        assert!(is_safe_cmd_script_path(r"D:\Tools\mount.cmd"));
        assert!(!is_safe_cmd_script_path(r"D:\Tools\a&b.cmd"));
        assert!(!is_safe_cmd_script_path(r"D:\Tools\%TEMP%\a.cmd"));
        assert!(!is_safe_cmd_script_path("D:\\Tools\\a\nb.cmd"));
    }

    #[test]
    fn junction_buffer_layout_matches_ntfs_spec() {
        let buf = build_junction_buffer(r"\??\R:\Cache", r"R:\Cache").unwrap();
        let tag = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let data_len = u16::from_le_bytes(buf[4..6].try_into().unwrap()) as usize;
        let sub_len = u16::from_le_bytes(buf[10..12].try_into().unwrap()) as usize;
        let print_off = u16::from_le_bytes(buf[12..14].try_into().unwrap()) as usize;
        let print_len = u16::from_le_bytes(buf[14..16].try_into().unwrap()) as usize;
        assert_eq!(tag, IO_REPARSE_TAG_MOUNT_POINT);
        assert_eq!(buf.len(), 8 + data_len);
        assert_eq!(sub_len, r"\??\R:\Cache".encode_utf16().count() * 2);
        assert_eq!(print_off, sub_len + 2);
        assert_eq!(print_len, r"R:\Cache".encode_utf16().count() * 2);
    }

    #[test]
    fn native_create_junction_roundtrip() {
        let base = std::env::temp_dir().join(format!(
            "magicdeck-junc-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let target = base.join("target");
        let link = base.join("link");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("ok.txt"), b"hello").unwrap();

        create_junction(&link, &target).unwrap();
        assert!(is_reparse_path(&link));
        assert_eq!(fs::read(link.join("ok.txt")).unwrap(), b"hello");

        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(&base);
    }
}
