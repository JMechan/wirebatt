//! Windows login auto-start management via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.

use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const VALUE_NAME: &str = "WireBatt";

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Formats the quoted executable command line stored in the `Run` registry value.
pub fn format_run_command(exe_path: &Path) -> String {
    format!("\"{}\"", exe_path.display())
}

/// Returns whether the `WireBatt` entry currently exists in `HKCU\...\Run`.
pub fn is_autostart_enabled() -> bool {
    let subkey = to_wide_nul(RUN_SUBKEY);
    let value = to_wide_nul(VALUE_NAME);
    let mut hkey = HKEY::default();

    // SAFETY: Standard Win32 registry open for read-only query.
    let open_err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if open_err != ERROR_SUCCESS {
        return false;
    }

    // SAFETY: `hkey` is open; passing None buffers only checks existence of `VALUE_NAME`.
    let query_err =
        unsafe { RegQueryValueExW(hkey, PCWSTR(value.as_ptr()), None, None, None, None) };
    // SAFETY: Closes opened key handle.
    unsafe {
        let _ = RegCloseKey(hkey);
    }

    query_err == ERROR_SUCCESS
}

/// Enables or disables Windows login auto-start for the current executable.
pub fn set_autostart_enabled(enabled: bool) -> Result<(), String> {
    let subkey = to_wide_nul(RUN_SUBKEY);
    let value = to_wide_nul(VALUE_NAME);
    let mut hkey = HKEY::default();

    // SAFETY: Opens or creates HKCU Run subkey with write permission.
    let create_err = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if create_err != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW failed with code {}", create_err.0));
    }

    let result = if enabled {
        match std::env::current_exe() {
            Ok(exe_path) => {
                let cmd = format_run_command(&exe_path);
                let wide = to_wide_nul(&cmd);
                let byte_len = wide.len() * std::mem::size_of::<u16>();
                // SAFETY: `wide` is a valid UTF-16 nul-terminated buffer of `byte_len` bytes.
                let bytes =
                    unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, byte_len) };
                let err = unsafe {
                    RegSetValueExW(hkey, PCWSTR(value.as_ptr()), Some(0), REG_SZ, Some(bytes))
                };
                if err == ERROR_SUCCESS {
                    Ok(())
                } else {
                    Err(format!("RegSetValueExW failed with code {}", err.0))
                }
            }
            Err(err) => Err(format!("failed to resolve current executable path: {err}")),
        }
    } else {
        // SAFETY: Deletes `WireBatt` value from the open Run key.
        let err = unsafe { RegDeleteValueW(hkey, PCWSTR(value.as_ptr())) };
        if err == ERROR_SUCCESS || err == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("RegDeleteValueW failed with code {}", err.0))
        }
    };

    // SAFETY: Always closes the opened key handle.
    unsafe {
        let _ = RegCloseKey(hkey);
    }

    result
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn formats_quoted_run_command_with_spaces() {
        let path = PathBuf::from(r"C:\Program Files\WireBatt\wirebatt.exe");
        assert_eq!(
            format_run_command(&path),
            r#""C:\Program Files\WireBatt\wirebatt.exe""#
        );
    }

    #[test]
    fn read_only_autostart_query_does_not_panic() {
        let _ = is_autostart_enabled();
    }
}
