//! Extended-length Win32 UTF-16 path formatting and canonicalization helpers.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::FsError;

const SLASH: u16 = b'/' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const COLON: u16 = b':' as u16;
const QUESTION: u16 = b'?' as u16;
const DOT: u16 = b'.' as u16;
const SPACE: u16 = b' ' as u16;
const MAX_WIN32_LEGACY_PATH_UNITS: usize = 260;

const VERBATIM_PREFIX: [u16; 4] = [BACKSLASH, BACKSLASH, QUESTION, BACKSLASH];
const DEVICE_PREFIX: [u16; 4] = [BACKSLASH, BACKSLASH, DOT, BACKSLASH];
const VERBATIM_UNC_PREFIX: [u16; 8] = [
    BACKSLASH,
    BACKSLASH,
    QUESTION,
    BACKSLASH,
    b'U' as u16,
    b'N' as u16,
    b'C' as u16,
    BACKSLASH,
];

/// Converts a Windows [`Path`] into a NUL-terminated UTF-16 extended-length Win32 path.
///
/// - Paths already starting with `\\?\` or `\\.\` keep their existing prefix.
/// - UNC paths (`\\server\share\...`) are converted to `\\?\UNC\server\share\...`.
/// - Local absolute paths (`C:\...`) are converted to `\\?\C:\...`.
/// - Relative paths are resolved via [`std::path::absolute`] before applying `\\?\` or `\\?\UNC\`.
/// - Forward slashes (`/`) are normalized to backslashes (`\`), lexical `.`/`..` segments are
///   collapsed for non-verbatim paths, and a single trailing `0u16` NUL terminator is appended.
#[must_use]
pub fn to_extended_win32_path(path: &Path) -> Vec<u16> {
    if path.as_os_str().is_empty() {
        return vec![0];
    }

    let raw = encode_normalized_wide(path);
    if let Some(formatted) = format_known_wide(&raw) {
        return formatted;
    }

    if let Ok(abs) = std::path::absolute(path) {
        let abs_wide = encode_normalized_wide(&abs);
        if let Some(formatted) = format_known_wide(&abs_wide) {
            return formatted;
        }
    }

    let mut fallback = raw;
    fallback.push(0);
    fallback
}

/// Canonicalizes an existing Windows path, resolving symlinks and relative segments without
/// panicking.
///
/// Paths longer than `MAX_PATH` (`260` UTF-16 code units) are transparently retried using their
/// extended `\\?\` form. When the canonical result fits safely within legacy Win32 path rules,
/// the `\\?\` (or `\\?\UNC\`) verbatim prefix is simplified to standard Win32 syntax (`C:\...`
/// or `\\server\share\...`); long or special paths retain their `\\?\` prefix so subsequent OS
/// operations continue to succeed.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `path` is empty or contains an interior NUL character.
/// - Returns [`FsError::Io`] if `path` does not exist or cannot be resolved by the OS.
pub fn canonicalize_win32(path: &Path) -> Result<PathBuf, FsError> {
    if path.as_os_str().is_empty() || path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(FsError::InvalidPath(path.to_path_buf()));
    }

    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(simplify_verbatim_win32_path(canonical)),
        Err(first_err) => {
            let extended_wide = to_extended_win32_path(path);
            let extended_slice = extended_wide.strip_suffix(&[0]).unwrap_or(&extended_wide);
            let extended_path = PathBuf::from(OsString::from_wide(extended_slice));

            if extended_path != path
                && let Ok(canonical) = std::fs::canonicalize(&extended_path)
            {
                return Ok(simplify_verbatim_win32_path(canonical));
            }

            Err(FsError::Io {
                path: path.to_path_buf(),
                source: first_err,
            })
        }
    }
}

fn encode_normalized_wide(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .map(|unit| if unit == SLASH { BACKSLASH } else { unit })
        .collect()
}

fn format_known_wide(raw: &[u16]) -> Option<Vec<u16>> {
    if raw.starts_with(&VERBATIM_PREFIX) || raw.starts_with(&DEVICE_PREFIX) {
        let mut out = Vec::with_capacity(raw.len() + 1);
        out.extend_from_slice(raw);
        out.push(0);
        return Some(out);
    }

    if let Some(rest) = raw.strip_prefix(&[BACKSLASH, BACKSLASH]) {
        return Some(format_unc_wide(rest));
    }

    if let Some((&drive, rest)) = split_drive_root(raw) {
        return Some(format_drive_wide(drive, rest));
    }

    None
}

