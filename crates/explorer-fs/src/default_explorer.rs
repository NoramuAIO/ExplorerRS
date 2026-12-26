//! Safe per-user (`HKCU\Software\Classes`) registration to set `ExplorerRS` as the default
//! Windows folder handler or restore standard Windows File Explorer cleanly without admin rights.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::core::{PCWSTR, w};

use crate::FsError;

const CLASS_OPEN_SUBKEYS: [&str; 3] = [
    r"Software\Classes\Directory\shell\open",
    r"Software\Classes\Drive\shell\open",
    r"Software\Classes\Folder\shell\open",
];

const DIRECTORY_COMMAND_KEY: &str = r"Software\Classes\Directory\shell\open\command";

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            #[expect(unsafe_code, reason = "Closing opened Win32 HKEY handle on drop")]
            // SAFETY: `self.0` was opened or created by Win32 Registry APIs and is closed once.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

/// Formats the Windows Shell `open\command` string for launching `exe_path` with a target folder.
#[must_use]
pub fn format_shell_open_command(exe_path: &Path) -> String {
    format!("\"{}\" \"%1\"", exe_path.display())
}

/// Checks whether `command_value` points to `exe_path` (case-insensitively on Windows).
#[must_use]
pub fn command_matches_executable(command_value: &str, exe_path: &Path) -> bool {
    let trimmed = command_value.trim();
    let extracted = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
    };
    if extracted.is_empty() {
        return false;
    }
    let lhs = extracted.replace('/', "\\").to_ascii_lowercase();
    let rhs = exe_path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    lhs == rhs
}

/// Returns `true` when `ExplorerRS` (the running executable) is registered as the current user's
/// default folder handler under `HKCU\Software\Classes\Directory\shell\open\command`.
#[must_use]
pub fn is_default_file_explorer() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(cmd) = read_hkcu_default_string(DIRECTORY_COMMAND_KEY) else {
        return false;
    };
    command_matches_executable(&cmd, &exe)
}

/// Registers the currently running `ExplorerRS` executable as the current user's default folder
/// handler (`Directory`, `Drive`, and `Folder` under `HKCU\Software\Classes`).
///
/// Requires no administrator elevation and immediately notifies Windows Shell via `SHChangeNotify`.
///
/// # Errors
///
/// - Returns [`FsError::Io`] if the running executable path cannot be resolved.
/// - Returns [`FsError::Win32`] if creating or writing any per-user Registry key fails.
pub fn set_as_default_file_explorer() -> Result<(), FsError> {
    let exe = std::env::current_exe().map_err(|source| FsError::Io {
        path: PathBuf::from("ExplorerRS.exe"),
        source,
    })?;
    let command = format_shell_open_command(&exe);

    for open_subkey in CLASS_OPEN_SUBKEYS {
        let cmd_subkey = format!(r"{open_subkey}\command");
        write_hkcu_command_key(&cmd_subkey, &command)?;
    }

    notify_shell_assoc_changed();
    Ok(())
}

/// Restores the standard Windows File Explorer handler by removing `ExplorerRS`'s per-user
/// `HKCU\Software\Classes\{Directory,Drive,Folder}\shell\open` overrides.
///
/// # Errors
///
/// Returns [`FsError::Win32`] if deleting an existing Registry override fails with an OS error
/// other than `ERROR_FILE_NOT_FOUND`.
pub fn restore_windows_default_explorer() -> Result<(), FsError> {
    for open_subkey in CLASS_OPEN_SUBKEYS {
        let wide = to_wide_nul(open_subkey);
        #[expect(
            unsafe_code,
            reason = "Deleting per-user HKCU shell\\open override to restore Windows Explorer"
        )]
        // SAFETY: `wide` is a NUL-terminated UTF-16 subkey path under `HKEY_CURRENT_USER`.
        let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr())) };
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            return Err(FsError::Win32 {
                api: "RegDeleteTreeW",
                code: status.0,
                path: Some(PathBuf::from(open_subkey)),
            });
        }
    }

    notify_shell_assoc_changed();
    Ok(())
}

fn write_hkcu_command_key(subkey: &str, command: &str) -> Result<(), FsError> {
    let subkey_wide = to_wide_nul(subkey);
    let mut handle = HKEY::default();
    #[expect(
        unsafe_code,
        reason = "Creating per-user HKCU shell\\open\\command registry key for default explorer"
    )]
    // SAFETY: `subkey_wide` is NUL-terminated UTF-16 and `handle` receives the opened key.
    let create_status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_wide.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &raw mut handle,
            None,
        )
    };
    if create_status != ERROR_SUCCESS {
        return Err(FsError::Win32 {
            api: "RegCreateKeyExW",
            code: create_status.0,
            path: Some(PathBuf::from(subkey)),
        });
    }
    let guard = RegKeyGuard(handle);

    write_reg_sz(guard.0, PCWSTR::null(), command, subkey)?;
    // Empty `DelegateExecute` overrides HKCR's explorer.exe COM handler so Windows invokes our
    // command line directly for the current user.
    write_reg_sz(guard.0, w!("DelegateExecute"), "", subkey)?;
    Ok(())
}

