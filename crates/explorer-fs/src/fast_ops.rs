//! High-speed Win32 file operations (fast same-volume moves, zero-overhead copies, fast
//! permanent deletes, direct `.exe` launching with working directory, Recycle Bin item deletion,
//! elevated folder launch, and native Windows 11 `IContextMenu` Quick Access pin/unpin).

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ELEVATION_REQUIRED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE,
    HWND, MAX_PATH, RPC_E_CHANGED_MODE, WIN32_ERROR,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::Storage::FileSystem::{
    CopyFileW, DeleteFileW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES,
    GetFileAttributesW, INVALID_FILE_ATTRIBUTES, RemoveDirectoryW, SetFileAttributesW,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, OpenProcessToken, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, BHID_SFUIObject, CMF_EXPLORE, CMINVOKECOMMANDINFO, GCS_VERBW, IContextMenu,
    IEnumShellItems, IShellFolder, IShellItem, SEE_MASK_FLAG_NO_UI, SHBindToParent,
    SHCNE_UPDATEDIR, SHCNF_PATHW, SHChangeNotify, SHCreateItemFromParsingName, SHELLEXECUTEINFOW,
    SHParseDisplayName, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, GetMenuItemCount, GetMenuItemInfoW, HMENU, MENUITEMINFOW,
    MIIM_ID, SW_SHOWNORMAL,
};
use windows::core::{PCSTR, PCWSTR, PWSTR, w};

use crate::ops::{move_same_volume_atomic, to_shell_wide_path};
use crate::{FsError, is_recycle_bin_disk_path, to_extended_win32_path};

/// Result of a fast-path batch filesystem operation.
///
/// Items that succeeded via direct Win32 APIs are counted in `succeeded`; items requiring Windows
/// Shell conflict resolution, cross-volume copy, or UAC elevation are returned in `fallback`.
#[derive(Debug, Default)]
pub struct FastBatchOutcome {
    /// Number of top-level items completed directly via the Win32 fast path.
    pub succeeded: usize,
    /// Top-level items that should fall back to `IFileOperation` (collisions, cross-volume, or
    /// elevated permissions).
    pub fallback: Vec<PathBuf>,
    /// First `Access Denied` path encountered, if any.
    pub access_denied_path: Option<PathBuf>,
}

struct StaGuard {
    should_uninit: bool,
}

impl StaGuard {
    fn init() -> Result<Self, FsError> {
        #[expect(
            unsafe_code,
            reason = "Initializing STA COM apartment for Windows Shell Quick Access/Recycle Bin verbs"
        )]
        // SAFETY: `CoInitializeEx` with `None` is safe on any thread and balanced in `Drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(FsError::Win32 {
                api: "CoInitializeEx",
                code: hr.0.cast_unsigned(),
                path: None,
            })
        }
    }
}

impl Drop for StaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            #[expect(
                unsafe_code,
                reason = "Balancing CoInitializeEx with CoUninitialize on drop"
            )]
            // SAFETY: `CoInitializeEx` succeeded on this thread and is uninitialized once.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct MenuGuard(HMENU);

impl Drop for MenuGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            #[expect(unsafe_code, reason = "Destroying temporary Win32 HMENU on drop")]
            // SAFETY: `self.0` was created by `CreatePopupMenu` and is destroyed once.
            let _ = unsafe { DestroyMenu(self.0) };
        }
    }
}

struct PidlGuard(*mut ITEMIDLIST);

impl Drop for PidlGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[expect(
                unsafe_code,
                reason = "Freeing SHParseDisplayName PIDL via CoTaskMemFree"
            )]
            // SAFETY: `self.0` was allocated by `SHParseDisplayName`.
            unsafe {
                CoTaskMemFree(Some(self.0.cast()));
            }
        }
    }
}

/// Launches a Win32 executable (`.exe` / `.com`) directly via `CreateProcessW` with its parent
/// folder as the working directory (`lpCurrentDirectory`) — avoiding `ShellExecuteExW`'s COM
/// shell-extension enumeration stalls (which severely delay Steam games and large executables).
///
/// Automatically falls back to `ShellExecuteExW` (without `SEE_MASK_INVOKEIDLIST`) when the
/// executable requires UAC elevation (`ERROR_ELEVATION_REQUIRED`).
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains NUL.
/// - Returns [`FsError::Win32`] if both `CreateProcessW` and fallback launch fail.
pub fn launch_executable_fast(path: &Path, owner_hwnd: Option<isize>) -> Result<(), FsError> {
    let app_wide = to_shell_wide_path(path)?;
    let mut cmd_line = Vec::with_capacity(app_wide.len() + 2);
    cmd_line.push(u16::from(b'"'));
    let app_no_nul = app_wide.strip_suffix(&[0]).unwrap_or(&app_wide);
    cmd_line.extend_from_slice(app_no_nul);
    cmd_line.push(u16::from(b'"'));
    cmd_line.push(0);

    let dir_wide = path.parent().and_then(|p| to_shell_wide_path(p).ok());
    let dir_ptr = dir_wide
        .as_ref()
        .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));

    let startup = STARTUPINFOW {
        #[allow(clippy::cast_possible_truncation)]
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..STARTUPINFOW::default()
    };
    let mut proc_info = PROCESS_INFORMATION::default();

    #[expect(
        unsafe_code,
        reason = "Directly launching Windows executable via CreateProcessW with parent working directory"
    )]
    // SAFETY: `app_wide`, mutable `cmd_line`, and optional `dir_wide` are NUL-terminated UTF-16
    // buffers alive for the duration of the call; `startup` has valid `cb`.
    let res = unsafe {
        CreateProcessW(
            PCWSTR(app_wide.as_ptr()),
            Some(PWSTR(cmd_line.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            dir_ptr,
            &raw const startup,
            &raw mut proc_info,
        )
    };

    match res {
        Ok(()) => {
            #[expect(
                unsafe_code,
                reason = "Closing returned process and thread handles after CreateProcessW"
            )]
            // SAFETY: Both handles were populated by a successful `CreateProcessW`.
            unsafe {
                if !proc_info.hThread.is_invalid() {
                    let _ = CloseHandle(proc_info.hThread);
                }
                if !proc_info.hProcess.is_invalid() {
                    let _ = CloseHandle(proc_info.hProcess);
                }
            }
            Ok(())
        }
        Err(err) if WIN32_ERROR::from_error(&err) == Some(ERROR_ELEVATION_REQUIRED) => {
            launch_via_shell_execute_fast(path, None, owner_hwnd)
        }
        Err(_) => {
            // Fall back to ShellExecuteExW (for example for App Execution Aliases / MSIX stubs
            // that require Shell activation).
            launch_via_shell_execute_fast(path, None, owner_hwnd)
        }
    }
}

