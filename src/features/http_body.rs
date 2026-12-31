//! OS-independent bounded body copy and transactional driver staging helpers.
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub(crate) const BUFFER_SIZE: usize = 64 * 1024;
static NEXT_DOWNLOAD_ID: AtomicU64 = AtomicU64::new(0);

/// EOF is represented only by a successful zero-byte read; a transport error
/// is never silently interpreted as EOF. Optional Content-Length is validated
/// before returning the completed body.
pub(crate) fn copy_http_body(
    writer: &mut impl Write,
    expected: Option<u64>,
    mut read: impl FnMut(&mut [u8]) -> Result<usize, String>,
) -> Result<u64, String> {
    let mut buffer = vec![0u8; BUFFER_SIZE];
    let mut total: u64 = 0;
    loop {
        let count = read(&mut buffer)?;
        if count == 0 {
            break;
        }
        if count > buffer.len() {
            return Err("Invalid HTTP body read size".into());
        }
        total = total.checked_add(count as u64).ok_or("HTTP body too large")?;
        if expected.is_some_and(|len| total > len) {
            return Err("HTTP body exceeded Content-Length".into());
        }
        writer
            .write_all(&buffer[..count])
            .map_err(|e| format!("HTTP body write failed: {e}"))?;
    }
    if let Some(len) = expected {
        if total != len {
            return Err(format!("Incomplete HTTP body: received {total}, expected {len}"));
        }
    }
    Ok(total)
}

/// Each operation owns a newly created directory. Never reuse a predictable
/// target filename (especially for concurrent downloads) or remove a pre-existing
/// directory. Keep the true file extension for signature providers.
struct StagedDownload {
    dir: PathBuf,
    partial: PathBuf,
    target: PathBuf,
    completed: bool,
}

impl StagedDownload {
    fn create(parent: &Path, filename: &str) -> Result<Self, String> {
        // Callers derive filename from a restricted allowlist. Double-check that
        // it remains a single component even if a future caller changes that.
        if filename.is_empty()
            || filename == "."
            || filename == ".."
            || filename.contains(['/', '\\', ':'])
            || filename.starts_with('.')
        {
            return Err("Invalid driver filename".into());
        }
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| format!("System clock: {e}"))?
            .as_nanos();
        for _ in 0..16 {
            let id = NEXT_DOWNLOAD_ID.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!("MagicDeckDrivers-{}-{time}-{id}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    return Ok(Self {
                        partial: dir.join(format!("partial-{filename}")),
                        target: dir.join(filename),
                        dir,
                        completed: false,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("Failed to create download directory: {e}")),
            }
        }
        Err("Unable to allocate a unique download directory".into())
    }
}

impl Drop for StagedDownload {
    fn drop(&mut self) {
        if !self.completed {
            let _ = std::fs::remove_file(&self.partial);
            // Never recurse: the only file this transaction owns is partial.
            let _ = std::fs::remove_dir(&self.dir);
        }
    }
}

#[cfg(windows)]
fn publish_no_replace(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileW(existing: *const u16, new: *const u16) -> i32;
    }
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    // Same-directory move, no overwrite flag. A collision fails atomically
    // and unlike hardlinks this works on FAT volumes as well as NTFS.
    if unsafe { MoveFileW(source.as_ptr(), target.as_ptr()) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn publish_no_replace(source: &Path, target: &Path) -> std::io::Result<()> {
    // Used by the portable test harness. Both names are in the same directory.
    std::fs::hard_link(source, target)?;
    if let Err(e) = std::fs::remove_file(source) {
        let _ = std::fs::remove_file(target);
        return Err(e);
    }
    Ok(())
}

pub(crate) fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        Err("Driver download canceled".into())
    } else {
        Ok(())
    }
}

/// Transaction boundary: complete the stream, sync to disk, verify using existing
/// signature policy, then publish. Failure leaves no installed/launchable target.
/// A unique directory also isolates simultaneous downloads of identically named
/// packages, instead of overwriting each other's files.
pub(crate) fn stage_verified_download_cancelable(
    parent: &Path,
    filename: &str,
    cancel: &AtomicBool,
    stream: impl FnOnce(&mut std::fs::File) -> Result<u64, String>,
    verify: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    check_cancelled(Some(cancel))?;
    let mut stage = StagedDownload::create(parent, filename)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let mut output = options.open(&stage.partial)
        .map_err(|e| format!("Failed to create download file: {e}"))?;

    let count = stream(&mut output)?;
    check_cancelled(Some(cancel))?;
    if count == 0 || output.metadata().map_err(|e| format!("File size: {e}"))?.len() != count {
        return Err("Empty or incomplete driver package".into());
    }
    output.sync_all().map_err(|e| format!("Failed to flush driver: {e}"))?;
    drop(output);
    check_cancelled(Some(cancel))?;
    verify(&stage.partial)?;
    check_cancelled(Some(cancel))?;

    // Atomically fail on a destination collision, never replace another
    // file even if the path appears after the initial directory creation.
    publish_no_replace(&stage.partial, &stage.target)
        .map_err(|e| format!("Failed to publish verified driver: {e}"))?;
    stage.completed = true;
    Ok(stage.target.clone())
}

