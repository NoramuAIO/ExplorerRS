//! Read-only `.zip` directory listing and Zip-Slip-hardened streaming extraction.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufReader, Read as _};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use compact_str::CompactString;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use zip::ZipArchive;

use crate::{EntryFlags, ExtId, ExtInterner, FileEntry, FsError, to_extended_win32_path};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns `true` when `ext` is an archive format browsable natively inside `ExplorerRS`
/// (`.zip`, `.rar`, `.7z`, `.tar`, `.tgz`, `.gz`, `.bz2`, `.xz`, `.zst`).
#[must_use]
pub fn is_supported_archive_ext(ext: &str) -> bool {
    let trimmed = ext.trim_start_matches('.');
    trimmed.eq_ignore_ascii_case("zip")
        || trimmed.eq_ignore_ascii_case("rar")
        || trimmed.eq_ignore_ascii_case("7z")
        || trimmed.eq_ignore_ascii_case("tar")
        || trimmed.eq_ignore_ascii_case("tgz")
        || trimmed.eq_ignore_ascii_case("gz")
        || trimmed.eq_ignore_ascii_case("bz2")
        || trimmed.eq_ignore_ascii_case("xz")
        || trimmed.eq_ignore_ascii_case("zst")
}

/// Lists immediate child entries at `inner_dir` inside any supported archive (`.zip`, `.rar`,
/// `.7z`, `.tar`, etc.), using native Rust zip parsing for `.zip` and Windows 11's built-in
/// `tar.exe` (`libarchive`) for `.rar`/`.7z`/`.tar` formats.
///
/// # Errors
///
/// Returns [`FsError::InvalidPath`], [`FsError::Io`], or [`FsError::Zip`] if listing fails or any
/// entry violates Zip-Slip path containment.
pub fn list_archive_dir(
    archive_path: &Path,
    inner_dir: &str,
    interner: &ExtInterner,
) -> Result<Vec<FileEntry>, FsError> {
    let is_zip = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if is_zip && let Ok(entries) = list_zip_dir(archive_path, inner_dir, interner) {
        return Ok(entries);
    }
    list_bsdtar_dir(archive_path, inner_dir, interner)
}

