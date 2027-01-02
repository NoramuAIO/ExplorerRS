//! Atomic Win32 file moves, STA `IFileOperation` shell worker, Shell launchers, and OS language
//! detection.

use std::ffi::{OsString, c_void};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Sender, bounded, unbounded};
use windows::Win32::Foundation::{ERROR_CANCELLED, FILETIME, HWND, WIN32_ERROR};
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_FLAGS_AND_ATTRIBUTES,
    FileTimeToLocalFileTime, GetFileAttributesW, GetLogicalDrives, INVALID_FILE_ATTRIBUTES,
    MOVE_FILE_FLAGS, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    SetFileAttributesW,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_SFUIObject, CMF_DEFAULTONLY, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX,
    COPYENGINE_E_USER_CANCELLED, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    FOF_WANTNUKEWARNING, FOFX_RECYCLEONDELETE, FOFX_SHOWELEVATIONPROMPT, FileOperation,
    IContextMenu, IFileOperation, IShellItem, SEE_MASK_IDLIST, SEE_MASK_INVOKEIDLIST,
    SEE_MASK_UNICODE, SHCreateItemFromParsingName, SHELLEXECUTEINFOW, SHERB_NOCONFIRMATION,
    SHERB_NOPROGRESSUI, SHERB_NOSOUND, SHEmptyRecycleBinW, SHParseDisplayName, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, GET_MENU_DEFAULT_ITEM_FLAGS, GetMenuDefaultItem, HMENU,
    SW_SHOWNORMAL,
};
use windows::core::{PCSTR, PCWSTR, w};

use crate::{FsError, to_extended_win32_path};

const MAX_TEMP_ATTEMPTS: usize = 1024;
const MAX_WIN32_LEGACY_PATH_UNITS: usize = 260;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically moves or renames `src` to `dst` on the same volume without ever overwriting an
/// existing destination.
///
/// Calls Win32 `MoveFileExW` with `MOVE_FILE_FLAGS(0)` (neither `MOVEFILE_REPLACE_EXISTING` nor
/// `MOVEFILE_COPY_ALLOWED`), using extended `\\?\` paths so deep trees and UNC paths work reliably.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `src` or `dst` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if `MoveFileExW` fails (for example `ERROR_ALREADY_EXISTS` when
///   `dst` exists, or `ERROR_NOT_SAME_DEVICE` across volumes).
pub fn move_same_volume_atomic(src: &Path, dst: &Path) -> Result<(), FsError> {
    validate_win32_path(src)?;
    validate_win32_path(dst)?;

    let src_wide = to_extended_win32_path(src);
    let dst_wide = to_extended_win32_path(dst);

    #[expect(
        unsafe_code,
        reason = "Calling Win32 MoveFileExW with MOVE_FILE_FLAGS(0) for no-overwrite atomic rename"
    )]
    // SAFETY: Both `src_wide` and `dst_wide` are valid NUL-terminated UTF-16 buffers produced by
    // `to_extended_win32_path` and remain alive for the duration of the `MoveFileExW` call.
    let result = unsafe {
        MoveFileExW(
            PCWSTR(src_wide.as_ptr()),
            PCWSTR(dst_wide.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    };

    result.map_err(|err| FsError::Win32 {
        api: "MoveFileExW",
        code: win32_code_from_error(&err),
        path: Some(dst.to_path_buf()),
    })
}

/// Atomically replaces `dst` with a staged sibling file `tmp` using `MoveFileExW`
/// (`MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`).
///
/// Intended for atomic configuration and metadata saves (such as `settings.toml`) where replacing
/// an existing file cleanly is required. General file moves must use [`move_same_volume_atomic`]
/// or [`move_cross_volume_safe`] instead so user files are never overwritten silently.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `tmp` or `dst` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if `MoveFileExW` fails.
pub fn replace_file_atomic(tmp: &Path, dst: &Path) -> Result<(), FsError> {
    validate_win32_path(tmp)?;
    validate_win32_path(dst)?;

    let tmp_wide = to_extended_win32_path(tmp);
    let dst_wide = to_extended_win32_path(dst);

    #[expect(
        unsafe_code,
        reason = "Calling Win32 MoveFileExW with MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH for atomic config replacement"
    )]
    // SAFETY: Both `tmp_wide` and `dst_wide` are valid NUL-terminated UTF-16 buffers produced by
    // `to_extended_win32_path` and remain alive for the duration of the `MoveFileExW` call.
    let result = unsafe {
        MoveFileExW(
            PCWSTR(tmp_wide.as_ptr()),
            PCWSTR(dst_wide.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };

    result.map_err(|err| FsError::Win32 {
        api: "MoveFileExW",
        code: win32_code_from_error(&err),
        path: Some(dst.to_path_buf()),
    })
}

/// Safely moves a regular file from `src` to `dst` across volumes without ever overwriting an
/// existing destination.
///
/// Rejects symlinks, junctions, directories, and other non-regular files via `symlink_metadata`
/// before opening `src`. Copies `src` into a uniquely named sibling temporary file
/// (`.explorerrs-tmp-<pid>-<seq>`) inside `dst.parent()`, syncs and verifies that the copied byte
/// count matches the source size, atomically promotes the temporary file to `dst` via
/// [`move_same_volume_atomic`], and finally removes `src`. Any failure prior to promotion deletes
/// the temporary file automatically via an RAII guard; if removing `src` fails after promotion,
/// the newly created `dst` is immediately rolled back on a best-effort basis so no orphan
/// duplicate remains.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `src` or `dst` is empty, contains NUL, or `dst` has no
///   parent directory.
/// - Returns [`FsError::Io`] if `dst` already exists, `src` cannot be opened or is a symlink,
///   junction, directory, or other non-regular file (`ErrorKind::InvalidInput`),
///   copying/verification fails, or removing `src` fails.
/// - Returns [`FsError::Win32`] if the final atomic promotion fails (for example on a concurrent
///   destination collision).
pub fn move_cross_volume_safe(src: &Path, dst: &Path) -> Result<(), FsError> {
    validate_win32_path(src)?;
    validate_win32_path(dst)?;

    let dst_abs = std::path::absolute(dst).map_err(|source| FsError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    let Some(dst_parent) = dst_abs.parent() else {
        return Err(FsError::InvalidPath(dst.to_path_buf()));
    };

    let src_fs = extended_path_buf(src);
    let dst_fs = extended_path_buf(&dst_abs);

    if fs::symlink_metadata(&dst_fs).is_ok() {
        return Err(FsError::Io {
            path: dst.to_path_buf(),
            source: io::Error::new(io::ErrorKind::AlreadyExists, "destination already exists"),
        });
    }

    let symlink_meta = fs::symlink_metadata(&src_fs).map_err(|source| FsError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    if symlink_meta.file_type().is_symlink() || symlink_meta.is_dir() || !symlink_meta.is_file() {
        return Err(FsError::Io {
            path: src.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "move_cross_volume_safe only supports regular files",
            ),
        });
    }

    let mut src_file = File::open(&src_fs).map_err(|source| FsError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    let handle_meta = src_file.metadata().map_err(|source| FsError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    if handle_meta.is_dir() || !handle_meta.is_file() {
        return Err(FsError::Io {
            path: src.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "move_cross_volume_safe only supports regular files",
            ),
        });
    }
    let expected_len = handle_meta.len();

    let mut temp_guard = create_unique_sibling_temp(dst_parent)?;
    let tmp_path = temp_guard.path().to_path_buf();

    let copied = {
        let Some(tmp_file) = temp_guard.file_mut() else {
            return Err(FsError::Io {
                path: tmp_path,
                source: io::Error::other("temporary sibling file handle unavailable"),
            });
        };
        let bytes = io::copy(&mut src_file, tmp_file).map_err(|source| FsError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        tmp_file.sync_data().map_err(|source| FsError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        bytes
    };

    // Release both Windows file handles before verifying metadata, renaming, and unlinking `src`.
    temp_guard.close_file();
    drop(src_file);

    let actual_len = fs::metadata(&tmp_path)
        .map_err(|source| FsError::Io {
            path: tmp_path.clone(),
            source,
        })?
        .len();
    if copied != expected_len || actual_len != expected_len {
        return Err(FsError::Io {
            path: tmp_path,
            source: io::Error::other(format!(
                "cross-volume copy verification failed: expected {expected_len} bytes, copied {copied}, on disk {actual_len}"
            )),
        });
    }

    move_same_volume_atomic(&tmp_path, &dst_abs)?;
    temp_guard.disarm();

    if let Err(source) = fs::remove_file(&src_fs) {
        if let Err(rb_err) = fs::remove_file(&dst_fs) {
            tracing::warn!(
                src = %src.display(),
                dst = %dst.display(),
                error = %rb_err,
                "failed to roll back destination after source unlink failure"
            );
        }
        return Err(FsError::Io {
            path: src.to_path_buf(),
            source,
        });
    }

    Ok(())
}

/// Returns the current user's Windows UI language identifier (`LANGID`) via
/// `GetUserDefaultUILanguage`.
///
/// For example, Turkish (`tr-TR`) is `0x041F` and US English (`en-US`) is `0x0409`.
#[must_use]
pub fn system_ui_language_id() -> u16 {
    #[expect(
        unsafe_code,
        reason = "Querying the current user's Win32 UI LANGID via GetUserDefaultUILanguage"
    )]
    // SAFETY: `GetUserDefaultUILanguage` takes no pointers and is thread-safe.
    unsafe {
        GetUserDefaultUILanguage()
    }
}

/// Native Windows Shell (`IFileOperation`) operation dispatched to [`ShellOpWorker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellOpKind {
    /// Copies one or more files or directories into `dst_dir`.
    Copy {
        /// Source paths to copy.
        srcs: Vec<PathBuf>,
        /// Destination directory that receives the copied items.
        dst_dir: PathBuf,
    },
    /// Moves one or more files or directories into `dst_dir`.
    Move {
        /// Source paths to move.
        srcs: Vec<PathBuf>,
        /// Destination directory that receives the moved items.
        dst_dir: PathBuf,
    },
    /// Sends one or more paths to the Windows Recycle Bin (`FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE
    /// | FOF_WANTNUKEWARNING`).
    Recycle {
        /// Paths to recycle.
        paths: Vec<PathBuf>,
    },
    /// Permanently deletes one or more paths without sending them to the Recycle Bin.
    DeletePermanent {
        /// Paths to permanently delete.
        paths: Vec<PathBuf>,
    },
    /// Renames a single file or directory in place to `new_name`.
    Rename {
        /// Existing file or directory path.
        src: PathBuf,
        /// Replacement filename (must be a single filename without path separators).
        new_name: String,
    },
}

struct ShellOpRequest {
    op: ShellOpKind,
    owner_hwnd: Option<isize>,
    reply: Sender<Result<(), FsError>>,
}

/// RAII guard matching a successful `CoInitializeEx` call with `CoUninitialize` on thread exit.
struct ComStaGuard;

impl ComStaGuard {
    fn init() -> Result<Self, FsError> {
        #[expect(
            unsafe_code,
            reason = "Initializing single-threaded COM apartment (STA) on dedicated ShellOpWorker thread"
        )]
        // SAFETY: Passing `None` for the reserved parameter and `COINIT_APARTMENTTHREADED` follows
        // the documented Win32 `CoInitializeEx` contract on this newly spawned worker thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self)
        } else {
            Err(FsError::Win32 {
                api: "CoInitializeEx",
                code: hr.0.cast_unsigned(),
                path: None,
            })
        }
    }
}

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        #[expect(
            unsafe_code,
            reason = "Pairing successful CoInitializeEx with CoUninitialize on STA worker shutdown"
        )]
        // SAFETY: `ComStaGuard` is created only after `CoInitializeEx` succeeded (`S_OK` or
        // `S_FALSE`) on this thread and is dropped on the same thread exactly once.
        unsafe {
            CoUninitialize();
        }
    }
}