#[cfg(test)]
fn stage_verified_download(
    parent: &Path,
    filename: &str,
    stream: impl FnOnce(&mut std::fs::File) -> Result<u64, String>,
    verify: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    stage_verified_download_cancelable(parent, filename, &AtomicBool::new(false), stream, verify)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_large_body_in_fixed_chunks() {
        let mut remaining = 5 * BUFFER_SIZE + 17;
        let size = remaining as u64;
        let mut output = Vec::new();
        let total = copy_http_body(&mut output, Some(size), |buf| {
            assert_eq!(buf.len(), BUFFER_SIZE);
            let count = remaining.min(buf.len());
            buf[..count].fill(42);
            remaining -= count;
            Ok(count)
        })
        .unwrap();
        assert_eq!(total, size);
        assert!(output.iter().all(|b| *b == 42));
    }

    #[test]
    fn rejects_truncated_overlong_and_failed_reads() {
        let mut out = Vec::new();
        assert!(copy_http_body(&mut out, Some(1), |_| Ok(0)).is_err());
        assert!(copy_http_body(&mut out, Some(1), |_| Ok(2)).is_err());
        // Failure after a successful partial chunk must not return success.
        let mut first = true;
        assert!(copy_http_body(&mut out, None, |buf| {
            if std::mem::take(&mut first) {
                buf[0] = 1;
                Ok(1)
            } else {
                Err("connection reset".into())
            }
        }).is_err());
        assert!(copy_http_body(&mut out, None, |buf| Ok(buf.len() + 1)).is_err());
    }

    #[test]
    fn supports_chunked_and_propagates_write_failure() {
        let mut out = Vec::new();
        let mut first = true;
        assert_eq!(
            copy_http_body(&mut out, None, |buf| {
                if !std::mem::take(&mut first) { return Ok(0); }
                buf[..3].copy_from_slice(b"abc");
                Ok(3)
            }).unwrap(),
            3
        );
        assert_eq!(out, b"abc");
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        assert!(copy_http_body(&mut Broken, None, |_| Ok(1)).is_err());
    }

    fn test_dir() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "MagicDeckHttpTest-{}-{}",
            std::process::id(),
            NEXT_DOWNLOAD_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn staged_failure_removes_partial_and_protects_existing_file() {
        let root = test_dir();
        std::fs::write(root.join("driver.exe"), b"do not overwrite").unwrap();
        let result = stage_verified_download(&root, "driver.exe", |file| {
            file.write_all(b"partial").unwrap();
            Err("network interrupted".into())
        }, |_| panic!("signature must not be invoked on incomplete file"));
        assert!(result.is_err());

        let result = stage_verified_download(&root, "driver.exe", |file| {
            file.write_all(b"unsigned").unwrap();
            Ok(8)
        }, |_| Err("unsigned".into()));
        assert!(result.is_err());
        assert_eq!(std::fs::read(root.join("driver.exe")).unwrap(), b"do not overwrite");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publishes_only_after_verification_and_isolates_concurrent_names() {
        let root = test_dir();
        let run = || stage_verified_download(&root, "driver.exe", |file| {
            file.write_all(b"verified").unwrap();
            Ok(8)
        }, |partial| {
            assert_eq!(partial.extension().unwrap(), "exe");
            assert!(!partial.parent().unwrap().join("driver.exe").exists());
            assert_eq!(std::fs::read(partial).unwrap(), b"verified");
            Ok(())
        }).unwrap();
        let a = run();
        let b = run();
        assert_ne!(a, b);
        assert_eq!(std::fs::read(a).unwrap(), b"verified");
        assert_eq!(std::fs::read(b).unwrap(), b"verified");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancellation_cleans_partial_and_never_publishes() {
        let root = test_dir();
        let flag = AtomicBool::new(true);
        assert!(stage_verified_download_cancelable(
            &root, "driver.exe", &flag,
            |_| panic!("already canceled; no stream"),
            |_| panic!("already canceled; no verification"),
        ).unwrap_err().contains("canceled"));

        flag.store(false, Ordering::Release);
        assert!(stage_verified_download_cancelable(
            &root, "driver.exe", &flag,
            |file| {
                file.write_all(b"data").unwrap();
                flag.store(true, Ordering::Release);
                Ok(4)
            },
            |_| panic!("canceled stream must not verify"),
        ).unwrap_err().contains("canceled"));

        flag.store(false, Ordering::Release);
        assert!(stage_verified_download_cancelable(
            &root, "driver.exe", &flag,
            |file| {
                file.write_all(b"data").unwrap();
                Ok(4)
            },
            |_| {
                flag.store(true, Ordering::Release);
                Ok(())
            },
        ).unwrap_err().contains("canceled"));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn atomic_publish_never_replaces_existing_target() {
        let root = test_dir();
        let source = root.join("partial.exe");
        let target = root.join("driver.exe");
        std::fs::write(&source, b"new").unwrap();
        std::fs::write(&target, b"existing").unwrap();
        assert!(publish_no_replace(&source, &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"existing");
        assert_eq!(std::fs::read(&source).unwrap(), b"new");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_filename_and_count_never_publish() {
        let root = test_dir();
        assert!(stage_verified_download(&root, "../evil.exe", |_| Ok(0), |_| Ok(())).is_err());
        assert!(stage_verified_download(&root, "empty.exe", |_| Ok(0), |_| Ok(())).is_err());
        assert!(stage_verified_download(&root, "mismatch.exe", |file| {
            file.write_all(b"a").unwrap();
            Ok(2)
        }, |_| Ok(())).is_err());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir(root).unwrap();
    }
}
