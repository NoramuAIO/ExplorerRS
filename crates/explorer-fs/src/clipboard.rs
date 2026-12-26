//! Native Windows system clipboard integration (`CF_HDROP` + `Preferred DropEffect`) for
//! cross-application file and folder Copy, Cut, and Paste (`Ctrl+C`, `Ctrl+X`, `Ctrl+V`).

use std::ffi::{OsString, c_void};
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT, WIN32_ERROR};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_MOVE, OleGetClipboard, OleInitialize, OleUninitialize,
};
use windows::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows::core::{BOOL, w};

use crate::FsError;
use crate::drag_drop::{
    extract_hdrop_paths, extract_virtual_files_from_data_object, file_group_descriptor_w_format,
};

/// File transfer mode recorded in the Windows Shell `Preferred DropEffect` clipboard format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemClipboardOp {
    /// Copy files/folders (`DROPEFFECT_COPY`).
    Copy,
    /// Cut/move files/folders (`DROPEFFECT_MOVE`).
    Cut,
}

/// Snapshot of filesystem paths currently stored on the Windows system clipboard (`CF_HDROP`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemClipboardFiles {
    /// Preferred transfer operation (`Cut` when `Preferred DropEffect` indicates move-only, else
    /// `Copy`).
    pub op: SystemClipboardOp,
    /// File and folder paths read from `CF_HDROP`.
    pub paths: Vec<PathBuf>,
    /// Clipboard sequence number (`GetClipboardSequenceNumber`) captured while reading.
    pub sequence: u32,
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open(owner_hwnd: Option<isize>) -> Result<Self, FsError> {
        let hwnd = owner_hwnd.map(hwnd_from_isize);
        let mut last_err = None;
        // Another application (Windows Clipboard History, Explorer, antivirus, RDP) can briefly
        // hold the clipboard open for a few milliseconds; retry briefly before giving up.
        for attempt in 0..8 {
            #[expect(unsafe_code, reason = "Opening Win32 system clipboard with RAII guard")]
            // SAFETY: `hwnd` is either `None` or a live top-level window handle; `CloseClipboard`
            // is guaranteed by `Drop`.
            match unsafe { OpenClipboard(hwnd) } {
                Ok(()) => return Ok(Self),
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 7 {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        let code = last_err.map_or(5, |err| win32_code(&err));
        Err(FsError::Win32 {
            api: "OpenClipboard",
            code,
            path: None,
        })
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        #[expect(unsafe_code, reason = "Closing Win32 system clipboard on guard drop")]
        // SAFETY: Balances the successful `OpenClipboard` in `ClipboardGuard::open`.
        let _ = unsafe { CloseClipboard() };
    }
}

/// RAII wrapper for an `HGLOBAL` block not yet transferred to Windows via `SetClipboardData`.
struct OwnedHGlobal(HGLOBAL);

impl OwnedHGlobal {
    fn alloc_and_copy(bytes: &[u8]) -> Result<Self, FsError> {
        #[expect(
            unsafe_code,
            reason = "Allocating moveable global memory for Win32 clipboard data"
        )]
        // SAFETY: `GlobalAlloc` with `GMEM_MOVEABLE | GMEM_ZEROINIT` returns a valid `HGLOBAL`.
        let hglobal =
            unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len()) }.map_err(|err| {
                FsError::Win32 {
                    api: "GlobalAlloc",
                    code: win32_code(&err),
                    path: None,
                }
            })?;
        let guard = Self(hglobal);

        #[expect(
            unsafe_code,
            reason = "Locking global clipboard buffer to copy payload bytes"
        )]
        // SAFETY: `guard.0` is freshly allocated with at least `bytes.len()` bytes.
        let ptr = unsafe { GlobalLock(guard.0) };
        if ptr.is_null() {
            return Err(FsError::Win32 {
                api: "GlobalLock",
                code: 8, // ERROR_NOT_ENOUGH_MEMORY
                path: None,
            });
        }
        #[expect(
            unsafe_code,
            reason = "Copying serialized clipboard payload into locked HGLOBAL buffer"
        )]
        // SAFETY: `ptr` points to `bytes.len()` writable bytes and does not overlap `bytes`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(guard.0);
        }
        Ok(guard)
    }

    /// Transfers ownership of the `HGLOBAL` to Windows after a successful `SetClipboardData`.
    fn leak_to_clipboard(self) {
        std::mem::forget(self);
    }
}