/// Fast `ShellExecuteExW` file launcher that always binds `lpDirectory` to `path.parent()` and
/// omits `SEE_MASK_INVOKEIDLIST` so registered shell context-menu extensions do not stall launch.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains NUL.
/// - Returns [`FsError::Win32`] if `ShellExecuteExW` fails.
pub fn launch_via_shell_execute_fast(
    path: &Path,
    verb: Option<PCWSTR>,
    owner_hwnd: Option<isize>,
) -> Result<(), FsError> {
    let path_wide = to_shell_wide_path(path)?;
    let dir_wide = path.parent().and_then(|p| to_shell_wide_path(p).ok());
    let dir_ptr = dir_wide
        .as_ref()
        .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));

    #[allow(clippy::cast_possible_truncation)]
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: 0,
        hwnd: owner_hwnd.map_or(HWND::default(), hwnd_from_isize),
        lpVerb: verb.unwrap_or(PCWSTR::null()),
        lpFile: PCWSTR(path_wide.as_ptr()),
        lpDirectory: dir_ptr,
        nShow: SW_SHOWNORMAL.0,
        ..SHELLEXECUTEINFOW::default()
    };

    #[expect(
        unsafe_code,
        reason = "Launching file via ShellExecuteExW with explicit working directory and without SEE_MASK_INVOKEIDLIST"
    )]
    // SAFETY: `info` has valid `cbSize`, and `path_wide` / `dir_wide` outlive the call.
    unsafe { ShellExecuteExW(&raw mut info) }.map_err(|err| FsError::Win32 {
        api: "ShellExecuteExW",
        code: win32_code(&err),
        path: Some(path.to_path_buf()),
    })
}

/// Returns `true` when the current process token is running with Windows Administrator elevation.
#[must_use]
pub fn is_process_elevated() -> bool {
    let mut token = HANDLE::default();
    #[expect(
        unsafe_code,
        reason = "Opening current process token to check Windows UAC elevation state"
    )]
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) }.is_err() {
        return false;
    }

    let mut elevation = TOKEN_ELEVATION::default();
    #[allow(clippy::cast_possible_truncation)]
    let size = std::mem::size_of::<TOKEN_ELEVATION>() as u32;
    let mut returned = 0_u32;
    #[expect(
        unsafe_code,
        reason = "Querying TokenElevation from process token via GetTokenInformation"
    )]
    // SAFETY: `token` is a valid handle opened above and `elevation` has size `size`.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size,
            &raw mut returned,
        )
    }
    .is_ok();

    #[expect(
        unsafe_code,
        reason = "Closing process token handle after elevation check"
    )]
    // SAFETY: `token` was opened by `OpenProcessToken`.
    unsafe {
        let _ = CloseHandle(token);
    }

    ok && elevation.TokenIsElevated != 0
}

/// Launches an elevated (`runas`) instance of `ExplorerRS` directly at `folder_path` so the user
/// can inspect administrator-protected folders from our Fluent 2 Access Denied modal.
///
/// Passes `--elevated --new-window` so the elevated child process never forwards back to a
/// non-elevated primary instance via IPC.
///
/// # Errors
///
/// - Returns [`FsError::Io`] if the running executable path cannot be resolved.
/// - Returns [`FsError::Win32`] if `ShellExecuteExW("runas")` fails or is cancelled.
pub fn open_folder_as_admin(folder_path: &Path, owner_hwnd: Option<isize>) -> Result<(), FsError> {
    let exe = std::env::current_exe().map_err(|source| FsError::Io {
        path: PathBuf::from("ExplorerRS.exe"),
        source,
    })?;
    let exe_wide = to_shell_wide_path(&exe)?;
    let params = format!("--elevated --new-window \"{}\"", folder_path.display());
    let mut params_wide: Vec<u16> = params.encode_utf16().collect();
    params_wide.push(0);

    #[allow(clippy::cast_possible_truncation)]
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: 0,
        hwnd: owner_hwnd.map_or(HWND::default(), hwnd_from_isize),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe_wide.as_ptr()),
        lpParameters: PCWSTR(params_wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..SHELLEXECUTEINFOW::default()
    };

    #[expect(
        unsafe_code,
        reason = "Launching elevated ExplorerRS window via ShellExecuteExW runas verb"
    )]
    // SAFETY: `info` has valid `cbSize`; `exe_wide` and `params_wide` are NUL-terminated UTF-16.
    unsafe { ShellExecuteExW(&raw mut info) }.map_err(|err| FsError::Win32 {
        api: "ShellExecuteExW(runas)",
        code: win32_code(&err),
        path: Some(folder_path.to_path_buf()),
    })
}

/// Fast same-volume move using Win32 `MoveFileExW` without overwriting existing destinations.
///
/// Skips no-op self-moves (where `src.parent() == Some(dst_dir)` or `dst_dir` lies inside `src`).
/// Any item that collides, crosses volumes, or requires elevated privileges is returned in
/// [`FastBatchOutcome::fallback`].
#[must_use]
pub fn fast_move_paths(srcs: &[PathBuf], dst_dir: &Path) -> FastBatchOutcome {
    let mut outcome = FastBatchOutcome::default();
    let dst_key = normalize_cmp_path(dst_dir);

    for src in srcs {
        let Some(name) = src.file_name() else {
            continue;
        };
        if let Some(parent) = src.parent()
            && normalize_cmp_path(parent) == dst_key
        {
            // Dropping or moving an item into its own parent directory is a silent no-op.
            continue;
        }
        let src_key = normalize_cmp_path(src);
        if dst_key == src_key || dst_key.starts_with(&format!("{src_key}\\")) {
            continue;
        }

        let dst = dst_dir.join(name);
        match move_same_volume_atomic(src, &dst) {
            Ok(()) => outcome.succeeded += 1,
            Err(err) => {
                if err.is_access_denied() && outcome.access_denied_path.is_none() {
                    outcome.access_denied_path = Some(src.clone());
                }
                outcome.fallback.push(src.clone());
            }
        }
    }

    outcome
}

