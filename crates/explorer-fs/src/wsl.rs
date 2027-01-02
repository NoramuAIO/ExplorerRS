//! Fast, zero-subprocess discovery of installed Windows Subsystem for Linux (WSL) distributions
//! via the per-user Win32 Registry (`HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss`).

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use compact_str::CompactString;
use parking_lot::Mutex;
use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_VALUE_TYPE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
};
use windows::core::{PCWSTR, PWSTR, w};

/// Installed Windows Subsystem for Linux (WSL) distribution discovered from the Windows Registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslDistro {
    /// Distribution name (for example `"Ubuntu"`, `"Debian"`, `"AlmaLinux-10"`).
    pub name: CompactString,
    /// Browsable Windows UNC root path (for example `\\wsl.localhost\Ubuntu`).
    pub unc_root: PathBuf,
    /// WSL architecture version (`1` or `2`).
    pub version: u32,
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            #[expect(unsafe_code, reason = "Closing opened Win32 HKEY handle on drop")]
            // SAFETY: `self.0` was opened via `RegOpenKeyExW` and is closed once.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

type WslCacheSlot = Mutex<Option<(Instant, Vec<WslDistro>)>>;
static WSL_CACHE: OnceLock<WslCacheSlot> = OnceLock::new();

fn wsl_cache() -> &'static WslCacheSlot {
    WSL_CACHE.get_or_init(|| Mutex::new(None))
}

/// Clears the cached WSL distribution list so the next call re-reads the Windows Registry.
pub fn clear_wsl_cache() {
    *wsl_cache().lock() = None;
}

