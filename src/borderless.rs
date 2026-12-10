//! Borderless fullscreen for games that only offer "windowed" or exclusive fullscreen.
//! Exclusive fullscreen bypasses the desktop compositor, so no overlay window can appear
//! over it; a captionless window covering the monitor looks the same and keeps the overlay
//! visible.

use std::sync::atomic::{AtomicIsize, Ordering};

use windows::core::Result;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Posted to the overlay with the new foreground window in `wParam`.
pub const WM_APP_FOREGROUND: u32 = WM_APP + 5;

const FRAME_STYLES: WINDOW_STYLE = WINDOW_STYLE(
    WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0,
);
const FRAME_EX_STYLES: WINDOW_EX_STYLE = WINDOW_EX_STYLE(
    WS_EX_DLGMODALFRAME.0 | WS_EX_CLIENTEDGE.0 | WS_EX_STATICEDGE.0 | WS_EX_WINDOWEDGE.0,
);

/// How a window looked before it was made borderless, to put it back.
pub struct Original {
    pub hwnd: HWND,
    style: isize,
    ex_style: isize,
    rect: RECT,
}

fn monitor_rect(hwnd: HWND) -> RECT {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
    }
    info.rcMonitor
}

pub fn is_borderless(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let mut rect = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    style & WS_CAPTION.0 != WS_CAPTION.0 && rect == monitor_rect(hwnd)
}

/// A normal window with a title bar: not minimized, not already fullscreen, not a dialog
/// or a tool window that happens to belong to the game.
pub fn can_make_borderless(hwnd: HWND) -> bool {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
            && style & WS_CAPTION.0 == WS_CAPTION.0
            && style & WS_CHILD.0 == 0
            && ex_style & WS_EX_TOOLWINDOW.0 == 0
            && GetWindow(hwnd, GW_OWNER).is_err()
    }
}

pub fn make_borderless(hwnd: HWND) -> Result<Original> {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect)?;
        let original = Original {
            hwnd,
            style,
            ex_style,
            rect,
        };

        // A game running as administrator refuses changes from a normal process (UIPI);
        // SetWindowLongPtr then returns 0 with an error set.
        windows::Win32::Foundation::SetLastError(windows::Win32::Foundation::WIN32_ERROR(0));
        if SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(FRAME_STYLES.0 as isize)) == 0 {
            let error = windows::core::Error::from_thread();
            if error.code().is_err() {
                return Err(error);
            }
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style & !(FRAME_EX_STYLES.0 as isize));
        let monitor = monitor_rect(hwnd);
        SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            monitor.left,
            monitor.top,
            monitor.right - monitor.left,
            monitor.bottom - monitor.top,
            SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
        )?;
        Ok(original)
    }
}

pub fn restore(original: &Original) {
    if !unsafe { IsWindow(Some(original.hwnd)) }.as_bool() {
        return;
    }
    let RECT {
        left,
        top,
        right,
        bottom,
    } = original.rect;
    unsafe {
        SetWindowLongPtrW(original.hwnd, GWL_STYLE, original.style);
        SetWindowLongPtrW(original.hwnd, GWL_EXSTYLE, original.ex_style);
        let _ = SetWindowPos(
            original.hwnd,
            Some(HWND_TOP),
            left,
            top,
            right - left,
            bottom - top,
            SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
        );
    }
}

static LISTENER: AtomicIsize = AtomicIsize::new(0);

/// Reports foreground changes, so a remembered game is made borderless as soon as its
/// window appears. Out-of-context events cost nothing between switches.
pub fn watch_foreground(listener: HWND) {
    LISTENER.store(listener.0 as isize, Ordering::Relaxed);
    unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
    }
}

unsafe extern "system" fn on_foreground(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    let listener = HWND(LISTENER.load(Ordering::Relaxed) as *mut _);
    let _ = unsafe {
        PostMessageW(
            Some(listener),
            WM_APP_FOREGROUND,
            WPARAM(hwnd.0 as usize),
            LPARAM(0),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    #[test]
    fn makes_a_window_borderless_and_restores_it() {
        unsafe {
            let instance = GetModuleHandleW(None).expect("module");
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Featherlay borderless test"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                640,
                360,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("test window");
            assert!(can_make_borderless(hwnd));

            let original = make_borderless(hwnd).expect("borderless");
            assert!(is_borderless(hwnd));
            assert!(!can_make_borderless(hwnd));

            restore(&original);
            assert!(!is_borderless(hwnd));
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect).expect("rect");
            assert_eq!((rect.right - rect.left, rect.bottom - rect.top), (640, 360));
            DestroyWindow(hwnd).expect("destroy");
        }
    }
}
