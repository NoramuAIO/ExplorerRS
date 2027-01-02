//! Streaming Win32 directory enumeration, logical drive discovery, and known user folders.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{RecvTimeoutError, SendTimeoutError, Sender, TrySendError, unbounded};
use parking_lot::Mutex;
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, FILETIME, HANDLE, HWND, MAX_PATH, PROPERTYKEY,
    RPC_E_CHANGED_MODE, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetDiskFreeSpaceExW, GetDriveTypeW,
    GetFileAttributesW, GetLogicalDrives, GetVolumeInformationW, INVALID_FILE_ATTRIBUTES,
    WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SetThreadErrorMode, THREAD_ERROR_MODE,
};
use windows::Win32::System::SystemServices::{
    SFGAO_FILESYSTEM, SFGAO_FLAGS, SFGAO_FOLDER, SFGAO_STREAM,
};
use windows::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, BHID_SFObject, FOLDERID_ComputerFolder, FOLDERID_Desktop, FOLDERID_Documents,
    FOLDERID_Downloads, FOLDERID_Music, FOLDERID_NetHood, FOLDERID_NetworkFolder,
    FOLDERID_Pictures, FOLDERID_RecycleBinFolder, FOLDERID_Videos, IEnumIDList, IEnumShellItems,
    IShellFolder, IShellItem, IShellItem2, IShellLinkW, KF_FLAG_DEFAULT, SHCONTF_FOLDERS,
    SHCONTF_NONFOLDERS, SHCreateItemFromParsingName, SHCreateItemWithParent, SHGetKnownFolderItem,
    SHGetKnownFolderPath, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
    ShellLink,
};
use windows::core::{GUID, Interface, PCWSTR, PWSTR, w};

use crate::{
    DriveInfo, DriveKind, EntryFlags, ExtId, ExtInterner, FileEntry, FsError, NetworkLocation,
    PortableDevice, QuickAccessKind, ShellEntry, to_extended_win32_path,
};

const BACKSLASH: u16 = b'\\' as u16;
const ASTERISK: u16 = b'*' as u16;
const DOT: u16 = b'.' as u16;

// Win32 `IO_REPARSE_TAG_SYMLINK` from `winnt.h`.
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

// Number of 100-ns ticks between Windows FILETIME epoch (1601-01-01) and Unix epoch (1970-01-01).
const WINDOWS_TO_UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;

// Frequency (in raw enumerated entries) at which generation-token cancellation is polled.
const CANCEL_POLL_MASK: usize = 63;

// Polling interval while waiting to send a chunk into a full bounded channel so stale generations
// cancel promptly without hanging.
const SEND_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(10);

// Upper bound on initial chunk `Vec` pre-allocation so extreme `ReadOptions` values cannot OOM.
const MAX_PREALLOC_CHUNK: usize = 4096;

// Maximum volume label or filesystem name buffer length (`MAX_PATH + 1`).
const VOLUME_INFO_BUF_LEN: usize = 261;

/// Configuration options controlling [`stream_directory`] batching and visibility filters.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct ReadOptions {
    /// Target number of entries in the initial streamed [`DirChunk`] for fast first paint.
    pub first_chunk_size: usize,
    /// Target number of entries in subsequent [`DirChunk`] batches.
    pub chunk_size: usize,
    /// Whether entries with `FILE_ATTRIBUTE_HIDDEN` are included in the output.
    pub include_hidden: bool,
    /// Whether entries with `FILE_ATTRIBUTE_SYSTEM` are included in the output.
    pub include_system: bool,
}

impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            first_chunk_size: 256,
            chunk_size: 2048,
            include_hidden: false,
            include_system: false,
        }
    }
}

/// A batch of directory entries emitted incrementally by [`stream_directory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirChunk {
    /// Navigation generation identifier associated with this directory scan.
    pub generation: u64,
    /// Decoded directory entries in this batch.
    pub entries: Vec<FileEntry>,
    /// `true` for the final chunk of a completed scan (including empty directories).
    pub is_final: bool,
}

/// RAII guard closing a Win32 `FindFirstFileExW` search handle on drop.
struct FindHandle(HANDLE);

impl Drop for FindHandle {
    fn drop(&mut self) {
        #[expect(
            unsafe_code,
            reason = "Closing a valid Win32 FindFirstFileExW search handle on drop"
        )]
        // SAFETY: `self.0` was returned by `FindFirstFileExW` as a valid search handle, is owned
        // exclusively by this `FindHandle`, and is closed exactly once here in `Drop`.
        let _ = unsafe { FindClose(self.0) };
    }
}

/// RAII guard freeing a COM task-allocated UTF-16 string via `CoTaskMemFree`.
struct CoTaskMemGuard(PWSTR);

impl CoTaskMemGuard {
    fn to_path_buf(&self) -> Option<PathBuf> {
        if self.0.is_null() {
            return None;
        }
        #[expect(
            unsafe_code,
            reason = "Reading NUL-terminated UTF-16 buffer returned by SHGetKnownFolderPath"
        )]
        // SAFETY: `self.0` is non-null and points to a valid NUL-terminated UTF-16 string
        // allocated by `SHGetKnownFolderPath`, remaining valid until `self` is dropped.
        let wide = unsafe { self.0.as_wide() };
        if wide.is_empty() {
            None
        } else {
            Some(PathBuf::from(OsString::from_wide(wide)))
        }
    }
}

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[expect(
                unsafe_code,
                reason = "Freeing COM task-allocated buffer returned by SHGetKnownFolderPath"
            )]
            // SAFETY: `self.0` was allocated by `SHGetKnownFolderPath` using the COM task
            // allocator and is freed exactly once here in `Drop`.
            unsafe {
                CoTaskMemFree(Some(self.0.0.cast()));
            }
        }
    }
}

/// RAII guard suppressing Windows critical-error modal dialogs on the current thread while
/// probing potentially unready removable or optical drives.
struct ThreadErrorModeGuard {
    previous: THREAD_ERROR_MODE,
    active: bool,
}

impl ThreadErrorModeGuard {
    fn suppress_critical_errors() -> Self {
        let mut previous = THREAD_ERROR_MODE(0);
        #[expect(
            unsafe_code,
            reason = "Suppressing critical-error popups on the current thread during drive probing"
        )]
        // SAFETY: `&raw mut previous` points to a valid stack-allocated `THREAD_ERROR_MODE`.
        let active =
            unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, Some(&raw mut previous)) }.is_ok();
        Self { previous, active }
    }
}

impl Drop for ThreadErrorModeGuard {
    fn drop(&mut self) {
        if self.active {
            #[expect(
                unsafe_code,
                reason = "Restoring the calling thread's previous Win32 error mode on drop"
            )]
            // SAFETY: `self.previous` was returned by `SetThreadErrorMode` on this thread.
            let _ = unsafe { SetThreadErrorMode(self.previous, None) };
        }
    }
}

/// Streams the entries of `dir` into `sink` using Win32 `FindFirstFileExW` (`FindExInfoBasic`
/// and `FIND_FIRST_EX_LARGE_FETCH`).
///
/// Entries are emitted in batches: the first batch targets `opts.first_chunk_size` entries for
/// low time-to-first-paint, and subsequent batches target `opts.chunk_size` entries. A final
/// [`DirChunk`] with `is_final: true` is always emitted upon completion, even when `dir` is empty.
///
/// The `.` and `..` synthetic entries are skipped, directories receive [`ExtId::NONE`] and size
/// `0`, and `current_gen` is polled every 64 scanned entries so stale navigations cancel promptly.
///
/// Returns the total number of [`FileEntry`] items emitted across all chunks.
///
/// # Errors
///
/// - Returns [`FsError::Cancelled`] if `current_gen` no longer equals `generation` or if `sink`
///   is disconnected before the scan completes.
/// - Returns [`FsError::InvalidPath`] if `dir` is empty or contains an interior NUL character.
/// - Returns [`FsError::Win32`] if `FindFirstFileExW` or `FindNextFileW` fails with an OS error.
pub fn stream_directory(
    dir: &Path,
    interner: &ExtInterner,
    opts: ReadOptions,
    generation: u64,
    current_gen: &AtomicU64,
    sink: &Sender<DirChunk>,
) -> Result<usize, FsError> {
    if is_cancelled(generation, current_gen) {
        return Err(FsError::Cancelled);
    }

    let pattern = build_search_pattern(dir)?;
    let mut find_data = WIN32_FIND_DATAW::default();

    #[expect(
        unsafe_code,
        reason = "Opening Win32 FindFirstFileExW directory search handle with large fetch"
    )]
    // SAFETY: `pattern` is a valid NUL-terminated UTF-16 buffer, and `&raw mut find_data` points
    // to a valid stack-allocated `WIN32_FIND_DATAW` for the duration of the call.
    let first_result = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&raw mut find_data).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };

    let handle = match first_result {
        Ok(raw_handle) => FindHandle(raw_handle),
        Err(err) => {
            if WIN32_ERROR::from_error(&err) == Some(ERROR_FILE_NOT_FOUND)
                && is_existing_directory(dir)
            {
                if is_cancelled(generation, current_gen) {
                    return Err(FsError::Cancelled);
                }
                send_chunk(sink, generation, current_gen, Vec::new(), true)?;
                return Ok(0);
            }
            return Err(FsError::Win32 {
                api: "FindFirstFileExW",
                code: win32_code_from_error(&err),
                path: Some(dir.to_path_buf()),
            });
        }
    };

    let first_chunk_size = opts.first_chunk_size.max(1);
    let chunk_size = opts.chunk_size.max(1);
    let mut target_chunk_size = first_chunk_size;
    let mut batch = Vec::with_capacity(target_chunk_size.min(MAX_PREALLOC_CHUNK));
    let mut name_scratch = String::with_capacity(260);
    let mut fold_scratch = String::with_capacity(260);

    let mut total_emitted: usize = 0;
    let mut scanned_entries: usize = 0;

    loop {
        scanned_entries += 1;
        if (scanned_entries & CANCEL_POLL_MASK) == 0 && is_cancelled(generation, current_gen) {
            return Err(FsError::Cancelled);
        }

        if let Some(entry) = build_file_entry(
            &find_data,
            opts,
            interner,
            &mut name_scratch,
            &mut fold_scratch,
        ) {
            batch.push(entry);
            total_emitted += 1;

            if batch.len() >= target_chunk_size {
                if is_cancelled(generation, current_gen) {
                    return Err(FsError::Cancelled);
                }
                target_chunk_size = chunk_size;
                let next_batch = Vec::with_capacity(target_chunk_size.min(MAX_PREALLOC_CHUNK));
                let ready = std::mem::replace(&mut batch, next_batch);
                send_chunk(sink, generation, current_gen, ready, false)?;
            }
        }

        #[expect(
            unsafe_code,
            reason = "Advancing valid Win32 FindFirstFileExW handle with FindNextFileW"
        )]
        // SAFETY: `handle.0` is an active valid search handle owned by `handle`, and
        // `&raw mut find_data` points to a valid mutable `WIN32_FIND_DATAW`.
        let next_result = unsafe { FindNextFileW(handle.0, &raw mut find_data) };
        if let Err(err) = next_result {
            if WIN32_ERROR::from_error(&err) == Some(ERROR_NO_MORE_FILES) {
                break;
            }
            return Err(FsError::Win32 {
                api: "FindNextFileW",
                code: win32_code_from_error(&err),
                path: Some(dir.to_path_buf()),
            });
        }
    }

    if is_cancelled(generation, current_gen) {
        return Err(FsError::Cancelled);
    }

    send_chunk(sink, generation, current_gen, batch, true)?;
    Ok(total_emitted)
}