/// Dedicated single-threaded COM apartment (STA) worker executing native Windows `IFileOperation`
/// requests (copy, move, recycle, permanent delete, and rename).
///
/// Operations run with `FOFX_SHOWELEVATIONPROMPT` (`FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE |
/// FOF_WANTNUKEWARNING` added for [`ShellOpKind::Recycle`]) and optional parent window attachment
/// via `SetOwnerWindow` (ignoring zero handles), delegating progress, conflict resolution, and UAC
/// prompts to Windows Shell dialogs.
///
/// Dropping [`ShellOpWorker`] closes its request channel and joins the background STA thread
/// cleanly so `CoUninitialize` always runs.
#[derive(Debug)]
pub struct ShellOpWorker {
    sender: Option<Sender<ShellOpRequest>>,
    thread: Option<JoinHandle<()>>,
}

impl ShellOpWorker {
    /// Spawns the dedicated STA COM thread and waits until COM initialization completes.
    ///
    /// # Errors
    ///
    /// - Returns [`FsError::Io`] if the OS thread cannot be spawned.
    /// - Returns [`FsError::Win32`] if `CoInitializeEx` fails on the worker thread.
    pub fn spawn() -> Result<Self, FsError> {
        let (req_tx, req_rx) = unbounded::<ShellOpRequest>();
        let (ready_tx, ready_rx) = bounded::<Result<(), FsError>>(1);

        let thread = thread::Builder::new()
            .name("explorer-shell-op-sta".to_owned())
            .spawn(move || {
                let _com_guard = match ComStaGuard::init() {
                    Ok(guard) => {
                        let _ = ready_tx.send(Ok(()));
                        guard
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };

                for request in req_rx {
                    let outcome = execute_shell_op(&request.op, request.owner_hwnd);
                    let _ = request.reply.send(outcome);
                }
            })
            .map_err(|source| FsError::Io {
                path: PathBuf::from("explorer-shell-op-sta"),
                source,
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                sender: Some(req_tx),
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(FsError::Io {
                    path: PathBuf::from("explorer-shell-op-sta"),
                    source: io::Error::other("shell operation STA thread exited before init"),
                })
            }
        }
    }

    /// Submits a [`ShellOpKind`] operation to the STA worker and waits for completion.
    ///
    /// Pass `owner_hwnd` to parent Windows progress, confirmation, and UAC dialogs to a window.
    ///
    /// # Errors
    ///
    /// - Returns [`FsError::InvalidPath`] if any path or rename target is invalid.
    /// - Returns [`FsError::Cancelled`] if the user cancels the Windows Shell operation.
    /// - Returns [`FsError::Win32`] if COM or `IFileOperation` reports an OS error.
    /// - Returns [`FsError::Io`] if the worker channel has disconnected unexpectedly.
    pub fn submit(&self, op: ShellOpKind, owner_hwnd: Option<isize>) -> Result<(), FsError> {
        let Some(sender) = self.sender.as_ref() else {
            return Err(FsError::Io {
                path: PathBuf::from("explorer-shell-op-sta"),
                source: io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "shell operation worker is shut down",
                ),
            });
        };

        let (reply_tx, reply_rx) = bounded(1);
        sender
            .send(ShellOpRequest {
                op,
                owner_hwnd,
                reply: reply_tx,
            })
            .map_err(|_| FsError::Io {
                path: PathBuf::from("explorer-shell-op-sta"),
                source: io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "shell operation worker channel closed",
                ),
            })?;

