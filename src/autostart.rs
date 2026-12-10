use windows::core::{w, Result, HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const VALUE_NAME: PCWSTR = w!("Featherlay");

fn command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\"", exe.display()))
}

/// Enabled only if the entry points at this exe: after the file is moved, the menu shows
/// autostart as off and turning it on again fixes the path.
pub fn is_enabled() -> bool {
    let Some(expected) = command() else {
        return false;
    };
    let mut buffer = [0u16; 1024];
    let mut size = std::mem::size_of_val(&buffer) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE_NAME,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return false;
    }
    let length = (size as usize / 2).saturating_sub(1);
    String::from_utf16_lossy(&buffer[..length]).eq_ignore_ascii_case(&expected)
}

pub fn set(enabled: bool) -> Result<()> {
    if !enabled {
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME) };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        return status.ok();
    }
    let command = HSTRING::from(command().unwrap_or_default());
    let bytes = (command.len() + 1) * 2;
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE_NAME,
            REG_SZ.0,
            Some(command.as_ptr().cast()),
            bytes as u32,
        )
        .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "writes to the current user's Run key"]
    fn toggles_run_entry_for_this_exe() {
        set(true).expect("enable");
        assert!(is_enabled());
        set(false).expect("disable");
        assert!(!is_enabled());
        set(false).expect("disabling twice is fine");
    }
}
