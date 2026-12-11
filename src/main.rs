#![cfg_attr(not(test), windows_subsystem = "windows")]

mod access;
mod app;
mod autostart;
mod capture;
mod config;
mod fps;
mod game_window;
mod hud;
mod install;
mod menu_input;
mod notify;
mod recorder;
mod stats;
mod ui;

use std::cell::RefCell;

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY;
use windows::Win32::UI::WindowsAndMessaging::*;

use app::App;
use notify::WM_APP_NOTICE;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let first = arguments.next();
    if first.as_deref() == Some(access::GRANT_ARGUMENT) {
        let user_sid = arguments.next().unwrap_or_default();
        std::process::exit(access::grant(&user_sid));
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    }

    let greeting = match first.as_deref() {
        Some(install::INSTALLED_ARGUMENT) | Some(install::UPDATED_ARGUMENT) => {
            if let Some(installer) = arguments.next() {
                install::clean_up_installer(installer.into());
            }
            if first.as_deref() == Some(install::INSTALLED_ARGUMENT) {
                install::show_installed_message();
                None
            } else {
                Some(format!(
                    "Featherlay обновлён до {}",
                    env!("CARGO_PKG_VERSION")
                ))
            }
        }
        Some(install::PORTABLE_ARGUMENT) => None,
        _ => match install::install_if_needed() {
            install::Startup::Run => None,
            install::Startup::Exit => return Ok(()),
        },
    };

    unsafe {
        let _instance = CreateMutexW(None, true, w!("Local\\Featherlay.SingleInstance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }
    }

    let config = config::Config::load();
    let hud = create_overlay_window(WS_EX_TRANSPARENT | WS_EX_NOACTIVATE)?;
    let menu = create_overlay_window(WS_EX_NOACTIVATE)?;
    let notice = create_overlay_window(WS_EX_TRANSPARENT | WS_EX_NOACTIVATE)?;
    let app = App::new(config, hud, menu, notice, greeting)?;
    APP.with(|slot| *slot.borrow_mut() = Some(app));

    let mut message = MSG::default();
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    if let Some(mut app) = APP.with(|slot| slot.borrow_mut().take()) {
        app.shutdown();
    }
    Ok(())
}

fn create_overlay_window(extra_style: WINDOW_EX_STYLE) -> Result<HWND> {
    const CLASS: PCWSTR = w!("FeatherlayOverlay");
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            // Without a class cursor Windows keeps whatever was shown last, typically the
            // "app starting" spinner from launching this process.
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        // Fails harmlessly with "class already exists" for the later windows.
        RegisterClassW(&class);

        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | extra_style,
            CLASS,
            w!("Featherlay"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // Keep the overlay out of our own screenshots and recordings, and out of OBS/Discord captures.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        Ok(hwnd)
    }
}

/// Window procedure for all overlay windows. Win32 calls can re-enter it synchronously
/// (ShowWindow, modal dialogs), so the app is borrowed with `try_borrow_mut`.
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        // Clicking the menu must not activate it: that would take focus from the game.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        install::WM_APP_QUIT => {
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        _ => {}
    }

    let handled = APP.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return false;
        };
        let Some(app) = slot.as_mut() else {
            return false;
        };
        match message {
            WM_HOTKEY => app.on_hotkey(app::wparam_to_hotkey(wparam)),
            WM_TIMER => app.on_timer(),
            WM_APP_NOTICE => app.on_notices(),
            game_window::WM_APP_FOREGROUND => app.on_foreground(HWND(wparam.0 as *mut _)),
            menu_input::WM_APP_MENU_KEY => app.on_menu_key(VIRTUAL_KEY(wparam.0 as u16)),
            menu_input::WM_APP_MENU_POINTER => app.on_menu_mouse_move(app::lparam_y(lparam)),
            menu_input::WM_APP_MENU_CLICK => app.on_menu_click(app::lparam_y(lparam)),
            // Only if the mouse hook could not be installed.
            WM_MOUSEMOVE if !menu_input::owns_mouse() => {
                app.on_menu_mouse_move(app::lparam_y(lparam))
            }
            WM_LBUTTONUP if !menu_input::owns_mouse() => app.on_menu_click(app::lparam_y(lparam)),
            _ => return false,
        }
        true
    });

    if handled {
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
}
