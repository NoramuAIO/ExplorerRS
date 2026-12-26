//! Streaming Win32 directory enumeration, logical drive discovery, and known user folders.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use compact_str::CompactString;
use crossbeam_channel::{SendTimeoutError, Sender, TrySendError};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, FILETIME, HANDLE, MAX_PATH, PROPERTYKEY,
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
use windows::Win32::UI::Shell::{
    BHID_EnumItems, FOLDERID_ComputerFolder, FOLDERID_Desktop, FOLDERID_Documents,
    FOLDERID_Downloads, FOLDERID_Music, FOLDERID_NetHood, FOLDERID_NetworkFolder,
    FOLDERID_Pictures, FOLDERID_RecycleBinFolder, FOLDERID_Videos, IEnumShellItems, IShellItem,
    IShellItem2, IShellLinkW, KF_FLAG_DEFAULT, SHCreateItemFromParsingName, SHGetKnownFolderItem,
    SHGetKnownFolderPath, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
    ShellLink,
};
use windows::core::{GUID, Interface, PCWSTR, PWSTR, w};

use crate::{
    DriveInfo, DriveKind, EntryFlags, ExtId, ExtInterner, FileEntry, FsError, NetworkLocation,
    QuickAccessKind, ShellEntry, to_extended_win32_path,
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

/// Enumerates mounted Windows logical drives (`A:\` through `Z:\`) with media kind, volume
/// label, filesystem name, and capacity metadata.
///
/// Unready drives (such as empty optical drives or disconnected network shares) are still
/// returned with zeroed capacity and empty label/filesystem metadata rather than failing the
/// entire enumeration.
///
/// # Errors
///
/// Returns [`FsError::Win32`] if `GetLogicalDrives` fails with a non-zero Win32 error code.
pub fn list_drives() -> Result<Vec<DriveInfo>, FsError> {
    #[expect(
        unsafe_code,
        reason = "Querying active Windows logical drive bitmask via GetLogicalDrives"
    )]
    // SAFETY: `GetLogicalDrives` takes no pointers or handles and returns a bitmask.
    let mask = unsafe { GetLogicalDrives() };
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
        if (mask & (1_u32 << bit)) != 0 {
            drives.push(probe_drive(b'A' + bit));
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

fn probe_drive(letter: u8) -> DriveInfo {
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

    let mut free_bytes = 0_u64;
    let mut total_bytes = 0_u64;
    #[expect(
        unsafe_code,
        reason = "Querying logical drive capacity via Win32 GetDiskFreeSpaceExW"
    )]
    // SAFETY: `root_wide` is NUL-terminated and both output pointers reference valid stack `u64`s.
    if let Err(err) = unsafe {
        GetDiskFreeSpaceExW(
            root_pcwstr,
            Some(&raw mut free_bytes),
            Some(&raw mut total_bytes),
            None,
        )
    } {
        tracing::debug!(
            drive = %root.display(),
            code = format_args!("0x{:08x}", win32_code_from_error(&err)),
            "GetDiskFreeSpaceExW unavailable for drive"
        );
        free_bytes = 0;
        total_bytes = 0;
    }

    let mut label_buf = [0_u16; VOLUME_INFO_BUF_LEN];
    let mut fs_buf = [0_u16; VOLUME_INFO_BUF_LEN];
    #[expect(
        unsafe_code,
        reason = "Querying volume label and filesystem name via Win32 GetVolumeInformationW"
    )]
    // SAFETY: `root_wide` is NUL-terminated and both mutable slices are valid stack buffers.
    let (label, fs_name) = match unsafe {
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
            decode_wide_nul_terminated(&label_buf),
            decode_wide_nul_terminated(&fs_buf),
        ),
        Err(err) => {
            tracing::debug!(
                drive = %root.display(),
                code = format_args!("0x{:08x}", win32_code_from_error(&err)),
                "GetVolumeInformationW unavailable for drive"
            );
            (CompactString::const_new(""), CompactString::const_new(""))
        }
    };

    DriveInfo {
        root,
        label,
        fs_name,
        kind,
        total_bytes,
        free_bytes,
    }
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
/// devices) via `IShellItem` and `BHID_EnumItems`.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `parsing_name` is empty or contains an interior NUL.
/// - Returns [`FsError::Win32`] if COM initialization, shell item binding, or enumeration fails.
#[expect(
    clippy::too_many_lines,
    reason = "Enumerates virtual Windows Shell namespaces with size and modification date properties"
)]
pub fn list_shell_namespace(
    parsing_name: &str,
    interner: &ExtInterner,
) -> Result<Vec<ShellEntry>, FsError> {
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

    if parsing_name.is_empty() || parsing_name.contains('\0') {
        return Err(FsError::InvalidPath(PathBuf::from(parsing_name)));
    }

    let Some(_com) = ComApartmentGuard::init_sta() else {
        return Err(FsError::Win32 {
            api: "CoInitializeEx",
            code: 0,
            path: Some(PathBuf::from(parsing_name)),
        });
    };

    let folder_item: IShellItem = if parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder") {
        #[expect(
            unsafe_code,
            reason = "Opening FOLDERID_RecycleBinFolder shell item for native Recycle Bin browsing"
        )]
        // SAFETY: STA COM is active and `FOLDERID_RecycleBinFolder` is a valid known-folder GUID.
        unsafe {
            SHGetKnownFolderItem(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None)
        }
    } else if parsing_name.eq_ignore_ascii_case("shell:NetworkPlacesFolder") {
        #[expect(
            unsafe_code,
            reason = "Opening FOLDERID_NetworkFolder shell item for native Network browsing"
        )]
        // SAFETY: STA COM is active and `FOLDERID_NetworkFolder` is a valid known-folder GUID.
        unsafe {
            SHGetKnownFolderItem(&FOLDERID_NetworkFolder, KF_FLAG_DEFAULT, None)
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

    let mut entries = Vec::new();
    let folder_stream_mask = SFGAO_FOLDER | SFGAO_STREAM;

    loop {
        let mut batch: [Option<IShellItem>; 1] = [None];
        let mut fetched = 0_u32;
        #[expect(
            unsafe_code,
            reason = "Fetching next child IShellItem from virtual Shell IEnumShellItems"
        )]
        // SAFETY: `batch` has length 1 and `fetched` is a valid stack output pointer.
        let hr = unsafe { enum_items.Next(&mut batch, Some(&raw mut fetched)) };
        if hr.is_err() || fetched == 0 {
            break;
        }
        let Some(item) = batch[0].take() else {
            break;
        };

        let Some(display) = shell_item_display_name(&item, SIGDN_NORMALDISPLAY) else {
            continue;
        };
        let child_parsing = shell_item_display_name(&item, SIGDN_DESKTOPABSOLUTEPARSING)
            .or_else(|| shell_item_display_name(&item, SIGDN_FILESYSPATH))
            .unwrap_or_default();

        #[expect(
            unsafe_code,
            reason = "Querying SFGAO_FOLDER | SFGAO_STREAM attributes on Shell child item"
        )]
        // SAFETY: `item` is a valid `IShellItem` COM interface pointer.
        let attrs = unsafe { item.GetAttributes(folder_stream_mask) }.unwrap_or(SFGAO_FLAGS(0));
        let is_dir =
            (attrs & SFGAO_FOLDER) != SFGAO_FLAGS(0) && (attrs & SFGAO_STREAM) == SFGAO_FLAGS(0);

        let (size, modified_ns) = if let Ok(item2) = item.cast::<IShellItem2>() {
            #[expect(
                unsafe_code,
                reason = "Reading PKEY_Size and PKEY_DateModified from IShellItem2"
            )]
            // SAFETY: `item2` is a valid `IShellItem2` and property keys are static.
            let sz = if is_dir {
                0
            } else {
                unsafe { item2.GetUInt64(&PKEY_SIZE) }.unwrap_or(0)
            };
            #[expect(
                unsafe_code,
                reason = "Reading PKEY_DateModified FILETIME from IShellItem2"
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

        entries.push(ShellEntry {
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
        });
    }

    Ok(entries)
}

/// Discovers Windows Quick Access pinned folders (`shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}`)
/// whose `System.Home.IsPinned` shell property is `true`.
///
/// Only existing filesystem folder paths are returned, deduplicated case-insensitively.
#[must_use]
pub fn list_windows_pinned_folders() -> Vec<PathBuf> {
    // `System.Home.IsPinned` (`{446D16B1-8DAD-4870-A748-402EA43D788C}`, PID 2).
    const PKEY_HOME_IS_PINNED: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x446D_16B1_8DAD_4870_A748_402E_A43D_788C),
        pid: 2,
    };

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
        // SAFETY: `item2` is a valid `IShellItem2` and `PKEY_HOME_IS_PINNED` is a static key.
        let is_pinned =
            unsafe { item2.GetBool(&PKEY_HOME_IS_PINNED) }.is_ok_and(windows::core::BOOL::as_bool);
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
    }
}
