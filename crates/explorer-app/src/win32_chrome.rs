//! Windows 11 Mica Alt DWM chrome, system dark mode detection, and process memory queries.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::mem::size_of;

use anyhow::{Context, Result, bail};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{
    DWM_SYSTEMBACKDROP_TYPE, DWMSBT_TABBEDWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX, PSAPI_WORKING_SET_INFORMATION,
    QueryWorkingSet,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::{BOOL, PCSTR, w};

/// Attaches stdout/stderr to the parent terminal when `ExplorerRS` is invoked from a CLI with
/// diagnostic flags (such as `--measure-idle-ram`) despite running under the `windows` subsystem.
pub fn attach_parent_console_if_available() {
    // SAFETY: `AttachConsole(ATTACH_PARENT_PROCESS)` safely attaches if a parent console exists
    // and returns an error (ignored) when launched from Explorer/taskbar.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

/// Configures Windows 10/11 process-wide dark-mode preference in `uxtheme.dll` (`SetPreferredAppMode`
/// ordinal 135 + `FlushMenuThemes` ordinal 136) so Win32 menus and Shell dialogs match the app theme.
pub fn apply_process_dark_mode(dark_mode: bool) {
    type SetPreferredAppModeFn = unsafe extern "system" fn(i32) -> i32;
    type FlushMenuThemesFn = unsafe extern "system" fn();

    // SAFETY: `uxtheme.dll` is a standard Windows system DLL; calling `LoadLibraryW` keeps it loaded
    // for the process lifetime and `GetProcAddress` with integer ordinals 135/136 is standard Win32.
    let Ok(uxtheme) = (unsafe { LoadLibraryW(w!("uxtheme.dll")) }) else {
        return;
    };
    // SAFETY: Ordinal 135 is `SetPreferredAppMode(PreferredAppMode)` (2 = ForceDark, 3 = ForceLight).
    if let Some(raw_fn) = unsafe { GetProcAddress(uxtheme, PCSTR(135usize as *const u8)) } {
        // SAFETY: Validated ordinal 135 signature on Windows 10 1903+ / Windows 11.
        let set_preferred: SetPreferredAppModeFn = unsafe { std::mem::transmute(raw_fn) };
        let mode = if dark_mode { 2 } else { 3 };
        let _ = unsafe { set_preferred(mode) };
    }
    // SAFETY: Ordinal 136 is `FlushMenuThemes()`.
    if let Some(raw_flush) = unsafe { GetProcAddress(uxtheme, PCSTR(136usize as *const u8)) } {
        // SAFETY: Validated ordinal 136 signature on Windows 10 1903+ / Windows 11.
        let flush_menus: FlushMenuThemesFn = unsafe { std::mem::transmute(raw_flush) };
        unsafe { flush_menus() };
    }
}

/// Applies Windows 11 Mica Alt (`DWMSBT_TABBEDWINDOW`) and immersive dark mode to `hwnd`.
///
/// Unsupported OS errors (such as Windows 10 builds lacking `DWMWA_SYSTEMBACKDROP_TYPE`) are
/// logged and ignored gracefully.
///
/// # Errors
///
/// Returns an error only if `hwnd` is `0`.
pub fn apply_mica_alt(hwnd: isize, dark_mode: bool) -> Result<()> {
    if hwnd == 0 {
        bail!("cannot apply Mica Alt to null HWND");
    }
    let hwnd = HWND(hwnd as *mut c_void);

    let dark = BOOL::from(dark_mode);
    // SAFETY: `hwnd` is a non-null Win32 window handle and `dark` is a `BOOL` matching
    // `DWMWA_USE_IMMERSIVE_DARK_MODE`.
    if let Err(err) = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast::<c_void>(),
            u32::try_from(size_of::<BOOL>()).unwrap_or(4),
        )
    } {
        tracing::debug!(?err, "DWMWA_USE_IMMERSIVE_DARK_MODE not supported");
    }

    let backdrop: DWM_SYSTEMBACKDROP_TYPE = DWMSBT_TABBEDWINDOW;
    // SAFETY: `hwnd` is a non-null Win32 window handle and `backdrop` is a `DWM_SYSTEMBACKDROP_TYPE`
    // (`i32` / `u32` sized) matching `DWMWA_SYSTEMBACKDROP_TYPE`.
    if let Err(err) = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&raw const backdrop).cast::<c_void>(),
            u32::try_from(size_of::<DWM_SYSTEMBACKDROP_TYPE>()).unwrap_or(4),
        )
    } {
        tracing::debug!(?err, "DWMWA_SYSTEMBACKDROP_TYPE (Mica Alt) not supported");
    }

    Ok(())
}

