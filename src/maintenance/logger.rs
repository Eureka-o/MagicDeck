use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use windows::Win32::System::Diagnostics::Debug::{
    SetUnhandledExceptionFilter, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};

const MAX_LOG_BYTES: u64 = 512 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn is_logging_enabled() -> bool {
    crate::maintenance::installer::is_installed_copy()
}

pub fn log_path() -> PathBuf {
    let app_logs = crate::maintenance::installer::install_dir().join("Logs");
    if fs::create_dir_all(&app_logs).is_ok() {
        let candidate = app_logs.join("MagicDeck.log");
        if OpenOptions::new().create(true).append(true).open(&candidate).is_ok() {
            return candidate;
        }
    }
    let dir = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("MagicDeck");
    let _ = fs::create_dir_all(&dir);
    dir.join("MagicDeck.log")
}

fn rotate_if_needed(path: &PathBuf) {
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= MAX_LOG_BYTES {
            let old = path.with_extension("log.old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(path, &old);
        }
    }
}

pub fn write_line(level: &str, msg: &str) {
    if !is_logging_enabled() {
        return;
    }
    let _guard = LOG_LOCK.lock().ok();
    let path = log_path();
    rotate_if_needed(&path);
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{ts}] [{level}] {msg}");
    }
}

pub fn info(msg: &str) {
    write_line("INFO", msg);
}

pub fn warn(msg: &str) {
    write_line("WARN", msg);
}

pub fn error(msg: &str) {
    write_line("ERROR", msg);
}

pub fn tail(max_lines: usize) -> String {
    let path = log_path();
    let Ok(content) = fs::read_to_string(&path) else {
        return String::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

unsafe extern "system" fn unhandled_exception_filter(
    info_ptr: *const EXCEPTION_POINTERS,
) -> i32 {
    let (code, addr) = if !info_ptr.is_null() {
        let rec = (*info_ptr).ExceptionRecord;
        if !rec.is_null() {
            ((*rec).ExceptionCode.0 as u32, (*rec).ExceptionAddress as usize)
        } else {
            (0, 0)
        }
    } else {
        (0, 0)
    };
    let bt = std::backtrace::Backtrace::force_capture();
    write_line(
        "CRASH",
        &format!("Unhandled Win32 exception: code=0x{code:08X} addr=0x{addr:016X}\n{bt}"),
    );
    EXCEPTION_CONTINUE_SEARCH
}

pub fn init(elevated: bool, args: &[String]) {
    if !is_logging_enabled() {
        return;
    }
    std::panic::set_hook(Box::new(|panic_info| {
        let loc = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let bt = std::backtrace::Backtrace::force_capture();
        write_line("PANIC", &format!("{payload} at {loc}\n{bt}"));
    }));

    unsafe {
        SetUnhandledExceptionFilter(Some(unhandled_exception_filter));
    }

    info(&format!(
        "MagicDeck {} started (elevated={}, args={:?})",
        crate::maintenance::version::display_version(),
        elevated,
        args
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_log_file_only_when_exceeding_max_size() {
        let dir = std::env::temp_dir().join(format!("hsuper_log_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let log = dir.join("test.log");
        let old = log.with_extension("log.old");
        let _ = fs::remove_file(&log);
        let _ = fs::remove_file(&old);

        fs::write(&log, b"small log").unwrap();
        rotate_if_needed(&log);
        assert!(log.exists());
        assert!(!old.exists());

        fs::write(&log, vec![b'x'; MAX_LOG_BYTES as usize + 16]).unwrap();
        rotate_if_needed(&log);
        assert!(!log.exists());
        assert!(old.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