/// Resolves a collision-free copy destination path inside `dst_dir` using the localized
/// `copy_word` (for example `"Kopya"` in Turkish or `"Copy"` in English):
///
/// - When `dst_dir\<name>` does not exist, returns `dst_dir\<name>`.
/// - When a folder or extensionless file collides:
///   `Folder - Copy`, `Folder - Copy (2)`, `Folder - Copy (3)`, ...
///   (`Klasör - Kopya`, `Klasör - Kopya (2)`, `Klasör - Kopya (3)`, ...)
/// - When a regular file with extension collides:
///   `report - Copy.pdf`, `report - Copy (2).pdf`, `report - Copy (3).pdf`, ...
#[must_use]
pub fn resolve_unique_copy_destination(src: &Path, dst_dir: &Path, copy_word: &str) -> PathBuf {
    let Some(name_os) = src.file_name() else {
        return dst_dir.to_path_buf();
    };
    let direct = dst_dir.join(name_os);
    if fs::symlink_metadata(extended_path_buf(&direct)).is_err() {
        return direct;
    }

    let suffix = if copy_word.trim().is_empty() {
        "Copy"
    } else {
        copy_word.trim()
    };
    let is_dir = fs::symlink_metadata(extended_path_buf(src)).is_ok_and(|m| m.is_dir());
    let name_str = name_os.to_string_lossy();
    let (stem, ext_suffix) = if is_dir {
        (name_str.as_ref(), "")
    } else if let Some(dot_idx) = name_str.rfind('.')
        && dot_idx > 0
        && dot_idx + 1 < name_str.len()
    {
        (&name_str[..dot_idx], &name_str[dot_idx..])
    } else {
        (name_str.as_ref(), "")
    };

    let first_name = format!("{stem} - {suffix}{ext_suffix}");
    let first_candidate = dst_dir.join(&first_name);
    if fs::symlink_metadata(extended_path_buf(&first_candidate)).is_err() {
        return first_candidate;
    }

    for n in 2_u32..10_000 {
        let numbered_name = format!("{stem} - {suffix} ({n}){ext_suffix}");
        let candidate = dst_dir.join(&numbered_name);
        if fs::symlink_metadata(extended_path_buf(&candidate)).is_err() {
            return candidate;
        }
    }

    direct
}

/// Fast non-overwriting copy using Win32 `CopyFileW(bFailIfExists = TRUE)` for files and
/// recursive directory copies, defaulting collision names to English `"Copy"`.
#[must_use]
pub fn fast_copy_paths(srcs: &[PathBuf], dst_dir: &Path) -> FastBatchOutcome {
    fast_copy_paths_with_copy_label(srcs, dst_dir, "Copy")
}

/// Fast non-overwriting copy using Win32 `CopyFileW(bFailIfExists = TRUE)` for files and
/// recursive directory copies, automatically naming collisions using localized `copy_word`
/// (`Folder - Copy`, `Folder - Copy (2)`, ... or `Klasör - Kopya`, `Klasör - Kopya (2)`, ...).
///
/// Symlinks/reparse items and access-denied paths are returned in [`FastBatchOutcome::fallback`]
/// so the caller can hand only those to `IFileOperation` or show the Fluent 2 Access Denied dialog.
#[must_use]
pub fn fast_copy_paths_with_copy_label(
    srcs: &[PathBuf],
    dst_dir: &Path,
    copy_word: &str,
) -> FastBatchOutcome {
    let mut outcome = FastBatchOutcome::default();
    let dst_key = normalize_cmp_path(dst_dir);

    for src in srcs {
        if src.file_name().is_none() {
            continue;
        }
        let src_key = normalize_cmp_path(src);
        // Never copy a folder recursively into itself or one of its own subdirectories.
        if dst_key == src_key || dst_key.starts_with(&format!("{src_key}\\")) {
            continue;
        }

        let dst = resolve_unique_copy_destination(src, dst_dir, copy_word);
        match copy_entry_no_overwrite(src, &dst) {
            Ok(()) => outcome.succeeded += 1,
            Err(err) => {
                if err.is_access_denied() && outcome.access_denied_path.is_none() {
                    outcome.access_denied_path = Some(src.clone());
                }
                outcome.fallback.push(src.clone());
            }
        }
    }

    outcome
}

fn copy_entry_no_overwrite(src: &Path, dst: &Path) -> Result<(), FsError> {
    let src_ext = extended_path_buf(src);
    let dst_ext = extended_path_buf(dst);

    if fs::symlink_metadata(&dst_ext).is_ok() {
        return Err(FsError::Win32 {
            api: "CopyFileW",
            code: 80, // ERROR_FILE_EXISTS
            path: Some(dst.to_path_buf()),
        });
    }

    let meta = fs::symlink_metadata(&src_ext).map_err(|source| FsError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() {
        return Err(FsError::InvalidPath(src.to_path_buf()));
    }

    if meta.is_file() {
        let src_wide = to_extended_win32_path(src);
        let dst_wide = to_extended_win32_path(dst);
        #[expect(
            unsafe_code,
            reason = "Fast non-overwriting file copy via Win32 CopyFileW(bFailIfExists = true)"
        )]
        // SAFETY: Both `src_wide` and `dst_wide` are NUL-terminated UTF-16 buffers alive for call.
        return unsafe { CopyFileW(PCWSTR(src_wide.as_ptr()), PCWSTR(dst_wide.as_ptr()), true) }
            .map_err(|err| FsError::Win32 {
                api: "CopyFileW",
                code: win32_code(&err),
                path: Some(src.to_path_buf()),
            });
    }

    if meta.is_dir() {
        fs::create_dir(&dst_ext).map_err(|source| FsError::Io {
            path: dst.to_path_buf(),
            source,
        })?;
        let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
        while let Some((cur_src, cur_dst)) = stack.pop() {
            let cur_src_ext = extended_path_buf(&cur_src);
            let entries = fs::read_dir(&cur_src_ext).map_err(|source| FsError::Io {
                path: cur_src.clone(),
                source,
            })?;
            for entry_res in entries {
                let entry = entry_res.map_err(|source| FsError::Io {
                    path: cur_src.clone(),
                    source,
                })?;
                let child_src = cur_src.join(entry.file_name());
                let child_dst = cur_dst.join(entry.file_name());
                let ftype = entry.file_type().map_err(|source| FsError::Io {
                    path: child_src.clone(),
                    source,
                })?;
                if ftype.is_symlink() {
                    continue;
                }
                if ftype.is_dir() {
                    fs::create_dir(extended_path_buf(&child_dst)).map_err(|source| {
                        FsError::Io {
                            path: child_dst.clone(),
                            source,
                        }
                    })?;
                    stack.push((child_src, child_dst));
                } else if ftype.is_file() {
                    let s_wide = to_extended_win32_path(&child_src);
                    let d_wide = to_extended_win32_path(&child_dst);
                    #[expect(
                        unsafe_code,
                        reason = "Copying nested regular file via Win32 CopyFileW"
                    )]
                    // SAFETY: `s_wide` and `d_wide` are NUL-terminated UTF-16 buffers.
                    unsafe { CopyFileW(PCWSTR(s_wide.as_ptr()), PCWSTR(d_wide.as_ptr()), true) }
                        .map_err(|err| FsError::Win32 {
                            api: "CopyFileW",
                            code: win32_code(&err),
                            path: Some(child_src),
                        })?;
                }
            }
        }
        return Ok(());
    }

    Err(FsError::InvalidPath(src.to_path_buf()))
}