/// Extracts the Win32 `HWND` from `window` via [`HasWindowHandle`] and applies Mica Alt chrome.
///
/// # Errors
///
/// Returns an error if the window does not expose a Win32 handle.
pub fn apply_mica_alt_to_window<W: HasWindowHandle>(window: &W, dark_mode: bool) -> Result<()> {
    let handle = window
        .window_handle()
        .map_err(|err| anyhow::anyhow!("failed to query raw window handle: {err:?}"))?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => apply_mica_alt(win32.hwnd.get(), dark_mode),
        other => bail!("expected Win32 window handle, got {other:?}"),
    }
}

/// Detects whether Windows is currently using dark mode for apps (`AppsUseLightTheme == 0`).
#[must_use]
pub fn detect_system_dark_mode() -> bool {
    let mut value = 1u32;
    let mut size = u32::try_from(size_of::<u32>()).unwrap_or(4);
    // SAFETY: `value` and `size` point to valid stack variables of size `u32`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast::<c_void>()),
            Some(&raw mut size),
        )
    };
    status.is_ok() && value == 0
}

/// Detailed process memory snapshot (all values in bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessMemoryStats {
    /// True Private Working Set in bytes (non-shared resident pages, matching Windows Task Manager).
    pub private_working_set: u64,
    /// Total Working Set in bytes (`PROCESS_MEMORY_COUNTERS_EX::WorkingSetSize`, includes shared DLLs).
    pub total_working_set: u64,
    /// Private Commit in bytes (`PROCESS_MEMORY_COUNTERS_EX::PrivateUsage`).
    pub private_commit: u64,
}

/// Queries detailed memory counters for the current process.
///
/// # Errors
///
/// Returns an error if `GetProcessMemoryInfo` fails.
pub fn query_process_memory_stats() -> Result<ProcessMemoryStats> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>())
            .context("struct size overflow")?,
        ..Default::default()
    };
    // SAFETY: `GetCurrentProcess` returns a valid pseudo-handle and `counters` is properly sized.
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut counters).cast(), counters.cb) }
        .context("GetProcessMemoryInfo failed")?;

    let private_working_set =
        query_true_private_working_set_bytes().unwrap_or(counters.WorkingSetSize as u64);

    Ok(ProcessMemoryStats {
        private_working_set,
        total_working_set: counters.WorkingSetSize as u64,
        private_commit: counters.PrivateUsage as u64,
    })
}

/// Queries the current process's true `Private Working Set` in bytes.
///
/// # Errors
///
/// Returns an error if `GetProcessMemoryInfo` fails.
#[allow(dead_code)]
pub fn query_private_working_set_bytes() -> Result<u64> {
    Ok(query_process_memory_stats()?.private_working_set)
}

fn query_true_private_working_set_bytes() -> Result<u64> {
    let mut sys_info = SYSTEM_INFO::default();
    // SAFETY: `sys_info` is a stack-allocated `SYSTEM_INFO` struct.
    unsafe { GetSystemInfo(&raw mut sys_info) };
    let page_size = u64::from(sys_info.dwPageSize.max(4096));

    let mut capacity = 32_768usize;
    for _ in 0..4 {
        let header_size = size_of::<usize>();
        let block_size = size_of::<usize>();
        let buf_bytes = header_size + capacity * block_size;
        let mut buf = vec![0usize; buf_bytes.div_ceil(size_of::<usize>())];
        let byte_len = u32::try_from(buf.len() * size_of::<usize>()).context("buffer overflow")?;

        // SAFETY: `buf` is `usize`-aligned and `byte_len` matches its allocated byte size.
        let ok = unsafe {
            QueryWorkingSet(
                GetCurrentProcess(),
                buf.as_mut_ptr().cast::<c_void>(),
                byte_len,
            )
        };
        // SAFETY: `buf` starts with `PSAPI_WORKING_SET_INFORMATION`.
        let info = unsafe { &*buf.as_ptr().cast::<PSAPI_WORKING_SET_INFORMATION>() };
        let entries = info.NumberOfEntries;
        if ok.is_ok() {
            let count = entries.min(capacity);
            let mut private_pages = 0u64;
            // `buf[0]` is `NumberOfEntries`, `buf[1..=count]` are `PSAPI_WORKING_SET_BLOCK` entries.
            // Bit 8 (`0x100`) in `PSAPI_WORKING_SET_BLOCK::Flags` is `Shared`.
            for &raw_block in &buf[1..=count] {
                if (raw_block & 0x100) == 0 {
                    private_pages += 1;
                }
            }
            return Ok(private_pages * page_size);
        }
        capacity = entries.max(capacity * 2) + 1024;
    }

    bail!("QueryWorkingSet buffer remained too small")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_private_working_set_returns_positive_bytes() -> Result<()> {
        let bytes = query_private_working_set_bytes()?;
        assert!(bytes > 0);
        Ok(())
    }
}