fn list_bsdtar_dir(
    archive_path: &Path,
    inner_dir: &str,
    interner: &ExtInterner,
) -> Result<Vec<FileEntry>, FsError> {
    validate_host_path(archive_path)?;
    let folded_prefix: Vec<CompactString> = normalize_inner_dir(inner_dir)?
        .into_iter()
        .map(|seg| fold_name(&seg))
        .collect();

    let output = Command::new("tar.exe")
        .arg("-tf")
        .arg(archive_path)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|source| FsError::Io {
            path: archive_path.to_path_buf(),
            source,
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(FsError::Io {
            path: archive_path.to_path_buf(),
            source: io::Error::other(format!("tar.exe failed: {}", stderr.trim())),
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut dirs: HashMap<CompactString, FileEntry> = HashMap::new();
    let mut files: HashMap<CompactString, FileEntry> = HashMap::new();

    for raw_line in stdout.lines() {
        let raw_name = raw_line.trim_end_matches('\r');
        if raw_name.is_empty() {
            continue;
        }
        let cleaned = raw_name.trim_start_matches("./").trim_start_matches(".\\");
        if cleaned.is_empty() {
            continue;
        }
        let Ok(segments) = validate_archive_entry_name(cleaned, Some(PathBuf::from(cleaned)))
        else {
            continue;
        };
        if !prefix_matches_folded(&segments, &folded_prefix) {
            continue;
        }

        let child = &segments[folded_prefix.len()];
        let is_nested = segments.len() > folded_prefix.len() + 1;
        let is_explicit_dir = !is_nested && (cleaned.ends_with('/') || cleaned.ends_with('\\'));

        if is_nested || is_explicit_dir {
            let name_fold = fold_name(child);
            dirs.entry(name_fold.clone()).or_insert_with(|| FileEntry {
                name: CompactString::new(child),
                name_fold,
                ext_id: ExtId::NONE,
                size: 0,
                modified_ns: 0,
                created_ns: 0,
                flags: EntryFlags::DIR,
            });
        } else {
            let name_fold = fold_name(child);
            let ext_id =
                extract_extension(&name_fold).map_or(ExtId::NONE, |ext| interner.intern(ext));
            files.entry(name_fold.clone()).or_insert_with(|| FileEntry {
                name: CompactString::new(child),
                name_fold,
                ext_id,
                size: 0,
                modified_ns: 0,
                created_ns: 0,
                flags: EntryFlags::EMPTY,
            });
        }
    }

    let mut entries = Vec::with_capacity(dirs.len() + files.len());
    entries.extend(dirs.into_values());
    entries.extend(files.into_values());
    entries.sort_by(|a, b| {
        b.flags
            .is_dir()
            .cmp(&a.flags.is_dir())
            .then_with(|| a.name_fold.cmp(&b.name_fold))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(entries)
}

/// Extracts a single file `inner_path` from `archive_path` into a per-user temporary directory and
/// returns the extracted file path so the user can open files directly from inside `.zip`/`.rar`/
/// `.7z`/`.tar` archives.
///
/// # Errors
///
/// Returns [`FsError::InvalidPath`], [`FsError::Io`], or [`FsError::Zip`] on extraction failure.
pub fn extract_archive_entry_to_temp(
    archive_path: &Path,
    inner_path: &str,
) -> Result<PathBuf, FsError> {
    validate_host_path(archive_path)?;
    let segments = normalize_inner_dir(inner_path)?;
    if segments.is_empty() {
        return Err(FsError::InvalidPath(PathBuf::from(inner_path)));
    }
    let rel = path_from_segments(&segments);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let temp_root = std::env::temp_dir().join(format!("ExplorerRS_arc_{stamp:x}"));
    fs::create_dir_all(&temp_root).map_err(|source| FsError::Io {
        path: temp_root.clone(),
        source,
    })?;

    let is_zip = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    let normalized_inner = segments.join("/");

    if is_zip
        && extract_zip_entries(archive_path, Some(&[normalized_inner.as_str()]), &temp_root).is_ok()
    {
        let candidate = temp_root.join(&rel);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    let output = Command::new("tar.exe")
        .arg("-xf")
        .arg(archive_path)
        .arg("-C")
        .arg(&temp_root)
        .arg(&normalized_inner)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|source| FsError::Io {
            path: archive_path.to_path_buf(),
            source,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(FsError::Io {
            path: archive_path.to_path_buf(),
            source: io::Error::other(format!("tar.exe extract failed: {}", stderr.trim())),
        });
    }

    let extracted = temp_root.join(&rel);
    if extracted.exists() {
        Ok(extracted)
    } else {
        Err(FsError::Io {
            path: extracted,
            source: io::Error::new(io::ErrorKind::NotFound, "extracted archive entry not found"),
        })
    }
}

/// Extracts all entries of `archive_path` (`.zip`, `.rar`, `.7z`, `.tar`, etc.) into `dest_dir`.
///
/// # Errors
///
/// Returns [`FsError::InvalidPath`], [`FsError::Io`], or [`FsError::Zip`] on extraction failure.
pub fn extract_archive_all(archive_path: &Path, dest_dir: &Path) -> Result<(), FsError> {
    validate_host_path(archive_path)?;
    validate_host_path(dest_dir)?;
    fs::create_dir_all(dest_dir).map_err(|source| FsError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;

    let is_zip = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if is_zip && extract_zip_entries(archive_path, None, dest_dir).is_ok() {
        return Ok(());
    }

    let output = Command::new("tar.exe")
        .arg("-xf")
        .arg(archive_path)
        .arg("-C")
        .arg(dest_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|source| FsError::Io {
            path: archive_path.to_path_buf(),
            source,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(FsError::Io {
            path: archive_path.to_path_buf(),
            source: io::Error::other(format!("tar.exe extract failed: {}", stderr.trim())),
        });
    }
    Ok(())
}

/// Extracts selected `inner_paths` (files and/or folders) from any supported archive (`.zip`,
/// `.rar`, `.7z`, `.tar`, `.tgz`, `.gz`, `.bz2`, `.xz`, `.zst`) into a clean temporary staging
/// directory so they can be placed on the Windows clipboard (`CF_HDROP`) or dragged out via OLE
/// `DoDragDrop`.
///
/// All returned paths share the same staging parent directory and preserve their exact entry
/// names so pasting or dropping them into `ExplorerRS`, Windows Explorer, Desktop, Discord,
/// 7-Zip, or `WinRAR` works natively.
///
/// # Errors
///
/// Returns [`FsError::InvalidPath`], [`FsError::Io`], or [`FsError::Zip`] if extraction fails.
pub fn stage_archive_entries_for_transfer(
    archive_path: &Path,
    inner_paths: &[String],
) -> Result<Vec<PathBuf>, FsError> {
    validate_host_path(archive_path)?;
    if inner_paths.is_empty() {
        return Err(FsError::InvalidPath(archive_path.to_path_buf()));
    }

    let mut normalized_list = Vec::with_capacity(inner_paths.len());
    let mut rel_paths = Vec::with_capacity(inner_paths.len());
    for raw in inner_paths {
        let segs = normalize_inner_dir(raw)?;
        if segs.is_empty() {
            continue;
        }
        rel_paths.push(path_from_segments(&segs));
        normalized_list.push(segs.join("/"));
    }
    if normalized_list.is_empty() {
        return Err(FsError::InvalidPath(archive_path.to_path_buf()));
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let temp_root = std::env::temp_dir().join(format!("ExplorerRS_clip_{pid}_{stamp:x}"));
    fs::create_dir_all(&temp_root).map_err(|source| FsError::Io {
        path: temp_root.clone(),
        source,
    })?;

    let is_zip = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    let refs: Vec<&str> = normalized_list.iter().map(String::as_str).collect();

    let zip_ok = is_zip && extract_zip_entries(archive_path, Some(&refs), &temp_root).is_ok();
    if !zip_ok {
        let mut cmd = Command::new("tar.exe");
        cmd.arg("-xf")
            .arg(archive_path)
            .arg("-C")
            .arg(&temp_root)
            .creation_flags(CREATE_NO_WINDOW);
        for sel in &normalized_list {
            cmd.arg(sel);
        }
        let output = cmd.output().map_err(|source| FsError::Io {
            path: archive_path.to_path_buf(),
            source,
        })?;
        // Some tarballs store entries with a leading `./` prefix; retry if direct paths missed.
        let any_present = rel_paths.iter().any(|r| temp_root.join(r).exists());
        if !output.status.success() || !any_present {
            let mut retry = Command::new("tar.exe");
            retry
                .arg("-xf")
                .arg(archive_path)
                .arg("-C")
                .arg(&temp_root)
                .creation_flags(CREATE_NO_WINDOW);
            for sel in &normalized_list {
                retry.arg(format!("./{sel}"));
            }
            let retry_out = retry.output().map_err(|source| FsError::Io {
                path: archive_path.to_path_buf(),
                source,
            })?;
            let retry_present = rel_paths.iter().any(|r| temp_root.join(r).exists());
            if !retry_present && !retry_out.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(FsError::Io {
                    path: archive_path.to_path_buf(),
                    source: io::Error::other(format!("tar.exe extract failed: {}", stderr.trim())),
                });
            }
        }
    }

    let extracted: Vec<PathBuf> = rel_paths
        .into_iter()
        .map(|rel| temp_root.join(rel))
        .filter(|p| p.exists())
        .collect();
    if extracted.is_empty() {
        return Err(FsError::Io {
            path: temp_root,
            source: io::Error::new(
                io::ErrorKind::NotFound,
                "no requested archive entries were extracted",
            ),
        });
    }
    Ok(extracted)
}

/// Lists the immediate child directories and files at `inner_dir` inside a `.zip` archive.
///
/// Every entry in the archive is validated against Zip Slip path traversal (`../`, `..\`, leading
/// `/` or `\`, Windows drive prefixes such as `C:\`, alternate data streams, reserved device
/// names, and [`zip::read::ZipFile::enclosed_name`]) before returning results. Missing parent
/// directory records (for example `docs/` when only `docs/guide.txt` is stored) are synthesized as
/// directory [`FileEntry`] items and deduplicated.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `archive_path` or `inner_dir` is invalid, or if any
///   archive entry attempts path traversal or uses an unsafe Windows path.
/// - Returns [`FsError::Io`] if `archive_path` cannot be opened.
/// - Returns [`FsError::Zip`] if `archive_path` is not a valid `.zip` archive.
pub fn list_zip_dir(
    archive_path: &Path,
    inner_dir: &str,
    interner: &ExtInterner,
) -> Result<Vec<FileEntry>, FsError> {
    validate_host_path(archive_path)?;
    let folded_prefix: Vec<CompactString> = normalize_inner_dir(inner_dir)?
        .into_iter()
        .map(|seg| fold_name(&seg))
        .collect();
    let archive = open_zip_archive(archive_path)?;

    let mut dirs: HashMap<CompactString, FileEntry> = HashMap::new();
    let mut files: Vec<FileEntry> = Vec::new();

    for idx in 0..archive.len() {
        let entry = archive.by_index_data(idx)?;
        let raw_name = entry.name()?;
        let segments = validate_archive_entry_name(&raw_name, entry.enclosed_name())?;

        if !prefix_matches_folded(&segments, &folded_prefix) {
            continue;
        }

        let child = &segments[folded_prefix.len()];
        let is_nested = segments.len() > folded_prefix.len() + 1;
        let is_explicit_dir =
            !is_nested && (entry.is_dir() || raw_name.ends_with('/') || raw_name.ends_with('\\'));

        if is_nested || is_explicit_dir {
            let name_fold = fold_name(child);
            let explicit_modified = if is_explicit_dir {
                zip_datetime_to_unix_ns(entry.last_modified())
            } else {
                0
            };

            dirs.entry(name_fold.clone())
                .and_modify(|existing| {
                    if explicit_modified != 0 && existing.modified_ns == 0 {
                        existing.modified_ns = explicit_modified;
                    }
                })
                .or_insert_with(|| FileEntry {
                    name: CompactString::new(child),
                    name_fold,
                    ext_id: ExtId::NONE,
                    size: 0,
                    modified_ns: explicit_modified,
                    created_ns: 0,
                    flags: EntryFlags::DIR,
                });
        } else {
            let name = CompactString::new(child);
            let name_fold = fold_name(child);
            let ext_id =
                extract_extension(&name_fold).map_or(ExtId::NONE, |ext| interner.intern(ext));
            let mut flags = EntryFlags::EMPTY;
            if entry.is_read_only() {
                flags |= EntryFlags::READONLY;
            }
            if entry.is_symlink() {
                flags |= EntryFlags::SYMLINK;
            }
            files.push(FileEntry {
                name,
                name_fold,
                ext_id,
                size: entry.size(),
                modified_ns: zip_datetime_to_unix_ns(entry.last_modified()),
                created_ns: 0,
                flags,
            });
        }
    }

    let mut entries = Vec::with_capacity(dirs.len() + files.len());
    entries.extend(dirs.into_values());
    entries.extend(files);
    entries.sort_by(|a, b| {
        b.flags
            .is_dir()
            .cmp(&a.flags.is_dir())
            .then_with(|| a.name_fold.cmp(&b.name_fold))
            .then_with(|| a.name.cmp(&b.name))
    });

    Ok(entries)
}

/// Safely extracts entries from `archive_path` into `dest_dir` via streaming [`std::io::copy`].
///
/// When `entry_names` is `None`, all entries in the archive are extracted. When `Some(names)` is
/// provided, entries matching any requested relative file path or directory prefix
/// (case-insensitively across path segments, matching [`list_zip_dir`]) are extracted.
///
/// Every entry in the archive is pre-validated for Zip Slip traversal before writing any bytes to
/// disk, symbolic link entries are rejected, `dest_dir` is accessed via an extended `\\?\` path
/// so destinations exceeding `MAX_PATH` succeed, and every intermediate directory component and
/// target file path is checked against pre-existing symlinks/reparse points and verified to stay
/// strictly within `dest_dir`.
///
/// Returns the number of regular files written to `dest_dir`.
///
/// # Errors
///
/// - Returns [`FsError::InvalidPath`] if `archive_path`, `dest_dir`, any requested entry name, or
///   any entry inside the archive fails path validation or containment checks (including symlinks
///   or pre-existing reparse points/junctions inside `dest_dir`).
/// - Returns [`FsError::Io`] if opening the archive, creating directories, or writing extracted
///   files fails.
/// - Returns [`FsError::Zip`] if decoding the `.zip` archive fails.
pub fn extract_zip_entries(
    archive_path: &Path,
    entry_names: Option<&[&str]>,
    dest_dir: &Path,
) -> Result<usize, FsError> {
    validate_host_path(archive_path)?;
    validate_host_path(dest_dir)?;

    let selectors = match entry_names {
        Some(names) => Some(normalize_selectors(names)?),
        None => None,
    };

    let mut archive = open_zip_archive(archive_path)?;

    // Pass 1: validate EVERY archive entry up front so a malicious archive writes nothing to disk.
    let mut plan: Vec<ValidatedExtractEntry> = Vec::new();
    for idx in 0..archive.len() {
        let entry = archive.by_index_data(idx)?;
        let raw_name = entry.name()?;
        let segments = validate_archive_entry_name(&raw_name, entry.enclosed_name())?;
        if segments.is_empty() {
            continue;
        }

        let is_selected = selectors
            .as_ref()
            .is_none_or(|wanted| matches_selector(&segments, wanted));
        if !is_selected {
            continue;
        }

        let rel_path = path_from_segments(&segments);
        if entry.is_symlink() {
            return Err(FsError::InvalidPath(rel_path));
        }

        let is_dir = entry.is_dir() || raw_name.ends_with('/') || raw_name.ends_with('\\');
        plan.push(ValidatedExtractEntry {
            index: idx,
            segments,
            rel_path,
            is_dir,
        });
    }

    // Pass 2: create `dest_dir` via extended `\\?\` path, canonicalize it, and stream-extract
    // component-by-component while rejecting pre-existing symlinks and reparse points.
    let dest_fs = extended_path_buf(dest_dir);
    fs::create_dir_all(&dest_fs).map_err(|source| FsError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;
    let canonical_dest = fs::canonicalize(&dest_fs).map_err(|source| FsError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;

    let mut extracted_files = 0_usize;
    for item in plan {
        if item.is_dir {
            ensure_safe_dir_chain(&canonical_dest, &item.segments, &item.rel_path)?;
            continue;
        }

        let Some((file_name, parent_segments)) = item.segments.split_last() else {
            return Err(FsError::InvalidPath(item.rel_path));
        };
        let canonical_parent =
            ensure_safe_dir_chain(&canonical_dest, parent_segments, &item.rel_path)?;
        let safe_target = canonical_parent.join(file_name);

        match fs::symlink_metadata(&safe_target) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) || meta.is_dir() {
                    return Err(FsError::InvalidPath(item.rel_path));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(FsError::Io {
                    path: safe_target,
                    source,
                });
            }
        }

        let mut zip_file = archive.by_index(item.index)?;
        let mut out_file = File::create(&safe_target).map_err(|source| FsError::Io {
            path: safe_target.clone(),
            source,
        })?;
        io::copy(&mut zip_file, &mut out_file).map_err(|source| FsError::Io {
            path: safe_target,
            source,
        })?;
        extracted_files += 1;
    }

    Ok(extracted_files)
}

struct ValidatedExtractEntry {
    index: usize,
    segments: Vec<String>,
    rel_path: PathBuf,
    is_dir: bool,
}

fn open_zip_archive(archive_path: &Path) -> Result<ZipArchive<BufReader<File>>, FsError> {
    let fs_path = extended_path_buf(archive_path);
    let file = File::open(&fs_path).map_err(|source| FsError::Io {
        path: archive_path.to_path_buf(),
        source,
    })?;
    Ok(ZipArchive::new(BufReader::new(file))?)
}

fn validate_host_path(path: &Path) -> Result<(), FsError> {
    if path.as_os_str().is_empty() || path.as_os_str().encode_wide().any(|u| u == 0) {
        return Err(FsError::InvalidPath(path.to_path_buf()));
    }
    Ok(())
}

fn extended_path_buf(path: &Path) -> PathBuf {
    let wide = to_extended_win32_path(path);
    let trimmed = wide.strip_suffix(&[0]).unwrap_or(&wide);
    PathBuf::from(OsString::from_wide(trimmed))
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

fn ensure_safe_dir_chain(
    canonical_dest: &Path,
    dir_segments: &[String],
    rel_path: &Path,
) -> Result<PathBuf, FsError> {
    let mut cur = canonical_dest.to_path_buf();
    for seg in dir_segments {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                    return Err(FsError::InvalidPath(rel_path.to_path_buf()));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => match fs::create_dir(&cur) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&cur).map_err(|source| FsError::Io {
                        path: cur.clone(),
                        source,
                    })?;
                    if is_reparse_or_symlink(&meta) || !meta.is_dir() {
                        return Err(FsError::InvalidPath(rel_path.to_path_buf()));
                    }
                }
                Err(source) => {
                    return Err(FsError::Io { path: cur, source });
                }
            },
            Err(source) => {
                return Err(FsError::Io { path: cur, source });
            }
        }
        cur = verify_contained(canonical_dest, &cur, rel_path)?;
    }
    Ok(cur)
}

fn verify_contained(
    canonical_dest: &Path,
    candidate_dir: &Path,
    rel_path: &Path,
) -> Result<PathBuf, FsError> {
    let canonical = fs::canonicalize(candidate_dir).map_err(|source| FsError::Io {
        path: candidate_dir.to_path_buf(),
        source,
    })?;
    if !canonical.starts_with(canonical_dest) {
        return Err(FsError::InvalidPath(rel_path.to_path_buf()));
    }
    Ok(canonical)
}

/// Validates a raw ZIP entry name and its `ZipFile::enclosed_name()` result, rejecting Zip Slip
/// traversal (`..`), leading `/` or `\`, Windows drive prefixes (`C:\`), ADS colons (`:`), NUL
/// bytes, and any non-normal path components.
fn validate_archive_entry_name(
    raw_name: &str,
    enclosed: Option<PathBuf>,
) -> Result<Vec<String>, FsError> {
    let invalid = || FsError::InvalidPath(PathBuf::from(raw_name));

    if raw_name.is_empty()
        || raw_name.contains('\0')
        || raw_name.starts_with('/')
        || raw_name.starts_with('\\')
        || has_windows_drive_or_colon(raw_name)
    {
        return Err(invalid());
    }

    for segment in raw_name.split(['/', '\\']) {
        if segment == ".." || has_windows_drive_or_colon(segment) {
            return Err(invalid());
        }
    }

    let enclosed_path = enclosed.ok_or_else(invalid)?;
    let mut segments = Vec::new();
    for component in enclosed_path.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(invalid)?;
                if text.is_empty() || text == ".." || has_windows_drive_or_colon(text) {
                    return Err(invalid());
                }
                segments.push(text.to_owned());
            }
            Component::Prefix(_)
            | Component::RootDir
            | Component::ParentDir
            | Component::CurDir => return Err(invalid()),
        }
    }

    Ok(segments)
}

fn normalize_inner_dir(inner_dir: &str) -> Result<Vec<String>, FsError> {
    if inner_dir.is_empty() {
        return Ok(Vec::new());
    }
    let invalid = || FsError::InvalidPath(PathBuf::from(inner_dir));
    if inner_dir.contains('\0')
        || inner_dir.starts_with('/')
        || inner_dir.starts_with('\\')
        || has_windows_drive_or_colon(inner_dir)
    {
        return Err(invalid());
    }

    let trimmed = inner_dir.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return Err(invalid());
    }

    let mut segments = Vec::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." || has_windows_drive_or_colon(seg) {
            return Err(invalid());
        }
        segments.push(seg.to_owned());
    }
    Ok(segments)
}