/// Fast permanent deletion using direct Win32 `DeleteFileW` / `RemoveDirectoryW` with extended
/// `\\?\` paths (clearing `FILE_ATTRIBUTE_READONLY` on user-confirmed permanent deletes).
///
/// Any item failing due to permissions or file locks is returned in [`FastBatchOutcome::fallback`].
#[must_use]
pub fn fast_delete_permanent(paths: &[PathBuf]) -> FastBatchOutcome {
    let mut outcome = FastBatchOutcome::default();
    for path in paths {
        match delete_path_recursive_fast(path) {
            Ok(()) => outcome.succeeded += 1,
            Err(err) => {
                if err.is_access_denied() && outcome.access_denied_path.is_none() {
                    outcome.access_denied_path = Some(path.clone());
                }
                outcome.fallback.push(path.clone());
            }
        }
    }
    outcome
}

fn delete_path_recursive_fast(path: &Path) -> Result<(), FsError> {
    let ext_path = extended_path_buf(path);
    let meta = fs::symlink_metadata(&ext_path).map_err(|source| FsError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    let is_reparse = (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
    if meta.file_type().is_symlink() || is_reparse {
        if meta.is_dir() {
            return remove_dir_win32(path);
        }
        return delete_file_win32(path);
    }

    if !meta.is_dir() {
        return delete_file_win32(path);
    }

    let mut dirs_to_remove = Vec::new();
    let mut walk = vec![path.to_path_buf()];

    while let Some(dir) = walk.pop() {
        let dir_ext = extended_path_buf(&dir);
        let entries = fs::read_dir(&dir_ext).map_err(|source| FsError::Io {
            path: dir.clone(),
            source,
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|source| FsError::Io {
                path: dir.clone(),
                source,
            })?;
            let child = dir.join(entry.file_name());
            let ftype = entry.file_type().map_err(|source| FsError::Io {
                path: child.clone(),
                source,
            })?;
            let child_is_reparse = entry
                .metadata()
                .is_ok_and(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0);
            if ftype.is_symlink() || child_is_reparse {
                if ftype.is_dir() {
                    remove_dir_win32(&child)?;
                } else {
                    delete_file_win32(&child)?;
                }
            } else if ftype.is_dir() {
                walk.push(child);
            } else {
                delete_file_win32(&child)?;
            }
        }
        dirs_to_remove.push(dir);
    }

    for dir in dirs_to_remove.into_iter().rev() {
        remove_dir_win32(&dir)?;
    }
    Ok(())
}

fn clear_readonly_if_set(wide: &[u16]) {
    const RESTRICTIVE_MASK: u32 =
        FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;
    #[expect(
        unsafe_code,
        reason = "Checking restrictive Win32 attributes before confirmed permanent delete"
    )]
    // SAFETY: `wide` is a NUL-terminated UTF-16 path.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs != INVALID_FILE_ATTRIBUTES && (attrs & RESTRICTIVE_MASK) != 0 {
        let next = attrs & !RESTRICTIVE_MASK;
        #[expect(
            unsafe_code,
            reason = "Clearing READONLY/HIDDEN/SYSTEM attributes before confirmed permanent delete"
        )]
        // SAFETY: `wide` is a NUL-terminated UTF-16 path.
        let _ =
            unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(next)) };
    }
}

fn delete_file_win32(path: &Path) -> Result<(), FsError> {
    let wide = to_extended_win32_path(path);
    clear_readonly_if_set(&wide);
    #[expect(unsafe_code, reason = "Fast file removal via Win32 DeleteFileW")]
    // SAFETY: `wide` is a NUL-terminated UTF-16 path.
    unsafe { DeleteFileW(PCWSTR(wide.as_ptr())) }.map_err(|err| FsError::Win32 {
        api: "DeleteFileW",
        code: win32_code(&err),
        path: Some(path.to_path_buf()),
    })
}

fn remove_dir_win32(path: &Path) -> Result<(), FsError> {
    let wide = to_extended_win32_path(path);
    clear_readonly_if_set(&wide);
    #[expect(
        unsafe_code,
        reason = "Fast empty directory removal via Win32 RemoveDirectoryW"
    )]
    // SAFETY: `wide` is a NUL-terminated UTF-16 path.
    unsafe { RemoveDirectoryW(PCWSTR(wide.as_ptr())) }.map_err(|err| FsError::Win32 {
        api: "RemoveDirectoryW",
        code: win32_code(&err),
        path: Some(path.to_path_buf()),
    })
}

/// Outcome of [`delete_recycle_bin_items_parallel`].
#[derive(Debug, Default)]
pub struct RecycleDeleteOutcome {
    /// Parsing names of Recycle Bin items deleted cleanly (safe to remove from UI immediately).
    pub deleted_parsing_names: Vec<String>,
    /// First error encountered for any item that failed deletion, if any.
    pub first_error: Option<FsError>,
    /// Number of items that failed to delete.
    pub failed_count: usize,
}

fn strip_recycle_bin_clsid_prefix(parsing_name: &str) -> &str {
    const PREFIX: &str = "::{645FF040-5081-101B-9F08-00AA002F954E}\\";
    if parsing_name.len() > PREFIX.len()
        && parsing_name[..PREFIX.len()].eq_ignore_ascii_case(PREFIX)
    {
        &parsing_name[PREFIX.len()..]
    } else {
        parsing_name
    }
}