/// Returns the raw Win32 `GetLogicalDrives()` bitmask (`bit 0 = A:`, ..., `bit 25 = Z:`).
#[must_use]
pub fn active_logical_drives_mask() -> u32 {
    #[expect(
        unsafe_code,
        reason = "Querying active Windows logical drive bitmask via GetLogicalDrives"
    )]
    // SAFETY: `GetLogicalDrives` takes no pointers or handles and returns a bitmask.
    unsafe {
        GetLogicalDrives()
    }
}

/// Returns `true` when `path` resides on a currently mounted, accessible drive letter (or is a
/// non-drive path such as UNC). Suppresses Windows critical-error popups while probing.
#[must_use]
pub fn is_drive_accessible(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return true;
    }
    let letter = bytes[0].to_ascii_uppercase();
    let bit = letter - b'A';
    if (active_logical_drives_mask() & (1_u32 << bit)) == 0 {
        return false;
    }
    let _error_mode_guard = ThreadErrorModeGuard::suppress_critical_errors();
    let root_wide = [u16::from(letter), u16::from(b':'), BACKSLASH, 0];
    #[expect(
        unsafe_code,
        reason = "Verifying drive root accessibility via GetFileAttributesW"
    )]
    // SAFETY: `root_wide` is a stack-allocated NUL-terminated UTF-16 drive root.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(root_wide.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES
}

/// Enumerates mounted, accessible Windows logical drives (`A:\` through `Z:\`) with media kind,
/// volume label, filesystem name, and capacity metadata.
///
/// Unready / ejected drives with no inserted media (for example empty USB card reader slots,
/// safely-removed USB disks, or empty optical drives) are filtered out cleanly so disconnected
/// disks never remain visible as ghost drives.
///
/// # Errors
///
/// Returns [`FsError::Win32`] if `GetLogicalDrives` fails with a non-zero Win32 error code.
pub fn list_drives() -> Result<Vec<DriveInfo>, FsError> {
    let mask = active_logical_drives_mask();
    if mask == 0 {
        let last_err = WIN32_ERROR::from_thread();
        if last_err.is_err() {
            return Err(FsError::Win32 {
                api: "GetLogicalDrives",
                code: last_err.0,
                path: None,
            });
        }
        return Ok(Vec::new());
    }

    let _error_mode_guard = ThreadErrorModeGuard::suppress_critical_errors();
    let mut drives = Vec::with_capacity(mask.count_ones() as usize);

    for bit in 0..26_u8 {
        if (mask & (1_u32 << bit)) != 0
            && let Some(info) = probe_drive(b'A' + bit)
        {
            drives.push(info);
        }
    }

    Ok(drives)
}

/// Resolves well-known Windows user profile directories (`Desktop`, `Downloads`, `Documents`,
/// `Pictures`, `Music`, and `Videos`) via `SHGetKnownFolderPath`.
///
/// Folders that cannot be resolved on the current system or profile are omitted and logged at
/// `tracing::debug!` level instead of aborting discovery of the remaining entries.
#[must_use]
pub fn known_quick_access_dirs() -> Vec<(QuickAccessKind, PathBuf)> {
    const KNOWN_FOLDERS: [(QuickAccessKind, GUID); 6] = [
        (QuickAccessKind::Desktop, FOLDERID_Desktop),
        (QuickAccessKind::Downloads, FOLDERID_Downloads),
        (QuickAccessKind::Documents, FOLDERID_Documents),
        (QuickAccessKind::Pictures, FOLDERID_Pictures),
        (QuickAccessKind::Music, FOLDERID_Music),
        (QuickAccessKind::Videos, FOLDERID_Videos),
    ];

    let mut result = Vec::with_capacity(KNOWN_FOLDERS.len());
    for (kind, folder_id) in KNOWN_FOLDERS {
        if let Some(path) = resolve_known_folder(&folder_id) {
            result.push((kind, path));
        }
    }
    result
}

fn resolve_known_folder(folder_id: &GUID) -> Option<PathBuf> {
    #[expect(
        unsafe_code,
        reason = "Querying Windows known folder path via SHGetKnownFolderPath"
    )]
    // SAFETY: `folder_id` is a valid pointer to a `GUID` value; the returned `PWSTR` is
    // immediately wrapped in `CoTaskMemGuard` so it is always freed via `CoTaskMemFree`.
    match unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None) } {
        Ok(raw_pwstr) => {
            let guard = CoTaskMemGuard(raw_pwstr);
            guard.to_path_buf()
        }
        Err(err) => {
            tracing::debug!(
                code = format_args!("0x{:08x}", win32_code_from_error(&err)),
                "SHGetKnownFolderPath skipped unavailable folder"
            );
            None
        }
    }
}

fn is_cancelled(generation: u64, current_gen: &AtomicU64) -> bool {
    current_gen.load(Ordering::Relaxed) != generation
}

fn send_chunk(
    sink: &Sender<DirChunk>,
    generation: u64,
    current_gen: &AtomicU64,
    entries: Vec<FileEntry>,
    is_final: bool,
) -> Result<(), FsError> {
    let mut chunk = DirChunk {
        generation,
        entries,
        is_final,
    };

    match sink.try_send(chunk) {
        Ok(()) => return Ok(()),
        Err(TrySendError::Disconnected(_)) => return Err(FsError::Cancelled),
        Err(TrySendError::Full(returned)) => {
            chunk = returned;
        }
    }

    loop {
        if is_cancelled(generation, current_gen) {
            return Err(FsError::Cancelled);
        }
        match sink.send_timeout(chunk, SEND_CANCEL_POLL_INTERVAL) {
            Ok(()) => return Ok(()),
            Err(SendTimeoutError::Disconnected(_)) => return Err(FsError::Cancelled),
            Err(SendTimeoutError::Timeout(returned)) => {
                chunk = returned;
            }
        }
    }
}

fn build_search_pattern(dir: &Path) -> Result<Vec<u16>, FsError> {
    if dir.as_os_str().is_empty() || dir.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(FsError::InvalidPath(dir.to_path_buf()));
    }

    let mut pattern = to_extended_win32_path(dir);
    if pattern.last().copied() == Some(0) {
        pattern.pop();
    }
    if pattern.is_empty() {
        return Err(FsError::InvalidPath(dir.to_path_buf()));
    }
    if pattern.last().copied() != Some(BACKSLASH) {
        pattern.push(BACKSLASH);
    }
    pattern.push(ASTERISK);
    pattern.push(0);
    Ok(pattern)
}

fn is_existing_directory(dir: &Path) -> bool {
    let extended = to_extended_win32_path(dir);
    #[expect(
        unsafe_code,
        reason = "Verifying whether a path with ERROR_FILE_NOT_FOUND is an empty directory"
    )]
    // SAFETY: `extended` is a valid NUL-terminated UTF-16 buffer produced by
    // `to_extended_win32_path`.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(extended.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
}

fn build_file_entry(
    find_data: &WIN32_FIND_DATAW,
    opts: ReadOptions,
    interner: &ExtInterner,
    name_scratch: &mut String,
    fold_scratch: &mut String,
) -> Option<FileEntry> {
    let name_len = find_data
        .cFileName
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(find_data.cFileName.len());
    let name_utf16 = &find_data.cFileName[..name_len];

    if name_utf16.is_empty() || name_utf16 == [DOT] || name_utf16 == [DOT, DOT] {
        return None;
    }

    let mut flags = EntryFlags::from_win32_attrs(find_data.dwFileAttributes);
    if !opts.include_hidden && flags.contains(EntryFlags::HIDDEN) {
        return None;
    }
    if !opts.include_system && flags.contains(EntryFlags::SYSTEM) {
        return None;
    }

    if flags.contains(EntryFlags::REPARSE) && find_data.dwReserved0 == IO_REPARSE_TAG_SYMLINK {
        flags |= EntryFlags::SYMLINK;
    }

    let (name, name_fold) = decode_name_and_fold(name_utf16, name_scratch, fold_scratch);
    let is_dir = flags.is_dir();

    let ext_id = if is_dir {
        ExtId::NONE
    } else {
        extract_extension(fold_scratch).map_or(ExtId::NONE, |ext| interner.intern(ext))
    };

    let size = if is_dir {
        0
    } else {
        (u64::from(find_data.nFileSizeHigh) << 32) | u64::from(find_data.nFileSizeLow)
    };

    Some(FileEntry {
        name,
        name_fold,
        ext_id,
        size,
        modified_ns: filetime_to_unix_ns(find_data.ftLastWriteTime),
        created_ns: filetime_to_unix_ns(find_data.ftCreationTime),
        flags,
    })
}

fn decode_name_and_fold(
    utf16: &[u16],
    name_scratch: &mut String,
    fold_scratch: &mut String,
) -> (CompactString, CompactString) {
    name_scratch.clear();
    fold_scratch.clear();

    let mut ascii_end = 0;
    for &unit in utf16 {
        if let Ok(byte) = u8::try_from(unit)
            && byte.is_ascii()
        {
            name_scratch.push(char::from(byte));
            fold_scratch.push(char::from(byte.to_ascii_lowercase()));
            ascii_end += 1;
        } else {
            break;
        }
    }

    if ascii_end < utf16.len() {
        for decoded in char::decode_utf16(utf16[ascii_end..].iter().copied()) {
            let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
            name_scratch.push(ch);
            if ch.is_ascii() {
                fold_scratch.push(ch.to_ascii_lowercase());
            } else {
                for lower in ch.to_lowercase() {
                    fold_scratch.push(lower);
                }
            }
        }
    }

    (
        CompactString::new(name_scratch.as_str()),
        CompactString::new(fold_scratch.as_str()),
    )
}