        reply_rx.recv().map_err(|_| FsError::Io {
            path: PathBuf::from("explorer-shell-op-sta"),
            source: io::Error::new(
                io::ErrorKind::BrokenPipe,
                "shell operation worker terminated before replying",
            ),
        })?
    }
}

impl Drop for ShellOpWorker {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Opens the native Windows Properties dialog for `path` using `ShellExecuteExW` (`"properties"`
/// verb with `SEE_MASK_INVOKEIDLIST`).
///
/// # COM Threading Requirement
///
/// Callers must invoke this function from a thread initialized in a single-threaded COM apartment
/// (STA, for example via `CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)`
/// or on the GPUI/Win32 UI thread), as required by Windows Shell for `ShellExecuteExW` with
/// `SEE_MASK_INVOKEIDLIST`.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if `ShellExecuteExW` fails.
pub fn open_properties_dialog(path: &Path, owner_hwnd: Option<isize>) -> Result<(), FsError> {
    let path_wide = to_shell_wide_path(path)?;
    let cb_size = shell_execute_info_size()?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: cb_size,
        fMask: SEE_MASK_INVOKEIDLIST,
        hwnd: owner_hwnd.map_or(HWND::default(), hwnd_from_isize),
        lpVerb: w!("properties"),
        lpFile: PCWSTR(path_wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..SHELLEXECUTEINFOW::default()
    };

    #[expect(
        unsafe_code,
        reason = "Launching the native Windows Properties dialog via ShellExecuteExW"
    )]
    // SAFETY: `info` is stack-allocated with valid `cbSize`; `lpVerb` points to a static UTF-16
    // literal and `lpFile` points to `path_wide`, which stays alive for the call.
    unsafe { ShellExecuteExW(&raw mut info) }.map_err(|err| FsError::Win32 {
        api: "ShellExecuteExW",
        code: win32_code_from_error(&err),
        path: Some(path.to_path_buf()),
    })
}

/// Opens `path` using its fastest native Windows launcher:
/// - Direct `CreateProcessW` with `lpCurrentDirectory = path.parent()` for `.exe` / `.com` files
///   (bypassing slow COM shell-extension enumeration that delays Steam games and large binaries),
///   falling back seamlessly to `ShellExecuteExW` on `ERROR_ELEVATION_REQUIRED`.
/// - Fast `ShellExecuteExW` with `lpDirectory = path.parent()` and without `SEE_MASK_INVOKEIDLIST`
///   for all other files and shortcuts.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if launching fails.
pub fn open_path_default(path: &Path, owner_hwnd: Option<isize>) -> Result<(), FsError> {
    // Prevent Windows Shell from popping up a legacy white error dialog ("The system cannot find
    // the drive specified.") when opening a stale/disconnected drive path.
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        let bit = bytes[0].to_ascii_uppercase() - b'A';
        #[expect(
            unsafe_code,
            reason = "Checking mounted logical drives via GetLogicalDrives before ShellExecuteExW"
        )]
        // SAFETY: `GetLogicalDrives` takes no pointers and is thread-safe.
        let mask = unsafe { GetLogicalDrives() };
        if (mask & (1_u32 << bit)) == 0 || fs::symlink_metadata(path).is_err() {
            return Err(FsError::Io {
                path: path.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("target path does not exist: {}", path.display()),
                ),
            });
        }
    }

    let is_exe = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("com"));
    if is_exe {
        return crate::fast_ops::launch_executable_fast(path, owner_hwnd);
    }
    crate::fast_ops::launch_via_shell_execute_fast(path, None, owner_hwnd)
}

/// Opens a Windows Shell network location, virtual device, or URI target (such as a virtual
/// `::{...}` SSDP/DLNA device, `shell:...` folder, `ftp://` / `https://` shortcut, or
/// filesystem/UNC path).
///
/// For virtual `::{...}` shell items (like Network TVs, renderers, printers, or devices), invokes
/// the item's native Shell default context menu command first, falling back to `SHParseDisplayName`
/// with `ShellExecuteExW(SEE_MASK_IDLIST)` and then the `"properties"` shell verb so double-clicking
/// any Network device performs its native Windows action instead of silently failing.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `target` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if all Shell invocation paths fail.
pub fn open_shell_target(target: &str, owner_hwnd: Option<isize>) -> Result<(), FsError> {
    if target.is_empty() || target.contains('\0') {
        return Err(FsError::InvalidPath(PathBuf::from(target)));
    }

    if target.starts_with("::") {
        if invoke_shell_item_default_verb(target, owner_hwnd).is_ok() {
            return Ok(());
        }
        if open_shell_target_by_pidl(target, owner_hwnd).is_ok() {
            return Ok(());
        }
        return invoke_shell_item_verb(target, "properties", owner_hwnd);
    }

    if target.starts_with("shell:") || target.contains("://") {
        let mut file_wide: Vec<u16> = target.encode_utf16().collect();
        file_wide.push(0);
        let cb_size = shell_execute_info_size()?;
        let mut info = SHELLEXECUTEINFOW {
            cbSize: cb_size,
            fMask: 0,
            hwnd: owner_hwnd.map_or(HWND::default(), hwnd_from_isize),
            lpVerb: w!("open"),
            lpFile: PCWSTR(file_wide.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..SHELLEXECUTEINFOW::default()
        };

        #[expect(
            unsafe_code,
            reason = "Opening a shell: or URI network target via ShellExecuteExW"
        )]
        // SAFETY: `info` is stack-allocated with valid `cbSize`; `lpVerb` is a static literal and
        // `lpFile` points to NUL-terminated `file_wide` alive for the call duration.
        return unsafe { ShellExecuteExW(&raw mut info) }.map_err(|err| FsError::Win32 {
            api: "ShellExecuteExW",
            code: win32_code_from_error(&err),
            path: Some(PathBuf::from(target)),
        });
    }

    open_path_default(Path::new(target), owner_hwnd)
}

struct PopupMenuGuard(HMENU);

impl Drop for PopupMenuGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            #[expect(unsafe_code, reason = "Destroying temporary Win32 HMENU on drop")]
            // SAFETY: `self.0` was created by `CreatePopupMenu` and is destroyed once.
            let _ = unsafe { DestroyMenu(self.0) };
        }
    }
}

struct OpsPidlGuard(*mut ITEMIDLIST);

impl Drop for OpsPidlGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[expect(
                unsafe_code,
                reason = "Freeing SHParseDisplayName PIDL via CoTaskMemFree"
            )]
            // SAFETY: `self.0` was allocated by `SHParseDisplayName` and is freed once.
            unsafe {
                CoTaskMemFree(Some(self.0.cast()));
            }
        }
    }
}