fn split_drive_root(raw: &[u16]) -> Option<(&u16, &[u16])> {
    let [drive, colon, backslash, rest @ ..] = raw else {
        return None;
    };
    if is_ascii_letter(*drive) && *colon == COLON && *backslash == BACKSLASH {
        Some((drive, rest))
    } else {
        None
    }
}

fn format_drive_wide(drive: u16, rest: &[u16]) -> Vec<u16> {
    let (segments, keep_trailing_sep) = normalize_segments(rest);
    let mut out = Vec::with_capacity(VERBATIM_PREFIX.len() + 3 + rest.len() + 1);
    out.extend_from_slice(&VERBATIM_PREFIX);
    out.push(drive);
    out.push(COLON);
    out.push(BACKSLASH);

    for (idx, seg) in segments.iter().enumerate() {
        if idx > 0 {
            out.push(BACKSLASH);
        }
        out.extend_from_slice(seg);
    }

    if keep_trailing_sep && !segments.is_empty() {
        out.push(BACKSLASH);
    }
    out.push(0);
    out
}

fn format_unc_wide(rest: &[u16]) -> Vec<u16> {
    let mut parts = rest
        .split(|&u| u == BACKSLASH)
        .filter(|seg| !seg.is_empty());
    let server = parts.next();
    let share = parts.next();

    let mut tail_segments: Vec<&[u16]> = Vec::new();
    let mut last_non_empty: Option<&[u16]> = share.or(server);
    for seg in parts {
        last_non_empty = Some(seg);
        if seg == [DOT] {
            continue;
        }
        if seg == [DOT, DOT] {
            tail_segments.pop();
            continue;
        }
        tail_segments.push(seg);
    }

    let keep_trailing_sep =
        rest.ends_with(&[BACKSLASH]) && !matches!(last_non_empty, Some([DOT] | [DOT, DOT]));

    let mut out = Vec::with_capacity(VERBATIM_UNC_PREFIX.len() + rest.len() + 2);
    out.extend_from_slice(&VERBATIM_UNC_PREFIX);

    if let Some(srv) = server {
        out.extend_from_slice(srv);
    }
    if let Some(sh) = share {
        out.push(BACKSLASH);
        out.extend_from_slice(sh);
    }
    for seg in &tail_segments {
        out.push(BACKSLASH);
        out.extend_from_slice(seg);
    }
    if keep_trailing_sep && server.is_some() {
        out.push(BACKSLASH);
    }
    out.push(0);
    out
}

fn normalize_segments(rest: &[u16]) -> (Vec<&[u16]>, bool) {
    let mut stack: Vec<&[u16]> = Vec::new();
    let mut last_non_empty: Option<&[u16]> = None;

    for seg in rest.split(|&u| u == BACKSLASH) {
        if seg.is_empty() {
            continue;
        }
        last_non_empty = Some(seg);
        if seg == [DOT] {
            continue;
        }
        if seg == [DOT, DOT] {
            stack.pop();
            continue;
        }
        stack.push(seg);
    }

    let keep_trailing_sep =
        rest.ends_with(&[BACKSLASH]) && !matches!(last_non_empty, Some([DOT] | [DOT, DOT]));
    (stack, keep_trailing_sep)
}

fn simplify_verbatim_win32_path(path: PathBuf) -> PathBuf {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let Some(after_verbatim) = wide.strip_prefix(&VERBATIM_PREFIX) else {
        return path;
    };
    let (candidate, components_slice): (Vec<u16>, &[u16]) =
        if let Some(unc_tail) = strip_unc_tag(after_verbatim) {
            if unc_tail.is_empty() {
                return path;
            }
            let mut unc = Vec::with_capacity(2 + unc_tail.len());
            unc.push(BACKSLASH);
            unc.push(BACKSLASH);
            unc.extend_from_slice(unc_tail);
            (unc, unc_tail)
        } else if let Some((_, tail)) = split_drive_root(after_verbatim) {
            (after_verbatim.to_vec(), tail)
        } else {
            return path;
        };

    if candidate.len() >= MAX_WIN32_LEGACY_PATH_UNITS {
        return path;
    }

    if components_slice
        .split(|&u| u == BACKSLASH)
        .filter(|seg| !seg.is_empty())
        .any(requires_verbatim_prefix)
    {
        return path;
    }

    PathBuf::from(OsString::from_wide(&candidate))
}

fn strip_unc_tag(slice: &[u16]) -> Option<&[u16]> {
    let [u, n, c, sep, rest @ ..] = slice else {
        return None;
    };
    if (*u == u16::from(b'U') || *u == u16::from(b'u'))
        && (*n == u16::from(b'N') || *n == u16::from(b'n'))
        && (*c == u16::from(b'C') || *c == u16::from(b'c'))
        && *sep == BACKSLASH
    {
        Some(rest)
    } else {
        None
    }
}