impl Drop for OwnedHGlobal {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            #[expect(
                unsafe_code,
                reason = "Freeing un-transferred HGLOBAL if clipboard write failed"
            )]
            // SAFETY: `self.0` was allocated by `GlobalAlloc` and was never transferred to Windows.
            let _ = unsafe { GlobalFree(Some(self.0)) };
        }
    }
}

/// Returns the current Win32 clipboard sequence number without locking the clipboard.
#[must_use]
pub fn clipboard_sequence_number() -> u32 {
    #[expect(
        unsafe_code,
        reason = "Lock-free read of Windows clipboard change sequence counter"
    )]
    // SAFETY: `GetClipboardSequenceNumber` takes no arguments and is thread-safe.
    unsafe {
        GetClipboardSequenceNumber()
    }
}

/// Returns `true` if the Windows system clipboard currently contains real files (`CF_HDROP`) or
/// virtual archive/shell files (`FileGroupDescriptorW`, e.g., from 7-Zip, `WinRAR`, Windows Explorer
/// `.zip`, or Outlook).
///
/// This is a lock-free Win32 check suitable for UI enablement checks (Paste button / menu).
#[must_use]
pub fn has_clipboard_files() -> bool {
    #[expect(
        unsafe_code,
        reason = "Lock-free check for CF_HDROP or FileGroupDescriptorW on Windows system clipboard"
    )]
    // SAFETY: `IsClipboardFormatAvailable` does not lock or modify the clipboard.
    unsafe {
        if IsClipboardFormatAvailable(u32::from(CF_HDROP.0)).is_ok() {
            return true;
        }
        let fgd = u32::from(file_group_descriptor_w_format());
        fgd != 0 && IsClipboardFormatAvailable(fgd).is_ok()
    }
}

/// Writes `paths` to the Windows system clipboard using `CF_HDROP` and `Preferred DropEffect` so
/// files and folders copied or cut in `ExplorerRS` can be pasted into Windows File Explorer,
/// Desktop, Discord, browsers, VS Code, or another `ExplorerRS` window.
///
/// Intentionally omits `CF_UNICODETEXT` (matching Windows File Explorer) so chat and editor apps
/// attach the actual files rather than pasting raw path strings.
///
/// Returns the updated Windows clipboard sequence number on success.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `paths` is empty or contains no valid non-empty paths.
/// - Returns [`FsError::Win32`] if opening or writing to the Windows clipboard fails.
pub fn write_clipboard_files(
    paths: &[PathBuf],
    op: SystemClipboardOp,
    owner_hwnd: Option<isize>,
) -> Result<u32, FsError> {
    let drop_bytes = encode_dropfiles_utf16(paths)?;
    let effect_dword: u32 = match op {
        SystemClipboardOp::Copy => DROPEFFECT_COPY.0,
        SystemClipboardOp::Cut => DROPEFFECT_MOVE.0,
    };
    let effect_bytes = effect_dword.to_le_bytes();

    let hdrop_mem = OwnedHGlobal::alloc_and_copy(&drop_bytes)?;
    let effect_mem = OwnedHGlobal::alloc_and_copy(&effect_bytes)?;

    let _clip = ClipboardGuard::open(owner_hwnd)?;

    #[expect(
        unsafe_code,
        reason = "Clearing existing system clipboard data before writing CF_HDROP"
    )]
    // SAFETY: Clipboard is open via `_clip`.
    unsafe { EmptyClipboard() }.map_err(|err| FsError::Win32 {
        api: "EmptyClipboard",
        code: win32_code(&err),
        path: None,
    })?;

    #[expect(
        unsafe_code,
        reason = "Publishing CF_HDROP file list to Windows system clipboard"
    )]
    // SAFETY: Clipboard is open and `hdrop_mem.0` is a valid unlocked `HGLOBAL`.
    unsafe { SetClipboardData(u32::from(CF_HDROP.0), Some(HANDLE(hdrop_mem.0.0))) }.map_err(
        |err| FsError::Win32 {
            api: "SetClipboardData(CF_HDROP)",
            code: win32_code(&err),
            path: None,
        },
    )?;
    // Windows now owns `hdrop_mem`.
    hdrop_mem.leak_to_clipboard();

    let pref_fmt = preferred_drop_effect_format();
    if pref_fmt != 0 {
        #[expect(
            unsafe_code,
            reason = "Publishing Preferred DropEffect DWORD (copy vs cut) to Windows system clipboard"
        )]
        // SAFETY: Clipboard is open and `effect_mem.0` is a valid unlocked `HGLOBAL`.
        if unsafe { SetClipboardData(pref_fmt, Some(HANDLE(effect_mem.0.0))) }.is_ok() {
            effect_mem.leak_to_clipboard();
        }
    }

    Ok(clipboard_sequence_number())
}

