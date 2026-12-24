//! Streaming Win32 directory enumeration, logical drive discovery, and known user folders.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use compact_str::CompactString;
use crossbeam_channel::{SendTimeoutError, Sender, TrySendError};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, FILETIME, HANDLE, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetDiskFreeSpaceExW, GetDriveTypeW,
    GetFileAttributesW, GetLogicalDrives, GetVolumeInformationW, INVALID_FILE_ATTRIBUTES,
    WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SetThreadErrorMode, THREAD_ERROR_MODE,
};
use windows::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
    FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::{GUID, PCWSTR, PWSTR};

use crate::{
    DriveInfo, DriveKind, EntryFlags, ExtId, ExtInterner, FileEntry, FsError, QuickAccessKind,
    to_extended_win32_path,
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
        #[expect(
            unsafe_code,
            reason = "Querying Windows known folder path via SHGetKnownFolderPath"
        )]
        // SAFETY: `&raw const folder_id` is a valid pointer to a `GUID` value; the returned
        // `PWSTR` is immediately wrapped in `CoTaskMemGuard` so it is always freed via
        // `CoTaskMemFree`.
        match unsafe { SHGetKnownFolderPath(&raw const folder_id, KF_FLAG_DEFAULT, None) } {
            Ok(raw_pwstr) => {
                let guard = CoTaskMemGuard(raw_pwstr);
                if let Some(path) = guard.to_path_buf() {
                    result.push((kind, path));
                }
            }
            Err(err) => {
                tracing::debug!(
                    ?kind,
                    code = format_args!("0x{:08x}", win32_code_from_error(&err)),
                    "SHGetKnownFolderPath skipped unavailable folder"
                );
            }
        }
    }
    result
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
}
