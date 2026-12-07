//! Auto-start management through the per-user Run registry key.
//!
//! Using `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` avoids requiring
//! administrator rights. For a machine-wide service the user can instead
//! register the executable with the Task Scheduler (see README).

use std::path::Path;

use anyhow::Result;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "ntfy-windows";

/// Enable or disable auto-start. When `headless` is true the GUI is skipped.
#[cfg(windows)]
pub fn set_autostart(enabled: bool, exe: &Path, headless: bool) -> Result<()> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let subkey = HSTRING::from(RUN_KEY);
    let value_name = HSTRING::from(VALUE_NAME);
    let mut hkey = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &subkey,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .ok()?;
    }

    let result = if enabled {
        let args = if headless { " --no-gui" } else { " --minimized" };
        let command = format!("\"{}\"{}", exe.display(), args);
        let wide: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes =
            unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
        let res = unsafe { RegSetValueExW(hkey, &value_name, 0, REG_SZ, Some(bytes)).ok() };
        if res.is_ok() {
            tracing::info!(
                "{}",
                crate::i18n::tr_args(
                    "已写入开机自启注册表项: {command}",
                    &[("command", command.as_str())]
                )
            );
        }
        res.map_err(Into::into)
    } else {
        let status = unsafe { RegDeleteValueW(hkey, &value_name) };
        if status.is_ok() {
            tracing::info!("{}", crate::i18n::tr("已移除开机自启注册表项"));
            Ok(())
        } else if status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(windows::core::Error::from(status).into())
        }
    };

    unsafe {
        let _ = RegCloseKey(hkey);
    }
    result
}

#[cfg(windows)]
pub fn is_autostart_enabled() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
    };

    let subkey = HSTRING::from(RUN_KEY);
    let value_name = HSTRING::from(VALUE_NAME);
    let mut hkey = HKEY::default();
    let open_ok = unsafe {
        RegOpenKeyExW(HKEY_CURRENT_USER, &subkey, 0, KEY_QUERY_VALUE, &mut hkey).is_ok()
    };
    if !open_ok {
        return false;
    }
    let exists = unsafe {
        RegQueryValueExW(hkey, &value_name, None, None, None, None).is_ok()
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    exists
}

#[cfg(not(windows))]
pub fn set_autostart(_enabled: bool, _exe: &Path, _headless: bool) -> Result<()> {
    anyhow::bail!("开机自启仅支持 Windows")
}

#[cfg(not(windows))]
pub fn is_autostart_enabled() -> bool {
    false
}
