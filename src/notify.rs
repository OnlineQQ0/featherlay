use std::sync::Mutex;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_APP_NOTICE: u32 = WM_APP + 1;

pub enum Notice {
    Toast(String),
    SessionEnded { id: u64, error: Option<String> },
}

/// Hands messages from worker threads to the UI thread and wakes its message loop.
pub struct Notifier {
    hwnd: isize,
    queue: Mutex<Vec<Notice>>,
}

impl Notifier {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd: hwnd.0 as isize,
            queue: Mutex::new(Vec::new()),
        }
    }

    pub fn send(&self, notice: Notice) {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(notice);
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as _)),
                WM_APP_NOTICE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    pub fn toast(&self, text: impl Into<String>) {
        self.send(Notice::Toast(text.into()));
    }

    pub fn drain(&self) -> Vec<Notice> {
        std::mem::take(
            &mut *self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }
}

/// Every toast also goes to %LOCALAPPDATA%\Featherlay\featherlay.log: the overlay is excluded
/// from screen capture, so the log is the only way to see what happened after the fact.
pub fn log(text: &str) {
    use std::io::Write;
    const MAX_LOG_BYTES: u64 = 256 * 1024;

    let dir = crate::config::known_folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData)
        .join("Featherlay");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("featherlay.log");
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        let _ = std::fs::rename(&path, dir.join("featherlay.old.log"));
    }
    let time = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(
            file,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {text}",
            time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
        );
    }
}
