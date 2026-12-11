//! What Featherlay does to game windows so its overlay can be seen over them.
//!
//! Exclusive fullscreen bypasses the desktop compositor, so no overlay window can appear
//! over it. Games that offer only "windowed" or exclusive fullscreen can be made
//! borderless: a captionless window covering the monitor looks the same and keeps the
//! overlay visible.

use std::sync::atomic::{AtomicIsize, Ordering};

use windows::core::Result;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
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

/// Whether other programs' windows can appear over a game window.
pub enum GameScreen {
    Shared,
    /// An OpenGL driver gave the game the whole screen because its window covers the
    /// monitor exactly; a window one row taller is composed by Windows again.
    OpenGlExclusive,
    /// Exclusive Direct3D, or an API we cannot tell: nothing can be drawn over it.
    Exclusive,
}

pub fn game_screen(hwnd: HWND) -> GameScreen {
    if !covers_monitor(hwnd) || !screen_is_exclusive() {
        return GameScreen::Shared;
    }
    if draws_with_opengl(hwnd) {
        GameScreen::OpenGlExclusive
    } else {
        GameScreen::Exclusive
    }
}

/// A frameless window exactly the size of its monitor: how games go fullscreen.
pub fn covers_monitor(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let mut rect = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut rect);
    }
    !unsafe { IsIconic(hwnd) }.as_bool()
        && style & (WS_BORDER.0 | WS_DLGFRAME.0 | WS_CHILD.0) == 0
        && rect == monitor_rect(hwnd)
}

/// What Windows reports while one program has the screen to itself.
fn screen_is_exclusive() -> bool {
    unsafe { SHQueryUserNotificationState() }
        .is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN)
}

/// Minecraft and other games built on GLFW or LWJGL draw with OpenGL. The window class
/// tells that without opening the game's process, which anti-cheats object to.
fn draws_with_opengl(hwnd: HWND) -> bool {
    matches!(window_class(hwnd).as_str(), "GLFW30" | "LWJGL")
}

pub fn uses_glfw(hwnd: HWND) -> bool {
    window_class(hwnd) == "GLFW30"
}

fn window_class(hwnd: HWND) -> String {
    let mut class = [0u16; 32];
    let length = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    String::from_utf16_lossy(&class[..length])
}

/// A game window made one row taller than its monitor, and the size to put back.
pub struct Extended {
    pub hwnd: HWND,
    rect: RECT,
}

pub fn extend_past_screen(hwnd: HWND) -> Result<Extended> {
    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut rect)?;
        SetWindowPos(
            hwnd,
            None,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top + 1,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        )?;
    }
    Ok(Extended { hwnd, rect })
}

impl Extended {
    pub fn is_open(&self) -> bool {
        unsafe { IsWindow(Some(self.hwnd)) }.as_bool()
    }

    pub fn restore(&self) {
        // Resizing a minimized window brings it back on screen; a game refits itself to
        // the monitor when restored anyway.
        if !self.is_open() || unsafe { IsIconic(self.hwnd) }.as_bool() {
            return;
        }
        let RECT {
            left,
            top,
            right,
            bottom,
        } = self.rect;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                left,
                top,
                right - left,
                bottom - top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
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

    #[test]
    fn extends_a_fullscreen_window_by_one_row_and_back() {
        unsafe {
            let instance = GetModuleHandleW(None).expect("module");
            // Never shown, so the test does not flash over the screen.
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Featherlay fullscreen test"),
                WS_POPUP,
                0,
                0,
                100,
                100,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("test window");
            let monitor = monitor_rect(hwnd);
            let (width, height) = (monitor.right - monitor.left, monitor.bottom - monitor.top);
            SetWindowPos(
                hwnd,
                None,
                monitor.left,
                monitor.top,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .expect("cover monitor");
            assert!(covers_monitor(hwnd));
            assert!(!draws_with_opengl(hwnd));

            let extended = extend_past_screen(hwnd).expect("extend");
            let mut rect = RECT::default();
            GetWindowRect(hwnd, &mut rect).expect("rect");
            assert_eq!(
                (rect.right - rect.left, rect.bottom - rect.top),
                (width, height + 1)
            );
            assert!(!covers_monitor(hwnd));

            extended.restore();
            assert!(covers_monitor(hwnd));
            DestroyWindow(hwnd).expect("destroy");
            assert!(!extended.is_open());
        }
    }
}