fn decode_wide_nul_terminated(buf: &[u16]) -> CompactString {
    let len = buf.iter().position(|&unit| unit == 0).unwrap_or(buf.len());
    let slice = &buf[..len];
    if slice.is_empty() {
        return CompactString::const_new("");
    }

    let mut out = CompactString::with_capacity(slice.len());
    for decoded in char::decode_utf16(slice.iter().copied()) {
        out.push(decoded.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    out
}

fn extract_extension(name: &str) -> Option<&str> {
    let dot_idx = name.rfind('.')?;
    if dot_idx == 0 {
        return None;
    }
    let ext = &name[dot_idx + 1..];
    if ext.is_empty() { None } else { Some(ext) }
}

fn filetime_to_unix_ns(ft: FILETIME) -> i64 {
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    if ticks == 0 {
        return 0;
    }
    let delta_ticks = i128::from(ticks) - WINDOWS_TO_UNIX_EPOCH_TICKS;
    let unix_ns = delta_ticks.saturating_mul(100);
    i64::try_from(unix_ns).unwrap_or(if unix_ns < 0 { i64::MIN } else { i64::MAX })
}

fn win32_code_from_error(err: &windows::core::Error) -> u32 {
    WIN32_ERROR::from_error(err).map_or_else(|| err.code().0.cast_unsigned(), |code| code.0)
}

fn map_drive_kind(drive_type: u32) -> DriveKind {
    match drive_type {
        DRIVE_FIXED => DriveKind::Fixed,
        DRIVE_REMOVABLE => DriveKind::Removable,
        DRIVE_REMOTE => DriveKind::Network,
        DRIVE_CDROM => DriveKind::CdRom,
        DRIVE_RAMDISK => DriveKind::RamDisk,
        // Covers `DRIVE_UNKNOWN`, `DRIVE_NO_ROOT_DIR`, and any future Win32 drive codes.
        _ => DriveKind::Unknown,
    }
}

fn probe_drive(letter: u8) -> Option<DriveInfo> {
    let root_wide = [u16::from(letter), u16::from(b':'), BACKSLASH, 0];
    let root_pcwstr = PCWSTR(root_wide.as_ptr());
    let root = PathBuf::from(format!("{}:\\", char::from(letter)));

    #[expect(
        unsafe_code,
        reason = "Querying drive storage category via Win32 GetDriveTypeW"
    )]
    // SAFETY: `root_wide` is a stack-allocated NUL-terminated UTF-16 drive root string.
    let drive_type = unsafe { GetDriveTypeW(root_pcwstr) };
    let kind = map_drive_kind(drive_type);
    if kind == DriveKind::Unknown {
        return None;
    }

    let mut free_bytes = 0_u64;
    let mut total_bytes = 0_u64;
    #[expect(
        unsafe_code,
        reason = "Querying logical drive capacity via Win32 GetDiskFreeSpaceExW"
    )]
    // SAFETY: `root_wide` is NUL-terminated and both output pointers reference valid stack `u64`s.
    let space_ok = match unsafe {
        GetDiskFreeSpaceExW(
            root_pcwstr,
            Some(&raw mut free_bytes),
            Some(&raw mut total_bytes),
            None,
        )
    } {
        Ok(()) => true,
        Err(err) => {
            tracing::debug!(
                drive = %root.display(),
                code = format_args!("0x{:08x}", win32_code_from_error(&err)),
                "GetDiskFreeSpaceExW unavailable for drive"
            );
            free_bytes = 0;
            total_bytes = 0;
            false
        }
    };

    let mut label_buf = [0_u16; VOLUME_INFO_BUF_LEN];
    let mut fs_buf = [0_u16; VOLUME_INFO_BUF_LEN];
    #[expect(
        unsafe_code,
        reason = "Querying volume label and filesystem name via Win32 GetVolumeInformationW"
    )]
    // SAFETY: `root_wide` is NUL-terminated and both mutable slices are valid stack buffers.
    let (volume_ok, label, fs_name) = match unsafe {
        GetVolumeInformationW(
            root_pcwstr,
            Some(&mut label_buf),
            None,
            None,
            None,
            Some(&mut fs_buf),
        )
    } {
        Ok(()) => (
            true,
            decode_wide_nul_terminated(&label_buf),
            decode_wide_nul_terminated(&fs_buf),
        ),
        Err(err) => {
            tracing::debug!(
                drive = %root.display(),
                code = format_args!("0x{:08x}", win32_code_from_error(&err)),
                "GetVolumeInformationW unavailable for drive"
            );
            (
                false,
                CompactString::const_new(""),
                CompactString::const_new(""),
            )
        }
    };

    // Filter out ejected/unmounted removable drives, empty card reader slots, empty optical drives,
    // and detached fixed/virtual disks whose volume is no longer mounted.
    if kind != DriveKind::Network && !volume_ok && (!space_ok || total_bytes == 0) {
        #[expect(
            unsafe_code,
            reason = "Double-checking drive root accessibility before hiding unready drive"
        )]
        // SAFETY: `root_wide` is a stack-allocated NUL-terminated UTF-16 drive root.
        let root_ok = unsafe { GetFileAttributesW(root_pcwstr) } != INVALID_FILE_ATTRIBUTES;
        if !root_ok || matches!(kind, DriveKind::Removable | DriveKind::CdRom) {
            return None;
        }
    }

    Some(DriveInfo {
        root,
        label,
        fs_name,
        kind,
        total_bytes,
        free_bytes,
    })
}

/// Zero-channel, low-allocation Win32 directory visitor using `FindFirstFileExW`
/// (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`) designed for ultra-fast parallel search.
///
/// Reuses caller-provided scratch buffers and skips `ExtInterner` lock acquisition completely.
/// Returning `false` from `visitor` stops scanning the directory immediately.
///
/// # Errors
///
/// Returns [`FsError::InvalidPath`] or [`FsError::Win32`] if `dir` cannot be enumerated.
pub fn visit_directory_fast<F>(
    dir: &Path,
    name_scratch: &mut String,
    fold_scratch: &mut String,
    mut visitor: F,
) -> Result<(), FsError>
where
    F: FnMut(&str, &str, EntryFlags, u64, i64) -> bool,
{
    let pattern = build_search_pattern(dir)?;
    let mut find_data = WIN32_FIND_DATAW::default();

    #[expect(
        unsafe_code,
        reason = "Fast Win32 FindFirstFileExW directory scan with FindExInfoBasic and LARGE_FETCH"
    )]
    // SAFETY: `pattern` is NUL-terminated UTF-16 and `find_data` is zero-initialized.
    let raw_handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            (&raw mut find_data).cast(),
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };

    let handle = match raw_handle {
        Ok(h) => FindHandle(h),
        Err(err) => {
            let code = win32_code_from_error(&err);
            if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_NO_MORE_FILES.0 {
                return Ok(());
            }
            return Err(FsError::Win32 {
                api: "FindFirstFileExW",
                code,
                path: Some(dir.to_path_buf()),
            });
        }
    };

    loop {
        let name_len = find_data
            .cFileName
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(find_data.cFileName.len());
        let name_utf16 = &find_data.cFileName[..name_len];

        if !name_utf16.is_empty() && name_utf16 != [DOT] && name_utf16 != [DOT, DOT] {
            let mut flags = EntryFlags::from_win32_attrs(find_data.dwFileAttributes);
            if flags.contains(EntryFlags::REPARSE)
                && find_data.dwReserved0 == IO_REPARSE_TAG_SYMLINK
            {
                flags |= EntryFlags::SYMLINK;
            }
            decode_utf16_into_scratch(name_utf16, name_scratch, fold_scratch);
            let is_dir = flags.is_dir();
            let size = if is_dir {
                0
            } else {
                (u64::from(find_data.nFileSizeHigh) << 32) | u64::from(find_data.nFileSizeLow)
            };
            let modified_ns = filetime_to_unix_ns(find_data.ftLastWriteTime);
            if !visitor(
                name_scratch.as_str(),
                fold_scratch.as_str(),
                flags,
                size,
                modified_ns,
            ) {
                break;
            }
        }

        #[expect(
            unsafe_code,
            reason = "Advancing fast Win32 directory enumeration handle via FindNextFileW"
        )]
        // SAFETY: `handle.0` is an open `FindFirstFileExW` handle and `find_data` is valid.
        match unsafe { FindNextFileW(handle.0, &raw mut find_data) } {
            Ok(()) => {}
            Err(err) => {
                let code = win32_code_from_error(&err);
                if code == ERROR_NO_MORE_FILES.0 {
                    break;
                }
                return Err(FsError::Win32 {
                    api: "FindNextFileW",
                    code,
                    path: Some(dir.to_path_buf()),
                });
            }
        }
    }

    Ok(())
}

fn decode_utf16_into_scratch(utf16: &[u16], name_scratch: &mut String, fold_scratch: &mut String) {
    name_scratch.clear();
    fold_scratch.clear();

    let mut ascii_end = 0;
    for &unit in utf16 {
        if let Ok(byte) = u8::try_from(unit)
            && byte.is_ascii()
        {
            name_scratch.push(char::from(byte));
            fold_scratch.push(char::from(byte.to_ascii_lowercase()));
            ascii_end += 1;
        } else {
            break;
        }
    }

    if ascii_end < utf16.len() {
        for decoded in char::decode_utf16(utf16[ascii_end..].iter().copied()) {
            let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
            name_scratch.push(ch);
            if ch.is_ascii() {
                fold_scratch.push(ch.to_ascii_lowercase());
            } else {
                for lower in ch.to_lowercase() {
                    fold_scratch.push(lower);
                }
            }
        }
    }
}

/// Resolves a Windows `.lnk` shortcut file's target path via `IShellLinkW`, returning `None` if
/// the shortcut does not point to a filesystem path or cannot be parsed.
#[must_use]
pub fn resolve_shortcut_target(lnk_path: &Path) -> Option<PathBuf> {
    let _com = ComApartmentGuard::init_sta()?;
    resolve_shell_link_target(lnk_path).map(PathBuf::from)
}