fn requires_verbatim_prefix(seg: &[u16]) -> bool {
    if seg == [DOT] || seg == [DOT, DOT] {
        return true;
    }
    if matches!(seg.last().copied(), Some(SPACE | DOT)) {
        return true;
    }
    is_reserved_dos_device_name(seg)
}

fn is_reserved_dos_device_name(seg: &[u16]) -> bool {
    let stem = seg.split(|&u| u == DOT).next().unwrap_or(seg);
    if stem.len() != 3 && stem.len() != 4 {
        return false;
    }

    let mut upper = [0_u8; 4];
    for (idx, &unit) in stem.iter().enumerate() {
        let Ok(byte) = u8::try_from(unit) else {
            return false;
        };
        if !byte.is_ascii() {
            return false;
        }
        upper[idx] = byte.to_ascii_uppercase();
    }

    match stem.len() {
        3 => matches!(&upper[..3], b"CON" | b"PRN" | b"AUX" | b"NUL"),
        4 => matches!(&upper[..3], b"COM" | b"LPT") && matches!(upper[3], b'1'..=b'9'),
        _ => false,
    }
}

const fn is_ascii_letter(unit: u16) -> bool {
    (unit >= b'A' as u16 && unit <= b'Z' as u16) || (unit >= b'a' as u16 && unit <= b'z' as u16)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::{canonicalize_win32, simplify_verbatim_win32_path, to_extended_win32_path};
    use crate::FsError;

    #[test]
    fn extended_win32_path_formats_long_local_and_unc_paths() {
        let long_seg = "a".repeat(260);
        let local = PathBuf::from(format!(r"C:\dir\{long_seg}\file.txt"));
        let wide = to_extended_win32_path(&local);
        let decoded = String::from_utf16_lossy(&wide[..wide.len() - 1]);
        assert!(decoded.starts_with(r"\\?\C:\dir\"));

        let unc = Path::new(r"\\fileserver\share\docs");
        let wide_unc = to_extended_win32_path(unc);
        let decoded_unc = String::from_utf16_lossy(&wide_unc[..wide_unc.len() - 1]);
        assert_eq!(decoded_unc, r"\\?\UNC\fileserver\share\docs");
    }

    #[test]
    fn extended_win32_path_preserves_verbatim_and_device_prefixes() {
        let verbatim = Path::new(r"\\?\C:\dir\file.txt");
        let wide = to_extended_win32_path(verbatim);
        assert_eq!(wide.last().copied(), Some(0));
        assert_eq!(
            String::from_utf16_lossy(&wide[..wide.len() - 1]),
            r"\\?\C:\dir\file.txt"
        );

        let verbatim_unc = Path::new(r"\\?\UNC\server\share/nested/file.txt");
        let wide_unc = to_extended_win32_path(verbatim_unc);
        assert_eq!(
            String::from_utf16_lossy(&wide_unc[..wide_unc.len() - 1]),
            r"\\?\UNC\server\share\nested\file.txt"
        );

        let device = Path::new(r"\\.\pipe\ExplorerRS-IPC");
        let wide_dev = to_extended_win32_path(device);
        assert_eq!(
            String::from_utf16_lossy(&wide_dev[..wide_dev.len() - 1]),
            r"\\.\pipe\ExplorerRS-IPC"
        );
    }

    #[test]
    fn extended_win32_path_normalizes_slashes_dot_segments_and_roots() {
        let mixed = Path::new(r"C:/dir/sub/../file.txt");
        let wide = to_extended_win32_path(mixed);
        assert_eq!(
            String::from_utf16_lossy(&wide[..wide.len() - 1]),
            r"\\?\C:\dir\file.txt"
        );

        let unc_slashes = Path::new("//fileserver/share/a/../docs");
        let wide_unc = to_extended_win32_path(unc_slashes);
        assert_eq!(
            String::from_utf16_lossy(&wide_unc[..wide_unc.len() - 1]),
            r"\\?\UNC\fileserver\share\docs"
        );

        let drive_root = Path::new(r"C:\");
        let wide_root = to_extended_win32_path(drive_root);
        assert_eq!(
            String::from_utf16_lossy(&wide_root[..wide_root.len() - 1]),
            r"\\?\C:\"
        );

        let empty = to_extended_win32_path(Path::new(""));
        assert_eq!(empty, vec![0]);
    }

    #[test]
    fn extended_win32_path_resolves_relative_paths() {
        let rel = Path::new("nested/item.txt");
        let wide = to_extended_win32_path(rel);
        assert_eq!(wide.last().copied(), Some(0));
        let decoded = String::from_utf16_lossy(&wide[..wide.len() - 1]);
        assert!(decoded.starts_with(r"\\?\"));
        assert!(decoded.ends_with(r"\nested\item.txt"));
    }

    #[test]
    fn canonicalize_win32_resolves_existing_path_and_parent_segments() {
        let tmp = TempDir::new().unwrap();
        let nested = tmp.path().join("alpha").join("beta");
        fs::create_dir_all(&nested).unwrap();
        let target = nested.join("hello.txt");
        fs::write(&target, b"ok").unwrap();

        let messy = nested.join("..").join("beta").join("hello.txt");
        let canonical = canonicalize_win32(&messy).unwrap();
        assert!(!canonical.to_string_lossy().contains(".."));
        assert!(!canonical.to_string_lossy().starts_with(r"\\?\"));
        assert!(canonical.ends_with(Path::new("alpha").join("beta").join("hello.txt")));
        assert!(canonical.exists());
    }

    #[test]
    fn canonicalize_win32_rejects_empty_nul_and_missing_paths() {
        let empty_err = canonicalize_win32(Path::new("")).unwrap_err();
        assert!(matches!(empty_err, FsError::InvalidPath(_)));

        let nul_err = canonicalize_win32(Path::new("C:\\bad\0path")).unwrap_err();
        assert!(matches!(nul_err, FsError::InvalidPath(_)));

        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist.bin");
        let missing_err = canonicalize_win32(&missing).unwrap_err();
        assert!(matches!(missing_err, FsError::Io { .. }));
    }

    #[test]
    fn simplify_verbatim_path_handles_local_unc_volume_reserved_and_long_paths() {
        assert_eq!(
            simplify_verbatim_win32_path(PathBuf::from(r"\\?\C:\Users\demo\doc.txt")),
            PathBuf::from(r"C:\Users\demo\doc.txt")
        );
        assert_eq!(
            simplify_verbatim_win32_path(PathBuf::from(r"\\?\UNC\fileserver\share\docs")),
            PathBuf::from(r"\\fileserver\share\docs")
        );
        assert_eq!(
            simplify_verbatim_win32_path(PathBuf::from(r"\\?\Volume{1234-5678}\file.txt")),
            PathBuf::from(r"\\?\Volume{1234-5678}\file.txt")
        );
        assert_eq!(
            simplify_verbatim_win32_path(PathBuf::from(r"\\?\C:\dir\NUL.txt")),
            PathBuf::from(r"\\?\C:\dir\NUL.txt")
        );
        assert_eq!(
            simplify_verbatim_win32_path(PathBuf::from(r"\\?\C:\dir\COM1")),
            PathBuf::from(r"\\?\C:\dir\COM1")
        );
        assert_eq!(
            simplify_verbatim_win32_path(PathBuf::from(r"\\?\C:\dir\trailing.")),
            PathBuf::from(r"\\?\C:\dir\trailing.")
        );
        let long_path = PathBuf::from(format!(r"\\?\C:\{}", "a".repeat(260)));
        assert_eq!(simplify_verbatim_win32_path(long_path.clone()), long_path);
    }

    #[test]
    fn canonicalize_win32_handles_paths_exceeding_max_path() {
        let tmp = TempDir::new().unwrap();
        let seg = "x".repeat(90);
        let deep_dir = tmp.path().join(&seg).join(&seg).join(&seg);
        let deep_file = deep_dir.join("deep.txt");
        assert!(deep_file.as_os_str().len() > 260);

        let wide_dir = to_extended_win32_path(&deep_dir);
        let ext_dir = PathBuf::from(String::from_utf16_lossy(&wide_dir[..wide_dir.len() - 1]));
        fs::create_dir_all(&ext_dir).unwrap();
        let ext_file = ext_dir.join("deep.txt");
        fs::write(&ext_file, b"long").unwrap();

        let canonical = canonicalize_win32(&deep_file).unwrap();
        assert!(canonical.ends_with("deep.txt"));
        assert!(fs::metadata(&canonical).is_ok());

        // Clean up deep directory explicitly via extended path so TempDir drop leaves nothing behind.
        let _ = fs::remove_file(&ext_file);
        let _ = fs::remove_dir(&ext_dir);
        if let Some(p1) = ext_dir.parent() {
            let _ = fs::remove_dir(p1);
            if let Some(p2) = p1.parent() {
                let _ = fs::remove_dir(p2);
            }
        }
    }
}