/// Discovers all installed WSL distributions directly from
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss` without spawning `wsl.exe` or flashing a
/// console window.
///
/// Results are cached in-process for 10 seconds and sorted case-insensitively by distribution name.
#[must_use]
pub fn list_wsl_distros() -> Vec<WslDistro> {
    const CACHE_TTL: Duration = Duration::from_secs(10);
    let cache = wsl_cache();
    {
        let guard = cache.lock();
        if let Some((ts, ref cached)) = *guard
            && ts.elapsed() < CACHE_TTL
        {
            return cached.clone();
        }
    }

    let fresh = query_wsl_distros_uncached();
    *cache.lock() = Some((Instant::now(), fresh.clone()));
    fresh
}

fn query_wsl_distros_uncached() -> Vec<WslDistro> {
    let mut root_key = HKEY::default();
    #[expect(
        unsafe_code,
        reason = "Opening HKCU Lxss registry key to enumerate installed WSL distributions"
    )]
    // SAFETY: `w!(...)` is a valid NUL-terminated UTF-16 string and `root_key` receives the handle.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Lxss"),
            Some(0),
            KEY_READ,
            &raw mut root_key,
        )
    };
    if status != ERROR_SUCCESS {
        return Vec::new();
    }
    let root_guard = RegKeyGuard(root_key);

    let mut distros = Vec::new();
    let mut index: u32 = 0;
    let mut name_buf = [0_u16; 256];

    loop {
        #[allow(clippy::cast_possible_truncation)]
        let mut name_len = name_buf.len() as u32;
        #[expect(
            unsafe_code,
            reason = "Enumerating Lxss GUID subkeys via Win32 RegEnumKeyExW"
        )]
        // SAFETY: `root_guard.0` is an open registry key and `name_buf` has capacity `name_len`.
        let enum_res = unsafe {
            RegEnumKeyExW(
                root_guard.0,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &raw mut name_len,
                None,
                None,
                None,
                None,
            )
        };
        index = index.saturating_add(1);

        if enum_res == ERROR_NO_MORE_ITEMS {
            break;
        }
        if enum_res != ERROR_SUCCESS && enum_res != ERROR_MORE_DATA {
            break;
        }

        let subkey_wide = &name_buf[..name_len as usize];
        let mut subkey_nul = Vec::with_capacity(subkey_wide.len() + 1);
        subkey_nul.extend_from_slice(subkey_wide);
        subkey_nul.push(0);

        let mut sub_key = HKEY::default();
        #[expect(
            unsafe_code,
            reason = "Opening individual WSL distribution subkey via RegOpenKeyExW"
        )]
        // SAFETY: `root_guard.0` is valid and `subkey_nul` is NUL-terminated UTF-16.
        let open_res = unsafe {
            RegOpenKeyExW(
                root_guard.0,
                PCWSTR(subkey_nul.as_ptr()),
                Some(0),
                KEY_READ,
                &raw mut sub_key,
            )
        };
        if open_res != ERROR_SUCCESS {
            continue;
        }
        let sub_guard = RegKeyGuard(sub_key);

        let Some(distro_name) = read_reg_string(sub_guard.0, w!("DistributionName")) else {
            continue;
        };
        if distro_name.is_empty() {
            continue;
        }
        let version = read_reg_dword(sub_guard.0, w!("Version")).unwrap_or(2);
        let unc_root = PathBuf::from(format!(r"\\wsl.localhost\{distro_name}"));
        distros.push(WslDistro {
            name: CompactString::new(distro_name),
            unc_root,
            version,
        });
    }

    distros.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
    });
    distros
}

/// Returns `true` when `path` targets a WSL Linux UNC path (`\\wsl.localhost\...` or `\\wsl$\...`).
#[must_use]
pub fn is_wsl_unc_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    lower.starts_with(r"\\wsl.localhost\")
        || lower == r"\\wsl.localhost"
        || lower.starts_with(r"\\wsl$\")
        || lower == r"\\wsl$"
}

fn read_reg_string(key: HKEY, value_name: PCWSTR) -> Option<String> {
    let mut byte_len: u32 = 0;
    let mut kind = REG_VALUE_TYPE::default();
    #[expect(
        unsafe_code,
        reason = "Querying UTF-16 string byte size from an open Win32 registry key"
    )]
    // SAFETY: `key` is an open registry key and `value_name` is a static NUL-terminated string.
    let size_status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            value_name,
            RRF_RT_REG_SZ,
            Some(&raw mut kind),
            None,
            Some(&raw mut byte_len),
        )
    };
    if size_status != ERROR_SUCCESS || byte_len < 2 {
        return None;
    }

    let unit_count = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0_u16; unit_count];
    #[expect(
        unsafe_code,
        reason = "Reading UTF-16 string value from an open Win32 registry key"
    )]
    // SAFETY: `buf` has at least `byte_len` bytes allocated for `RegGetValueW`.
    let read_status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            value_name,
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

fn read_reg_dword(key: HKEY, value_name: PCWSTR) -> Option<u32> {
    let mut value: u32 = 0;
    #[allow(clippy::cast_possible_truncation)]
    let mut byte_len = std::mem::size_of::<u32>() as u32;
    let mut kind = REG_VALUE_TYPE::default();
    #[expect(
        unsafe_code,
        reason = "Reading REG_DWORD value from an open Win32 registry key"
    )]
    // SAFETY: `key` is an open registry key and `value` has size `byte_len`.
    let status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            value_name,
            RRF_RT_REG_DWORD,
            Some(&raw mut kind),
            Some((&raw mut value).cast()),
            Some(&raw mut byte_len),
        )
    };
    (status == ERROR_SUCCESS).then_some(value)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{is_wsl_unc_path, list_wsl_distros};

    #[test]
    fn recognizes_wsl_unc_paths_case_insensitively() {
        assert!(is_wsl_unc_path(Path::new(r"\\wsl.localhost\Ubuntu\home")));
        assert!(is_wsl_unc_path(Path::new(r"\\WSL.LOCALHOST\Debian")));
        assert!(is_wsl_unc_path(Path::new(r"\\wsl$\AlmaLinux-10\etc")));
        assert!(!is_wsl_unc_path(Path::new(r"\\nas-server\shared")));
        assert!(!is_wsl_unc_path(Path::new(r"C:\Users\Demo")));
    }

    #[test]
    fn list_wsl_distros_enumerates_without_panicking() {
        let distros = list_wsl_distros();
        for distro in &distros {
            assert!(!distro.name.is_empty());
            assert!(is_wsl_unc_path(&distro.unc_root));
        }
    }
}