fn invoke_shell_item_default_verb(
    parsing_name: &str,
    owner_hwnd: Option<isize>,
) -> Result<(), FsError> {
    let _com = ComStaGuard::init()?;
    let mut wide_name: Vec<u16> = parsing_name.encode_utf16().collect();
    wide_name.push(0);

    #[expect(
        unsafe_code,
        reason = "Binding virtual Shell parsing name to IShellItem for default verb invocation"
    )]
    // SAFETY: `wide_name` is NUL-terminated UTF-16 and STA COM is initialized.
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(wide_name.as_ptr()), None) }
        .map_err(|err| FsError::Win32 {
            api: "SHCreateItemFromParsingName",
            code: win32_code_from_error(&err),
            path: Some(PathBuf::from(parsing_name)),
        })?;

    #[expect(
        unsafe_code,
        reason = "Binding IContextMenu via BHID_SFUIObject to query the default Shell action"
    )]
    // SAFETY: `item` is a valid `IShellItem` COM interface pointer.
    let menu: IContextMenu =
        unsafe { item.BindToHandler(None, &BHID_SFUIObject) }.map_err(|err| FsError::Win32 {
            api: "IShellItem::BindToHandler(IContextMenu)",
            code: win32_code_from_error(&err),
            path: Some(PathBuf::from(parsing_name)),
        })?;

    #[expect(
        unsafe_code,
        reason = "Creating a temporary popup menu for IContextMenu::QueryContextMenu(CMF_DEFAULTONLY)"
    )]
    // SAFETY: `CreatePopupMenu` takes no pointers and the returned `HMENU` is owned by `PopupMenuGuard`.
    let hmenu = unsafe { CreatePopupMenu() }.map_err(|err| FsError::Win32 {
        api: "CreatePopupMenu",
        code: win32_code_from_error(&err),
        path: Some(PathBuf::from(parsing_name)),
    })?;
    let menu_guard = PopupMenuGuard(hmenu);

    #[expect(
        unsafe_code,
        reason = "Populating default Shell verb into temporary menu via QueryContextMenu"
    )]
    // SAFETY: `menu` and `menu_guard.0` are valid handles.
    let qhr = unsafe { menu.QueryContextMenu(menu_guard.0, 0, 1, 0x7FFF, CMF_DEFAULTONLY) };
    if qhr.is_err() {
        return Err(FsError::Win32 {
            api: "IContextMenu::QueryContextMenu",
            code: qhr.0.cast_unsigned(),
            path: Some(PathBuf::from(parsing_name)),
        });
    }

    #[expect(
        unsafe_code,
        reason = "Reading default menu command ID via GetMenuDefaultItem"
    )]
    // SAFETY: `menu_guard.0` is a valid `HMENU`.
    let default_cmd =
        unsafe { GetMenuDefaultItem(menu_guard.0, 0, GET_MENU_DEFAULT_ITEM_FLAGS(0)) };
    if default_cmd == u32::MAX || default_cmd == 0 {
        return Err(FsError::Win32 {
            api: "GetMenuDefaultItem",
            code: 0,
            path: Some(PathBuf::from(parsing_name)),
        });
    }

    let offset = (default_cmd - 1) as usize;
    let cb_size = u32::try_from(std::mem::size_of::<CMINVOKECOMMANDINFO>()).unwrap_or(0);
    let info = CMINVOKECOMMANDINFO {
        cbSize: cb_size,
        fMask: 0,
        hwnd: owner_hwnd.map_or(HWND::default(), hwnd_from_isize),
        lpVerb: PCSTR(offset as *const u8),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    #[expect(
        unsafe_code,
        reason = "Invoking the default Shell menu command ID via IContextMenu::InvokeCommand"
    )]
    // SAFETY: `menu` is valid and `lpVerb` holds the integer command offset (`MAKEINTRESOURCEA`).
    unsafe { menu.InvokeCommand(&raw const info) }.map_err(|err| FsError::Win32 {
        api: "IContextMenu::InvokeCommand(default)",
        code: win32_code_from_error(&err),
        path: Some(PathBuf::from(parsing_name)),
    })
}

fn open_shell_target_by_pidl(target: &str, owner_hwnd: Option<isize>) -> Result<(), FsError> {
    let mut wide: Vec<u16> = target.encode_utf16().collect();
    wide.push(0);
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();

    #[expect(
        unsafe_code,
        reason = "Parsing virtual Shell target into a PIDL via SHParseDisplayName"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `pidl` receives an owned `ITEMIDLIST`.
    unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &raw mut pidl, 0, None) }.map_err(
        |err| FsError::Win32 {
            api: "SHParseDisplayName",
            code: win32_code_from_error(&err),
            path: Some(PathBuf::from(target)),
        },
    )?;
    let pidl_guard = OpsPidlGuard(pidl);

    let cb_size = shell_execute_info_size()?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: cb_size,
        fMask: SEE_MASK_IDLIST,
        hwnd: owner_hwnd.map_or(HWND::default(), hwnd_from_isize),
        lpVerb: PCWSTR::null(),
        lpIDList: pidl_guard.0.cast(),
        nShow: SW_SHOWNORMAL.0,
        ..SHELLEXECUTEINFOW::default()
    };

    #[expect(
        unsafe_code,
        reason = "Invoking default action on a virtual Shell PIDL via ShellExecuteExW(SEE_MASK_IDLIST)"
    )]
    // SAFETY: `info` has valid `cbSize` and `lpIDList` points to `pidl_guard.0` alive for the call.
    unsafe { ShellExecuteExW(&raw mut info) }.map_err(|err| FsError::Win32 {
        api: "ShellExecuteExW(SEE_MASK_IDLIST)",
        code: win32_code_from_error(&err),
        path: Some(PathBuf::from(target)),
    })
}

/// Launches [`open_path_default`] asynchronously on a short-lived STA worker thread so Win32
/// Shell message pumping (especially for `.lnk` shortcuts) never re-enters a GPUI UI borrow.
pub fn open_path_default_async(path: PathBuf, owner_hwnd: Option<isize>) {
    let _ = thread::Builder::new()
        .name("explorer-shell-open".to_owned())
        .spawn(move || {
            let _com = ComStaGuard::init();
            if let Err(err) = open_path_default(&path, owner_hwnd) {
                tracing::warn!(?err, path = %path.display(), "async open_path_default failed");
            }
        });
}

/// Launches [`open_properties_dialog`] asynchronously on a short-lived STA worker thread.
pub fn open_properties_dialog_async(path: PathBuf, owner_hwnd: Option<isize>) {
    let _ = thread::Builder::new()
        .name("explorer-shell-props".to_owned())
        .spawn(move || {
            let _com = ComStaGuard::init();
            if let Err(err) = open_properties_dialog(&path, owner_hwnd) {
                tracing::warn!(?err, path = %path.display(), "async open_properties_dialog failed");
            }
        });
}

/// Launches [`open_shell_target`] asynchronously on a short-lived STA worker thread.
pub fn open_shell_target_async(target: String, owner_hwnd: Option<isize>) {
    let _ = thread::Builder::new()
        .name("explorer-shell-target".to_owned())
        .spawn(move || {
            let _com = ComStaGuard::init();
            if let Err(err) = open_shell_target(&target, owner_hwnd) {
                tracing::warn!(?err, %target, "async open_shell_target failed");
            }
        });
}

/// Launches [`invoke_shell_item_verb`] asynchronously on a short-lived STA worker thread.
pub fn invoke_shell_item_verb_async(parsing_name: String, verb: String, owner_hwnd: Option<isize>) {
    let _ = thread::Builder::new()
        .name("explorer-shell-verb".to_owned())
        .spawn(move || {
            if let Err(err) = invoke_shell_item_verb(&parsing_name, &verb, owner_hwnd) {
                tracing::warn!(?err, %parsing_name, %verb, "async invoke_shell_item_verb failed");
            }
        });
}

/// Empties the Windows Recycle Bin silently without showing a legacy white Win32 dialog.
///
/// # Errors
///
/// Returns [`FsError::Win32`] if `SHEmptyRecycleBinW` fails.
pub fn empty_recycle_bin(owner_hwnd: Option<isize>) -> Result<(), FsError> {
    let hwnd = owner_hwnd.map(hwnd_from_isize);
    #[expect(
        unsafe_code,
        reason = "Emptying Windows Recycle Bin via SHEmptyRecycleBinW"
    )]
    // SAFETY: `hwnd` is an optional window handle and `PCWSTR::null()` targets all drives.
    unsafe {
        SHEmptyRecycleBinW(
            hwnd,
            PCWSTR::null(),
            SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND,
        )
    }
    .map_err(|err| FsError::Win32 {
        api: "SHEmptyRecycleBinW",
        code: win32_code_from_error(&err),
        path: None,
    })
}