/// Reads file paths (`CF_HDROP`) or virtual shell/archive files (`FileGroupDescriptorW` +
/// `FileContents` via `OleGetClipboard` — used by 7-Zip, `WinRAR`, Windows Explorer `.zip`, and
/// Outlook) along with the cut/copy transfer mode (`Preferred DropEffect`) from the Windows system
/// clipboard.
///
/// Returns `None` if the clipboard does not currently contain files or cannot be opened.
#[must_use]
pub fn read_clipboard_files(owner_hwnd: Option<isize>) -> Option<SystemClipboardFiles> {
    if !has_clipboard_files() {
        return None;
    }

    let mut fallback_op = SystemClipboardOp::Copy;
    let sequence = clipboard_sequence_number();

    if let Ok(_clip) = ClipboardGuard::open(owner_hwnd) {
        let open_seq = clipboard_sequence_number();
        fallback_op = read_preferred_drop_effect_open().unwrap_or(SystemClipboardOp::Copy);
        if let Some(paths) = read_open_hdrop_paths() {
            return Some(SystemClipboardFiles {
                op: fallback_op,
                paths,
                sequence: open_seq,
            });
        }
    }

    // Virtual files (`FileGroupDescriptorW` + `FileContents` from 7-Zip / WinRAR / Windows `.zip`)
    // or COM-backed delayed `CF_HDROP` via `OleGetClipboard`.
    let ole_paths = read_ole_clipboard_files();
    if ole_paths.is_empty() {
        return None;
    }
    Some(SystemClipboardFiles {
        op: fallback_op,
        paths: ole_paths,
        sequence,
    })
}

fn read_open_hdrop_paths() -> Option<Vec<PathBuf>> {
    #[expect(
        unsafe_code,
        reason = "Reading CF_HDROP handle from open Windows system clipboard"
    )]
    // SAFETY: Clipboard is open by caller; handle remains valid until `CloseClipboard`.
    let handle = unsafe { GetClipboardData(u32::from(CF_HDROP.0)) }.ok()?;
    if handle.0.is_null() {
        return None;
    }

    let hdrop = HDROP(handle.0);
    #[expect(
        unsafe_code,
        reason = "Querying file count from CF_HDROP via DragQueryFileW"
    )]
    // SAFETY: `hdrop` is owned by the open clipboard.
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
    if count == 0 {
        return None;
    }

    let mut paths = Vec::with_capacity(count as usize);
    for idx in 0..count {
        #[expect(
            unsafe_code,
            reason = "Querying UTF-16 path length from CF_HDROP via DragQueryFileW"
        )]
        // SAFETY: `idx < count` and `hdrop` is valid while clipboard is open.
        let chars = unsafe { DragQueryFileW(hdrop, idx, None) };
        if chars == 0 {
            continue;
        }
        let mut buf = vec![0_u16; chars as usize + 1];
        #[expect(
            unsafe_code,
            reason = "Copying UTF-16 file path from CF_HDROP via DragQueryFileW"
        )]
        // SAFETY: `buf` has capacity `chars + 1` including NUL terminator.
        let written = unsafe { DragQueryFileW(hdrop, idx, Some(&mut buf)) } as usize;
        if written > 0 {
            let os = OsString::from_wide(&buf[..written.min(buf.len())]);
            paths.push(PathBuf::from(os));
        }
    }
    if paths.is_empty() { None } else { Some(paths) }
}