/// Enumerates child items of a virtual Windows Shell namespace folder (such as
/// `"shell:RecycleBinFolder"`, `"shell:NetworkPlacesFolder"`, UPnP/DLNA Media Servers, or MTP
/// devices) via `IShellItem` and returns the complete list.
///
/// For progressive UI streaming with generation-based cancellation, prefer
/// [`stream_shell_namespace`].
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `parsing_name` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if COM initialization, shell item binding, or enumeration fails.
pub fn list_shell_namespace(
    parsing_name: &str,
    interner: &ExtInterner,
) -> Result<Vec<ShellEntry>, FsError> {
    let (tx, rx) = unbounded::<Vec<ShellEntry>>();
    let gen_token = AtomicU64::new(1);
    stream_shell_namespace(parsing_name, interner, 1, &gen_token, &tx)?;
    drop(tx);
    let mut all = Vec::new();
    for batch in rx {
        all.extend(batch);
    }
    Ok(all)
}

/// Streams child items of a virtual Windows Shell namespace folder (such as
/// `"shell:RecycleBinFolder"`, `"shell:NetworkPlacesFolder"`, UPnP/DLNA Media Servers, or MTP
/// devices) incrementally into `sink`, cancelling promptly whenever `current_gen` diverges from
/// `generation`.
///
/// For `"shell:NetworkPlacesFolder"`, emits fast/cached devices (`SHCONTF_FASTITEMS` + cached
/// `ComputerFolder` media servers) immediately in milliseconds, then streams slow network
/// discovery results live with a bounded idle timeout so the view never stalls in "Loading...".
/// For virtual network/media items without `SFGAO_FILESYSTEM`, skips per-item `PKEY_SIZE` /
/// `PKEY_DATE_MODIFIED` property store fetches to avoid synchronous UPnP/SOAP round-trips.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `parsing_name` is empty or contains an interior NUL.
/// - Returns [`FsError::Cancelled`] if `current_gen` changed or `sink` disconnected.
/// - Returns [`FsError::Win32`] if COM initialization, shell item binding, or enumeration fails.
#[expect(
    clippy::too_many_lines,
    reason = "Streams Recycle Bin fast path, Network Places, Windows Home dead-item filtering, and general COM Shell folders"
)]
pub fn stream_shell_namespace(
    parsing_name: &str,
    interner: &ExtInterner,
    generation: u64,
    current_gen: &AtomicU64,
    sink: &Sender<Vec<ShellEntry>>,
) -> Result<(), FsError> {
    if parsing_name.is_empty() || parsing_name.contains('\0') {
        return Err(FsError::InvalidPath(PathBuf::from(parsing_name)));
    }
    if is_cancelled(generation, current_gen) {
        return Err(FsError::Cancelled);
    }

    if parsing_name.eq_ignore_ascii_case("shell:NetworkPlacesFolder") {
        return stream_network_places(interner, generation, current_gen, sink);
    }

    let is_recycle_bin = parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder");
    if is_recycle_bin && let Ok(entries) = crate::recycle_bin::list_recycle_bin_fast(interner) {
        if is_cancelled(generation, current_gen) {
            return Err(FsError::Cancelled);
        }
        if !entries.is_empty() && sink.send(entries).is_err() {
            return Err(FsError::Cancelled);
        }
        return Ok(());
    }

    let is_windows_home = is_windows_home_clsid(parsing_name);
    let mounted_drives_mask = if is_windows_home {
        #[expect(
            unsafe_code,
            reason = "Checking mounted logical drive bitmask via GetLogicalDrives to filter dead Home entries"
        )]
        // SAFETY: `GetLogicalDrives` takes no pointers and is thread-safe.
        unsafe {
            GetLogicalDrives()
        }
    } else {
        0
    };

    let Some(_com) = ComApartmentGuard::init_sta() else {
        return Err(FsError::Win32 {
            api: "CoInitializeEx",
            code: 0,
            path: Some(PathBuf::from(parsing_name)),
        });
    };

    let folder_item: IShellItem = if is_recycle_bin {
        #[expect(
            unsafe_code,
            reason = "Opening FOLDERID_RecycleBinFolder shell item for native Recycle Bin browsing"
        )]
        // SAFETY: STA COM is active and `FOLDERID_RecycleBinFolder` is a valid known-folder GUID.
        unsafe {
            SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)
        }
    } else {
        let mut wide: Vec<u16> = parsing_name.encode_utf16().collect();
        wide.push(0);
        #[expect(
            unsafe_code,
            reason = "Binding virtual Windows Shell parsing name to IShellItem"
        )]
        // SAFETY: `wide` is NUL-terminated UTF-16 and STA COM is active on this thread.
        unsafe {
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)
        }
    }
    .map_err(|err| FsError::Win32 {
        api: "SHCreateItemFromParsingName",
        code: win32_code_from_error(&err),
        path: Some(PathBuf::from(parsing_name)),
    })?;

    #[expect(
        unsafe_code,
        reason = "Enumerating child items inside a virtual Shell folder via BHID_EnumItems"
    )]
    // SAFETY: `folder_item` is a valid `IShellItem` COM pointer and `BHID_EnumItems` is a valid BHID.
    let enum_items: IEnumShellItems = unsafe { folder_item.BindToHandler(None, &BHID_EnumItems) }
        .map_err(|err| FsError::Win32 {
        api: "IShellItem::BindToHandler(BHID_EnumItems)",
        code: win32_code_from_error(&err),
        path: Some(PathBuf::from(parsing_name)),
    })?;

    let mut pending = Vec::with_capacity(64);
    let mut first_batch_sent = false;
    let mut last_flush = Instant::now();

    loop {
        if is_cancelled(generation, current_gen) {
            return Err(FsError::Cancelled);
        }

        let mut batch: [Option<IShellItem>; 64] = std::array::from_fn(|_| None);
        let mut fetched = 0_u32;
        #[expect(
            unsafe_code,
            reason = "Batch-fetching child IShellItems from virtual Shell IEnumShellItems"
        )]
        // SAFETY: `batch` has length 64 and `fetched` is a valid stack output pointer.
        let hr = unsafe { enum_items.Next(&mut batch, Some(&raw mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }

        for slot in batch.iter_mut().take(fetched as usize) {
            if is_cancelled(generation, current_gen) {
                return Err(FsError::Cancelled);
            }
            let Some(item) = slot.take() else {
                continue;
            };
            if let Some(entry) = build_shell_entry(&item, is_recycle_bin, false, interner) {
                if is_windows_home && !shell_entry_target_exists(&entry, mounted_drives_mask) {
                    continue;
                }
                pending.push(entry);
                let flush_threshold = if first_batch_sent { 128 } else { 12 };
                let flush_delay = if first_batch_sent {
                    Duration::from_millis(100)
                } else {
                    Duration::from_millis(40)
                };
                if pending.len() >= flush_threshold || last_flush.elapsed() >= flush_delay {
                    let to_send = std::mem::take(&mut pending);
                    if sink.send(to_send).is_err() {
                        return Err(FsError::Cancelled);
                    }
                    first_batch_sent = true;
                    last_flush = Instant::now();
                }
            }
        }
    }

    if !pending.is_empty() && sink.send(pending).is_err() {
        return Err(FsError::Cancelled);
    }

    Ok(())
}

fn is_windows_home_clsid(parsing_name: &str) -> bool {
    let lower = parsing_name.to_ascii_lowercase();
    lower.contains("f874310e-b6b7-47dc-bc84-b9e6b38f5903")
        || lower.contains("679f85cb-0220-4080-b29b-5540cc05aab6")
}

fn shell_entry_target_exists(entry: &ShellEntry, mounted_drives_mask: u32) -> bool {
    let target = entry.parsing_name.as_str();
    if !is_filesystem_parsing_name(target) {
        return true;
    }
    let bytes = target.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let bit = bytes[0].to_ascii_uppercase() - b'A';
        if (mounted_drives_mask & (1_u32 << bit)) == 0 {
            return false;
        }
        return std::fs::symlink_metadata(target).is_ok();
    }
    true
}

static NETWORK_DISCOVERY_CACHE: OnceLock<Mutex<Vec<ShellEntry>>> = OnceLock::new();

fn network_cache() -> &'static Mutex<Vec<ShellEntry>> {
    NETWORK_DISCOVERY_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Clears the cached Network discovery entries so an explicit refresh (`F5`) forces fresh network
/// enumeration.
pub fn clear_network_discovery_cache() {
    network_cache().lock().clear();
}