/// Invokes a Windows Shell context-menu verb (such as `"undelete"` for Recycle Bin restore,
/// `"delete"`, or `"open"`) on a virtual Shell item identified by `parsing_name`.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `parsing_name` or `verb` is empty or contains NUL.
/// - Returns [`FsError::Win32`] if COM binding or `IContextMenu::InvokeCommand` fails.
pub fn invoke_shell_item_verb(
    parsing_name: &str,
    verb: &str,
    owner_hwnd: Option<isize>,
) -> Result<(), FsError> {
    if parsing_name.is_empty() || parsing_name.contains('\0') {
        return Err(FsError::InvalidPath(PathBuf::from(parsing_name)));
    }
    if verb.is_empty() || verb.contains('\0') {
        return Err(FsError::InvalidPath(PathBuf::from(verb)));
    }

    let _com = ComStaGuard::init()?;
    let mut wide_name: Vec<u16> = parsing_name.encode_utf16().collect();
    wide_name.push(0);

    #[expect(
        unsafe_code,
        reason = "Binding virtual Shell parsing name to IShellItem for verb invocation"
    )]
    // SAFETY: `wide_name` is NUL-terminated UTF-16 and STA COM is initialized.
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(wide_name.as_ptr()), None) }
        .map_err(|err| FsError::Win32 {
            api: "SHCreateItemFromParsingName",
            code: win32_code_from_error(&err),
            path: Some(PathBuf::from(parsing_name)),
        })?;

    #[expect(
        unsafe_code,
        reason = "Binding IContextMenu via BHID_SFUIObject to invoke a shell verb"
    )]
    // SAFETY: `item` is a valid `IShellItem` COM interface pointer.
    let menu: IContextMenu =
        unsafe { item.BindToHandler(None, &BHID_SFUIObject) }.map_err(|err| FsError::Win32 {
            api: "IShellItem::BindToHandler(IContextMenu)",
            code: win32_code_from_error(&err),
            path: Some(PathBuf::from(parsing_name)),
        })?;

    let verb_cstr =
        std::ffi::CString::new(verb).map_err(|_| FsError::InvalidPath(PathBuf::from(verb)))?;
    let mut verb_wide: Vec<u16> = verb.encode_utf16().collect();
    verb_wide.push(0);

    let cb_size = u32::try_from(std::mem::size_of::<CMINVOKECOMMANDINFOEX>()).unwrap_or(0);
    let info = CMINVOKECOMMANDINFOEX {
        cbSize: cb_size,
        fMask: SEE_MASK_UNICODE | CMF_DEFAULTONLY,
        hwnd: owner_hwnd.map_or(HWND::default(), hwnd_from_isize),
        lpVerb: PCSTR(verb_cstr.as_ptr().cast::<u8>()),
        lpVerbW: PCWSTR(verb_wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    #[expect(
        unsafe_code,
        reason = "Invoking shell verb via IContextMenu::InvokeCommand"
    )]
    // SAFETY: `menu` is valid and `info` points to stack-owned C/UTF-16 verb strings alive for the call.
    unsafe { menu.InvokeCommand((&raw const info).cast::<CMINVOKECOMMANDINFO>()) }.map_err(|err| {
        FsError::Win32 {
            api: "IContextMenu::InvokeCommand",
            code: win32_code_from_error(&err),
            path: Some(PathBuf::from(parsing_name)),
        }
    })
}

/// Updates the Windows `FILE_ATTRIBUTE_READONLY` and `FILE_ATTRIBUTE_HIDDEN` attributes on `path`
/// while preserving all other existing Win32 file attributes.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if `GetFileAttributesW` or `SetFileAttributesW` fails.
pub fn set_file_read_only_hidden(
    path: &Path,
    read_only: bool,
    hidden: bool,
) -> Result<(), FsError> {
    validate_win32_path(path)?;
    let wide = to_extended_win32_path(path);

    #[expect(
        unsafe_code,
        reason = "Reading existing Win32 file attributes via GetFileAttributesW"
    )]
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer produced by `to_extended_win32_path`.
    let current = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if current == INVALID_FILE_ATTRIBUTES {
        return Err(FsError::Win32 {
            api: "GetFileAttributesW",
            code: 0,
            path: Some(path.to_path_buf()),
        });
    }

    let mut next = current;
    if read_only {
        next |= FILE_ATTRIBUTE_READONLY.0;
    } else {
        next &= !FILE_ATTRIBUTE_READONLY.0;
    }
    if hidden {
        next |= FILE_ATTRIBUTE_HIDDEN.0;
    } else {
        next &= !FILE_ATTRIBUTE_HIDDEN.0;
    }

    #[expect(
        unsafe_code,
        reason = "Updating Win32 Read-Only and Hidden attributes via SetFileAttributesW"
    )]
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer alive for the call duration.
    unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_FLAGS_AND_ATTRIBUTES(next)) }.map_err(
        |err| FsError::Win32 {
            api: "SetFileAttributesW",
            code: win32_code_from_error(&err),
            path: Some(path.to_path_buf()),
        },
    )
}

/// Unpins `path` from Windows Quick Access using the native `IContextMenu` `"unpinfromhome"` verb.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if COM or `IContextMenu` fails.
pub fn unpin_from_windows_quick_access(path: &Path) -> Result<(), FsError> {
    crate::fast_ops::unpin_from_windows_quick_access_native(path)
}

/// Returns the current Windows local timezone offset from UTC in seconds (for example `+10800`
/// for UTC+3 Istanbul), accounting for active Daylight Saving Time rules via
/// `FileTimeToLocalFileTime`.
#[must_use]
pub fn local_utc_offset_secs() -> i64 {
    const UNIX_TO_FILETIME_SECS: u64 = 11_644_473_600;
    const TICKS_PER_SEC: u64 = 10_000_000;

    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let utc_ticks = now_unix
        .saturating_add(UNIX_TO_FILETIME_SECS)
        .saturating_mul(TICKS_PER_SEC);
    let utc_ft = FILETIME {
        dwLowDateTime: (utc_ticks & 0xFFFF_FFFF) as u32,
        dwHighDateTime: (utc_ticks >> 32) as u32,
    };
    let mut local_ft = FILETIME::default();

    #[expect(
        unsafe_code,
        reason = "Querying current local timezone offset via Win32 FileTimeToLocalFileTime"
    )]
    // SAFETY: Both `utc_ft` and `local_ft` are valid stack-allocated `FILETIME` structs.
    let ok = unsafe { FileTimeToLocalFileTime(&raw const utc_ft, &raw mut local_ft) }.is_ok();
    if !ok {
        return 0;
    }

    let local_ticks =
        (u64::from(local_ft.dwHighDateTime) << 32) | u64::from(local_ft.dwLowDateTime);
    let diff_ticks = local_ticks
        .cast_signed()
        .wrapping_sub(utc_ticks.cast_signed());
    diff_ticks / 10_000_000
}