fn read_ole_clipboard_files() -> Vec<PathBuf> {
    struct OleGuard(bool);
    impl Drop for OleGuard {
        fn drop(&mut self) {
            if self.0 {
                #[expect(unsafe_code, reason = "Balancing OleInitialize for OleGetClipboard")]
                // SAFETY: `OleInitialize` succeeded on this thread.
                unsafe {
                    OleUninitialize();
                }
            }
        }
    }

    #[expect(
        unsafe_code,
        reason = "Initializing OLE on current STA thread for OleGetClipboard"
    )]
    // SAFETY: `OleInitialize(None)` is safe on any STA thread.
    let ole_ok = unsafe { OleInitialize(None) }.is_ok();
    let _guard = OleGuard(ole_ok);

    #[expect(
        unsafe_code,
        reason = "Retrieving COM IDataObject from Windows clipboard via OleGetClipboard"
    )]
    // SAFETY: OLE/COM is active on this thread.
    let Ok(data_obj) = (unsafe { OleGetClipboard() }) else {
        return Vec::new();
    };

    let hdrop = extract_hdrop_paths(&data_obj);
    if !hdrop.is_empty() {
        return hdrop;
    }
    extract_virtual_files_from_data_object(&data_obj)
}

/// Empties the Windows system clipboard if its sequence number still matches `expected_sequence`
/// (used after completing a Cut + Paste so pressing `Ctrl+V` again will not re-move moved files).
pub fn clear_clipboard_if_sequence(expected_sequence: u32, owner_hwnd: Option<isize>) {
    if clipboard_sequence_number() != expected_sequence {
        return;
    }
    let Ok(_clip) = ClipboardGuard::open(owner_hwnd) else {
        return;
    };
    if clipboard_sequence_number() != expected_sequence {
        return;
    }
    #[expect(
        unsafe_code,
        reason = "Clearing system clipboard after Cut+Paste completion"
    )]
    // SAFETY: Clipboard is open via `_clip`.
    let _ = unsafe { EmptyClipboard() };
}

fn read_preferred_drop_effect_open() -> Option<SystemClipboardOp> {
    let pref_fmt = preferred_drop_effect_format();
    if pref_fmt == 0 {
        return None;
    }
    #[expect(
        unsafe_code,
        reason = "Checking Preferred DropEffect format on open Windows system clipboard"
    )]
    // SAFETY: Clipboard is held open by caller.
    if unsafe { IsClipboardFormatAvailable(pref_fmt) }.is_err() {
        return None;
    }
    #[expect(
        unsafe_code,
        reason = "Reading Preferred DropEffect DWORD from open Windows system clipboard"
    )]
    // SAFETY: Clipboard is held open by caller; returned handle stays valid until `CloseClipboard`.
    let handle = unsafe { GetClipboardData(pref_fmt) }.ok()?;
    if handle.0.is_null() {
        return None;
    }
    let hglobal = HGLOBAL(handle.0);
    #[expect(
        unsafe_code,
        reason = "Reading 4-byte Preferred DropEffect DWORD via GlobalLock"
    )]
    // SAFETY: `hglobal` is a valid clipboard global memory handle while clipboard is open.
    let dword = unsafe {
        let size = GlobalSize(hglobal);
        if size < size_of::<u32>() {
            return None;
        }
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            return None;
        }
        let val = std::ptr::read_unaligned(ptr.cast::<u32>());
        let _ = GlobalUnlock(hglobal);
        val
    };

    Some(decode_preferred_drop_effect(dword))
}

