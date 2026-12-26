//! Safe per-user (`HKCU\Software\Classes`) registration to set `ExplorerRS` as the default
//! Windows folder handler or restore standard Windows File Explorer cleanly without admin rights.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW,
};
use windows::Win32::UI::Shell::{
    SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, w};

use crate::FsError;

const CLASS_OPEN_SUBKEYS: [&str; 3] = [
    r"Software\Classes\Directory\shell\open",
    r"Software\Classes\Drive\shell\open",
    r"Software\Classes\Folder\shell\open",
];

const DIRECTORY_COMMAND_KEY: &str = r"Software\Classes\Directory\shell\open\command";
const REGISTERED_APPLICATIONS_KEY: &str = r"Software\RegisteredApplications";
const CAPABILITIES_KEY: &str = r"Software\ExplorerRS\Capabilities";
const CAPABILITIES_FILE_ASSOC_KEY: &str = r"Software\ExplorerRS\Capabilities\FileAssociations";
const CAPABILITIES_URL_ASSOC_KEY: &str = r"Software\ExplorerRS\Capabilities\URLAssociations";
const PROGID_ARCHIVE: &str = "ExplorerRS.Archive";
const PROGID_FOLDER: &str = "ExplorerRS.Folder";
const SUPPORTED_ARCHIVE_EXTS: [&str; 6] = [".zip", ".rar", ".7z", ".tar", ".gz", ".tgz"];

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

/// Registers `ExplorerRS` under Windows 11's per-user `RegisteredApplications`, `Capabilities`,
/// `ProgIDs` (`ExplorerRS.Archive`, `ExplorerRS.Folder`), `Applications\ExplorerRS.exe`, and
/// `App Paths\ExplorerRS.exe` so it appears natively in **Windows Settings -> Apps -> Default apps**
/// and the "Open With" picker without requiring administrator elevation or hijacking existing defaults.
///
/// # Errors
///
/// - Returns [`FsError::Io`] if the running executable path cannot be resolved.
/// - Returns [`FsError::Win32`] if writing any per-user Registry key fails.
pub fn register_app_in_windows_default_apps() -> Result<(), FsError> {
    let exe = std::env::current_exe().map_err(|source| FsError::Io {
        path: PathBuf::from("ExplorerRS.exe"),
        source,
    })?;
    register_app_in_windows_default_apps_for_exe(&exe)?;
    notify_shell_assoc_changed();
    Ok(())
}

fn register_app_in_windows_default_apps_for_exe(exe: &Path) -> Result<(), FsError> {
    let command = format_shell_open_command(exe);
    let icon_val = format!("\"{}\",0", exe.display());
    let exe_str = exe.to_string_lossy().into_owned();

    // 1. Register under HKCU\Software\RegisteredApplications -> Capabilities path.
    let reg_apps = open_or_create_hkcu_key(REGISTERED_APPLICATIONS_KEY)?;
    write_reg_sz(
        reg_apps.0,
        w!("ExplorerRS"),
        CAPABILITIES_KEY,
        REGISTERED_APPLICATIONS_KEY,
    )?;

    // 2. Capabilities metadata (name, description, icon).
    let caps = open_or_create_hkcu_key(CAPABILITIES_KEY)?;
    write_reg_sz(
        caps.0,
        w!("ApplicationName"),
        "ExplorerRS",
        CAPABILITIES_KEY,
    )?;
    write_reg_sz(
        caps.0,
        w!("ApplicationDescription"),
        "Fast, native Rust Windows 11 File Explorer",
        CAPABILITIES_KEY,
    )?;
    write_reg_sz(caps.0, w!("ApplicationIcon"), &icon_val, CAPABILITIES_KEY)?;

    // 3. Capabilities\FileAssociations & URLAssociations (required by Windows 11 Default Apps UI).
    let file_assoc = open_or_create_hkcu_key(CAPABILITIES_FILE_ASSOC_KEY)?;
    for ext in SUPPORTED_ARCHIVE_EXTS {
        let ext_w = to_wide_nul(ext);
        write_reg_sz(
            file_assoc.0,
            PCWSTR(ext_w.as_ptr()),
            PROGID_ARCHIVE,
            CAPABILITIES_FILE_ASSOC_KEY,
        )?;
    }

    let url_assoc = open_or_create_hkcu_key(CAPABILITIES_URL_ASSOC_KEY)?;
    write_reg_sz(
        url_assoc.0,
        w!("explorerrs"),
        PROGID_FOLDER,
        CAPABILITIES_URL_ASSOC_KEY,
    )?;

    // 4. ProgIDs under HKCU\Software\Classes.
    register_progid(
        PROGID_ARCHIVE,
        "ExplorerRS Archive",
        false,
        &icon_val,
        &command,
    )?;
    register_progid(
        PROGID_FOLDER,
        "ExplorerRS Folder",
        true,
        &icon_val,
        &command,
    )?;

    // 5. HKCU\Software\Classes\Applications\ExplorerRS.exe (Open With + friendly name).
    let app_cls = r"Software\Classes\Applications\ExplorerRS.exe";
    let k_app = open_or_create_hkcu_key(app_cls)?;
    write_reg_sz(k_app.0, w!("FriendlyAppName"), "ExplorerRS", app_cls)?;
    let app_icon_key = format!(r"{app_cls}\DefaultIcon");
    let k_app_icon = open_or_create_hkcu_key(&app_icon_key)?;
    write_reg_sz(k_app_icon.0, PCWSTR::null(), &icon_val, &app_icon_key)?;
    let app_cmd_key = format!(r"{app_cls}\shell\open\command");
    let k_app_cmd = open_or_create_hkcu_key(&app_cmd_key)?;
    write_reg_sz(k_app_cmd.0, PCWSTR::null(), &command, &app_cmd_key)?;
    let app_types_key = format!(r"{app_cls}\SupportedTypes");
    let k_app_types = open_or_create_hkcu_key(&app_types_key)?;
    for ext in SUPPORTED_ARCHIVE_EXTS {
        let ext_w = to_wide_nul(ext);
        write_reg_sz(k_app_types.0, PCWSTR(ext_w.as_ptr()), "", &app_types_key)?;
    }

    // 6. App Paths registration for shell executable discovery.
    let app_paths = r"Software\Microsoft\Windows\CurrentVersion\App Paths\ExplorerRS.exe";
    let k_paths = open_or_create_hkcu_key(app_paths)?;
    write_reg_sz(k_paths.0, PCWSTR::null(), &exe_str, app_paths)?;
    if let Some(parent) = exe.parent() {
        let dir_str = parent.to_string_lossy().into_owned();
        write_reg_sz(k_paths.0, w!("Path"), &dir_str, app_paths)?;
    }

    Ok(())
}