/// Opens the system Windows Recycle Bin window via `ShellExecuteExW` (`"open"` on
/// `"shell:RecycleBinFolder"`).
///
/// # COM Threading Requirement
///
/// Callers must invoke this function from a thread initialized in a single-threaded COM apartment
/// (STA, for example via `CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)`
/// or on the GPUI/Win32 UI thread), as required by Windows Shell for `ShellExecuteExW`.
///
/// # Errors
///
/// - Returns [`FsError::Win32`] if `ShellExecuteExW` fails.
pub fn open_system_recycle_bin() -> Result<(), FsError> {
    let cb_size = shell_execute_info_size()?;
    let mut info = SHELLEXECUTEINFOW {
        cbSize: cb_size,
        fMask: 0,
        lpVerb: w!("open"),
        lpFile: w!("shell:RecycleBinFolder"),
        nShow: SW_SHOWNORMAL.0,
        ..SHELLEXECUTEINFOW::default()
    };

    #[expect(
        unsafe_code,
        reason = "Opening the system Recycle Bin shell folder via ShellExecuteExW"
    )]
    // SAFETY: `info` is stack-allocated with valid `cbSize`, and both `lpVerb` and `lpFile` point
    // to static NUL-terminated UTF-16 literals.
    unsafe { ShellExecuteExW(&raw mut info) }.map_err(|err| FsError::Win32 {
        api: "ShellExecuteExW",
        code: win32_code_from_error(&err),
        path: None,
    })
}

struct TempFileGuard {
    path: PathBuf,
    file: Option<File>,
    armed: bool,
}

impl TempFileGuard {
    const fn new(path: PathBuf, file: File) -> Self {
        Self {
            path,
            file: Some(file),
            armed: true,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn file_mut(&mut self) -> Option<&mut File> {
        self.file.as_mut()
    }

    fn close_file(&mut self) {
        self.file.take();
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        // Always close the file handle BEFORE unlinking `self.path` so filesystems without
        // delete-while-open semantics (FAT32/exFAT/SMB) do not fail with `ERROR_SHARING_VIOLATION`.
        self.file.take();
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_unique_sibling_temp(parent_dir: &Path) -> Result<TempFileGuard, FsError> {
    let parent_fs = extended_path_buf(parent_dir);
    let pid = std::process::id();

    for _ in 0..MAX_TEMP_ATTEMPTS {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent_fs.join(format!(".explorerrs-tmp-{pid}-{seq:x}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok(TempFileGuard::new(candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(FsError::Io {
                    path: parent_dir.to_path_buf(),
                    source,
                });
            }
        }
    }

    Err(FsError::Io {
        path: parent_dir.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "unable to allocate unique temporary sibling file",
        ),
    })
}

fn execute_shell_op(op: &ShellOpKind, owner_hwnd: Option<isize>) -> Result<(), FsError> {
    if !validate_shell_op(op)? {
        return Ok(());
    }

    #[expect(
        unsafe_code,
        reason = "Instantiating COM IFileOperation on the STA worker thread"
    )]
    // SAFETY: The calling thread has initialized STA COM via `ComStaGuard::init`.
    let file_op: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }
        .map_err(|err| FsError::Win32 {
            api: "CoCreateInstance",
            code: win32_code_from_error(&err),
            path: None,
        })?;

    let flags = match op {
        ShellOpKind::Recycle { .. } => {
            FOFX_SHOWELEVATIONPROMPT
                | FOF_ALLOWUNDO
                | FOFX_RECYCLEONDELETE
                | FOF_WANTNUKEWARNING
                | FOF_NOCONFIRMATION
                | FOF_SILENT
                | FOF_NOERRORUI
        }
        ShellOpKind::DeletePermanent { .. } => {
            FOFX_SHOWELEVATIONPROMPT | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI
        }
        ShellOpKind::Copy { .. } | ShellOpKind::Move { .. } | ShellOpKind::Rename { .. } => {
            FOFX_SHOWELEVATIONPROMPT
        }
    };

    #[expect(
        unsafe_code,
        reason = "Configuring Win32 IFileOperation flags on the STA worker thread"
    )]
    // SAFETY: `file_op` is a valid STA-bound COM interface pointer.
    unsafe { file_op.SetOperationFlags(flags) }.map_err(|err| FsError::Win32 {
        api: "IFileOperation::SetOperationFlags",
        code: win32_code_from_error(&err),
        path: None,
    })?;

    if let Some(hwnd) = owner_hwnd.filter(|&raw| raw != 0) {
        #[expect(
            unsafe_code,
            reason = "Binding optional owner HWND to IFileOperation dialogs"
        )]
        // SAFETY: `file_op` is valid on this STA thread and `hwnd` is a non-zero opaque Win32 handle.
        unsafe { file_op.SetOwnerWindow(hwnd_from_isize(hwnd)) }.map_err(|err| FsError::Win32 {
            api: "IFileOperation::SetOwnerWindow",
            code: win32_code_from_error(&err),
            path: None,
        })?;
    }

    queue_shell_items(&file_op, op)?;

    #[expect(
        unsafe_code,
        reason = "Executing queued IFileOperation shell tasks on the STA worker thread"
    )]
    // SAFETY: `file_op` and all queued `IShellItem` arguments are valid COM interfaces.
    let perform_result = unsafe { file_op.PerformOperations() };

    #[expect(
        unsafe_code,
        reason = "Checking whether the user aborted any IFileOperation action"
    )]
    // SAFETY: `file_op` remains a valid COM interface after `PerformOperations`, even when
    // `PerformOperations` returned a failure HRESULT due to user cancellation.
    let aborted_result =
        unsafe { file_op.GetAnyOperationsAborted() }.map(windows::core::BOOL::as_bool);

    classify_perform_operations_result(perform_result, aborted_result)
}

fn classify_perform_operations_result(
    perform_result: windows::core::Result<()>,
    aborted_result: windows::core::Result<bool>,
) -> Result<(), FsError> {
    match (perform_result, aborted_result) {
        (_, Ok(true)) => Err(FsError::Cancelled),
        (Err(err), _) if is_shell_cancelled_error(&err) => Err(FsError::Cancelled),
        (Err(err), _) => Err(FsError::Win32 {
            api: "IFileOperation::PerformOperations",
            code: win32_code_from_error(&err),
            path: None,
        }),
        (Ok(()), Ok(false)) => Ok(()),
        (Ok(()), Err(err)) => Err(FsError::Win32 {
            api: "IFileOperation::GetAnyOperationsAborted",
            code: win32_code_from_error(&err),
            path: None,
        }),
    }
}

fn is_shell_cancelled_error(err: &windows::core::Error) -> bool {
    err.code() == COPYENGINE_E_USER_CANCELLED
        || WIN32_ERROR::from_error(err) == Some(ERROR_CANCELLED)
}