fn prefix_matches_folded(segments: &[String], folded_prefix: &[CompactString]) -> bool {
    segments.len() > folded_prefix.len()
        && segments
            .iter()
            .zip(folded_prefix.iter())
            .all(|(seg, pref)| fold_name(seg) == *pref)
}

fn normalize_selectors(names: &[&str]) -> Result<HashSet<Vec<CompactString>>, FsError> {
    let mut normalized = HashSet::with_capacity(names.len());
    for &name in names {
        let segments = normalize_inner_dir(name)?;
        if segments.is_empty() {
            return Err(FsError::InvalidPath(PathBuf::from(name)));
        }
        let folded: Vec<CompactString> = segments.iter().map(|seg| fold_name(seg)).collect();
        normalized.insert(folded);
    }
    Ok(normalized)
}

fn matches_selector(entry_segments: &[String], selectors: &HashSet<Vec<CompactString>>) -> bool {
    let folded_entry: Vec<CompactString> =
        entry_segments.iter().map(|seg| fold_name(seg)).collect();
    if selectors.contains(&folded_entry) {
        return true;
    }
    selectors
        .iter()
        .any(|prefix| folded_entry.starts_with(prefix.as_slice()))
}

fn path_from_segments(segments: &[String]) -> PathBuf {
    let mut path = PathBuf::new();
    for seg in segments {
        path.push(seg);
    }
    path
}

