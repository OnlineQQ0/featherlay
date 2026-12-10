//! Per-user install, the way most launchers do it: the exe lives in
//! %LOCALAPPDATA%\Programs\Featherlay with a Start menu shortcut, and no admin rights are
//! needed. A downloaded copy installs itself and hands over to the installed one; a newer
//! download replaces it the same way.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use windows::core::BOOL;
use windows::core::{w, Interface, Result as WinResult, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_Programs, FOLDERID_RoamingAppData,
    FOLDERID_UserProgramFiles, IShellLinkW, SHFileOperationW, ShellLink, FOF_ALLOWUNDO,
    FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowThreadProcessId, MessageBoxW, PostMessageW, IDYES,
    MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MB_YESNO, WM_APP,
};

use crate::config::known_folder;

/// Passed to the installed copy, followed by the path of the copy that installed it.
pub const INSTALLED_ARGUMENT: &str = "--installed";
pub const UPDATED_ARGUMENT: &str = "--updated";
/// Runs from wherever the exe is, without installing (development builds, USB sticks).
pub const PORTABLE_ARGUMENT: &str = "--portable";
/// Asks a running copy to shut down cleanly, finishing any recording first.
pub const WM_APP_QUIT: u32 = WM_APP + 3;

const WINDOW_CLASS: &str = "FeatherlayOverlay";
const QUIT_TIMEOUT_MS: u32 = 10_000;

pub enum Startup {
    Run,
    Exit,
}

pub fn install_dir() -> PathBuf {
    known_folder(&FOLDERID_UserProgramFiles).join("Featherlay")
}

fn installed_exe() -> PathBuf {
    install_dir().join("featherlay.exe")
}

fn shortcut_path() -> PathBuf {
    known_folder(&FOLDERID_Programs).join("Featherlay.lnk")
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
    }
}

pub fn is_installed_copy() -> bool {
    std::env::current_exe().is_ok_and(|exe| same_file(&exe, &installed_exe()))
}

/// Runs before the single-instance check, so an update can replace a running copy.
pub fn install_if_needed() -> Startup {
    let Ok(current) = std::env::current_exe() else {
        return Startup::Run;
    };
    let target = installed_exe();
    if same_file(&current, &target) {
        return Startup::Run;
    }
    if !stop_running_copies() {
        message_box(
            "Сначала закройте открытый Featherlay (Alt+Z → Выход), затем запустите этот файл снова.",
            MB_OK | MB_ICONWARNING,
        );
        return Startup::Exit;
    }
    let updating = target.exists();
    if let Err(error) = install(&current, &target, &shortcut_path()) {
        crate::notify::log(&format!("Установка в {}: {error}", target.display()));
        message_box(
            &format!(
                "Не удалось установить Featherlay: {error}\n\nПрограмма запустится из текущей папки."
            ),
            MB_OK | MB_ICONWARNING,
        );
        return Startup::Run;
    }
    if crate::autostart::exists() {
        if let Err(error) = crate::autostart::enable_for(&target) {
            crate::notify::log(&format!("Перенос автозапуска: {error}"));
        }
    }
    match Command::new(&target)
        .arg(if updating {
            UPDATED_ARGUMENT
        } else {
            INSTALLED_ARGUMENT
        })
        .arg(&current)
        .spawn()
    {
        Ok(_) => Startup::Exit,
        Err(error) => {
            crate::notify::log(&format!("Запуск установленной копии: {error}"));
            Startup::Run
        }
    }
}

fn install(source: &Path, target: &Path, shortcut: &Path) -> io::Result<()> {
    if let Some(folder) = target.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::copy(source, target)?;
    create_shortcut(target, shortcut).map_err(io::Error::other)
}

fn create_shortcut(target: &Path, shortcut: &Path) -> WinResult<()> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target))?;
        if let Some(folder) = target.parent() {
            link.SetWorkingDirectory(&HSTRING::from(folder))?;
        }
        link.SetDescription(w!("Лёгкий игровой оверлей"))?;
        link.cast::<IPersistFile>()?
            .Save(&HSTRING::from(shortcut), true)
    }
}

/// The copy that installed this one exits right after starting it. A download is moved to
/// the Recycle Bin so it does not linger in Downloads; a copy anywhere else is left alone.
pub fn clean_up_installer(source: PathBuf) {
    let downloads = known_folder(&FOLDERID_Downloads);
    if !source
        .parent()
        .is_some_and(|folder| same_file(folder, &downloads))
    {
        return;
    }
    thread::spawn(move || {
        for _ in 0..20 {
            match recycle(&source) {
                Ok(()) => return,
                Err(_) => thread::sleep(Duration::from_millis(250)),
            }
        }
        crate::notify::log(&format!("Не удалось убрать {}", source.display()));
    });
}