fn queue_shell_items(file_op: &IFileOperation, op: &ShellOpKind) -> Result<(), FsError> {
    match op {
        ShellOpKind::Copy { srcs, dst_dir } => {
            let dst_item = create_shell_item(dst_dir)?;
            for src in srcs {
                let src_item = create_shell_item(src)?;
                #[expect(
                    unsafe_code,
                    reason = "Queuing IFileOperation::CopyItem for a validated source and destination"
                )]
                // SAFETY: `file_op`, `src_item`, and `dst_item` are valid STA COM interfaces.
                unsafe { file_op.CopyItem(&src_item, &dst_item, PCWSTR::null(), None) }.map_err(
                    |err| FsError::Win32 {
                        api: "IFileOperation::CopyItem",
                        code: win32_code_from_error(&err),
                        path: Some(src.clone()),
                    },
                )?;
            }
        }
        ShellOpKind::Move { srcs, dst_dir } => {
            let dst_item = create_shell_item(dst_dir)?;
            for src in srcs {
                let src_item = create_shell_item(src)?;
                #[expect(
                    unsafe_code,
                    reason = "Queuing IFileOperation::MoveItem for a validated source and destination"
                )]
                // SAFETY: `file_op`, `src_item`, and `dst_item` are valid STA COM interfaces.
                unsafe { file_op.MoveItem(&src_item, &dst_item, PCWSTR::null(), None) }.map_err(
                    |err| FsError::Win32 {
                        api: "IFileOperation::MoveItem",
                        code: win32_code_from_error(&err),
                        path: Some(src.clone()),
                    },
                )?;
            }
        }
        ShellOpKind::Recycle { paths } | ShellOpKind::DeletePermanent { paths } => {
            for path in paths {
                let item = create_shell_item(path)?;
                #[expect(
                    unsafe_code,
                    reason = "Queuing IFileOperation::DeleteItem for a validated path"
                )]
                // SAFETY: `file_op` and `item` are valid STA COM interfaces.
                unsafe { file_op.DeleteItem(&item, None) }.map_err(|err| FsError::Win32 {
                    api: "IFileOperation::DeleteItem",
                    code: win32_code_from_error(&err),
                    path: Some(path.clone()),
                })?;
            }
        }
        ShellOpKind::Rename { src, new_name } => {
            let item = create_shell_item(src)?;
            let mut new_name_wide: Vec<u16> = new_name.encode_utf16().collect();
            new_name_wide.push(0);
            #[expect(
                unsafe_code,
                reason = "Queuing IFileOperation::RenameItem for a validated source and leaf name"
            )]
            // SAFETY: `file_op` and `item` are valid STA COM interfaces and `new_name_wide` is a
            // NUL-terminated UTF-16 string alive for the duration of the call.
            unsafe { file_op.RenameItem(&item, PCWSTR(new_name_wide.as_ptr()), None) }.map_err(
                |err| FsError::Win32 {
                    api: "IFileOperation::RenameItem",
                    code: win32_code_from_error(&err),
                    path: Some(src.clone()),
                },
            )?;
        }
    }
    Ok(())
}

fn create_shell_item(path: &Path) -> Result<IShellItem, FsError> {
    let wide = to_shell_wide_path(path)?;
    #[expect(
        unsafe_code,
        reason = "Creating COM IShellItem from an absolute UTF-16 path via SHCreateItemFromParsingName"
    )]
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 string and STA COM is initialized.
    unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.map_err(|err| {
        FsError::Win32 {
            api: "SHCreateItemFromParsingName",
            code: win32_code_from_error(&err),
            path: Some(path.to_path_buf()),
        }
    })
}

fn validate_shell_op(op: &ShellOpKind) -> Result<bool, FsError> {
    match op {
        ShellOpKind::Copy { srcs, dst_dir } | ShellOpKind::Move { srcs, dst_dir } => {
            validate_win32_path(dst_dir)?;
            for src in srcs {
                validate_win32_path(src)?;
            }
            Ok(!srcs.is_empty())
        }
        ShellOpKind::Recycle { paths } | ShellOpKind::DeletePermanent { paths } => {
            for path in paths {
                validate_win32_path(path)?;
            }
            Ok(!paths.is_empty())
        }
        ShellOpKind::Rename { src, new_name } => {
            validate_win32_path(src)?;
            if new_name.is_empty()
                || new_name == "."
                || new_name == ".."
                || new_name.contains(['\0', '/', '\\'])
            {
                return Err(FsError::InvalidPath(PathBuf::from(new_name)));
            }
            Ok(true)
        }
    }
}

fn validate_win32_path(path: &Path) -> Result<(), FsError> {
    if path.as_os_str().is_empty() || path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(FsError::InvalidPath(path.to_path_buf()));
    }
    Ok(())
}

fn extended_path_buf(path: &Path) -> PathBuf {
    let wide = to_extended_win32_path(path);
    let trimmed = wide.strip_suffix(&[0]).unwrap_or(&wide);
    PathBuf::from(OsString::from_wide(trimmed))
}