/// Permanently deletes a single Recycle Bin item identified by its Windows Shell `parsing_name`.
///
/// For on-disk `$Recycle.Bin` items (`$R...` or orphan `$I...`), deletes both the data item (even
/// long `> 260` char paths, hidden/system/read-only files, or broken symlinks) and its companion
/// `$I...` metadata record directly via Win32 without showing a legacy white confirmation popup.
/// Falls back to silent `IContextMenu` `"delete"` verb invocation for non-filesystem virtual items.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `parsing_name` is empty or contains NUL.
/// - Returns [`FsError::Win32`] or [`FsError::Io`] if deletion fails.
pub fn delete_recycle_bin_item(
    parsing_name: &str,
    owner_hwnd: Option<isize>,
) -> Result<(), FsError> {
    if parsing_name.is_empty() || parsing_name.contains('\0') {
        return Err(FsError::InvalidPath(PathBuf::from(parsing_name)));
    }

    let disk_str = strip_recycle_bin_clsid_prefix(parsing_name);
    let candidate = Path::new(disk_str);
    if is_recycle_bin_disk_path(candidate) {
        let ext_candidate = extended_path_buf(candidate);
        if fs::symlink_metadata(&ext_candidate).is_ok()
            && let Err(err) = delete_path_recursive_fast(candidate)
            && !is_not_found_error(&err)
        {
            return Err(err);
        }
        // Always remove the companion `$I...` (or `$R...`) record using extended `\\?\` paths so
        // orphan metadata entries never linger in the Recycle Bin.
        if let Some(name) = candidate.file_name().and_then(|n| n.to_str())
            && let Some(parent) = candidate.parent()
        {
            let companion =
                if let Some(suffix) = name.strip_prefix("$R").or_else(|| name.strip_prefix("$r")) {
                    Some(parent.join(format!("$I{suffix}")))
                } else {
                    name.strip_prefix("$I")
                        .or_else(|| name.strip_prefix("$i"))
                        .map(|suffix| parent.join(format!("$R{suffix}")))
                };
            if let Some(comp_path) = companion {
                let comp_ext = extended_path_buf(&comp_path);
                if fs::symlink_metadata(&comp_ext).is_ok() {
                    let _ = delete_path_recursive_fast(&comp_path);
                }
            }
        }
        return Ok(());
    }

    match invoke_item_canonical_verb_by_parsing_name(parsing_name, "delete", owner_hwnd, true) {
        Ok(()) => Ok(()),
        Err(err) if is_not_found_error(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

fn is_not_found_error(err: &FsError) -> bool {
    match err {
        FsError::Io { source, .. } => source.kind() == std::io::ErrorKind::NotFound,
        FsError::Win32 { code, .. } => {
            *code == ERROR_FILE_NOT_FOUND.0 || *code == ERROR_PATH_NOT_FOUND.0 || *code == 1168
        }
        _ => false,
    }
}

/// Permanently deletes a batch of Recycle Bin items in parallel (up to 8 worker threads), updating
/// `progress_done` atomically after each item and notifying Windows Shell once on completion so
/// the desktop Recycle Bin icon refreshes immediately.
#[must_use]
pub fn delete_recycle_bin_items_parallel(
    parsing_names: &[String],
    progress_done: &AtomicUsize,
    owner_hwnd: Option<isize>,
) -> RecycleDeleteOutcome {
    if parsing_names.is_empty() {
        return RecycleDeleteOutcome::default();
    }

    let worker_count = parsing_names.len().min(8);
    let mut outcome = RecycleDeleteOutcome::default();
    let mut touched_dirs: HashSet<PathBuf> = HashSet::new();

    if worker_count <= 1 {
        for parsing in parsing_names {
            match delete_recycle_bin_item(parsing, owner_hwnd) {
                Ok(()) => {
                    record_recycle_parent(parsing, &mut touched_dirs);
                    outcome.deleted_parsing_names.push(parsing.clone());
                }
                Err(err) => {
                    outcome.failed_count += 1;
                    if outcome.first_error.is_none() {
                        outcome.first_error = Some(err);
                    }
                }
            }
            progress_done.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        let next_idx = AtomicUsize::new(0);
        let partial_results: Vec<RecycleDeleteOutcome> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                handles.push(scope.spawn(|| {
                    let mut local = RecycleDeleteOutcome::default();
                    loop {
                        let i = next_idx.fetch_add(1, Ordering::Relaxed);
                        let Some(parsing) = parsing_names.get(i) else {
                            break;
                        };
                        match delete_recycle_bin_item(parsing, owner_hwnd) {
                            Ok(()) => local.deleted_parsing_names.push(parsing.clone()),
                            Err(err) => {
                                local.failed_count += 1;
                                if local.first_error.is_none() {
                                    local.first_error = Some(err);
                                }
                            }
                        }
                        progress_done.fetch_add(1, Ordering::Relaxed);
                    }
                    local
                }));
            }
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });

        for part in partial_results {
            for p in &part.deleted_parsing_names {
                record_recycle_parent(p, &mut touched_dirs);
            }
            outcome
                .deleted_parsing_names
                .extend(part.deleted_parsing_names);
            outcome.failed_count += part.failed_count;
            if outcome.first_error.is_none() {
                outcome.first_error = part.first_error;
            }
        }
    }

    for dir in touched_dirs {
        if let Ok(wide) = to_shell_wide_path(&dir) {
            #[expect(
                unsafe_code,
                reason = "Notifying Windows Shell that a $Recycle.Bin directory changed so desktop icon refreshes"
            )]
            // SAFETY: `wide` is a NUL-terminated UTF-16 path alive for the call.
            unsafe {
                SHChangeNotify(
                    SHCNE_UPDATEDIR,
                    SHCNF_PATHW,
                    Some(wide.as_ptr().cast()),
                    None,
                );
            }
        }
    }

    outcome
}

fn record_recycle_parent(parsing: &str, dirs: &mut HashSet<PathBuf>) {
    let p = Path::new(strip_recycle_bin_clsid_prefix(parsing));
    if is_recycle_bin_disk_path(p)
        && let Some(parent) = p.parent()
    {
        dirs.insert(parent.to_path_buf());
    }
}

/// Pins `path` to Windows 11 Quick Access / File Explorer Home using the native `IContextMenu`
/// `"pintohome"` canonical verb (`SHParseDisplayName` -> `SHBindToParent` -> `GetUIObjectOf` ->
/// `QueryContextMenu(CMF_EXPLORE)` -> `GetCommandString(GCS_VERBW)` -> `InvokeCommand`).
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains NUL.
/// - Returns [`FsError::Win32`] if COM or `IContextMenu` fails.
pub fn pin_to_windows_quick_access(path: &Path) -> Result<(), FsError> {
    let wide = to_shell_wide_path(path)?;
    let parsing = OsString::from_wide(wide.strip_suffix(&[0]).unwrap_or(&wide))
        .to_string_lossy()
        .into_owned();
    invoke_folder_context_menu_verb(&parsing, "pintohome", None, true)
}