/// Moves a file to the Recycle Bin rather than deleting it outright. Fails while the
/// file is still running, which is what the caller's retry loop waits out.
fn recycle(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    // Opening for write fails while the exe is still mapped by its exiting process.
    std::fs::OpenOptions::new().append(true).open(path)?;
    // SHFileOperation takes a list of paths ending with an empty one.
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    from.extend([0, 0]);
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    match unsafe { SHFileOperationW(&mut operation) } {
        0 if !operation.fAnyOperationsAborted.as_bool() => Ok(()),
        code => Err(io::Error::other(format!("SHFileOperation вернул {code}"))),
    }
}

/// Asks every other running copy to quit and waits for them. Copies older than this
/// message ignore it, and then the user has to close them.
fn stop_running_copies() -> bool {
    let windows = overlay_windows_of_other_processes();
    let mut processes = Vec::new();
    for (hwnd, pid) in &windows {
        unsafe {
            let _ = PostMessageW(Some(*hwnd), WM_APP_QUIT, WPARAM(0), LPARAM(0));
        }
        if !processes.contains(pid) {
            processes.push(*pid);
        }
    }
    processes.into_iter().all(|pid| unsafe {
        let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return true;
        };
        let exited = WaitForSingleObject(process, QUIT_TIMEOUT_MS) == WAIT_OBJECT_0;
        let _ = CloseHandle(process);
        exited
    })
}

fn overlay_windows_of_other_processes() -> Vec<(HWND, u32)> {
    unsafe extern "system" fn collect(hwnd: HWND, found: LPARAM) -> BOOL {
        // SAFETY: `found` is the Vec passed to EnumWindows below, alive for the whole call.
        let found = unsafe { &mut *(found.0 as *mut Vec<(HWND, u32)>) };
        let mut class = [0u16; 64];
        let length = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
        if String::from_utf16_lossy(&class[..length]) == WINDOW_CLASS {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if pid != unsafe { GetCurrentProcessId() } {
                found.push((hwnd, pid));
            }
        }
        true.into()
    }
    let mut found: Vec<(HWND, u32)> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut found as *mut _ as isize));
    }
    found
}

pub fn confirm_uninstall() -> bool {
    message_box(
        "Удалить Featherlay с компьютера?\n\nБудут удалены программа, ярлык, автозапуск и настройки. Записи и скриншоты останутся.",
        MB_YESNO | MB_ICONWARNING,
    ) == IDYES.0
}

/// Removes everything but the user's recordings. The running exe cannot delete itself, so
/// a hidden cmd waits for this process to exit and removes the install folder.
pub fn uninstall() -> io::Result<()> {
    crate::autostart::set(false).map_err(io::Error::other)?;
    remove_if_present(&shortcut_path(), |path| std::fs::remove_file(path))?;
    remove_if_present(
        &known_folder(&FOLDERID_RoamingAppData).join("Featherlay"),
        |path| std::fs::remove_dir_all(path),
    )?;
    let _ = remove_if_present(
        &known_folder(&FOLDERID_LocalAppData).join("Featherlay"),
        |path| std::fs::remove_dir_all(path),
    );
    if is_installed_copy() {
        Command::new("cmd.exe")
            .raw_arg(format!(
                "/c ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"",
                install_dir().display()
            ))
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()?;
    }
    Ok(())
}

fn remove_if_present(path: &Path, remove: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    match remove(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn show_installed_message() {
    message_box(
        "Featherlay установлен и запущен.\n\nЯрлык — в меню «Пуск». Меню оверлея открывается по Alt+Z.",
        MB_OK | MB_ICONINFORMATION,
    );
}

fn message_box(
    text: &str,
    style: windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE,
) -> i32 {
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("Featherlay"), style).0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

    #[test]
    fn installs_copy_and_start_menu_shortcut() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let root = std::env::temp_dir().join(format!("featherlay-install-{}", std::process::id()));
        let target = root
            .join("Programs")
            .join("Featherlay")
            .join("featherlay.exe");
        let shortcut = root.join("Featherlay.lnk");
        let source = std::env::current_exe().expect("test exe");

        install(&source, &target, &shortcut).expect("install");
        install(&source, &target, &shortcut).expect("reinstall over an existing copy");

        assert_eq!(
            std::fs::metadata(&target).expect("copied exe").len(),
            std::fs::metadata(&source).expect("source exe").len()
        );
        assert!(shortcut.exists());
        assert!(same_file(
            &target,
            &root.join("Programs\\Featherlay\\FEATHERLAY.EXE")
        ));
        std::fs::remove_dir_all(&root).expect("clean up");
    }

    #[test]
    fn missing_files_count_as_removed() {
        let missing = std::env::temp_dir().join("featherlay-missing-file");
        remove_if_present(&missing, |path| std::fs::remove_file(path)).expect("not an error");
    }
}