/// Decodes a Windows `Preferred DropEffect` DWORD into [`SystemClipboardOp`].
#[must_use]
const fn decode_preferred_drop_effect(dword: u32) -> SystemClipboardOp {
    // Only treat as Cut when MOVE is set and COPY is not also preferred.
    if (dword & DROPEFFECT_MOVE.0) != 0 && (dword & DROPEFFECT_COPY.0) == 0 {
        SystemClipboardOp::Cut
    } else {
        SystemClipboardOp::Copy
    }
}

fn preferred_drop_effect_format() -> u32 {
    static FORMAT_ID: OnceLock<u32> = OnceLock::new();
    *FORMAT_ID.get_or_init(|| {
        #[expect(
            unsafe_code,
            reason = "Registering standard Windows Shell Preferred DropEffect clipboard format"
        )]
        // SAFETY: Static NUL-terminated UTF-16 string literal.
        unsafe {
            RegisterClipboardFormatW(w!("Preferred DropEffect"))
        }
    })
}

fn encode_dropfiles_utf16(paths: &[PathBuf]) -> Result<Vec<u8>, FsError> {
    if paths.is_empty() {
        return Err(FsError::InvalidPath(PathBuf::new()));
    }

    let mut wide_list: Vec<u16> = Vec::new();
    let mut valid_count = 0_usize;
    for path in paths {
        let normalized = strip_extended_win32_prefix(path);
        if normalized.as_os_str().is_empty() {
            continue;
        }
        let start_len = wide_list.len();
        let mut has_nul = false;
        for unit in normalized.as_os_str().encode_wide() {
            if unit == 0 {
                has_nul = true;
                break;
            }
            wide_list.push(unit);
        }
        if has_nul {
            wide_list.truncate(start_len);
            continue;
        }
        wide_list.push(0);
        valid_count += 1;
    }

    if valid_count == 0 {
        return Err(FsError::InvalidPath(PathBuf::new()));
    }
    // Double-NUL terminator required by `DROPFILES`.
    wide_list.push(0);

    #[allow(clippy::cast_possible_truncation)]
    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: BOOL(0),
        fWide: BOOL(1),
    };

    let mut bytes = Vec::with_capacity(size_of::<DROPFILES>() + wide_list.len() * size_of::<u16>());
    #[expect(
        unsafe_code,
        reason = "Serializing repr(C) Win32 DROPFILES header into contiguous byte buffer"
    )]
    // SAFETY: `DROPFILES` is a plain-old-data Win32 FFI struct with no padding invariants violated
    // when read as bytes after full field initialization.
    let header_bytes = unsafe {
        std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>())
    };
    bytes.extend_from_slice(header_bytes);
    for unit in wide_list {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(bytes)
}

/// Strips extended-length Win32 prefixes (`\\?\` and `\\?\UNC\`) and normalizes `/` to `\` so
/// external apps (Windows Explorer, Desktop, Discord, 7-Zip, `WinRAR`) receive standard Win32 paths
/// in `CF_HDROP`.
fn strip_extended_win32_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy().replace('/', "\\");
    if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    PathBuf::from(raw)
}

fn hwnd_from_isize(raw: isize) -> HWND {
    HWND(std::ptr::without_provenance_mut::<c_void>(
        raw.cast_unsigned(),
    ))
}