/// Converts `path` into an absolute NUL-terminated UTF-16 path suitable for Windows Shell APIs
/// (`SHCreateItemFromParsingName` and `ShellExecuteExW`), stripping `\\?\` when under `MAX_PATH`
/// because Shell parsing rejects verbatim prefixes for ordinary short paths.
pub(crate) fn to_shell_wide_path(path: &Path) -> Result<Vec<u16>, FsError> {
    validate_win32_path(path)?;

    let abs = std::path::absolute(path).map_err(|source| FsError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut wide: Vec<u16> = abs
        .as_os_str()
        .encode_wide()
        .map(|u| {
            if u == u16::from(b'/') {
                u16::from(b'\\')
            } else {
                u
            }
        })
        .collect();

    let verbatim = [
        u16::from(b'\\'),
        u16::from(b'\\'),
        u16::from(b'?'),
        u16::from(b'\\'),
    ];

    if let Some(after_verbatim) = wide.strip_prefix(&verbatim) {
        if let Some(unc_tail) = strip_unc_tag(after_verbatim)
            && unc_tail.len() + 2 < MAX_WIN32_LEGACY_PATH_UNITS
        {
            let mut standard = Vec::with_capacity(unc_tail.len() + 3);
            standard.push(u16::from(b'\\'));
            standard.push(u16::from(b'\\'));
            standard.extend_from_slice(unc_tail);
            standard.push(0);
            return Ok(standard);
        }

        if after_verbatim.len() >= 3
            && after_verbatim[1] == u16::from(b':')
            && after_verbatim.len() < MAX_WIN32_LEGACY_PATH_UNITS
        {
            let mut standard = Vec::with_capacity(after_verbatim.len() + 1);
            standard.extend_from_slice(after_verbatim);
            standard.push(0);
            return Ok(standard);
        }
    }

    wide.push(0);
    Ok(wide)
}

fn strip_unc_tag(slice: &[u16]) -> Option<&[u16]> {
    let [u, n, c, sep, rest @ ..] = slice else {
        return None;
    };
    if (*u == u16::from(b'U') || *u == u16::from(b'u'))
        && (*n == u16::from(b'N') || *n == u16::from(b'n'))
        && (*c == u16::from(b'C') || *c == u16::from(b'c'))
        && *sep == u16::from(b'\\')
    {
        Some(rest)
    } else {
        None
    }
}

fn shell_execute_info_size() -> Result<u32, FsError> {
    u32::try_from(std::mem::size_of::<SHELLEXECUTEINFOW>()).map_err(|_| FsError::Win32 {
        api: "ShellExecuteExW",
        code: 0,
        path: None,
    })
}

fn hwnd_from_isize(raw: isize) -> HWND {
    HWND(std::ptr::without_provenance_mut::<c_void>(
        raw.cast_unsigned(),
    ))
}

fn win32_code_from_error(err: &windows::core::Error) -> u32 {
    WIN32_ERROR::from_error(err).map_or_else(|| err.code().0.cast_unsigned(), |code| code.0)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;
    use windows::Win32::Foundation::{E_ACCESSDENIED, ERROR_CANCELLED};
    use windows::Win32::UI::Shell::COPYENGINE_E_USER_CANCELLED;

    use super::{
        ShellOpKind, ShellOpWorker, TempFileGuard, classify_perform_operations_result,
        move_cross_volume_safe, move_same_volume_atomic, replace_file_atomic,
        system_ui_language_id, to_shell_wide_path, validate_shell_op,
    };
    use crate::FsError;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn shell_op_worker_is_send_and_sync() {
        assert_send_sync::<ShellOpWorker>();
    }

    #[test]
    fn atomic_move_helpers_reject_empty_and_nul_paths() {
        assert!(matches!(
            move_same_volume_atomic(Path::new(""), Path::new(r"C:\dst.txt")),
            Err(FsError::InvalidPath(_))
        ));
        assert!(matches!(
            move_same_volume_atomic(Path::new("a\0b"), Path::new(r"C:\dst.txt")),
            Err(FsError::InvalidPath(_))
        ));
        assert!(matches!(
            replace_file_atomic(Path::new(r"C:\tmp"), Path::new("")),
            Err(FsError::InvalidPath(_))
        ));
        assert!(matches!(
            move_cross_volume_safe(Path::new(r"C:\src.txt"), Path::new(r"C:\")),
            Err(FsError::InvalidPath(_))
        ));
    }

    #[test]
    fn move_cross_volume_safe_rejects_directories_without_leaving_temp_files() {
        let tmp = TempDir::new().unwrap();
        let src_dir = tmp.path().join("folder");
        fs::create_dir(&src_dir).unwrap();
        let dst = tmp.path().join("moved_folder");

        let err = move_cross_volume_safe(&src_dir, &dst).unwrap_err();
        assert!(matches!(
            err,
            FsError::Io { ref source, .. } if source.kind() == io::ErrorKind::InvalidInput
        ));
        assert!(src_dir.is_dir());
        assert!(!dst.exists());

        let entries: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["folder".to_owned()]);
    }

    #[test]
    fn validate_shell_op_rejects_bad_rename_names_and_empty_paths() {
        for bad in ["", ".", "..", "a/b", r"a\b", "bad\0name"] {
            let res = validate_shell_op(&ShellOpKind::Rename {
                src: PathBuf::from(r"C:\file.txt"),
                new_name: bad.to_owned(),
            });
            assert!(
                matches!(res, Err(FsError::InvalidPath(_))),
                "expected InvalidPath for rename target `{bad}`, got {res:?}"
            );
        }

        assert!(
            !validate_shell_op(&ShellOpKind::Move {
                srcs: Vec::new(),
                dst_dir: PathBuf::from(r"C:\"),
            })
            .unwrap()
        );
    }

    #[test]
    fn to_shell_wide_path_strips_short_verbatim_prefix() {
        let wide = to_shell_wide_path(Path::new(r"\\?\C:\Users\Demo\file.txt")).unwrap();
        assert_eq!(wide.last().copied(), Some(0));
        assert_eq!(
            String::from_utf16_lossy(&wide[..wide.len() - 1]),
            r"C:\Users\Demo\file.txt"
        );

        let unc = to_shell_wide_path(Path::new(r"\\?\UNC\server\share\doc.txt")).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&unc[..unc.len() - 1]),
            r"\\server\share\doc.txt"
        );
    }

    #[test]
    fn system_ui_language_id_is_valid_nonzero_langid() {
        assert_ne!(system_ui_language_id(), 0);
    }

    #[test]
    fn classify_perform_operations_maps_user_cancellations_and_preserves_other_errors() {
        let user_cancelled = Err(windows::core::Error::from_hresult(
            COPYENGINE_E_USER_CANCELLED,
        ));
        let win32_cancelled = Err(windows::core::Error::from_hresult(
            ERROR_CANCELLED.to_hresult(),
        ));
        let access_denied = Err(windows::core::Error::from_hresult(E_ACCESSDENIED));

        // COPYENGINE_E_USER_CANCELLED (0x80270000) maps to Cancelled regardless of aborted flag.
        assert!(matches!(
            classify_perform_operations_result(user_cancelled.clone(), Ok(false)),
            Err(FsError::Cancelled)
        ));
        assert!(matches!(
            classify_perform_operations_result(user_cancelled, Ok(true)),
            Err(FsError::Cancelled)
        ));

        // HRESULT_FROM_WIN32(ERROR_CANCELLED) (0x800704C7 / 1223) maps to Cancelled.
        assert!(matches!(
            classify_perform_operations_result(win32_cancelled.clone(), Ok(false)),
            Err(FsError::Cancelled)
        ));
        assert!(matches!(
            classify_perform_operations_result(
                win32_cancelled,
                access_denied.clone().map(|()| false)
            ),
            Err(FsError::Cancelled)
        ));

        // GetAnyOperationsAborted() == TRUE maps to Cancelled even if PerformOperations returned
        // S_OK or a non-cancelled HRESULT.
        assert!(matches!(
            classify_perform_operations_result(Ok(()), Ok(true)),
            Err(FsError::Cancelled)
        ));
        assert!(matches!(
            classify_perform_operations_result(access_denied.clone(), Ok(true)),
            Err(FsError::Cancelled)
        ));

        // Non-cancellation PerformOperations failures map to FsError::Win32.
        assert!(matches!(
            classify_perform_operations_result(access_denied.clone(), Ok(false)),
            Err(FsError::Win32 {
                api: "IFileOperation::PerformOperations",
                code: 5,
                path: None,
            })
        ));

        // Succeeding PerformOperations with failing GetAnyOperationsAborted surfaces Win32 error.
        assert!(matches!(
            classify_perform_operations_result(Ok(()), access_denied.map(|()| false)),
            Err(FsError::Win32 {
                api: "IFileOperation::GetAnyOperationsAborted",
                code: 5,
                path: None,
            })
        ));

        // Clean success with aborted == false returns Ok(()).
        classify_perform_operations_result(Ok(()), Ok(false)).unwrap();
    }

    #[test]
    fn temp_file_guard_closes_exclusive_handle_before_unlinking_on_drop() {
        let tmp = TempDir::new().unwrap();
        let exclusive_path = tmp.path().join(".explorerrs-tmp-exclusive-test");

        // Opening with `share_mode(0)` forbids `FILE_SHARE_DELETE` even on NTFS, reproducing
        // FAT32/exFAT/SMB behavior where unlinking an open handle fails with sharing violation.
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&exclusive_path)
            .unwrap();

        let guard = TempFileGuard::new(exclusive_path.clone(), file);

        // Sanity check: while the guard still holds the exclusive handle open, unlinking fails.
        assert!(
            fs::remove_file(&exclusive_path).is_err(),
            "expected OS to reject unlinking while share_mode(0) handle is open"
        );

        // Dropping the guard must close the handle first, then successfully unlink the file.
        drop(guard);
        assert!(
            !exclusive_path.exists(),
            "TempFileGuard must close the file handle before unlinking so the temp file does not leak"
        );

        // Disarmed guard must close its handle on drop while preserving the file on disk.
        let kept_path = tmp.path().join(".explorerrs-tmp-disarmed-test");
        let kept_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&kept_path)
            .unwrap();
        let mut kept_guard = TempFileGuard::new(kept_path.clone(), kept_file);
        kept_guard.disarm();
        drop(kept_guard);
        assert!(kept_path.exists());
        // If the handle were still leaked, removing `kept_path` would fail with sharing violation.
        fs::remove_file(&kept_path).unwrap();
    }

    #[test]
    fn temp_file_guard_cleans_up_exclusive_file_when_copy_fails_early() {
        struct FailingReader;
        impl io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("simulated mid-copy I/O failure"))
            }
        }

        let tmp = TempDir::new().unwrap();
        let temp_path = tmp.path().join(".explorerrs-tmp-copy-fail");
        let run_copy = || -> io::Result<()> {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(&temp_path)?;
            let mut guard = TempFileGuard::new(temp_path.clone(), file);
            let mut reader = FailingReader;
            if let Some(writer) = guard.file_mut() {
                io::copy(&mut reader, writer)?;
            }
            guard.disarm();
            Ok(())
        };

        assert!(run_copy().is_err());
        assert!(
            !temp_path.exists(),
            "exclusive temp file leaked after mid-copy error"
        );
    }
}