fn has_windows_drive_or_colon(text: &str) -> bool {
    text.contains(':')
}

fn fold_name(name: &str) -> CompactString {
    if name.is_ascii() {
        let mut buf = CompactString::with_capacity(name.len());
        for byte in name.bytes() {
            buf.push(char::from(byte.to_ascii_lowercase()));
        }
        buf
    } else {
        CompactString::from(name.to_lowercase())
    }
}

fn extract_extension(folded_name: &str) -> Option<&str> {
    let dot_idx = folded_name.rfind('.')?;
    if dot_idx == 0 {
        return None;
    }
    let ext = &folded_name[dot_idx + 1..];
    if ext.is_empty() { None } else { Some(ext) }
}

fn zip_datetime_to_unix_ns(dt: Option<zip::DateTime>) -> i64 {
    let Some(dt) = dt else {
        return 0;
    };
    let year = i64::from(dt.year());
    let month = i64::from(dt.month());
    let day = i64::from(dt.day());
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return 0;
    }

    // Howard Hinnant's civil-from-epoch day formula (valid across proleptic Gregorian dates).
    let adj_year = year - i64::from(month <= 2);
    let era = adj_year.div_euclid(400);
    let yoe = adj_year.rem_euclid(400);
    let adj_month = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * adj_month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;

    let secs = days_since_epoch * 86_400
        + i64::from(dt.hour()) * 3_600
        + i64::from(dt.minute()) * 60
        + i64::from(dt.second());
    secs.saturating_mul(1_000_000_000)
}

