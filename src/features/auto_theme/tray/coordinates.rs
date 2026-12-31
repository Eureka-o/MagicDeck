//! The tray and WinUI run in separate processes. Share only hundredths of a
//! degree in a session-local, page-file backed mapping. No coordinate goes
//! into the persisted status, settings, logs, or backup.
use super::{wide, Handle};
use crate::features::auto_theme::schedule::GeoPosition;
use std::sync::atomic::{AtomicU32, Ordering};
use windows_sys::Win32::{
    Foundation::{GetLastError, ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE},
    System::Memory::{
        CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
        FILE_MAP_WRITE, PAGE_READWRITE,
    },
};

const SIZE: usize = std::mem::size_of::<u32>();

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RoundedPosition {
    pub longitude: i16,
    pub latitude: i16,
}

impl RoundedPosition {
    fn encode(p: GeoPosition) -> Option<u32> {
        if !(-180.0..=180.0).contains(&p.longitude) || !(-90.0..=90.0).contains(&p.latitude) {
            return None;
        }
        // Reserve zero for an unpublished or cleared slot, including at (0, 0).
        let lon = (p.longitude * 100.0).round() as i32 + 18_001;
        let lat = (p.latitude * 100.0).round() as i32 + 9_001;
        Some((lon as u32) << 16 | lat as u32)
    }

    fn decode(value: u32) -> Option<Self> {
        let lon = value >> 16;
        let lat = value & 0xffff;
        if !(1..=36_001).contains(&lon) || !(1..=18_001).contains(&lat) {
            return None;
        }
        Some(Self {
            longitude: (lon as i32 - 18_001) as i16,
            latitude: (lat as i32 - 9_001) as i16,
        })
    }
}

fn name(pid: u32, revision: u64) -> Vec<u16> {
    wide(&format!(
        r"Local\MagicDeck.SolarPosition.V1.{pid}.{revision}"
    ))
}

fn with_slot<T>(handle: &Handle, access: u32, f: impl FnOnce(&AtomicU32) -> T) -> Option<T> {
    // MapViewOfFile is page aligned and we request exactly one atomic word.
    let view = unsafe { MapViewOfFile(handle.0, access, 0, 0, SIZE) };
    if view.Value.is_null() {
        return None;
    }
    let value = f(unsafe { &*view.Value.cast::<AtomicU32>() });
    unsafe { UnmapViewOfFile(view) };
    Some(value)
}

pub(super) struct SharedFix(Handle);

impl SharedFix {
    pub(super) fn publish(revision: u64, position: GeoPosition) -> Option<Self> {
        let value = RoundedPosition::encode(position)?;
        let name = name(std::process::id(), revision);
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                SIZE as u32,
                name.as_ptr(),
            )
        };
        if handle.is_null() {
            return None;
        }
        let handle = Handle(handle);
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return None;
        }
        with_slot(&handle, FILE_MAP_WRITE, |slot| {
            slot.store(value, Ordering::Release)
        })?;
        Some(Self(handle))
    }
}

impl Drop for SharedFix {
    fn drop(&mut self) {
        // Also invalidate any reader that has opened but not read the mapping.
        with_slot(&self.0, FILE_MAP_WRITE, |slot| {
            slot.store(0, Ordering::Release)
        });
    }
}

pub(super) fn read(pid: u32, revision: u64) -> Option<RoundedPosition> {
    let handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, name(pid, revision).as_ptr()) };
    if handle.is_null() {
        return None;
    }
    let value = with_slot(&Handle(handle), FILE_MAP_READ, |slot| {
        slot.load(Ordering::Acquire)
    })?;
    RoundedPosition::decode(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_signed_degrees_and_rejects_invalid_slots() {
        for (lon, lat, expected) in [
            (121.4762, 31.2345, (12148, 3123)),
            (-73.9876, -0.002, (-7399, 0)),
            (-180.0, -90.0, (-18000, -9000)),
            (180.0, 90.0, (18000, 9000)),
            (0.0, 0.0, (0, 0)),
        ] {
            let point = GeoPosition {
                longitude: lon,
                latitude: lat,
            };
            let p = RoundedPosition::decode(RoundedPosition::encode(point).unwrap()).unwrap();
            assert_eq!((p.longitude, p.latitude), expected);
        }
        assert!(RoundedPosition::decode(0).is_none());
        assert!(RoundedPosition::decode(u32::MAX).is_none());
        assert!(RoundedPosition::encode(GeoPosition {
            longitude: f64::NAN,
            latitude: 0.0
        })
        .is_none());
    }

    #[test]
    fn rounded_position_is_readable_by_a_separate_ui_process() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;

        const READER: &str = "MAGICDECK_TEST_POSITION_OWNER_PID";
        if let Ok(pid) = std::env::var(READER) {
            let pid = pid.parse().unwrap();
            assert_ne!(pid, std::process::id());
            let point = read(pid, 28).unwrap();
            assert_eq!((point.longitude, point.latitude), (11640, 3991));
            assert!(read(pid, 27).is_none());
            return;
        }

        // Run this test alone in a second test process. Neither process starts
        // the application, queries Windows location, or changes user settings.
        let position = GeoPosition {
            longitude: 116.4021,
            latitude: 39.9075,
        };
        let _owner = SharedFix::publish(28, position).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .env(READER, std::process::id().to_string())
            .args(["--exact", "features::auto_theme::tray::coordinates::tests::rounded_position_is_readable_by_a_separate_ui_process"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn virtual_position_expires_with_its_owner_and_is_scoped_to_revision() {
        let position = GeoPosition {
            longitude: -4.123,
            latitude: 35.678,
        };
        let pid = std::process::id();
        let fix = SharedFix::publish(17, position).unwrap();
        let p = read(pid, 17).unwrap();
        assert_eq!((p.longitude, p.latitude), (-412, 3568));
        assert!(read(pid, 18).is_none());
        drop(fix);
        assert!(read(pid, 17).is_none());
    }
}