fn win32_code(err: &windows::core::Error) -> u32 {
    WIN32_ERROR::from_error(err).map_or_else(|| err.code().0.cast_unsigned(), |code| code.0)
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;
    use std::path::{Path, PathBuf};

    use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
    use windows::Win32::UI::Shell::DROPFILES;

    use super::{
        SystemClipboardOp, decode_preferred_drop_effect, encode_dropfiles_utf16,
        strip_extended_win32_prefix,
    };

    #[test]
    fn encodes_dropfiles_with_wide_flag_double_nul_and_strips_extended_prefixes() {
        let paths = vec![
            PathBuf::from(r"\\?\C:\Users\Mustafa\Örnek Dosya.txt"),
            PathBuf::from(r"\\?\UNC\server\share\rapor.pdf"),
        ];
        let buf = encode_dropfiles_utf16(&paths).expect("valid paths must encode");
        assert!(buf.len() > size_of::<DROPFILES>());

        let p_files = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        assert_eq!(p_files as usize, size_of::<DROPFILES>());

        let wide_offset = size_of::<DROPFILES>();
        let wide_units: Vec<u16> = buf[wide_offset..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        // Must end with double-NUL (`0, 0`).
        assert!(wide_units.ends_with(&[0, 0]));

        let parts: Vec<String> = wide_units[..wide_units.len() - 2]
            .split(|&u| u == 0)
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(
            parts,
            vec![
                r"C:\Users\Mustafa\Örnek Dosya.txt".to_owned(),
                r"\\server\share\rapor.pdf".to_owned(),
            ]
        );
    }

    #[test]
    fn decodes_copy_cut_and_combined_drop_effects() {
        assert_eq!(
            decode_preferred_drop_effect(DROPEFFECT_COPY.0),
            SystemClipboardOp::Copy
        );
        assert_eq!(
            decode_preferred_drop_effect(DROPEFFECT_COPY.0 | DROPEFFECT_LINK.0),
            SystemClipboardOp::Copy
        );
        assert_eq!(
            decode_preferred_drop_effect(DROPEFFECT_MOVE.0),
            SystemClipboardOp::Cut
        );
        // Combined COPY|MOVE means copy-preferred; must never silently destructively move.
        assert_eq!(
            decode_preferred_drop_effect(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0),
            SystemClipboardOp::Copy
        );
    }

    #[test]
    fn strip_extended_prefix_handles_drive_unc_and_normal_paths() {
        assert_eq!(
            strip_extended_win32_prefix(Path::new(r"\\?\D:\Games\test.exe")),
            PathBuf::from(r"D:\Games\test.exe")
        );
        assert_eq!(
            strip_extended_win32_prefix(Path::new(r"\\?\UNC\wsl.localhost\Ubuntu\home")),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home")
        );
        assert_eq!(
            strip_extended_win32_prefix(Path::new(r"C:\Windows\System32")),
            PathBuf::from(r"C:\Windows\System32")
        );
    }

    #[test]
    #[ignore = "mutates the live Windows desktop clipboard; run explicitly with --ignored"]
    fn live_win32_clipboard_copy_and_cut_roundtrip() {
        use super::{
            clear_clipboard_if_sequence, has_clipboard_files, read_clipboard_files,
            write_clipboard_files,
        };

        let sample = vec![
            PathBuf::from(r"C:\Windows\notepad.exe"),
            PathBuf::from(r"C:\Windows\System32"),
        ];

        let copy_seq = write_clipboard_files(&sample, SystemClipboardOp::Copy, None)
            .expect("writing Copy CF_HDROP must succeed");
        assert!(has_clipboard_files());
        let read_copy = read_clipboard_files(None).expect("reading Copy CF_HDROP must succeed");
        assert_eq!(read_copy.op, SystemClipboardOp::Copy);
        assert_eq!(read_copy.paths, sample);
        assert_eq!(read_copy.sequence, copy_seq);

        let cut_seq = write_clipboard_files(&sample, SystemClipboardOp::Cut, None)
            .expect("writing Cut CF_HDROP must succeed");
        let read_cut = read_clipboard_files(None).expect("reading Cut CF_HDROP must succeed");
        assert_eq!(read_cut.op, SystemClipboardOp::Cut);
        assert_eq!(read_cut.paths, sample);
        assert_eq!(read_cut.sequence, cut_seq);

        clear_clipboard_if_sequence(cut_seq, None);
        assert!(!has_clipboard_files());
    }
}
