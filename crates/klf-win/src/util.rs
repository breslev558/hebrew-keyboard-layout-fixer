//! Small helpers: UTF-16 strings, paths, debug.log (never contains typed or copied text).

use std::fs;
use std::io::Write;
use std::path::PathBuf;

/// UTF-16 with the final NUL, for Win32 *W functions.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Reads a NUL-terminated UTF-16 buffer.
pub fn from_wide(buf: &[u16]) -> String {
    String::from_utf16_lossy(buf.split(|&c| c == 0).next().unwrap_or_default())
}

/// The first `n` units of a buffer filled by Windows (never panics, even if `n` is wrong).
pub fn prefix(buf: &[u16], n: usize) -> String {
    from_wide(buf.get(..n.min(buf.len())).unwrap_or_default())
}

/// %APPDATA%\KeyboardLayoutFixer (same folder as the .NET versions: settings.json + debug.log).
pub fn app_dir() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")?;
    let dir = PathBuf::from(base).join("KeyboardLayoutFixer");
    let _ = fs::create_dir_all(&dir);
    Some(dir)
}

pub fn settings_path() -> Option<PathBuf> {
    app_dir().map(|d| d.join("settings.json"))
}

/// Same file and same first messages as 1.2.x ("Hotkey registered: F10"...): the administrator's
/// check script reads them. Kept under 256 KB (+ .old).
/// 2.0.1: during an update the old and the new copy write at the same moment, and their lines got
/// mixed ("[[2026-11-18 18:19:26.4682026-11-18 18:19:26.468] ] ..."): the line is now built first
/// and written in ONE call (an append of one write is never cut by another), and every copy of the
/// program in this session takes a named mutex around the size check, the rotation and the write.
pub fn log(message: &str) {
    let Some(dir) = app_dir() else { return };
    let line = format!("[{}] {}\n", crate::platform::sys::local_time_string(), message);
    let guard = LogLock::take();
    let path = dir.join("debug.log");
    // (the rotation only under the lock: two copies never rename the file at the same time)
    if let (Some(_), Ok(meta)) = (&guard, fs::metadata(&path)) {
        if meta.len() > 256 * 1024 {
            let old = dir.join("debug.log.old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&path, &old);
        }
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// 2.0.1: the journal's named mutex (this session only), held for one line; never waited for more
/// than 50 ms (the UI thread logs too, and it runs the low-level hooks: Windows removes a hook that
/// waits about 300 ms). Not taken in time: the line is written anyway (one call), no rotation.
struct LogLock(usize);

impl LogLock {
    fn take() -> Option<LogLock> {
        use windows_sys::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        static MUTEX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let h = *MUTEX.get_or_init(|| {
            let name = wide("Local\\KeyboardLayoutFixer_Log");
            // SAFETY: valid name; not owned at creation; kept open for the life of the process.
            unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) as usize }
        });
        if h == 0 {
            return None;
        }
        // SAFETY: a mutex handle of ours.
        let r = unsafe { WaitForSingleObject(h as _, 50) };
        // (abandoned: a copy that quit while writing; the mutex is ours now)
        (r == WAIT_OBJECT_0 || r == WAIT_ABANDONED).then_some(LogLock(h))
    }
}

impl Drop for LogLock {
    fn drop(&mut self) {
        // SAFETY: the mutex taken by `take`.
        unsafe { windows_sys::Win32::System::Threading::ReleaseMutex(self.0 as _) };
    }
}
