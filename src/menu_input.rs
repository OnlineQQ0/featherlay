//! Input for the open menu without taking focus from the game. Activating an overlay
//! window makes many fullscreen games minimize, so the menu never activates. Instead,
//! low-level hooks, installed only while the menu is open, give the menu the keys it
//! needs and the whole mouse, and keep them from the game.
//!
//! Hooks cannot hold back raw input, which games read the mouse with. GLFW games, Minecraft
//! among them, are told a window menu has opened: GLFW stops reading the mouse then.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetCursorPos, GetForegroundWindow, GetWindowRect, PostMessageW,
    SendMessageTimeoutW, SetCursorPos, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK,
    HOOKPROC, KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT, SMTO_ABORTIFHUNG, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WINDOWS_HOOK_ID, WM_APP, WM_ENTERMENULOOP, WM_EXITMENULOOP, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSKEYDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP,
};

/// Posted to the menu window with the virtual key in `wParam`.
pub const WM_APP_MENU_KEY: u32 = WM_APP + 4;
/// Posted to the menu window with the cursor position, packed into `lParam` in client
/// coordinates the way WM_MOUSEMOVE packs it.
pub const WM_APP_MENU_POINTER: u32 = WM_APP + 6;
/// Like WM_APP_MENU_POINTER, for a left click.
pub const WM_APP_MENU_CLICK: u32 = WM_APP + 7;

static MENU: AtomicIsize = AtomicIsize::new(0);
static KEYBOARD_HOOK: AtomicIsize = AtomicIsize::new(0);
static MOUSE_HOOK: AtomicIsize = AtomicIsize::new(0);
static CAPTURING: AtomicBool = AtomicBool::new(false);
/// Keys and buttons pressed while the menu is open: their releases belong to the menu
/// too. The release of anything held since before the menu opened goes on to the game,
/// so nothing stays pressed there.
static KEYS_TAKEN: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
static BUTTONS_TAKEN: AtomicU8 = AtomicU8::new(0);

/// What the menu took from the game, to give it back on close.
pub struct Takeover {
    game: HWND,
    cursor: POINT,
    released_mouse: bool,
}

/// Gives the menu the keys it needs and the whole mouse until `give_back`. The menu must
/// already be on screen: the cursor is moved inside it.
pub fn take_over(menu: HWND, game: HWND) -> Takeover {
    let mut cursor = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut cursor);
    }
    let released_mouse = crate::game_window::uses_glfw(game);
    if released_mouse {
        tell_game(game, WM_ENTERMENULOOP);
    }

    MENU.store(menu.0 as isize, Ordering::Relaxed);
    for key in &KEYS_TAKEN {
        key.store(false, Ordering::Relaxed);
    }
    BUTTONS_TAKEN.store(0, Ordering::Relaxed);
    install(&KEYBOARD_HOOK, WH_KEYBOARD_LL, Some(on_key));
    install(&MOUSE_HOOK, WH_MOUSE_LL, Some(on_mouse));
    if let Some(area) = CursorArea::current() {
        let mut position = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut position);
            let inside = area.clamp(position);
            if inside != position {
                let _ = SetCursorPos(inside.x, inside.y);
            }
        }
    }
    Takeover {
        game,
        cursor,
        released_mouse,
    }
}

pub fn give_back(takeover: Takeover) {
    CAPTURING.store(false, Ordering::Relaxed);
    for slot in [&KEYBOARD_HOOK, &MOUSE_HOOK] {
        let hook = slot.swap(0, Ordering::Relaxed);
        if hook != 0 {
            unsafe {
                let _ = UnhookWindowsHookEx(HHOOK(hook as *mut _));
            }
        }
    }
    // After Alt+Tab the cursor belongs to another window, and GLFW grabs the mouse on
    // WM_EXITMENULOOP without checking focus: it would trap the cursor in the game.
    if unsafe { GetForegroundWindow() } != takeover.game {
        return;
    }
    unsafe {
        let _ = SetCursorPos(takeover.cursor.x, takeover.cursor.y);
    }
    if takeover.released_mouse {
        tell_game(takeover.game, WM_EXITMENULOOP);
    }
}