fn write_reg_sz(key: HKEY, name: PCWSTR, value: &str, context_key: &str) -> Result<(), FsError> {
    let wide = to_wide_nul(value);
    let bytes: &[u8] = {
        #[expect(
            unsafe_code,
            reason = "Reinterpreting NUL-terminated UTF-16 slice as raw bytes for RegSetValueExW"
        )]
        // SAFETY: `wide` is a valid contiguous slice of `u16`; viewing it as `u8` has alignment 1.
        unsafe {
            std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2)
        }
    };
    #[expect(
        unsafe_code,
        reason = "Writing REG_SZ command string via Win32 RegSetValueExW"
    )]
    // SAFETY: `key` is an open writable registry key and `bytes` holds NUL-terminated UTF-16.
    let status = unsafe { RegSetValueExW(key, name, Some(0), REG_SZ, Some(bytes)) };
    if status != ERROR_SUCCESS {
        return Err(FsError::Win32 {
            api: "RegSetValueExW",
            code: status.0,
            path: Some(PathBuf::from(context_key)),
        });
    }
    Ok(())
}

fn read_hkcu_default_string(subkey: &str) -> Option<String> {
    let subkey_wide = to_wide_nul(subkey);
    let mut handle = HKEY::default();
    #[expect(
        unsafe_code,
        reason = "Opening per-user HKCU command key to check default explorer registration"
    )]
    // SAFETY: `subkey_wide` is NUL-terminated UTF-16 and `handle` receives the opened key.
    let open_status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_wide.as_ptr()),
            Some(0),
            KEY_READ,
            &raw mut handle,
        )
    };
    if open_status != ERROR_SUCCESS {
        return None;
    }
    let guard = RegKeyGuard(handle);

    let mut byte_len: u32 = 0;
    let mut kind = REG_VALUE_TYPE::default();
    #[expect(
        unsafe_code,
        reason = "Querying default REG_SZ length from HKCU command key"
    )]
    // SAFETY: `guard.0` is an open registry key.
    let size_status = unsafe {
        RegGetValueW(
            guard.0,
            PCWSTR::null(),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            Some(&raw mut kind),
            None,
            Some(&raw mut byte_len),
        )
    };
    if size_status != ERROR_SUCCESS || byte_len < 2 {
        return None;
    }

    let mut buf = vec![0_u16; (byte_len as usize).div_ceil(2)];
    #[expect(
        unsafe_code,
        reason = "Reading default REG_SZ command string from HKCU command key"
    )]
    // SAFETY: `buf` has capacity `byte_len` bytes for `RegGetValueW`.
    let read_status = unsafe {
        RegGetValueW(
            guard.0,
            PCWSTR::null(),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            Some(&raw mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut byte_len),
        )
    };
    if read_status != ERROR_SUCCESS {
        return None;
    }
    let nul_pos = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    Some(
        OsString::from_wide(&buf[..nul_pos])
            .to_string_lossy()
            .into_owned(),
    )
}

fn notify_shell_assoc_changed() {
    #[expect(
        unsafe_code,
        reason = "Notifying Windows Shell that per-user folder associations changed"
    )]
    // SAFETY: `SHChangeNotify` with `SHCNE_ASSOCCHANGED | SHCNF_IDLIST` and null pointers is valid.
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = std::ffi::OsStr::new(s).encode_wide().collect();
    wide.push(0);
    wide
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{command_matches_executable, format_shell_open_command};

    #[test]
    fn formats_and_matches_shell_open_command_case_insensitively() {
        let exe = Path::new(r"F:\Apps\ExplorerRS\ExplorerRS.exe");
        let cmd = format_shell_open_command(exe);
        assert_eq!(cmd, r#""F:\Apps\ExplorerRS\ExplorerRS.exe" "%1""#);
        assert!(command_matches_executable(&cmd, exe));
        assert!(command_matches_executable(
            r#""f:\apps\explorerrs\explorerrs.exe" "%1""#,
            exe
        ));
        assert!(!command_matches_executable(
            r#""C:\Windows\explorer.exe" "%1""#,
            exe
        ));
    }
}