/// Unpins `path` from Windows 11 Quick Access / File Explorer Home by finding the matching folder
/// item inside `shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}` and invoking its native
/// `IContextMenu` `"unpinfromhome"` canonical verb (falling back to the folder's own context menu).
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains NUL.
/// - Returns [`FsError::Win32`] if COM or `IContextMenu` fails.
pub fn unpin_from_windows_quick_access_native(path: &Path) -> Result<(), FsError> {
    let wide = to_shell_wide_path(path)?;
    let target_str = OsString::from_wide(wide.strip_suffix(&[0]).unwrap_or(&wide))
        .to_string_lossy()
        .into_owned();
    let target_key = normalize_cmp_path(Path::new(&target_str));

    if unpin_via_quick_access_namespace(&target_key).is_ok() {
        return Ok(());
    }
    invoke_folder_context_menu_verb(&target_str, "unpinfromhome", None, true)
}

fn unpin_via_quick_access_namespace(target_key: &str) -> Result<(), FsError> {
    let _com = StaGuard::init()?;

    #[expect(
        unsafe_code,
        reason = "Opening Windows Quick Access shell folder to locate pinned item for unpinfromhome"
    )]
    // SAFETY: STA COM is active and the Quick Access CLSID literal is NUL-terminated UTF-16.
    let qa_item: IShellItem = unsafe {
        SHCreateItemFromParsingName(w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"), None)
    }
    .map_err(|err| FsError::Win32 {
        api: "SHCreateItemFromParsingName(QuickAccess)",
        code: win32_code(&err),
        path: None,
    })?;

    #[expect(
        unsafe_code,
        reason = "Enumerating Quick Access items via BHID_EnumItems to find target folder"
    )]
    // SAFETY: `qa_item` is a valid `IShellItem`.
    let enum_items: IEnumShellItems = unsafe { qa_item.BindToHandler(None, &BHID_EnumItems) }
        .map_err(|err| FsError::Win32 {
            api: "IShellItem::BindToHandler(BHID_EnumItems)",
            code: win32_code(&err),
            path: None,
        })?;

    loop {
        let mut batch: [Option<IShellItem>; 1] = [None];
        let mut fetched = 0_u32;
        #[expect(unsafe_code, reason = "Advancing Quick Access IEnumShellItems")]
        // SAFETY: `batch` has len 1 and `fetched` is a stack pointer.
        let hr = unsafe { enum_items.Next(&mut batch, Some(&raw mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(item) = batch[0].take() else {
            break;
        };
        let Some(item_path) = shell_item_path(&item) else {
            continue;
        };
        if normalize_cmp_path(Path::new(&item_path)) != target_key {
            continue;
        }

        #[expect(
            unsafe_code,
            reason = "Binding IContextMenu on Quick Access item to invoke unpinfromhome"
        )]
        // SAFETY: `item` is a valid `IShellItem`.
        let menu: IContextMenu =
            unsafe { item.BindToHandler(None, &BHID_SFUIObject) }.map_err(|err| {
                FsError::Win32 {
                    api: "IShellItem::BindToHandler(IContextMenu)",
                    code: win32_code(&err),
                    path: Some(PathBuf::from(&item_path)),
                }
            })?;
        return invoke_canonical_verb_on_menu(&menu, "unpinfromhome", None, true, &item_path);
    }

    Err(FsError::Win32 {
        api: "unpin_via_quick_access_namespace",
        code: 2, // ERROR_FILE_NOT_FOUND
        path: None,
    })
}

fn invoke_folder_context_menu_verb(
    parsing_name: &str,
    canonical_verb: &str,
    owner_hwnd: Option<isize>,
    no_ui: bool,
) -> Result<(), FsError> {
    let _com = StaGuard::init()?;
    let mut wide: Vec<u16> = parsing_name.encode_utf16().collect();
    wide.push(0);

    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    #[expect(
        unsafe_code,
        reason = "Parsing folder path to absolute PIDL via SHParseDisplayName for IContextMenu"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `pidl` receives an allocated `ITEMIDLIST`.
    unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &raw mut pidl, 0, None) }.map_err(
        |err| FsError::Win32 {
            api: "SHParseDisplayName",
            code: win32_code(&err),
            path: Some(PathBuf::from(parsing_name)),
        },
    )?;
    let pidl_guard = PidlGuard(pidl);

    let mut child_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    #[expect(
        unsafe_code,
        reason = "Binding parent IShellFolder and child PIDL via SHBindToParent"
    )]
    // SAFETY: `pidl_guard.0` is a valid absolute PIDL alive across the call.
    let parent_folder: IShellFolder =
        unsafe { SHBindToParent(pidl_guard.0.cast_const(), Some(&raw mut child_pidl)) }.map_err(
            |err| FsError::Win32 {
                api: "SHBindToParent",
                code: win32_code(&err),
                path: Some(PathBuf::from(parsing_name)),
            },
        )?;

    let child_arr = [child_pidl.cast_const()];
    let hwnd = owner_hwnd.map_or(HWND::default(), hwnd_from_isize);
    #[expect(
        unsafe_code,
        reason = "Retrieving IContextMenu for target folder via IShellFolder::GetUIObjectOf"
    )]
    // SAFETY: `parent_folder` and `child_pidl` (borrowed from `pidl_guard.0`) are valid.
    let menu: IContextMenu = unsafe { parent_folder.GetUIObjectOf(hwnd, &child_arr, None) }
        .map_err(|err| FsError::Win32 {
            api: "IShellFolder::GetUIObjectOf(IContextMenu)",
            code: win32_code(&err),
            path: Some(PathBuf::from(parsing_name)),
        })?;

    invoke_canonical_verb_on_menu(&menu, canonical_verb, owner_hwnd, no_ui, parsing_name)
}

fn invoke_item_canonical_verb_by_parsing_name(
    parsing_name: &str,
    canonical_verb: &str,
    owner_hwnd: Option<isize>,
    no_ui: bool,
) -> Result<(), FsError> {
    let _com = StaGuard::init()?;
    let mut wide: Vec<u16> = parsing_name.encode_utf16().collect();
    wide.push(0);

    #[expect(
        unsafe_code,
        reason = "Creating IShellItem from parsing name to invoke canonical context-menu verb"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and STA COM is initialized.
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
        .map_err(|err| FsError::Win32 {
            api: "SHCreateItemFromParsingName",
            code: win32_code(&err),
            path: Some(PathBuf::from(parsing_name)),
        })?;

    #[expect(
        unsafe_code,
        reason = "Binding IContextMenu via BHID_SFUIObject on virtual Shell item"
    )]
    // SAFETY: `item` is a valid `IShellItem`.
    let menu: IContextMenu =
        unsafe { item.BindToHandler(None, &BHID_SFUIObject) }.map_err(|err| FsError::Win32 {
            api: "IShellItem::BindToHandler(IContextMenu)",
            code: win32_code(&err),
            path: Some(PathBuf::from(parsing_name)),
        })?;

    invoke_canonical_verb_on_menu(&menu, canonical_verb, owner_hwnd, no_ui, parsing_name)
}