fn register_progid(
    progid: &str,
    friendly_name: &str,
    is_url_protocol: bool,
    icon_val: &str,
    command: &str,
) -> Result<(), FsError> {
    let base = format!(r"Software\Classes\{progid}");
    let k_base = open_or_create_hkcu_key(&base)?;
    write_reg_sz(k_base.0, PCWSTR::null(), friendly_name, &base)?;
    if is_url_protocol {
        write_reg_sz(k_base.0, w!("URL Protocol"), "", &base)?;
    }
    let icon_key = format!(r"{base}\DefaultIcon");
    let k_icon = open_or_create_hkcu_key(&icon_key)?;
    write_reg_sz(k_icon.0, PCWSTR::null(), icon_val, &icon_key)?;
    let cmd_key = format!(r"{base}\shell\open\command");
    let k_cmd = open_or_create_hkcu_key(&cmd_key)?;
    write_reg_sz(k_cmd.0, PCWSTR::null(), command, &cmd_key)?;
    Ok(())
}

/// Opens Windows 11 **Settings -> Apps -> Default apps** filtered directly to `ExplorerRS`
/// (`ms-settings:defaultapps?registeredAppUser=ExplorerRS`).
///
/// # Errors
///
/// Returns [`FsError::Win32`] if `ShellExecuteExW` fails to launch the Settings URI.
pub fn open_windows_default_apps_settings() -> Result<(), FsError> {
    let _ = register_app_in_windows_default_apps();
    let uri = to_wide_nul("ms-settings:defaultapps?registeredAppUser=ExplorerRS");
    #[allow(clippy::cast_possible_truncation)]
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: 0,
        hwnd: HWND::default(),
        lpVerb: w!("open"),
        lpFile: PCWSTR(uri.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..SHELLEXECUTEINFOW::default()
    };
    #[expect(
        unsafe_code,
        reason = "Opening Windows 11 Default Apps Settings page via ShellExecuteExW"
    )]
    // SAFETY: `info` has valid `cbSize` and `uri` is NUL-terminated UTF-16.
    unsafe { ShellExecuteExW(&raw mut info) }.map_err(|err| FsError::Win32 {
        api: "ShellExecuteExW(ms-settings:defaultapps)",
        code: err.code().0.cast_unsigned(),
        path: None,
    })
}

/// Registers the currently running `ExplorerRS` executable as the current user's default folder
/// handler (`Directory`, `Drive`, and `Folder` under `HKCU\Software\Classes`) and ensures it is
/// listed under Windows 11 Settings -> Apps -> Default apps.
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
    register_app_in_windows_default_apps_for_exe(&exe)?;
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

fn open_or_create_hkcu_key(subkey: &str) -> Result<RegKeyGuard, FsError> {
    let subkey_wide = to_wide_nul(subkey);
    let mut handle = HKEY::default();
    #[expect(
        unsafe_code,
        reason = "Creating per-user HKCU registry key for ExplorerRS app registration"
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
    Ok(RegKeyGuard(handle))
}

fn write_hkcu_command_key(subkey: &str, command: &str) -> Result<(), FsError> {
    let guard = open_or_create_hkcu_key(subkey)?;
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