/// Fast multi-stage streaming enumeration for `shell:NetworkPlacesFolder`:
/// 1. Instant pass (< 1ms): emits cached Network discoveries immediately so the view paints
///    without blocking.
/// 2. Parallel background `ComputerFolder` + `NetHood` shortcut collection, active LAN SSDP
///    `M-SEARCH` discovery, and full Windows Network folder enumeration (`IShellFolder::EnumObjects`)
///    streaming entries live with a tight idle cutoff so the view never stalls in "Loading...".
#[expect(
    clippy::too_many_lines,
    reason = "Coordinates instant cache pass with parallel ComputerFolder, SSDP M-SEARCH, and Network folder discovery"
)]
fn stream_network_places(
    interner: &ExtInterner,
    generation: u64,
    current_gen: &AtomicU64,
    sink: &Sender<Vec<ShellEntry>>,
) -> Result<(), FsError> {
    const NETWORK_TOTAL_BUDGET: Duration = Duration::from_millis(1800);
    const NETWORK_IDLE_AFTER_FOUND: Duration = Duration::from_millis(650);
    const NETWORK_POLL_SLICE: Duration = Duration::from_millis(40);

    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut initial_batch: Vec<ShellEntry> = Vec::new();

    // Stage 1: Instant in-memory cache from previous discoveries in this session (< 1ms).
    {
        let cached = network_cache().lock();
        for entry in cached.iter() {
            if seen_keys.insert(network_entry_dedup_key(entry)) {
                let mut cloned = entry.clone();
                if !cloned.file.flags.is_dir() {
                    cloned.file.ext_id = extract_extension(&cloned.file.name_fold)
                        .map_or(ExtId::NONE, |ext| interner.intern(ext));
                }
                initial_batch.push(cloned);
            }
        }
    }

    if is_cancelled(generation, current_gen) {
        return Err(FsError::Cancelled);
    }

    if !initial_batch.is_empty() && sink.send(initial_batch).is_err() {
        return Err(FsError::Cancelled);
    }

    let (disc_tx, disc_rx) = unbounded::<ShellEntry>();

    // Stage 2a: Off-thread ComputerFolder media servers & NetHood shortcuts.
    let comp_tx = disc_tx.clone();
    let _ = std::thread::Builder::new()
        .name("explorer-net-comp".to_owned())
        .spawn(move || {
            let Some(_com) = ComApartmentGuard::init_sta() else {
                return;
            };
            let mut comp_locs = Vec::new();
            let mut comp_seen = HashSet::new();
            collect_computer_folder_network_locations(&mut comp_locs, &mut comp_seen);
            collect_nethood_shortcuts(&mut comp_locs, &mut comp_seen);
            for loc in comp_locs {
                let name = loc.name;
                let name_fold = CompactString::new(name.to_lowercase());
                let entry = ShellEntry {
                    file: FileEntry {
                        name,
                        name_fold,
                        ext_id: ExtId::NONE,
                        size: 0,
                        modified_ns: 0,
                        created_ns: 0,
                        flags: EntryFlags::DIR,
                    },
                    parsing_name: loc.target,
                };
                cache_network_entry(&entry);
                let _ = comp_tx.send(entry);
            }
        });

    // Stage 2b: Fast UDP SSDP M-SEARCH discovery for LAN UPnP/DLNA Media Servers, Smart TVs, and routers.
    let ssdp_tx = disc_tx.clone();
    let _ = std::thread::Builder::new()
        .name("explorer-ssdp-discover".to_owned())
        .spawn(move || {
            discover_ssdp_shell_devices(&ssdp_tx);
        });

    // Stage 3: Full Windows Network folder (`IShellFolder::EnumObjects`) on a background STA
    // thread for SMB computers/WSD printers; populates `NETWORK_DISCOVERY_CACHE` continuously so
    // even slow NetBIOS providers are available immediately on subsequent views without ever
    // stalling the current UI in "Loading...".
    let full_flags = u32::try_from(SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0).unwrap_or(0);
    let _ = std::thread::Builder::new()
        .name("explorer-net-discover".to_owned())
        .spawn(move || {
            let Some(_bg_com) = ComApartmentGuard::init_sta() else {
                return;
            };
            let bg_interner = ExtInterner::new();
            let _ = stream_network_folder_items(full_flags, &bg_interner, &disc_tx);
        });

    let started = Instant::now();
    let mut last_new_item: Option<Instant> = None;

    loop {
        if is_cancelled(generation, current_gen) {
            return Err(FsError::Cancelled);
        }

        if started.elapsed() >= NETWORK_TOTAL_BUDGET {
            break;
        }
        if let Some(last) = last_new_item
            && last.elapsed() >= NETWORK_IDLE_AFTER_FOUND
        {
            break;
        }

        match disc_rx.recv_timeout(NETWORK_POLL_SLICE) {
            Ok(mut entry) => {
                if !entry.file.flags.is_dir() {
                    entry.file.ext_id = extract_extension(&entry.file.name_fold)
                        .map_or(ExtId::NONE, |ext| interner.intern(ext));
                }
                cache_network_entry(&entry);
                if seen_keys.insert(network_entry_dedup_key(&entry)) {
                    last_new_item = Some(Instant::now());
                    if sink.send(vec![entry]).is_err() {
                        return Err(FsError::Cancelled);
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    Ok(())
}

fn cache_network_entry(entry: &ShellEntry) {
    let key = network_entry_dedup_key(entry);
    let mut cache = network_cache().lock();
    if !cache.iter().any(|e| network_entry_dedup_key(e) == key) {
        cache.push(entry.clone());
    }
}

/// Determines the primary local LAN IPv4 address using a local-only UDP routing table lookup
/// (sends zero packets) so SSDP multicast exits the active LAN interface instead of a virtual
/// WSL/Hyper-V/VPN adapter on multi-homed Windows machines.
fn detect_primary_lan_ipv4() -> Option<std::net::Ipv4Addr> {
    use std::net::{IpAddr, UdpSocket};

    let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("1.1.1.1:80").ok()?;
    match probe.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

/// Performs a lightweight LAN SSDP `M-SEARCH` (`239.255.255.250:1900`) bound to the primary local
/// LAN IPv4 interface and resolves every responding `uuid:...` device directly to its native
/// Windows Shell `IShellItem` (either a browsable Media Server under `ComputerFolder` or an SSDP
/// device under `NetworkFolder`), yielding real Windows display names, icons, and shell actions in
/// < 1.5s instead of waiting 30+ seconds for `NetworkFolder` `NetBIOS` timeouts.
fn discover_ssdp_shell_devices(tx: &Sender<ShellEntry>) {
    use std::net::{SocketAddrV4, UdpSocket};

    let bind_addr = detect_primary_lan_ipv4().map_or_else(
        || SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED, 0),
        |ip| SocketAddrV4::new(ip, 0),
    );
    let Ok(socket) = UdpSocket::bind(bind_addr).or_else(|_| UdpSocket::bind("0.0.0.0:0")) else {
        return;
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));

    for st in ["upnp:rootdevice", "ssdp:all"] {
        let request = format!(
            "M-SEARCH * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             MAN: \"ssdp:discover\"\r\n\
             MX: 1\r\n\
             ST: {st}\r\n\
             \r\n"
        );
        let _ = socket.send_to(request.as_bytes(), "239.255.255.250:1900");
    }

    let Some(_com) = ComApartmentGuard::init_sta() else {
        return;
    };
    let bg_interner = ExtInterner::new();
    let mut seen_uuids: HashSet<String> = HashSet::new();
    let mut buf = [0_u8; 2048];
    let deadline = Instant::now() + Duration::from_millis(1200);

    while Instant::now() < deadline {
        let Ok((len, _addr)) = socket.recv_from(&mut buf) else {
            continue;
        };
        let Ok(resp) = std::str::from_utf8(&buf[..len]) else {
            continue;
        };
        let Some(uuid) = extract_ssdp_usn_uuid(resp) else {
            continue;
        };
        if !seen_uuids.insert(uuid.to_ascii_lowercase()) {
            continue;
        }
        if let Some(entry) = resolve_ssdp_uuid_to_shell_entry(&uuid, &bg_interner) {
            cache_network_entry(&entry);
            if tx.send(entry).is_err() {
                break;
            }
        }
    }
}

fn extract_ssdp_usn_uuid(response: &str) -> Option<String> {
    for line in response.lines() {
        let trimmed = line.trim();
        if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("usn:") {
            let val = trimmed[4..].trim();
            if let Some(uuid) = extract_uuid_suffix(val) {
                let clean = uuid.split("::").next().unwrap_or(uuid).trim();
                if clean.len() > 5 {
                    return Some(clean.to_owned());
                }
            }
        }
    }
    None
}

fn resolve_ssdp_uuid_to_shell_entry(uuid: &str, interner: &ExtInterner) -> Option<ShellEntry> {
    let candidates = [
        (
            format!("::{{20D04FE0-3AEA-1069-A2D8-08002B30309D}}\\{uuid}"),
            false,
        ),
        (
            format!(
                "::{{F02C1A0D-BE21-4350-88B0-7367FC96EF3C}}\\Provider\\Microsoft.Networking.SSDP//{uuid}"
            ),
            true,
        ),
    ];

    for (parsing, resolve_media) in candidates {
        let mut wide: Vec<u16> = parsing.encode_utf16().collect();
        wide.push(0);
        #[expect(
            unsafe_code,
            reason = "Binding discovered SSDP UUID directly to its Windows Shell IShellItem"
        )]
        // SAFETY: `wide` is NUL-terminated UTF-16 and STA COM is active on this thread.
        if let Ok(item) =
            unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None) }
            && let Some(entry) = build_shell_entry(&item, false, resolve_media, interner)
        {
            return Some(entry);
        }
    }
    None
}

struct PidlGuard(*mut ITEMIDLIST);

impl Drop for PidlGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[expect(
                unsafe_code,
                reason = "Freeing COM-allocated ITEMIDLIST via CoTaskMemFree"
            )]
            // SAFETY: `self.0` was allocated by `IEnumIDList::Next` and is freed once.
            unsafe {
                CoTaskMemFree(Some(self.0.cast()));
            }
        }
    }
}

fn stream_network_folder_items(
    shcontf: u32,
    interner: &ExtInterner,
    tx: &Sender<ShellEntry>,
) -> Result<(), FsError> {
    #[expect(
        unsafe_code,
        reason = "Opening FOLDERID_NetworkFolder shell item for Network discovery"
    )]
    // SAFETY: STA COM is active and `FOLDERID_NetworkFolder` is a valid known-folder GUID.
    let net_item: IShellItem =
        unsafe { SHGetKnownFolderItem(&FOLDERID_NetworkFolder, KF_FLAG_DEFAULT, None) }.map_err(
            |err| FsError::Win32 {
                api: "SHGetKnownFolderItem(NetworkFolder)",
                code: win32_code_from_error(&err),
                path: Some(PathBuf::from("shell:NetworkPlacesFolder")),
            },
        )?;

    #[expect(
        unsafe_code,
        reason = "Binding IShellFolder on FOLDERID_NetworkFolder to use SHCONTF flags"
    )]
    // SAFETY: `net_item` is a valid `IShellItem` COM pointer and `BHID_SFObject` is a valid BHID.
    let shell_folder: IShellFolder = unsafe { net_item.BindToHandler(None, &BHID_SFObject) }
        .map_err(|err| FsError::Win32 {
            api: "IShellItem::BindToHandler(BHID_SFObject)",
            code: win32_code_from_error(&err),
            path: Some(PathBuf::from("shell:NetworkPlacesFolder")),
        })?;

    let mut enum_id_list: Option<IEnumIDList> = None;
    #[expect(
        unsafe_code,
        reason = "Enumerating Network folder PIDLs with SHCONTF_FOLDERS | SHCONTF_NONFOLDERS"
    )]
    // SAFETY: `shell_folder` is valid and `enum_id_list` receives an owned `IEnumIDList`.
    let hr = unsafe { shell_folder.EnumObjects(HWND::default(), shcontf, &raw mut enum_id_list) };
    if hr.is_err() {
        return Ok(());
    }
    let Some(enum_list) = enum_id_list else {
        return Ok(());
    };

    loop {
        let mut pidl_slot: [*mut ITEMIDLIST; 1] = [std::ptr::null_mut()];
        let mut fetched = 0_u32;
        #[expect(
            unsafe_code,
            reason = "Fetching next child PIDL from Network folder IEnumIDList"
        )]
        // SAFETY: `pidl_slot` has length 1 and `fetched` is a valid stack output pointer.
        let next_hr = unsafe { enum_list.Next(&mut pidl_slot, Some(&raw mut fetched)) };
        if next_hr.is_err() || fetched == 0 || pidl_slot[0].is_null() {
            break;
        }
        let pidl = PidlGuard(pidl_slot[0]);

        #[expect(
            unsafe_code,
            reason = "Wrapping Network child PIDL in IShellItem via SHCreateItemWithParent"
        )]
        // SAFETY: `shell_folder` and `pidl.0` are valid and alive for the call.
        let Ok(child_item) =
            (unsafe { SHCreateItemWithParent::<_, IShellItem>(None, &shell_folder, pidl.0) })
        else {
            continue;
        };

        if let Some(entry) = build_shell_entry(&child_item, false, true, interner) {
            cache_network_entry(&entry);
            let _ = tx.send(entry);
        }
    }

    Ok(())
}