/// Whether the menu gets the mouse from its hook rather than from window messages.
pub fn owns_mouse() -> bool {
    MOUSE_HOOK.load(Ordering::Relaxed) != 0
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

fn is_menu_key(key: VIRTUAL_KEY) -> bool {
    if CAPTURING.load(Ordering::Relaxed) {
        !is_modifier(key)
    } else {
        is_navigation(key)
    }
}

fn tell_game(game: HWND, message: u32) {
    // Sent rather than posted, so the cursor GLFW moves on it lands before the menu's.
    unsafe {
        let _ = SendMessageTimeoutW(
            game,
            message,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            250,
            None,
        );
    }
}

fn install(slot: &AtomicIsize, kind: WINDOWS_HOOK_ID, procedure: HOOKPROC) {
    if slot.load(Ordering::Relaxed) != 0 {
        return;
    }
    let hook = unsafe {
        let module = GetModuleHandleW(None).ok();
        SetWindowsHookExW(kind, procedure, module.map(Into::into), 0)
    };
    match hook {
        Ok(hook) => slot.store(hook.0 as isize, Ordering::Relaxed),
        Err(error) => crate::notify::log(&format!("Перехват ввода для меню: {error}")),
    }
}

fn post_to_menu(message: u32, wparam: WPARAM, lparam: LPARAM) {
    let menu = HWND(MENU.load(Ordering::Relaxed) as *mut _);
    unsafe {
        let _ = PostMessageW(Some(menu), message, wparam, lparam);
    }
}

/// Where the cursor is kept while the menu is open, in screen coordinates.
#[derive(Clone, Copy)]
struct CursorArea {
    menu: RECT,
}

impl CursorArea {
    fn current() -> Option<Self> {
        let menu = HWND(MENU.load(Ordering::Relaxed) as *mut _);
        let mut rect = RECT::default();
        unsafe { GetWindowRect(menu, &mut rect) }.ok()?;
        Some(Self { menu: rect })
    }

    fn clamp(&self, point: POINT) -> POINT {
        // The rounded corners are transparent: a cursor there would fall through to the
        // game, which hides it. Their radius is 1/36 of the menu width at any scale.
        let inset = (self.menu.right - self.menu.left + 35) / 36;
        POINT {
            x: point
                .x
                .clamp(self.menu.left + inset, self.menu.right - 1 - inset),
            y: point
                .y
                .clamp(self.menu.top + inset, self.menu.bottom - 1 - inset),
        }
    }

    fn client_lparam(&self, point: POINT) -> LPARAM {
        let x = (point.x - self.menu.left) as u16 as isize;
        let y = (point.y - self.menu.top) as u16 as isize;
        LPARAM((y << 16) | x)
    }
}

/// The bit a mouse button has in BUTTONS_TAKEN, and whether the event presses it.
fn button(message: u32, mouse_data: u32) -> Option<(u8, bool)> {
    let pressed = matches!(
        message,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
    );
    let bit = match message {
        WM_LBUTTONDOWN | WM_LBUTTONUP => 1,
        WM_RBUTTONDOWN | WM_RBUTTONUP => 2,
        WM_MBUTTONDOWN | WM_MBUTTONUP => 4,
        // The high word says which side button: 1 or 2.
        WM_XBUTTONDOWN | WM_XBUTTONUP if mouse_data >> 16 == 1 => 8,
        WM_XBUTTONDOWN | WM_XBUTTONUP => 16,
        _ => return None,
    };
    Some((bit, pressed))
}

unsafe extern "system" fn on_key(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lParam points to a KBDLLHOOKSTRUCT valid during the call.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let key = VIRTUAL_KEY(info.vkCode as u16);
        let taken = &KEYS_TAKEN[usize::from(key.0 & 0xff)];
        if matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
            if is_menu_key(key) {
                taken.store(true, Ordering::Relaxed);
                post_to_menu(WM_APP_MENU_KEY, WPARAM(key.0 as usize), LPARAM(0));
                return LRESULT(1);
            }
        } else if taken.swap(false, Ordering::Relaxed) {
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn on_mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let area = CursorArea::current();
    let (true, Some(area)) = (code == HC_ACTION as i32, area) else {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    };
    // SAFETY: for HC_ACTION, lParam points to an MSLLHOOKSTRUCT valid during the call.
    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let message = wparam.0 as u32;
    let point = area.clamp(info.pt);

    if let Some((bit, pressed)) = button(message, info.mouseData) {
        if pressed {
            BUTTONS_TAKEN.fetch_or(bit, Ordering::Relaxed);
        } else if BUTTONS_TAKEN.fetch_and(!bit, Ordering::Relaxed) & bit == 0 {
            return unsafe { CallNextHookEx(None, code, wparam, lparam) };
        } else if message == WM_LBUTTONUP {
            post_to_menu(WM_APP_MENU_CLICK, WPARAM(0), area.client_lparam(point));
        }
        return LRESULT(1);
    }
    match message {
        WM_MOUSEMOVE => {
            unsafe {
                let _ = SetCursorPos(point.x, point.y);
            }
            post_to_menu(WM_APP_MENU_POINTER, WPARAM(0), area.client_lparam(point));
        }
        WM_MOUSEWHEEL => {
            let notches = (info.mouseData >> 16) as u16 as i16;
            let key = if notches > 0 { VK_UP } else { VK_DOWN };
            post_to_menu(WM_APP_MENU_KEY, WPARAM(key.0 as usize), LPARAM(0));
        }
        _ => {}
    }
    // Swallowed: the cursor moves only where the menu puts it, and no window gets the
    // event as a message.
    LRESULT(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu_at(left: i32, top: i32, width: i32, height: i32) -> CursorArea {
        CursorArea {
            menu: RECT {
                left,
                top,
                right: left + width,
                bottom: top + height,
            },
        }
    }

    #[test]
    fn keeps_the_cursor_inside_the_menu_clear_of_its_corners() {
        let area = menu_at(780, 300, 360, 400);
        assert_eq!(
            area.clamp(POINT { x: 900, y: 500 }),
            POINT { x: 900, y: 500 }
        );
        assert_eq!(area.clamp(POINT { x: 0, y: 0 }), POINT { x: 790, y: 310 });
        assert_eq!(
            area.clamp(POINT { x: 5000, y: 5000 }),
            POINT { x: 1129, y: 689 }
        );
    }

    #[test]
    fn packs_client_coordinates_like_mouse_messages() {
        let area = menu_at(780, 300, 360, 400);
        let lparam = area.client_lparam(POINT { x: 800, y: 345 });
        assert_eq!(lparam.0 & 0xffff, 20);
        assert_eq!(crate::app::lparam_y(lparam), 45);
    }

    #[test]
    fn tells_mouse_buttons_apart() {
        assert_eq!(button(WM_LBUTTONDOWN, 0), Some((1, true)));
        assert_eq!(button(WM_LBUTTONUP, 0), Some((1, false)));
        assert_eq!(button(WM_XBUTTONDOWN, 1 << 16), Some((8, true)));
        assert_eq!(button(WM_XBUTTONUP, 2 << 16), Some((16, false)));
        assert_eq!(button(WM_MOUSEMOVE, 0), None);
    }
}