fn invoke_canonical_verb_on_menu(
    menu: &IContextMenu,
    canonical_verb: &str,
    owner_hwnd: Option<isize>,
    no_ui: bool,
    context_path: &str,
) -> Result<(), FsError> {
    const ID_FIRST: u32 = 1;
    const ID_LAST: u32 = 0x7FFF;

    #[expect(
        unsafe_code,
        reason = "Creating temporary Win32 HMENU for QueryContextMenu canonical verb scan"
    )]
    // SAFETY: `CreatePopupMenu` takes no pointers and is destroyed by `MenuGuard`.
    let hmenu = unsafe { CreatePopupMenu() }.map_err(|err| FsError::Win32 {
        api: "CreatePopupMenu",
        code: win32_code(&err),
        path: Some(PathBuf::from(context_path)),
    })?;
    let menu_guard = MenuGuard(hmenu);

    #[expect(
        unsafe_code,
        reason = "Populating Shell IContextMenu commands with CMF_EXPLORE to discover canonical verb"
    )]
    // SAFETY: `menu` and `menu_guard.0` are valid handles.
    let qhr = unsafe { menu.QueryContextMenu(menu_guard.0, 0, ID_FIRST, ID_LAST, CMF_EXPLORE) };
    if qhr.is_err() {
        return Err(FsError::Win32 {
            api: "IContextMenu::QueryContextMenu",
            code: qhr.0.cast_unsigned(),
            path: Some(PathBuf::from(context_path)),
        });
    }

    #[expect(unsafe_code, reason = "Counting populated HMENU items")]
    // SAFETY: `menu_guard.0` is a valid `HMENU`.
    let count = unsafe { GetMenuItemCount(Some(menu_guard.0)) };
    let mut matched_offset: Option<usize> = None;

    for i in 0..count.max(0) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let pos = i as u32;
        let mut mii = MENUITEMINFOW {
            #[allow(clippy::cast_possible_truncation)]
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_ID,
            ..MENUITEMINFOW::default()
        };
        #[expect(
            unsafe_code,
            reason = "Reading menu item command ID via GetMenuItemInfoW"
        )]
        // SAFETY: `mii` has valid `cbSize` and `menu_guard.0` is valid.
        if unsafe { GetMenuItemInfoW(menu_guard.0, pos, true, &raw mut mii) }.is_err() {
            continue;
        }
        if mii.wID < ID_FIRST || mii.wID > ID_LAST {
            continue;
        }
        let cmd_offset = (mii.wID - ID_FIRST) as usize;
        let mut verb_buf = [0_u16; MAX_PATH as usize];
        #[expect(
            unsafe_code,
            reason = "Querying canonical UTF-16 verb string via IContextMenu::GetCommandString(GCS_VERBW)"
        )]
        // SAFETY: `verb_buf` holds `MAX_PATH` UTF-16 code units; `GetCommandString` expects
        // character count for `GCS_VERBW` when passed a wide buffer cast to `PSTR`.
        let gcs = unsafe {
            menu.GetCommandString(
                cmd_offset,
                GCS_VERBW,
                None,
                windows::core::PSTR(verb_buf.as_mut_ptr().cast::<u8>()),
                MAX_PATH,
            )
        };
        if gcs.is_ok() {
            let nul = verb_buf
                .iter()
                .position(|&u| u == 0)
                .unwrap_or(verb_buf.len());
            let candidate = String::from_utf16_lossy(&verb_buf[..nul]);
            if candidate.eq_ignore_ascii_case(canonical_verb) {
                matched_offset = Some(cmd_offset);
                break;
            }
        }
    }

    let Some(offset) = matched_offset else {
        return Err(FsError::Win32 {
            api: "IContextMenu::GetCommandString",
            code: 1168, // ERROR_NOT_FOUND
            path: Some(PathBuf::from(context_path)),
        });
    };

    #[allow(clippy::cast_possible_truncation)]
    let info = CMINVOKECOMMANDINFO {
        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
        fMask: if no_ui { SEE_MASK_FLAG_NO_UI } else { 0 },
        hwnd: owner_hwnd.map_or(HWND::default(), hwnd_from_isize),
        lpVerb: PCSTR(offset as *const u8),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    #[expect(
        unsafe_code,
        reason = "Invoking discovered canonical Shell command ID via IContextMenu::InvokeCommand"
    )]
    // SAFETY: `menu` is valid and `lpVerb` holds the integer command offset (`MAKEINTRESOURCEA`).
    unsafe { menu.InvokeCommand(&raw const info) }.map_err(|err| FsError::Win32 {
        api: "IContextMenu::InvokeCommand",
        code: win32_code(&err),
        path: Some(PathBuf::from(context_path)),
    })
}

fn shell_item_path(item: &IShellItem) -> Option<String> {
    for sigdn in [SIGDN_FILESYSPATH, SIGDN_DESKTOPABSOLUTEPARSING] {
        #[expect(unsafe_code, reason = "Reading display path from IShellItem")]
        // SAFETY: `item` is a valid `IShellItem`; returned PWSTR is freed via `CoTaskMemFree`.
        if let Ok(raw) = unsafe { item.GetDisplayName(sigdn) } {
            if raw.is_null() {
                continue;
            }
            #[expect(
                unsafe_code,
                reason = "Converting PWSTR from IShellItem::GetDisplayName"
            )]
            // SAFETY: `raw` is a valid NUL-terminated UTF-16 string allocated by COM.
            let text = unsafe {
                let mut len = 0_usize;
                while *raw.0.add(len) != 0 {
                    len += 1;
                }
                let s = OsString::from_wide(std::slice::from_raw_parts(raw.0, len))
                    .to_string_lossy()
                    .into_owned();
                CoTaskMemFree(Some(raw.0.cast()));
                s
            };
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn extended_path_buf(path: &Path) -> PathBuf {
    let wide = to_extended_win32_path(path);
    let trimmed = wide.strip_suffix(&[0]).unwrap_or(&wide);
    PathBuf::from(OsString::from_wide(trimmed))
}

fn normalize_cmp_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let trimmed = raw.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{}\\", trimmed.to_ascii_lowercase())
    } else {
        trimmed.to_ascii_lowercase()
    }
}