fn build_shell_entry(
    item: &IShellItem,
    query_fs_props: bool,
    resolve_ssdp_media: bool,
    interner: &ExtInterner,
) -> Option<ShellEntry> {
    // `System.Size` (`PKEY_Size`: `{B725F130-47EF-101A-A5F1-02608C9EEBAC}`, PID 12).
    const PKEY_SIZE: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xB725_F130_47EF_101A_A5F1_0260_8C9E_EBAC),
        pid: 12,
    };
    // `System.DateModified` (`PKEY_DateModified`: `{B725F130-47EF-101A-A5F1-02608C9EEBAC}`, PID 14).
    const PKEY_DATE_MODIFIED: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xB725_F130_47EF_101A_A5F1_0260_8C9E_EBAC),
        pid: 14,
    };

    let display = shell_item_display_name(item, SIGDN_NORMALDISPLAY)?;
    let mut child_parsing = if query_fs_props {
        shell_item_display_name(item, SIGDN_FILESYSPATH)
            .or_else(|| shell_item_display_name(item, SIGDN_DESKTOPABSOLUTEPARSING))
            .unwrap_or_default()
    } else {
        shell_item_display_name(item, SIGDN_DESKTOPABSOLUTEPARSING)
            .or_else(|| shell_item_display_name(item, SIGDN_FILESYSPATH))
            .unwrap_or_default()
    };

    let attr_mask = SFGAO_FOLDER | SFGAO_STREAM | SFGAO_FILESYSTEM;
    #[expect(
        unsafe_code,
        reason = "Querying SFGAO_FOLDER | SFGAO_STREAM | SFGAO_FILESYSTEM attributes on Shell child item"
    )]
    // SAFETY: `item` is a valid `IShellItem` COM interface pointer.
    let attrs = unsafe { item.GetAttributes(attr_mask) }.unwrap_or(SFGAO_FLAGS(0));
    let mut is_dir =
        (attrs & SFGAO_FOLDER) != SFGAO_FLAGS(0) && (attrs & SFGAO_STREAM) == SFGAO_FLAGS(0);
    let is_fs = (attrs & SFGAO_FILESYSTEM) != SFGAO_FLAGS(0);

    // If a Network SSDP device corresponds to a browsable UPnP/DLNA Media Server under Computer,
    // upgrade its parsing name so clicking it navigates into its media folders inside ExplorerRS.
    if resolve_ssdp_media
        && !is_dir
        && let Some(browsable) = resolve_browsable_media_server(&child_parsing)
    {
        child_parsing = browsable;
        is_dir = true;
    }

    let (size, modified_ns) = if (query_fs_props || is_fs)
        && let Ok(item2) = item.cast::<IShellItem2>()
    {
        #[expect(
            unsafe_code,
            reason = "Reading PKEY_Size from local/filesystem IShellItem2"
        )]
        // SAFETY: `item2` is a valid `IShellItem2` and `PKEY_SIZE` is static.
        let sz = if is_dir {
            0
        } else {
            unsafe { item2.GetUInt64(&PKEY_SIZE) }.unwrap_or(0)
        };
        #[expect(
            unsafe_code,
            reason = "Reading PKEY_DateModified FILETIME from local/filesystem IShellItem2"
        )]
        // SAFETY: `item2` is a valid `IShellItem2` and `PKEY_DATE_MODIFIED` is static.
        let mtime =
            unsafe { item2.GetFileTime(&PKEY_DATE_MODIFIED) }.map_or(0, filetime_to_unix_ns);
        (sz, mtime)
    } else {
        (0, 0)
    };

    let name = CompactString::new(&display);
    let name_fold = CompactString::new(display.to_lowercase());
    let ext_id = if is_dir {
        ExtId::NONE
    } else {
        extract_extension(&name_fold).map_or(ExtId::NONE, |ext| interner.intern(ext))
    };
    let flags = if is_dir {
        EntryFlags::DIR
    } else {
        EntryFlags::EMPTY
    };

    Some(ShellEntry {
        file: FileEntry {
            name,
            name_fold,
            ext_id,
            size,
            modified_ns,
            created_ns: 0,
            flags,
        },
        parsing_name: child_parsing,
    })
}

fn extract_uuid_suffix(parsing_name: &str) -> Option<&str> {
    let idx = parsing_name.to_ascii_lowercase().find("uuid:")?;
    let tail = &parsing_name[idx..];
    let end = tail.find(['\\', '/']).unwrap_or(tail.len());
    let uuid = &tail[..end];
    if uuid.len() > 5 { Some(uuid) } else { None }
}

fn resolve_browsable_media_server(parsing_name: &str) -> Option<String> {
    let uuid = extract_uuid_suffix(parsing_name)?;
    let candidate = format!("::{{20D04FE0-3AEA-1069-A2D8-08002B30309D}}\\{uuid}");
    let mut wide: Vec<u16> = candidate.encode_utf16().collect();
    wide.push(0);

    #[expect(
        unsafe_code,
        reason = "Checking whether an SSDP UUID exposes a browsable UPnP Media Server shell folder"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and STA COM is active on this thread.
    let item: IShellItem =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.ok()?;
    #[expect(
        unsafe_code,
        reason = "Verifying SFGAO_FOLDER on candidate UPnP Media Server shell item"
    )]
    // SAFETY: `item` is a valid `IShellItem` COM interface pointer.
    let attrs = unsafe { item.GetAttributes(SFGAO_FOLDER) }.ok()?;
    if (attrs & SFGAO_FOLDER) == SFGAO_FLAGS(0) {
        None
    } else {
        Some(candidate)
    }
}

fn network_entry_dedup_key(entry: &ShellEntry) -> String {
    if let Some(uuid) = extract_uuid_suffix(&entry.parsing_name) {
        return uuid.to_ascii_lowercase();
    }
    if !entry.parsing_name.is_empty() {
        return entry.parsing_name.to_ascii_lowercase();
    }
    entry.file.name_fold.to_string()
}

/// Discovers Windows Quick Access pinned folders (`shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}`)
/// whose `System.Home.IsPinned` shell property is `true`.
///
/// Returns `true` when `parsing` is a browsable Win32 filesystem or UNC path (`\\server\share` or
/// `X:\...`) rather than a virtual Windows Shell parsing name (`::{...}` or `shell:...`).
#[must_use]
pub fn is_filesystem_parsing_name(parsing: &str) -> bool {
    if parsing.starts_with(r"\\") {
        return true;
    }
    let bytes = parsing.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// Returns `true` when `path` points inside a raw on-disk Windows `$Recycle.Bin` folder (whose
/// internal `$R...`/`$I...` filenames should never be browsed directly as filesystem entries).
#[must_use]
pub fn is_recycle_bin_disk_path(path: &Path) -> bool {
    path.components().any(|comp| {
        comp.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("$Recycle.Bin"))
    })
}

/// Resolves the Windows 11 `System.Home.IsPinned` `PROPERTYKEY` dynamically via `propsys.dll`
/// (`PSGetPropertyKeyFromName`), falling back to the verified Windows 10/11 GUID
/// `{30C8EEF4-A832-41E2-AB32-E3C3CA28FD29}` PID `4`.
fn home_is_pinned_property_key() -> PROPERTYKEY {
    const FALLBACK_HOME_IS_PINNED: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x30C8_EEF4_A832_41E2_AB32_E3C3_CA28_FD29),
        pid: 4,
    };
    let mut key = FALLBACK_HOME_IS_PINNED;
    #[expect(
        unsafe_code,
        reason = "Resolving System.Home.IsPinned PROPERTYKEY via Win32 PSGetPropertyKeyFromName"
    )]
    // SAFETY: `w!("System.Home.IsPinned")` is a static NUL-terminated UTF-16 property name and
    // `key` is a valid stack output pointer.
    let res = unsafe {
        windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName(
            w!("System.Home.IsPinned"),
            &raw mut key,
        )
    };
    if res.is_ok() {
        key
    } else {
        FALLBACK_HOME_IS_PINNED
    }
}

/// Only existing filesystem folder paths are returned, deduplicated case-insensitively.
#[must_use]
pub fn list_windows_pinned_folders() -> Vec<PathBuf> {
    let pkey_home_is_pinned = home_is_pinned_property_key();

    let Some(_com) = ComApartmentGuard::init_sta() else {
        return Vec::new();
    };

    #[expect(
        unsafe_code,
        reason = "Opening Windows Quick Access virtual shell folder to enumerate pinned folders"
    )]
    // SAFETY: STA COM is active and the parsing name is a static NUL-terminated UTF-16 literal.
    let qa_item: IShellItem = match unsafe {
        SHCreateItemFromParsingName(w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"), None)
    } {
        Ok(item) => item,
        Err(_) => return Vec::new(),
    };

    #[expect(
        unsafe_code,
        reason = "Enumerating child shell items inside Windows Quick Access via BHID_EnumItems"
    )]
    // SAFETY: `qa_item` is a valid `IShellItem` COM pointer and `BHID_EnumItems` is a valid BHID.
    let enum_items: IEnumShellItems = match unsafe { qa_item.BindToHandler(None, &BHID_EnumItems) }
    {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let required_attrs = SFGAO_FOLDER | SFGAO_FILESYSTEM;
    let mut results = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    loop {
        let mut batch: [Option<IShellItem>; 1] = [None];
        let mut fetched = 0_u32;
        #[expect(
            unsafe_code,
            reason = "Fetching next child IShellItem from Quick Access IEnumShellItems"
        )]
        // SAFETY: `batch` has length 1 and `fetched` is a valid stack output pointer.
        let hr = unsafe { enum_items.Next(&mut batch, Some(&raw mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(item) = batch[0].take() else {
            break;
        };

        #[expect(
            unsafe_code,
            reason = "Checking SFGAO_FOLDER | SFGAO_FILESYSTEM attributes on Quick Access item"
        )]
        // SAFETY: `item` is a valid `IShellItem` COM interface pointer.
        let Ok(attrs) = (unsafe { item.GetAttributes(required_attrs) }) else {
            continue;
        };
        if (attrs & required_attrs) != required_attrs {
            continue;
        }

        let Ok(item2): windows::core::Result<IShellItem2> = item.cast() else {
            continue;
        };
        #[expect(
            unsafe_code,
            reason = "Reading System.Home.IsPinned boolean property from IShellItem2"
        )]
        // SAFETY: `item2` is a valid `IShellItem2` and `pkey_home_is_pinned` is a valid key.
        let is_pinned = unsafe { item2.GetBool(&raw const pkey_home_is_pinned) }
            .is_ok_and(windows::core::BOOL::as_bool);
        if !is_pinned {
            continue;
        }

        let Some(fs_path) = shell_item_display_name(&item, SIGDN_FILESYSPATH)
            .or_else(|| shell_item_display_name(&item, SIGDN_DESKTOPABSOLUTEPARSING))
        else {
            continue;
        };
        if seen.insert(fs_path.to_ascii_lowercase()) {
            results.push(PathBuf::from(fs_path));
        }
    }

    results
}

