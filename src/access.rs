//! Real-time ETW sessions are open to administrators and to members of the built-in
//! "Performance Log Users" group. Joining the group once lets the overlay count FPS as a
//! normal user, e.g. from autostart, instead of asking for elevation on every launch.

use std::sync::Arc;
use std::thread;

use windows::core::{w, Error, Result, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_CANCELLED, E_FAIL, HANDLE, HLOCAL, WIN32_ERROR,
};
use windows::Win32::NetworkManagement::NetManagement::{
    NetApiBufferFree, NetLocalGroupAddMembers, NetLocalGroupGetMembers, LOCALGROUP_MEMBERS_INFO_0,
    MAX_PREFERRED_LENGTH,
};
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows::Win32::Security::{
    CreateWellKnownSid, EqualSid, GetTokenInformation, LookupAccountSidW, TokenUser,
    WinBuiltinPerfLoggingUsersSid, PSID, SID_NAME_USE, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::notify::Notifier;

pub const GRANT_ARGUMENT: &str = "--allow-fps";

/// Exit codes of the elevated helper.
pub const ADDED: i32 = 0;
pub const FAILED: i32 = 1;
pub const ALREADY_MEMBER: i32 = 2;

const ERROR_MEMBER_IN_ALIAS: u32 = 1378;

/// Starts an elevated copy of this exe that adds the current user to the group, and reports
/// the result as a toast. The UAC prompt blocks, so it waits on its own thread.
pub fn request(notifier: Arc<Notifier>) {
    thread::spawn(move || {
        let message = match run_elevated_helper() {
            Ok(ADDED) => "FPS разрешён. Выйдите из Windows и войдите снова, чтобы он заработал",
            Ok(ALREADY_MEMBER) => {
                "Доступ уже выдан. Выйдите из Windows и войдите снова, чтобы он заработал"
            }
            Ok(_) => "Не удалось выдать доступ к FPS, подробности в журнале",
            Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => "Запрос прав отменён",
            Err(error) => {
                crate::notify::log(&format!("Запуск помощника для FPS: {error}"));
                "Не удалось запросить права администратора"
            }
        };
        notifier.toast(message.to_string());
    });
}

fn run_elevated_helper() -> Result<i32> {
    let exe = std::env::current_exe().map_err(|error| Error::new(E_FAIL, error.to_string()))?;
    let file = HSTRING::from(exe.as_path());
    let parameters = HSTRING::from(format!("{GRANT_ARGUMENT} {}", current_user_sid()?));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        ShellExecuteExW(&mut info)?;
        let process = info.hProcess;
        WaitForSingleObject(process, INFINITE);
        let mut code = FAILED as u32;
        let queried = GetExitCodeProcess(process, &mut code);
        let _ = CloseHandle(process);
        queried?;
        Ok(code as i32)
    }
}

fn current_user_sid() -> Result<String> {
    with_user_sid(|sid| unsafe {
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(sid, &mut text)?;
        let string = text.to_string();
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(string?)
    })
}

fn with_user_sid<T>(use_sid: impl FnOnce(PSID) -> Result<T>) -> Result<T> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        let mut size = 0;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        // u64 storage keeps TOKEN_USER suitably aligned.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let queried = GetTokenInformation(
            token,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size,
            &mut size,
        );
        let _ = CloseHandle(token);
        queried?;
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        use_sid(user.User.Sid)
    }
}

/// Called after ETW refused access. If the user is already in the group, the access was
/// granted after this Windows sign-in, and the logon token only picks it up at the next one.
pub fn granted_after_sign_in() -> bool {
    match user_in_group() {
        Ok(member) => member,
        Err(error) => {
            crate::notify::log(&format!(
                "Проверка группы журналов производительности: {error}"
            ));
            false
        }
    }
}

fn user_in_group() -> Result<bool> {
    let group = HSTRING::from(performance_log_users_name()?);
    with_user_sid(|user| unsafe {
        let mut buffer: *mut u8 = std::ptr::null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        let status = NetLocalGroupGetMembers(
            None,
            &group,
            0,
            &mut buffer,
            MAX_PREFERRED_LENGTH,
            &mut read,
            &mut total,
            None,
        );
        if status != 0 {
            return Err(WIN32_ERROR(status).into());
        }
        let members =
            std::slice::from_raw_parts(buffer as *const LOCALGROUP_MEMBERS_INFO_0, read as usize);
        let found = members
            .iter()
            .any(|member| EqualSid(member.lgrmi0_sid, user).is_ok());
        NetApiBufferFree(Some(buffer.cast()));
        Ok(found)
    })
}

/// Runs in the elevated helper. Returns the process exit code.
pub fn grant(user_sid: &str) -> i32 {
    match add_to_performance_log_users(user_sid) {
        Ok(code) => code,
        Err(error) => {
            crate::notify::log(&format!(
                "Добавление в группу журналов производительности: {error}"
            ));
            FAILED
        }
    }
}

fn add_to_performance_log_users(user_sid: &str) -> Result<i32> {
    let group = performance_log_users_name()?;
    unsafe {
        let mut user = PSID::default();
        ConvertStringSidToSidW(&HSTRING::from(user_sid), &mut user)?;
        let member = LOCALGROUP_MEMBERS_INFO_0 { lgrmi0_sid: user };
        let status = NetLocalGroupAddMembers(
            None,
            &HSTRING::from(group),
            0,
            &member as *const LOCALGROUP_MEMBERS_INFO_0 as *const u8,
            1,
        );
        let _ = LocalFree(Some(HLOCAL(user.0)));
        match status {
            0 => Ok(ADDED),
            ERROR_MEMBER_IN_ALIAS => Ok(ALREADY_MEMBER),
            code => Err(WIN32_ERROR(code).into()),
        }
    }
}

/// The group's name is localized ("Пользователи журналов производительности"), so it is
/// looked up from its well-known SID.
fn performance_log_users_name() -> Result<String> {
    unsafe {
        let mut sid_buffer = [0u64; 16];
        let mut sid_size = std::mem::size_of_val(&sid_buffer) as u32;
        let sid = PSID(sid_buffer.as_mut_ptr().cast());
        CreateWellKnownSid(
            WinBuiltinPerfLoggingUsersSid,
            None,
            Some(sid),
            &mut sid_size,
        )?;
        let mut name = [0u16; 256];
        let mut domain = [0u16; 256];
        let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
        let mut kind = SID_NAME_USE::default();
        LookupAccountSidW(
            None,
            sid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )?;
        Ok(String::from_utf16_lossy(&name[..name_len as usize]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_group_name_and_user_sid() {
        assert!(!performance_log_users_name().expect("group name").is_empty());
        assert!(current_user_sid().expect("user sid").starts_with("S-1-5-"));
        user_in_group().expect("group membership query");
    }
}