/// Extracts bounded plain-text preview snippets from ZIP-based Office and `OpenDocument` files
/// (`.docx`, `.xlsx`, `.pptx`, `.odt`, `.ods`, `.odp`) without invoking Office COM servers.
#[must_use]
pub fn extract_office_preview_text(path: &Path, max_chars: usize) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let targets: &[&str] = match ext.as_str() {
        "docx" => &["word/document.xml"],
        "xlsx" => &["xl/sharedStrings.xml"],
        "pptx" => &[
            "ppt/slides/slide1.xml",
            "ppt/slides/slide2.xml",
            "ppt/slides/slide3.xml",
        ],
        "odt" | "ods" | "odp" => &["content.xml"],
        _ => return None,
    };

    let file = File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let mut out = String::new();

    for entry_name in targets {
        let Ok(entry) = archive.by_name(entry_name) else {
            continue;
        };
        let mut xml = String::new();
        let _ = entry.take(262_144).read_to_string(&mut xml);
        strip_xml_to_text(&xml, &mut out, max_chars);
        if out.len() >= max_chars {
            break;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
    }

    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn strip_xml_to_text(xml: &str, out: &mut String, max_chars: usize) {
    let mut in_tag = false;
    let mut tag_buf = String::new();
    let mut last_was_space = false;

    for ch in xml.chars() {
        if out.len() >= max_chars {
            break;
        }
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
            continue;
        }
        if ch == '>' {
            in_tag = false;
            if tag_buf.starts_with("/w:p")
                || tag_buf.starts_with("/a:p")
                || tag_buf.starts_with("/text:p")
                || tag_buf.starts_with("/si")
                || tag_buf.starts_with("w:br")
            {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                last_was_space = true;
            }
            continue;
        }
        if in_tag {
            if tag_buf.len() < 16 {
                tag_buf.push(ch);
            }
            continue;
        }
        if ch.is_whitespace() {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        matches_selector, normalize_inner_dir, normalize_selectors, validate_archive_entry_name,
        zip_datetime_to_unix_ns,
    };
    use crate::FsError;

    #[test]
    fn validate_archive_entry_name_rejects_traversal_prefixes_and_ads() {
        let bad_cases = [
            "../evil.txt",
            r"..\evil.txt",
            "docs/../../evil.txt",
            "/etc/passwd",
            r"\windows\win.ini",
            r"C:\evil.txt",
            "C:/evil.txt",
            "docs/file.txt:Zone.Identifier",
            "bad\0name.txt",
            "",
        ];
        for raw in bad_cases {
            let err = validate_archive_entry_name(raw, Some(PathBuf::from("safe"))).unwrap_err();
            assert!(
                matches!(err, FsError::InvalidPath(_)),
                "expected InvalidPath for `{raw}`, got {err:?}"
            );
        }

        let none_enclosed = validate_archive_entry_name("CON.txt", None).unwrap_err();
        assert!(matches!(none_enclosed, FsError::InvalidPath(_)));

        let valid =
            validate_archive_entry_name("docs/guide.txt", Some(PathBuf::from("docs/guide.txt")))
                .unwrap();
        assert_eq!(valid, vec!["docs".to_owned(), "guide.txt".to_owned()]);
    }

    #[test]
    fn normalize_inner_dir_handles_root_trailing_slash_and_rejects_escape() {
        assert_eq!(normalize_inner_dir("").unwrap(), Vec::<String>::new());
        assert_eq!(normalize_inner_dir("docs/").unwrap(), vec!["docs"]);
        assert_eq!(
            normalize_inner_dir("docs/sub").unwrap(),
            vec!["docs", "sub"]
        );
        assert!(matches!(
            normalize_inner_dir("../docs"),
            Err(FsError::InvalidPath(_))
        ));
        assert!(matches!(
            normalize_inner_dir("/docs"),
            Err(FsError::InvalidPath(_))
        ));
        assert!(matches!(
            normalize_inner_dir(r"C:\docs"),
            Err(FsError::InvalidPath(_))
        ));
    }

    #[test]
    fn zip_datetime_to_unix_ns_converts_dos_timestamps_accurately() {
        // 1980-01-01 00:00:00 UTC is 315_532_800 seconds after Unix epoch.
        let epoch_1980 = zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(
            zip_datetime_to_unix_ns(Some(epoch_1980)),
            315_532_800_i64 * 1_000_000_000
        );

        // 2026-12-24 12:30:10 UTC -> 20_811 days * 86_400 + 12*3600 + 30*60 + 10 = 1_798_115_410.
        let dt = zip::DateTime::from_date_and_time(2026, 12, 24, 12, 30, 10).unwrap();
        assert_eq!(
            zip_datetime_to_unix_ns(Some(dt)),
            1_798_115_410_i64 * 1_000_000_000
        );
        assert_eq!(zip_datetime_to_unix_ns(None), 0);
    }

    #[test]
    fn matches_selector_folds_case_across_segments_without_partial_name_matches() {
        let selectors = normalize_selectors(&["Docs/", "Assets/Logo.PNG"]).unwrap();
        assert!(matches_selector(
            &["Docs".to_owned(), "a.txt".to_owned()],
            &selectors
        ));
        assert!(matches_selector(
            &["docs".to_owned(), "b.txt".to_owned()],
            &selectors
        ));
        assert!(matches_selector(
            &["DOCS".to_owned(), "sub".to_owned(), "c.txt".to_owned()],
            &selectors
        ));
        assert!(matches_selector(
            &["assets".to_owned(), "logo.png".to_owned()],
            &selectors
        ));
        assert!(!matches_selector(
            &["docs2".to_owned(), "a.txt".to_owned()],
            &selectors
        ));
        assert!(!matches_selector(
            &["assets".to_owned(), "logo.png.bak".to_owned()],
            &selectors
        ));
    }
}