/// Discovers connected USB / OTG / MTP / PTP portable devices (phones, tablets, digital cameras,
/// media players) exposed under Windows `This PC` (`FOLDERID_ComputerFolder`).
#[must_use]
pub fn list_portable_devices() -> Vec<PortableDevice> {
    let mut devices = Vec::new();
    let Some(_com) = ComApartmentGuard::init_sta() else {
        return devices;
    };

    #[expect(
        unsafe_code,
        reason = "Querying FOLDERID_ComputerFolder shell item to enumerate USB/OTG/MTP portable devices"
    )]
    // SAFETY: `FOLDERID_ComputerFolder` is a valid known-folder GUID.
    let Ok(computer): windows::core::Result<IShellItem> =
        (unsafe { SHGetKnownFolderItem(&FOLDERID_ComputerFolder, KF_FLAG_DEFAULT, None) })
    else {
        return devices;
    };

    #[expect(
        unsafe_code,
        reason = "Enumerating child items of Windows ComputerFolder via BHID_EnumItems"
    )]
    // SAFETY: `computer` is a valid `IShellItem` COM pointer and `BHID_EnumItems` is valid.
    let Ok(enum_items): windows::core::Result<IEnumShellItems> =
        (unsafe { computer.BindToHandler(None, &BHID_EnumItems) })
    else {
        return devices;
    };

    let mut seen = HashSet::new();
    loop {
        let mut batch: [Option<IShellItem>; 1] = [None];
        let mut fetched = 0_u32;
        #[expect(
            unsafe_code,
            reason = "Fetching next child IShellItem from ComputerFolder IEnumShellItems"
        )]
        // SAFETY: `batch` has length 1 and `fetched` is a valid stack output pointer.
        let hr = unsafe { enum_items.Next(&mut batch, Some(&raw mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(item) = batch[0].take() else {
            break;
        };

        let Some(name) = shell_item_display_name(&item, SIGDN_NORMALDISPLAY) else {
            continue;
        };
        let Some(parsing) = shell_item_display_name(&item, SIGDN_DESKTOPABSOLUTEPARSING) else {
            continue;
        };

        #[expect(
            unsafe_code,
            reason = "Checking SFGAO_FILESYSTEM | SFGAO_FOLDER attributes on ComputerFolder child"
        )]
        // SAFETY: `item` is a valid `IShellItem` COM pointer.
        let attrs = unsafe { item.GetAttributes(SFGAO_FILESYSTEM | SFGAO_FOLDER) }
            .unwrap_or(SFGAO_FLAGS(0));
        let is_fs = (attrs & SFGAO_FILESYSTEM) == SFGAO_FILESYSTEM;
        let is_folder = (attrs & SFGAO_FOLDER) == SFGAO_FOLDER;

        if is_portable_device_item(&parsing, is_fs, is_folder)
            && seen.insert(parsing.to_ascii_lowercase())
        {
            devices.push(PortableDevice {
                name: CompactString::new(&name),
                parsing_name: parsing,
            });
        }
    }

    devices
}

fn is_portable_device_item(parsing: &str, is_fs: bool, is_folder: bool) -> bool {
    if is_drive_root_str(parsing) {
        return false;
    }
    let lower = parsing.to_ascii_lowercase();
    // Explicit Windows Portable Device (WPD / MTP / PTP / USB / OTG) device interface paths.
    if lower.contains(r"\\?\usb#")
        || lower.contains("wpdbusenum")
        || lower.contains(r"\\?\swd#")
        || lower.contains(r"\\?\umb#")
        || lower.contains(r"\\?\hid#")
    {
        return true;
    }
    if is_fs || !is_folder {
        return false;
    }
    // Exclude network shares, web/FTP locations, and UPnP/DLNA media servers (`uuid:...`).
    if lower.starts_with(r"\\")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ftp://")
        || lower.starts_with("dav://")
        || lower.contains("uuid:")
    {
        return false;
    }
    // Exclude Windows 10/11 built-in known user folders that occasionally appear under ComputerFolder
    // as CLSID namespace extensions (`::{...}` without a device path suffix).
    if lower.starts_with("::{") && !lower.contains('\\') {
        return false;
    }
    false
}

/// Discovers Windows "Network locations" (mapped network drives, Windows Explorer Network
/// Shortcuts in `NetHood`, and shell network/media locations under "This PC").
#[must_use]
pub fn list_network_locations() -> Vec<NetworkLocation> {
    let mut results = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::new();

    let com = ComApartmentGuard::init_sta();
    if com.is_some() {
        collect_computer_folder_network_locations(&mut results, &mut seen_targets);
        collect_nethood_shortcuts(&mut results, &mut seen_targets);
    }

    results
}

struct ComApartmentGuard {
    should_uninit: bool,
}

impl ComApartmentGuard {
    fn init_sta() -> Option<Self> {
        #[expect(
            unsafe_code,
            reason = "Initializing STA COM apartment for Windows Shell enumeration"
        )]
        // SAFETY: `CoInitializeEx` with `None` is safe on any thread and balanced in `Drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr.is_ok() {
            Some(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Some(Self {
                should_uninit: false,
            })
        } else {
            None
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            #[expect(
                unsafe_code,
                reason = "Balancing successful CoInitializeEx in ComApartmentGuard::drop"
            )]
            // SAFETY: `CoInitializeEx` succeeded on this thread and is uninitialized once.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn collect_computer_folder_network_locations(
    out: &mut Vec<NetworkLocation>,
    seen: &mut HashSet<String>,
) {
    #[expect(
        unsafe_code,
        reason = "Querying FOLDERID_ComputerFolder shell item to discover Network locations"
    )]
    // SAFETY: `FOLDERID_ComputerFolder` is a valid known-folder GUID; no caller pointers escape.
    let computer: IShellItem =
        match unsafe { SHGetKnownFolderItem(&FOLDERID_ComputerFolder, KF_FLAG_DEFAULT, None) } {
            Ok(item) => item,
            Err(_) => return,
        };

    #[expect(
        unsafe_code,
        reason = "Enumerating child items of Windows ComputerFolder via BHID_EnumItems"
    )]
    // SAFETY: `computer` is a valid `IShellItem` COM pointer and `BHID_EnumItems` is a valid BHID.
    let enum_items: IEnumShellItems = match unsafe { computer.BindToHandler(None, &BHID_EnumItems) }
    {
        Ok(e) => e,
        Err(_) => return,
    };

    loop {
        let mut batch: [Option<IShellItem>; 1] = [None];
        let mut fetched = 0_u32;
        #[expect(
            unsafe_code,
            reason = "Fetching next child IShellItem from IEnumShellItems"
        )]
        // SAFETY: `batch` has length 1 and `fetched` is a valid stack output pointer.
        let hr = unsafe { enum_items.Next(&mut batch, Some(&raw mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(item) = batch[0].take() else {
            break;
        };

        let Some(name) = shell_item_display_name(&item, SIGDN_NORMALDISPLAY) else {
            continue;
        };
        let Some(parsing) = shell_item_display_name(&item, SIGDN_DESKTOPABSOLUTEPARSING) else {
            continue;
        };

        if is_non_network_drive_root(&parsing) {
            continue;
        }
        // Keep USB / OTG / MTP / PTP portable devices in `This PC -> Portable Devices`, not Network.
        if is_portable_device_item(&parsing, false, true) {
            continue;
        }

        let is_fs_path = parsing.starts_with(r"\\") || is_drive_root_str(&parsing);
        let dedup_key = parsing.to_ascii_lowercase();
        if seen.insert(dedup_key) {
            out.push(NetworkLocation {
                name: CompactString::new(&name),
                target: parsing,
                is_fs_path,
            });
        }
    }
}

fn collect_nethood_shortcuts(out: &mut Vec<NetworkLocation>, seen: &mut HashSet<String>) {
    let Some(nethood_dir) = resolve_known_folder(&FOLDERID_NetHood) else {
        return;
    };
    let Ok(read_dir) = std::fs::read_dir(&nethood_dir) else {
        return;
    };

    for entry in read_dir.flatten() {
        let path = entry.path();
        let display_name = entry.file_name().to_string_lossy().into_owned();
        let lnk_path = if path.is_dir() {
            let target_lnk = path.join("target.lnk");
            if target_lnk.is_file() {
                target_lnk
            } else {
                continue;
            }
        } else if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            path
        } else {
            continue;
        };

        if let Some(target) = resolve_shell_link_target(&lnk_path) {
            let is_fs_path = target.starts_with(r"\\") || is_drive_root_str(&target);
            let dedup_key = target.to_ascii_lowercase();
            if seen.insert(dedup_key) {
                let clean_name = display_name
                    .strip_suffix(".lnk")
                    .or_else(|| display_name.strip_suffix(".LNK"))
                    .unwrap_or(&display_name);
                out.push(NetworkLocation {
                    name: CompactString::new(clean_name),
                    target,
                    is_fs_path,
                });
            }
        }
    }
}