fn hwnd_from_isize(raw: isize) -> HWND {
    HWND(std::ptr::without_provenance_mut::<std::ffi::c_void>(
        raw.cast_unsigned(),
    ))
}

fn win32_code(err: &windows::core::Error) -> u32 {
    WIN32_ERROR::from_error(err).map_or_else(|| err.code().0.cast_unsigned(), |code| code.0)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::{fast_copy_paths, fast_delete_permanent, fast_move_paths};

    #[test]
    fn fast_move_ignores_same_parent_and_moves_files_atomically() {
        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("src");
        let dst_dir = tmp.path().join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        let file = src_dir.join("note.txt");
        fs::write(&file, b"hello").unwrap();

        // Moving into own parent directory must silently no-op with zero fallback.
        let noop = fast_move_paths(std::slice::from_ref(&file), &src_dir);
        assert_eq!(noop.succeeded, 0);
        assert_eq!(noop.fallback, Vec::<std::path::PathBuf>::new());
        assert!(file.exists());

        // Moving to sibling directory succeeds atomically.
        let moved = fast_move_paths(std::slice::from_ref(&file), &dst_dir);
        assert_eq!(moved.succeeded, 1);
        assert_eq!(moved.fallback, Vec::<std::path::PathBuf>::new());
        assert!(!file.exists());
        assert!(dst_dir.join("note.txt").exists());
    }

    #[test]
    fn fast_copy_and_fast_delete_handle_nested_directories_cleanly() {
        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("tree");
        let nested = src_dir.join("sub");
        let dst_parent = tmp.path().join("dest");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&dst_parent).unwrap();
        fs::write(nested.join("data.bin"), b"123456").unwrap();

        let copied = fast_copy_paths(std::slice::from_ref(&src_dir), &dst_parent);
        assert_eq!(copied.succeeded, 1);
        assert_eq!(copied.fallback, Vec::<std::path::PathBuf>::new());
        assert_eq!(
            fs::read(dst_parent.join("tree").join("sub").join("data.bin")).unwrap(),
            b"123456"
        );

        let deleted = fast_delete_permanent(&[dst_parent.join("tree")]);
        assert_eq!(deleted.succeeded, 1);
        assert_eq!(deleted.fallback, Vec::<std::path::PathBuf>::new());
        assert!(!dst_parent.join("tree").exists());
    }

    #[test]
    fn fast_copy_names_colliding_folders_and_files_with_localized_copy_sequence() {
        use super::fast_copy_paths_with_copy_label;

        let tmp = TempDir::new().unwrap();
        let folder = tmp.path().join("Klasor");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.txt"), b"ok").unwrap();

        // Turkish: 1st -> "Klasor - Kopya", 2nd -> "Klasor - Kopya (2)", 3rd -> "Klasor - Kopya (3)"
        for _ in 0..3 {
            let res =
                fast_copy_paths_with_copy_label(std::slice::from_ref(&folder), tmp.path(), "Kopya");
            assert_eq!(res.succeeded, 1);
            assert_eq!(res.fallback, Vec::<std::path::PathBuf>::new());
        }
        assert!(tmp.path().join("Klasor - Kopya").join("a.txt").exists());
        assert!(tmp.path().join("Klasor - Kopya (2)").join("a.txt").exists());
        assert!(tmp.path().join("Klasor - Kopya (3)").join("a.txt").exists());

        // Dotted folder name must keep dots intact, not split as a file extension.
        let dotted = tmp.path().join("v1.0");
        fs::create_dir(&dotted).unwrap();
        let res_dot =
            fast_copy_paths_with_copy_label(std::slice::from_ref(&dotted), tmp.path(), "Copy");
        assert_eq!(res_dot.succeeded, 1);
        assert!(tmp.path().join("v1.0 - Copy").is_dir());

        // Regular files preserve their extension after the copy suffix.
        let file = tmp.path().join("rapor.pdf");
        fs::write(&file, b"pdf").unwrap();
        for _ in 0..2 {
            let res =
                fast_copy_paths_with_copy_label(std::slice::from_ref(&file), tmp.path(), "Copy");
            assert_eq!(res.succeeded, 1);
        }
        assert!(tmp.path().join("rapor - Copy.pdf").is_file());
        assert!(tmp.path().join("rapor - Copy (2).pdf").is_file());
    }

    #[test]
    fn recycle_bin_delete_removes_data_and_metadata_pair_even_when_readonly() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::{delete_recycle_bin_items_parallel, strip_recycle_bin_clsid_prefix};

        assert_eq!(
            strip_recycle_bin_clsid_prefix(
                r"::{645FF040-5081-101B-9F08-00AA002F954E}\C:\$Recycle.Bin\S-1-5-21-1\$RABC123.txt"
            ),
            r"C:\$Recycle.Bin\S-1-5-21-1\$RABC123.txt"
        );

        let tmp = TempDir::new().unwrap();
        let sid_dir = tmp.path().join("$Recycle.Bin").join("S-1-5-21-test");
        fs::create_dir_all(&sid_dir).unwrap();

        let data_file = sid_dir.join("$RXYZ01.txt");
        let meta_file = sid_dir.join("$IXYZ01.txt");
        fs::write(&data_file, b"deleted-payload").unwrap();
        fs::write(&meta_file, b"meta-header").unwrap();
        let mut perms = fs::metadata(&data_file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&data_file, perms).unwrap();

        let orphan_meta = sid_dir.join("$IORPH02.dat");
        fs::write(&orphan_meta, b"orphan-meta").unwrap();
        let orphan_data_parsing = sid_dir.join("$RORPH02.dat");

        let items = vec![
            data_file.to_string_lossy().into_owned(),
            orphan_data_parsing.to_string_lossy().into_owned(),
        ];
        let progress = AtomicUsize::new(0);
        let outcome = delete_recycle_bin_items_parallel(&items, &progress, None);
        assert_eq!(progress.load(Ordering::Relaxed), 2);
        assert_eq!(outcome.failed_count, 0);
        assert_eq!(outcome.deleted_parsing_names.len(), 2);
        assert!(!data_file.exists());
        assert!(!meta_file.exists());
        assert!(!orphan_meta.exists());
    }
}
