//! Keys for the open menu without taking focus from the game. Activating an overlay
//! window makes many fullscreen games minimize, so the menu never activates; instead a
//! low-level keyboard hook, installed only while the menu is open, takes the keys it needs
//! and keeps them from reaching the game.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK,
    KBDLLHOOKSTRUCT, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_SYSKEYDOWN,
};

/// Posted to the menu window with the virtual key in `wParam`.
pub const WM_APP_MENU_KEY: u32 = WM_APP + 4;

static MENU: AtomicIsize = AtomicIsize::new(0);
static HOOK: AtomicIsize = AtomicIsize::new(0);
static CAPTURING: AtomicBool = AtomicBool::new(false);

pub fn start(menu: HWND) {
    MENU.store(menu.0 as isize, Ordering::Relaxed);
    if HOOK.load(Ordering::Relaxed) != 0 {
        return;
    }
    let hook = unsafe {
        let module = GetModuleHandleW(None).ok();
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), module.map(Into::into), 0)
    };
    match hook {
        Ok(hook) => HOOK.store(hook.0 as isize, Ordering::Relaxed),
        Err(error) => crate::notify::log(&format!("Перехват клавиш меню: {error}")),
    }
}

pub fn stop() {
    CAPTURING.store(false, Ordering::Relaxed);
    let hook = HOOK.swap(0, Ordering::Relaxed);
    if hook != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(hook as *mut _));
        }
    }
}

/// While a new hotkey is being recorded every non-modifier key belongs to the menu.
pub fn set_capturing(capturing: bool) {
    CAPTURING.store(capturing, Ordering::Relaxed);
}

pub fn is_modifier(key: VIRTUAL_KEY) -> bool {
    matches!(
        key,
        VK_SHIFT
            | VK_LSHIFT
            | VK_RSHIFT
            | VK_CONTROL
            | VK_LCONTROL
            | VK_RCONTROL
            | VK_MENU
            | VK_LMENU
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_CAPITAL
    )
}

fn is_navigation(key: VIRTUAL_KEY) -> bool {
    matches!(
        key,
        VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT | VK_RETURN | VK_SPACE | VK_ESCAPE
    )
}

unsafe extern "system" fn on_key(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lParam points to a KBDLLHOOKSTRUCT valid during the call.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let key = VIRTUAL_KEY(info.vkCode as u16);
        let ours = if CAPTURING.load(Ordering::Relaxed) {
            !is_modifier(key)
        } else {
            is_navigation(key)
        };
        if ours {
            let pressed = matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let menu = HWND(MENU.load(Ordering::Relaxed) as *mut _);
            if pressed {
                let _ = unsafe {
                    PostMessageW(
                        Some(menu),
                        WM_APP_MENU_KEY,
                        WPARAM(key.0 as usize),
                        LPARAM(0),
                    )
                };
            }
            // Swallow both press and release so the game sees neither.
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