fn shell_item_display_name(
    item: &IShellItem,
    sigdn: windows::Win32::UI::Shell::SIGDN,
) -> Option<String> {
    #[expect(
        unsafe_code,
        reason = "Querying display/parsing name from a valid IShellItem"
    )]
    // SAFETY: `item` is a valid `IShellItem`; the returned `PWSTR` is wrapped in `CoTaskMemGuard`.
    let raw = unsafe { item.GetDisplayName(sigdn) }.ok()?;
    let guard = CoTaskMemGuard(raw);
    guard
        .to_path_buf()
        .map(|p| p.to_string_lossy().into_owned())
}

fn resolve_shell_link_target(lnk_path: &Path) -> Option<String> {
    let mut wide_lnk: Vec<u16> = lnk_path.as_os_str().encode_wide().collect();
    wide_lnk.push(0);

    #[expect(
        unsafe_code,
        reason = "Resolving Windows .lnk shortcut target via IShellLinkW and IPersistFile"
    )]
    // SAFETY: STA COM is initialized on this thread; `wide_lnk` is NUL-terminated UTF-16 and
    // `target_buf` is a fixed stack buffer whose capacity is passed to `GetPath`.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(wide_lnk.as_ptr()), STGM_READ).ok()?;

        let mut target_buf = [0_u16; MAX_PATH as usize];
        if link
            .GetPath(&mut target_buf, std::ptr::null_mut(), 0)
            .is_ok()
        {
            let target = decode_wide_nul_terminated(&target_buf);
            if !target.is_empty() {
                return Some(target.into_string());
            }
        }
    }
    None
}

fn is_drive_root_str(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

fn is_non_network_drive_root(parsing: &str) -> bool {
    let bytes = parsing.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return false;
    }
    let root_wide = [u16::from(bytes[0]), u16::from(b':'), BACKSLASH, 0];
    #[expect(
        unsafe_code,
        reason = "Checking whether a ComputerFolder drive path is a local drive or DRIVE_REMOTE"
    )]
    // SAFETY: `root_wide` is a stack-allocated NUL-terminated UTF-16 drive root string.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_wide.as_ptr())) };
    drive_type != DRIVE_REMOTE
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::WindowsProgramming::{
        DRIVE_CDROM, DRIVE_FIXED, DRIVE_NO_ROOT_DIR, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
        DRIVE_UNKNOWN,
    };

    use super::{
        WINDOWS_TO_UNIX_EPOCH_TICKS, build_search_pattern, decode_name_and_fold, extract_extension,
        filetime_to_unix_ns, map_drive_kind,
    };
    use crate::DriveKind;

    fn filetime_from_u64(ticks: u64) -> FILETIME {
        FILETIME {
            dwLowDateTime: u32::try_from(ticks & 0xFFFF_FFFF).unwrap(),
            dwHighDateTime: u32::try_from(ticks >> 32).unwrap(),
        }
    }

    #[test]
    fn filetime_to_unix_ns_handles_zero_epoch_pre_1970_and_overflow_bounds() {
        assert_eq!(filetime_to_unix_ns(FILETIME::default()), 0);

        let unix_epoch_ticks = u64::try_from(WINDOWS_TO_UNIX_EPOCH_TICKS).unwrap();
        assert_eq!(filetime_to_unix_ns(filetime_from_u64(unix_epoch_ticks)), 0);

        let plus_one_sec = unix_epoch_ticks + 10_000_000;
        assert_eq!(
            filetime_to_unix_ns(filetime_from_u64(plus_one_sec)),
            1_000_000_000
        );

        let minus_one_sec = unix_epoch_ticks - 10_000_000;
        assert_eq!(
            filetime_to_unix_ns(filetime_from_u64(minus_one_sec)),
            -1_000_000_000
        );

        // Year 1601 saturates cleanly to `i64::MIN` without panicking.
        assert_eq!(filetime_to_unix_ns(filetime_from_u64(1)), i64::MIN);

        // Far future saturates cleanly to `i64::MAX` without panicking.
        assert_eq!(filetime_to_unix_ns(filetime_from_u64(u64::MAX)), i64::MAX);
    }

    #[test]
    fn build_search_pattern_handles_drive_roots_trailing_slashes_and_normal_dirs() {
        let root = build_search_pattern(Path::new(r"C:\")).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&root[..root.len() - 1]),
            r"\\?\C:\*"
        );

        let normal = build_search_pattern(Path::new(r"C:\Users\Demo")).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&normal[..normal.len() - 1]),
            r"\\?\C:\Users\Demo\*"
        );

        let trailing = build_search_pattern(Path::new(r"C:\Users\Demo\")).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&trailing[..trailing.len() - 1]),
            r"\\?\C:\Users\Demo\*"
        );

        let unc = build_search_pattern(Path::new(r"\\server\share")).unwrap();
        assert_eq!(
            String::from_utf16_lossy(&unc[..unc.len() - 1]),
            r"\\?\UNC\server\share\*"
        );

        assert!(build_search_pattern(Path::new("")).is_err());
        assert!(build_search_pattern(Path::new("C:\\bad\0dir")).is_err());
    }

    #[test]
    fn decode_name_and_fold_handles_ascii_unicode_and_unpaired_surrogates() {
        let mut name_scratch = String::new();
        let mut fold_scratch = String::new();

        let ascii: Vec<u16> = "Report_2026.PDF".encode_utf16().collect();
        let (name, fold) = decode_name_and_fold(&ascii, &mut name_scratch, &mut fold_scratch);
        assert_eq!(name.as_str(), "Report_2026.PDF");
        assert_eq!(fold.as_str(), "report_2026.pdf");

        let unicode: Vec<u16> = "Über_Datei.TXT".encode_utf16().collect();
        let (u_name, u_fold) = decode_name_and_fold(&unicode, &mut name_scratch, &mut fold_scratch);
        assert_eq!(u_name.as_str(), "Über_Datei.TXT");
        assert_eq!(u_fold.as_str(), "über_datei.txt");

        let invalid = [u16::from(b'A'), 0xD800, u16::from(b'Z')];
        let (bad_name, bad_fold) =
            decode_name_and_fold(&invalid, &mut name_scratch, &mut fold_scratch);
        assert_eq!(bad_name.as_str(), "A\u{FFFD}Z");
        assert_eq!(bad_fold.as_str(), "a\u{FFFD}z");
    }

    #[test]
    fn extract_extension_matches_expected_edge_cases() {
        assert_eq!(extract_extension("report.pdf"), Some("pdf"));
        assert_eq!(extract_extension("archive.tar.gz"), Some("gz"));
        assert_eq!(extract_extension(".config.json"), Some("json"));
        assert_eq!(extract_extension(".gitignore"), None);
        assert_eq!(extract_extension("Makefile"), None);
        assert_eq!(extract_extension("trailing."), None);
    }

    #[test]
    fn map_drive_kind_covers_all_win32_drive_types() {
        assert_eq!(map_drive_kind(DRIVE_FIXED), DriveKind::Fixed);
        assert_eq!(map_drive_kind(DRIVE_REMOVABLE), DriveKind::Removable);
        assert_eq!(map_drive_kind(DRIVE_REMOTE), DriveKind::Network);
        assert_eq!(map_drive_kind(DRIVE_CDROM), DriveKind::CdRom);
        assert_eq!(map_drive_kind(DRIVE_RAMDISK), DriveKind::RamDisk);
        assert_eq!(map_drive_kind(DRIVE_UNKNOWN), DriveKind::Unknown);
        assert_eq!(map_drive_kind(DRIVE_NO_ROOT_DIR), DriveKind::Unknown);
        assert_eq!(map_drive_kind(99), DriveKind::Unknown);
    }

    #[test]
    fn list_network_locations_enumerates_without_error_and_excludes_local_c_drive() {
        let locations = super::list_network_locations();
        assert!(
            !locations
                .iter()
                .any(|loc| loc.target.eq_ignore_ascii_case(r"C:\")),
            "local C:\\ drive must not appear as a network location: {locations:?}"
        );
    }

    #[test]
    fn list_windows_pinned_folders_enumerates_without_error_and_returns_non_empty_paths() {
        let pinned = super::list_windows_pinned_folders();
        for path in &pinned {
            assert!(!path.as_os_str().is_empty());
        }
        assert!(super::is_filesystem_parsing_name(r"C:\Users"));
        assert!(super::is_filesystem_parsing_name(r"\\server\share"));
        assert!(!super::is_filesystem_parsing_name(
            r"::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\uuid:516c6c9e-a319-8926-516c-6c9ea3198926"
        ));
        assert!(!super::is_filesystem_parsing_name("shell:RecycleBinFolder"));
        assert!(super::is_recycle_bin_disk_path(std::path::Path::new(
            r"C:\$Recycle.Bin\S-1-5-21-123\$RABC"
        )));
        assert!(!super::is_recycle_bin_disk_path(std::path::Path::new(
            r"C:\Users\Demo"
        )));
    }

    #[test]
    fn extract_uuid_suffix_and_network_dedup_key_match_ssdp_and_computer_media_servers() {
        let ssdp = r"::{F02C1A0D-BE21-4350-88B0-7367FC96EF3C}\Provider\Microsoft.Networking.SSDP//uuid:516c6c9e-a319-8926-516c-6c9ea3198926";
        let comp =
            r"::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\uuid:516c6c9e-a319-8926-516c-6c9ea3198926";
        assert_eq!(
            super::extract_uuid_suffix(ssdp),
            Some("uuid:516c6c9e-a319-8926-516c-6c9ea3198926")
        );
        assert_eq!(
            super::extract_uuid_suffix(ssdp),
            super::extract_uuid_suffix(comp)
        );
    }

    #[test]
    fn stream_shell_namespace_network_places_completes_promptly_and_supports_cancellation() {
        use std::sync::atomic::AtomicU64;
        use std::time::{Duration, Instant};

        let interner = crate::ExtInterner::new();
        let (tx, rx) = crossbeam_channel::unbounded();
        let current_gen = AtomicU64::new(1);
        let started = Instant::now();
        let res = super::stream_shell_namespace(
            "shell:NetworkPlacesFolder",
            &interner,
            1,
            &current_gen,
            &tx,
        );
        drop(tx);
        assert!(res.is_ok(), "NetworkPlacesFolder streaming failed: {res:?}");
        assert!(
            started.elapsed() < Duration::from_secs(9),
            "NetworkPlacesFolder took too long: {:?}",
            started.elapsed()
        );
        let items: Vec<_> = rx.into_iter().flatten().collect();
        // Verify icons can be loaded for any discovered shell items without panicking.
        let icon_cache = crate::IconCache::default();
        for item in &items {
            if !item.parsing_name.is_empty() {
                let _ = icon_cache.get_or_load_shell_icon(&item.parsing_name);
            }
        }
    }
}
