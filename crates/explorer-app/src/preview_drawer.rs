//! Cloud-safe, resizable streaming preview drawer supporting images, video frame photos,
//! audio artwork, PDFs, Office documents, archives, 60+ code/text formats, shortcuts,
//! high-resolution native Windows Shell file/folder icons, live recursive folder size calculation,
//! and detailed EXIF / Video / Audio / Document / PE metadata inspection.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use compact_str::{CompactString, format_compact};
use crossbeam_channel::{TryRecvError as CrossbeamTryRecvError, unbounded};
use explorer_core::{Locale, PreviewSize, TextKey, format_bytes, tr};
use explorer_fs::{
    ExtId, ExtInterner, FileEntry, FileMetadataReport, IconCache, MetadataSection,
    MetadataSectionKind, RgbaImage, ThumbnailCache, extract_file_metadata,
    extract_office_preview_text, is_per_file_icon_ext, is_supported_archive_ext, list_archive_dir,
    resolve_shortcut_target,
};
use gpui_kit::base::StyledExt;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, Context, ImageSource, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    RenderImage, StatefulInteractiveElement, Styled, StyledImage, div, img, px, rgb,
};
use image::imageops::FilterType;

use crate::file_list::rgba_to_render_image;
use crate::icons::{AppIcon, palette, render_icon, render_tinted_badge};
use crate::properties_modal::{SizeProgress, compute_recursive_size};
use crate::shell::ExplorerWindow;
use crate::theme::FluentTheme;
use crate::ui_shared::status_badge;

/// Maximum UTF-8 text preview size in bytes (`64 KB`).
pub const DEFAULT_MAX_TEXT_BYTES: usize = 65_536;
/// Maximum raw image file size eligible for direct `image` crate fallback decoding (`24 MiB`).
const MAX_DIRECT_IMAGE_BYTES: u64 = 24 * 1024 * 1024;
/// Maximum number of archive entries shown inside the preview drawer.
const MAX_ARCHIVE_PREVIEW_ITEMS: usize = 40;

/// Live recursive folder size state updated asynchronously inside [`PreviewState`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSizeState {
    /// Accumulated recursive byte count across all contained files.
    pub total_bytes: u64,
    /// Total nested files encountered.
    pub file_count: u64,
    /// Total nested subfolders encountered.
    pub folder_count: u64,
    /// Whether the background walk is still running.
    pub calculating: bool,
}

/// Decoded preview payload for the currently selected entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewPayload {
    /// No entry is selected.
    Empty,
    /// Cloud-only placeholder (`OneDrive` offline file) that must never be hydrated.
    CloudPlaceholder {
        /// Display name of the placeholder file.
        name: CompactString,
        /// Reported file size in bytes.
        size: u64,
    },
    /// Bounded UTF-8 text, source code, or extracted Office document preview.
    Text {
        /// Decoded UTF-8 text slice (at most `max_text_bytes`).
        content: String,
        /// Whether the file exceeded `max_text_bytes` and was truncated.
        truncated: bool,
        /// Kind badge shown in footer (`Code / Text` or `Document`).
        kind: TextKey,
        /// Entry size in bytes.
        size: u64,
    },
    /// Decoded RGBA8 visual preview (image, video frame photo, PDF page, album art, or native icon).
    Image {
        /// Decoded pixel buffer.
        rgba: RgbaImage,
        /// Localized kind badge (`Image`, `Video`, `PDF Document`, `Audio`, `Application`, etc.).
        kind: TextKey,
        /// Entry size in bytes.
        size: u64,
        /// Optional extra detail line (for example `.lnk` target, format signature, or dimensions).
        subtitle: Option<CompactString>,
        /// When `true`, renders the graphic centered as a crisp icon badge instead of stretched media.
        is_icon_stage: bool,
    },
    /// Archive contents preview listing the first entries inside `.zip`/`.rar`/`.7z`/`.tar`.
    ArchiveListing {
        /// Sampled `(name, is_dir, size)` rows.
        items: Vec<(CompactString, bool, u64)>,
        /// Total number of root entries in the archive.
        total_count: usize,
        /// Archive file size in bytes.
        size: u64,
    },
    /// Rich summary card for directories, virtual items, or binary files (with optional native icon).
    SummaryCard {
        /// Localized kind label.
        kind: TextKey,
        /// Entry size in bytes.
        size: u64,
        /// Whether this entry is a folder (uses live recursive [`FolderSizeState`] when available).
        is_dir: bool,
        /// Optional high-resolution Windows Shell icon rendered at the top of the card.
        icon: Option<RgbaImage>,
        /// Optional detected format signature or target URI.
        signature: Option<CompactString>,
        /// Key-value detail rows.
        details: Vec<(TextKey, CompactString)>,
    },
}

/// Generation-keyed preview state owned by [`ExplorerWindow`].
pub struct PreviewState {
    generation: u64,
    latest_gen: Arc<AtomicU64>,
    folder_size_cancel: Option<Arc<AtomicBool>>,
    selected_path: Option<PathBuf>,
    selected_name: CompactString,
    last_edge_px: u32,
    is_loading: bool,
    payload: PreviewPayload,
    metadata: FileMetadataReport,
    folder_size: Option<FolderSizeState>,
    rendered_image: Option<Arc<RenderImage>>,
}

impl PreviewState {
    /// Creates an empty [`PreviewState`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            generation: 0,
            latest_gen: Arc::new(AtomicU64::new(0)),
            folder_size_cancel: None,
            selected_path: None,
            selected_name: CompactString::const_new(""),
            last_edge_px: 0,
            is_loading: false,
            payload: PreviewPayload::Empty,
            metadata: FileMetadataReport::default(),
            folder_size: None,
            rendered_image: None,
        }
    }

    fn bump_generation(&mut self) -> u64 {
        if let Some(cancel) = self.folder_size_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.generation = self.generation.wrapping_add(1);
        self.latest_gen.store(self.generation, Ordering::Release);
        self.generation
    }

    /// Clears the preview and invalidates any in-flight background load or folder size walk.
    pub fn clear(&mut self) {
        self.bump_generation();
        self.selected_path = None;
        self.selected_name.clear();
        self.last_edge_px = 0;
        self.is_loading = false;
        self.payload = PreviewPayload::Empty;
        self.metadata = FileMetadataReport::default();
        self.folder_size = None;
        self.rendered_image = None;
    }

    /// Sets a metadata-only summary card without performing filesystem I/O (used for archive,
    /// remote, virtual Shell, and Windows Settings search items).
    pub fn set_summary_only(&mut self, virtual_path: PathBuf, entry: &FileEntry) {
        self.bump_generation();
        let is_win_settings =
            crate::windows_settings_search::is_windows_settings_uri(&virtual_path);
        let uri_opt =
            is_win_settings.then(|| CompactString::new(virtual_path.to_string_lossy().as_ref()));
        self.selected_path = Some(virtual_path);
        self.selected_name.clone_from(&entry.name);
        self.is_loading = false;
        self.metadata = FileMetadataReport::default();
        self.folder_size = None;
        self.rendered_image = None;
        let ext = Path::new(entry.name.as_str())
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if let Some(uri) = uri_opt {
            self.payload = PreviewPayload::SummaryCard {
                kind: TextKey::WindowsSettingsCategory,
                size: 0,
                is_dir: false,
                icon: None,
                signature: Some(uri),
                details: Vec::new(),
            };
        } else {
            self.payload = summary_for_entry(entry, ext.as_deref(), None, None);
        }
    }

    /// Schedules a generation-keyed background preview + rich metadata load (plus live recursive
    /// size calculation for local folders) for `entry` at `path`.
    #[expect(
        clippy::too_many_lines,
        reason = "Coordinates generation-keyed preview decoding, EXIF/Property System metadata, and cancellable folder size walks"
    )]
    pub fn request_preview(
        &mut self,
        path: PathBuf,
        entry: FileEntry,
        preview_size: PreviewSize,
        thumbnail_cache: Arc<ThumbnailCache>,
        icon_cache: Arc<IconCache>,
        cx: &mut Context<ExplorerWindow>,
    ) {
        let edge_px = preview_size.media_edge_px();
        if self.selected_path.as_ref() == Some(&path)
            && self.last_edge_px == edge_px
            && !self.is_loading
            && self.payload != PreviewPayload::Empty
        {
            return;
        }

        let generation = self.bump_generation();
        let latest_gen = Arc::clone(&self.latest_gen);
        self.selected_path = Some(path.clone());
        self.selected_name.clone_from(&entry.name);
        self.last_edge_px = edge_px;
        self.rendered_image = None;
        self.metadata = FileMetadataReport::default();
        self.folder_size = None;

        // Cloud-only placeholders never touch the disk or spawn background I/O.
        if entry.flags.is_cloud_placeholder() {
            self.is_loading = false;
            self.payload = PreviewPayload::CloudPlaceholder {
                name: entry.name,
                size: entry.size,
            };
            cx.notify();
            return;
        }

        let is_dir = entry.flags.is_dir();
        if is_dir {
            self.folder_size = Some(FolderSizeState {
                total_bytes: 0,
                file_count: 0,
                folder_count: 0,
                calculating: true,
            });
            let cancel = Arc::new(AtomicBool::new(false));
            self.folder_size_cancel = Some(Arc::clone(&cancel));
            let (tx, rx) = unbounded::<SizeProgress>();
            let dir_path = path.clone();
            let cancel_bg = Arc::clone(&cancel);
            let _ = std::thread::Builder::new()
                .name(format!("explorer-preview-dirsize-{generation}"))
                .spawn(move || {
                    compute_recursive_size(vec![dir_path], &cancel_bg, &tx);
                });

            cx.spawn(async move |weak, cx| {
                loop {
                    if cancel.load(Ordering::Acquire) {
                        break;
                    }
                    let mut latest = None;
                    let mut disconnected = false;
                    loop {
                        match rx.try_recv() {
                            Ok(p) => latest = Some(p),
                            Err(CrossbeamTryRecvError::Empty) => break,
                            Err(CrossbeamTryRecvError::Disconnected) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    if let Some(p) = latest {
                        let ok = weak
                            .update(cx, |win, cx| {
                                if win.preview.generation != generation {
                                    return;
                                }
                                win.preview.folder_size = Some(FolderSizeState {
                                    total_bytes: p.total_bytes,
                                    file_count: p.file_count,
                                    folder_count: p.folder_count,
                                    calculating: !p.done,
                                });
                                cx.notify();
                            })
                            .is_ok();
                        if !ok || p.done {
                            break;
                        }
                    }
                    if disconnected {
                        let _ = weak.update(cx, |win, cx| {
                            if win.preview.generation == generation
                                && let Some(fsz) = win.preview.folder_size.as_mut()
                            {
                                fsz.calculating = false;
                                cx.notify();
                            }
                        });
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(60))
                        .await;
                }
            })
            .detach();
        }

        self.is_loading = true;
        cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    if latest_gen.load(Ordering::Acquire) != generation {
                        return None;
                    }
                    let meta = extract_file_metadata(&path);
                    let mut live_entry = entry;
                    if !live_entry.flags.is_dir()
                        && let Some(actual) = meta.actual_size
                    {
                        live_entry.size = actual;
                    }
                    let payload = load_preview_with_metadata(
                        &path,
                        &live_entry,
                        &meta,
                        DEFAULT_MAX_TEXT_BYTES,
                        edge_px,
                        Some(&thumbnail_cache),
                        Some(&icon_cache),
                    );
                    Some((payload, meta))
                })
                .await;

            let _ = weak.update(cx, |win, cx| {
                let Some((payload, meta)) = loaded else {
                    return;
                };
                if win.preview.generation != generation {
                    return;
                }
                win.preview.is_loading = false;
                win.preview.rendered_image = match &payload {
                    PreviewPayload::Image { rgba, .. }
                    | PreviewPayload::SummaryCard {
                        icon: Some(rgba), ..
                    } => rgba_to_render_image(rgba),
                    _ => None,
                };
                win.preview.metadata = meta;
                win.preview.payload = payload;
                cx.notify();
            });
        })
        .detach();
    }
}

/// Loads a bounded, cloud-safe preview for `entry` at `path`.
///
/// Cloud-only placeholders (`EntryFlags::CLOUD_PLACEHOLDER`) immediately return
/// [`PreviewPayload::CloudPlaceholder`] without opening or reading `path`.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Public preview helper covered by unit tests")
)]
#[must_use]
pub fn load_preview(path: &Path, entry: &FileEntry, max_text_bytes: usize) -> PreviewPayload {
    if entry.flags.is_cloud_placeholder() {
        return PreviewPayload::CloudPlaceholder {
            name: entry.name.clone(),
            size: entry.size,
        };
    }
    let meta = extract_file_metadata(path);
    let mut live_entry = entry.clone();
    if !live_entry.flags.is_dir()
        && let Some(actual) = meta.actual_size
    {
        live_entry.size = actual;
    }
    load_preview_with_metadata(path, &live_entry, &meta, max_text_bytes, 512, None, None)
}

/// Loads a bounded, cloud-safe preview for `entry` at `path`, covering images, video frame photos,
/// audio artwork, PDFs, Office documents, archives, code/text, shortcuts, Windows Shell
/// thumbnail providers, and high-res Shell icon + magic-byte signature fallback cards.
#[expect(
    clippy::too_many_lines,
    reason = "Dispatches comprehensive preview decoding across images, videos, Office, PDFs, archives, audio, text, and universal Shell icon fallback"
)]
#[must_use]
fn load_preview_with_metadata(
    path: &Path,
    entry: &FileEntry,
    meta: &FileMetadataReport,
    max_text_bytes: usize,
    edge_px: u32,
    thumbnail_cache: Option<&ThumbnailCache>,
    icon_cache: Option<&IconCache>,
) -> PreviewPayload {
    // CRITICAL: Never open, stat, or hydrate cloud-only placeholders.
    if entry.flags.is_cloud_placeholder() {
        return PreviewPayload::CloudPlaceholder {
            name: entry.name.clone(),
            size: entry.size,
        };
    }

    if entry.flags.is_dir() {
        let folder_icon =
            icon_cache.and_then(|c| c.get_or_load_ext_large(ExtId::NONE, "", true).ok());
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindFolder,
            size: 0,
            is_dir: true,
            icon: folder_icon,
            signature: None,
            details: Vec::new(),
        };
    }

    let effective_size = meta.actual_size.unwrap_or(entry.size);
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let ext_ref = ext.as_deref();
    let load_fallback_icon = || -> Option<RgbaImage> {
        let cache = icon_cache?;
        if let Ok(icon) = cache.get_or_load_path(path, entry.flags) {
            return Some(icon);
        }
        let clean = ext_ref.unwrap_or_default();
        let interner = ExtInterner::new();
        let ext_id = if clean.is_empty() {
            ExtId::NONE
        } else {
            interner.intern(clean)
        };
        cache.get_or_load_ext_large(ext_id, clean, false).ok()
    };

    // 1. Archives (.zip, .rar, .7z, .tar, etc.) -> live entry list preview.
    if ext_ref.is_some_and(is_supported_archive_ext) {
        let interner = ExtInterner::new();
        if let Ok(entries) = list_archive_dir(path, "", &interner) {
            let total_count = entries.len();
            let items: Vec<(CompactString, bool, u64)> = entries
                .into_iter()
                .take(MAX_ARCHIVE_PREVIEW_ITEMS)
                .map(|e| (e.name, e.flags.is_dir(), e.size))
                .collect();
            return PreviewPayload::ArchiveListing {
                items,
                total_count,
                size: effective_size,
            };
        }
    }

    // 2. Direct images (with high-res `image` crate decode fallback if shell thumbnail misses).
    if ext_ref.is_some_and(is_image_extension) {
        if let Some(rgba) = decode_direct_image(path, edge_px).or_else(|| {
            thumbnail_cache.and_then(|c| c.get_or_load(path, entry.flags, edge_px).ok().flatten())
        }) {
            let dims = format_compact!("{} × {} px", rgba.width, rgba.height);
            return PreviewPayload::Image {
                rgba,
                kind: TextKey::PreviewImage,
                size: effective_size,
                subtitle: Some(dims),
                is_icon_stage: false,
            };
        }
        return summary_for_entry(
            entry,
            ext_ref,
            load_fallback_icon(),
            meta.format_signature.clone(),
        );
    }

    // 3. Videos -> crisp extracted frame photo (never plays heavy media inline; always shows frame).
    if ext_ref.is_some_and(is_video_extension) {
        if let Some(cache) = thumbnail_cache
            && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, edge_px)
        {
            let dims = format_compact!("{} × {} px", rgba.width, rgba.height);
            return PreviewPayload::Image {
                rgba,
                kind: TextKey::KindVideo,
                size: effective_size,
                subtitle: Some(dims),
                is_icon_stage: false,
            };
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindVideo,
            size: effective_size,
            is_dir: false,
            icon: load_fallback_icon(),
            signature: meta.format_signature.clone(),
            details: extension_details(ext_ref),
        };
    }

    // 4. PDF documents -> Shell page thumbnail.
    if ext_ref == Some("pdf") {
        if let Some(cache) = thumbnail_cache
            && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, edge_px)
        {
            return PreviewPayload::Image {
                rgba,
                kind: TextKey::KindPdf,
                size: effective_size,
                subtitle: meta.format_signature.clone(),
                is_icon_stage: false,
            };
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindPdf,
            size: effective_size,
            is_dir: false,
            icon: load_fallback_icon(),
            signature: meta.format_signature.clone(),
            details: extension_details(ext_ref),
        };
    }

    // 5. Office & OpenDocument files (.docx, .xlsx, .pptx, .odt, .ods, .odp) -> text or thumbnail.
    if ext_ref.is_some_and(is_office_extension) {
        if let Some(text) = extract_office_preview_text(path, max_text_bytes.min(16_384)) {
            return PreviewPayload::Text {
                truncated: text.len() >= 16_380,
                content: text,
                kind: TextKey::KindDocument,
                size: effective_size,
            };
        }
        if let Some(cache) = thumbnail_cache
            && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, edge_px)
        {
            return PreviewPayload::Image {
                rgba,
                kind: TextKey::KindDocument,
                size: effective_size,
                subtitle: meta.format_signature.clone(),
                is_icon_stage: false,
            };
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindDocument,
            size: effective_size,
            is_dir: false,
            icon: load_fallback_icon(),
            signature: meta.format_signature.clone(),
            details: extension_details(ext_ref),
        };
    }

    // 6. Audio files -> embedded album artwork via Shell thumbnail, or rich Audio icon card.
    if ext_ref.is_some_and(is_audio_extension) {
        if let Some(cache) = thumbnail_cache
            && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, edge_px.min(512))
        {
            return PreviewPayload::Image {
                rgba,
                kind: TextKey::KindAudio,
                size: effective_size,
                subtitle: meta
                    .format_signature
                    .clone()
                    .or_else(|| ext_ref.map(|e| format_compact!(".{}", e.to_ascii_uppercase()))),
                is_icon_stage: false,
            };
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindAudio,
            size: effective_size,
            is_dir: false,
            icon: load_fallback_icon(),
            signature: meta.format_signature.clone(),
            details: extension_details(ext_ref),
        };
    }

    // 7. Shortcuts & executables (.lnk, .exe, .msi, .ico, .url) -> per-file icon + target/arch.
    if ext_ref.is_some_and(is_per_file_icon_ext) {
        let kind = if ext_ref == Some("lnk") || ext_ref == Some("url") {
            TextKey::KindShortcut
        } else {
            TextKey::KindApplication
        };
        let subtitle = if ext_ref == Some("lnk") {
            resolve_shortcut_target(path).map(|p| CompactString::new(p.to_string_lossy().as_ref()))
        } else {
            meta.format_signature
                .clone()
                .or_else(|| ext_ref.map(|e| format_compact!(".{e}")))
        };
        if let Some(rgba) = load_fallback_icon() {
            return PreviewPayload::Image {
                rgba,
                kind,
                size: effective_size,
                subtitle,
                is_icon_stage: true,
            };
        }
        return summary_for_entry(entry, ext_ref, None, subtitle);
    }

    // 8. Code, config, logs, and any valid UTF-8 text file.
    if let Some(text_payload) = read_bounded_utf8_text(path, effective_size, max_text_bytes) {
        return text_payload;
    }

    // 9. Universal Shell thumbnail provider (e.g. .psd, .svg, .stl, .ai, .eps, .3mf).
    if let Some(cache) = thumbnail_cache
        && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, edge_px.min(512))
    {
        return PreviewPayload::Image {
            rgba,
            kind: TextKey::PreviewBinaryFile,
            size: effective_size,
            subtitle: meta
                .format_signature
                .clone()
                .or_else(|| ext_ref.map(|e| format_compact!(".{e}"))),
            is_icon_stage: false,
        };
    }

    // 10. Rich fallback card with real high-res Windows icon + detected format signature + metadata
    //     (never renders a dead "Preview is not available" wall!).
    summary_for_entry(
        entry,
        ext_ref,
        load_fallback_icon(),
        meta.format_signature.clone(),
    )
}

fn decode_direct_image(path: &Path, max_edge: u32) -> Option<RgbaImage> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "tif" | "tiff" | "tga" | "qoi"
    ) {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if meta.len() == 0 || meta.len() > MAX_DIRECT_IMAGE_BYTES {
        return None;
    }
    let decoded = image::open(path).ok()?;
    let resized = if decoded.width() > max_edge || decoded.height() > max_edge {
        decoded.resize(max_edge, max_edge, FilterType::Triangle)
    } else {
        decoded
    };
    let rgba = resized.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(RgbaImage {
        width,
        height,
        pixels: Arc::from(rgba.into_raw()),
    })
}

fn is_image_extension(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "jfif"
            | "gif"
            | "bmp"
            | "webp"
            | "ico"
            | "tif"
            | "tiff"
            | "avif"
            | "heic"
            | "heif"
            | "tga"
            | "qoi"
            | "dds"
            | "svg"
            | "psd"
    )
}

fn is_video_extension(ext: &str) -> bool {
    matches!(
        ext,
        "mp4"
            | "mkv"
            | "avi"
            | "mov"
            | "webm"
            | "wmv"
            | "m4v"
            | "flv"
            | "ts"
            | "m2ts"
            | "mpg"
            | "mpeg"
            | "3gp"
            | "ogv"
            | "vob"
            | "asf"
    )
}

fn is_audio_extension(ext: &str) -> bool {
    matches!(
        ext,
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "wma" | "opus" | "aiff"
    )
}

fn is_office_extension(ext: &str) -> bool {
    matches!(ext, "docx" | "xlsx" | "pptx" | "odt" | "ods" | "odp")
}

fn extension_details(ext: Option<&str>) -> Vec<(TextKey, CompactString)> {
    match ext {
        Some(e) if !e.is_empty() => {
            vec![(TextKey::PreviewExtension, format_compact!(".{e}"))]
        }
        _ => Vec::new(),
    }
}

fn summary_for_entry(
    entry: &FileEntry,
    ext: Option<&str>,
    icon: Option<RgbaImage>,
    signature: Option<CompactString>,
) -> PreviewPayload {
    let kind = if entry.flags.is_dir() {
        TextKey::KindFolder
    } else if ext.is_some_and(is_image_extension) {
        TextKey::PreviewImage
    } else if ext.is_some_and(is_video_extension) {
        TextKey::KindVideo
    } else if ext.is_some_and(is_audio_extension) {
        TextKey::KindAudio
    } else if ext == Some("pdf") {
        TextKey::KindPdf
    } else if ext.is_some_and(is_office_extension) {
        TextKey::KindDocument
    } else if ext.is_some_and(is_supported_archive_ext) {
        TextKey::PreviewZipArchive
    } else {
        TextKey::PreviewBinaryFile
    };
    PreviewPayload::SummaryCard {
        kind,
        size: entry.size,
        is_dir: entry.flags.is_dir(),
        icon,
        signature,
        details: extension_details(ext),
    }
}

fn read_bounded_utf8_text(
    path: &Path,
    reported_size: u64,
    max_text_bytes: usize,
) -> Option<PreviewPayload> {
    let file = File::open(path).ok()?;
    let limit = u64::try_from(max_text_bytes).unwrap_or(u64::MAX);
    let read_cap = limit.saturating_add(1);

    let mut buf = Vec::with_capacity(max_text_bytes.min(8192));
    file.take(read_cap).read_to_end(&mut buf).ok()?;

    // Treat files containing NUL bytes as binary.
    if buf.contains(&0) {
        return None;
    }

    let over_limit = buf.len() > max_text_bytes;
    if over_limit {
        buf.truncate(max_text_bytes);
    }

    match std::str::from_utf8(&buf) {
        Ok(valid) => Some(PreviewPayload::Text {
            content: valid.to_owned(),
            truncated: over_limit || reported_size > limit,
            kind: TextKey::KindCode,
            size: reported_size,
        }),
        Err(err) if err.error_len().is_none() => {
            let valid_prefix = &buf[..err.valid_up_to()];
            let content = std::str::from_utf8(valid_prefix).ok()?.to_owned();
            Some(PreviewPayload::Text {
                content,
                truncated: true,
                kind: TextKey::KindCode,
                size: reported_size,
            })
        }
        Err(_) => None,
    }
}

/// Renders the right-hand Fluent 2 preview drawer sized according to `preview_size`, optionally
/// showing detailed categorized EXIF/Video/Audio/Document/Application metadata when
/// `show_metadata` is enabled in Settings.
#[expect(
    clippy::too_many_lines,
    reason = "Dispatches preview drawer header and body rendering across all PreviewPayload variants"
)]
pub fn render_preview_drawer(
    state: &PreviewState,
    preview_size: PreviewSize,
    show_metadata: bool,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let drawer_width = preview_size.width_px();
    let has_meta = show_metadata && !state.metadata.sections.is_empty();

    let header = div()
        .w_full()
        .px(px(14.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(rgb(theme.text_muted))
                        .child(tr(locale, TextKey::Preview)),
                )
                .when(has_meta, |el| {
                    el.child(status_badge(
                        tr(locale, TextKey::PreviewMetadataLabel),
                        theme.accent,
                    ))
                }),
        )
        .when(!state.selected_name.is_empty(), |el| {
            el.child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(rgb(theme.text_primary))
                    .truncate()
                    .child(state.selected_name.to_string()),
            )
        });

    let body = if state.is_loading {
        div()
            .flex_1()
            .p(px(14.0))
            .text_xs()
            .text_color(rgb(theme.text_muted))
            .child(tr(locale, TextKey::Loading))
            .into_any_element()
    } else {
        match &state.payload {
            PreviewPayload::Empty => div()
                .flex_1()
                .p(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .child(tr(locale, TextKey::PreviewSelectPrompt))
                .into_any_element(),
            PreviewPayload::CloudPlaceholder { name, size } => {
                render_cloud_placeholder_card(name, *size, theme, locale)
            }
            PreviewPayload::Text {
                content,
                truncated,
                kind,
                size,
            } => render_text_preview(
                content,
                *truncated,
                *kind,
                *size,
                has_meta.then_some(&state.metadata),
                theme,
                locale,
            ),
            PreviewPayload::Image {
                kind,
                size,
                subtitle,
                is_icon_stage,
                ..
            } => render_image_preview(
                state.rendered_image.clone(),
                *kind,
                *size,
                subtitle.as_deref(),
                *is_icon_stage,
                has_meta.then_some(&state.metadata),
                theme,
                locale,
            ),
            PreviewPayload::ArchiveListing {
                items,
                total_count,
                size,
            } => render_archive_listing(
                items,
                *total_count,
                *size,
                has_meta.then_some(&state.metadata),
                theme,
                locale,
            ),
            PreviewPayload::SummaryCard {
                kind,
                size,
                is_dir,
                signature,
                details,
                ..
            } => render_summary_card(
                *kind,
                *size,
                *is_dir,
                state.rendered_image.clone(),
                signature.as_deref(),
                details,
                state.folder_size.as_ref(),
                has_meta.then_some(&state.metadata),
                theme,
                locale,
            ),
        }
    };

    div()
        .w(px(drawer_width))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .bg(theme.bg_chrome())
        .border_l_1()
        .border_color(rgb(theme.border))
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
}

fn render_cloud_placeholder_card(
    name: &CompactString,
    size: u64,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    div()
        .flex_1()
        .p(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(rgb(theme.accent))
                        .child(tr(locale, TextKey::CloudPlaceholderNotice)),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(theme.text_primary))
                        .truncate()
                        .child(name.to_string()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(format!(
                            "{}: {}",
                            tr(locale, TextKey::ColumnSize),
                            format_bytes(size, locale)
                        )),
                ),
        )
        .into_any_element()
}

fn render_text_preview(
    content: &str,
    truncated: bool,
    kind: TextKey,
    size: u64,
    metadata: Option<&FileMetadataReport>,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let mut col = div()
        .id("preview-text-col")
        .flex_1()
        .min_h(px(0.0))
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .overflow_y_scroll();

    if truncated {
        col = col.child(
            div()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border))
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .child(tr(locale, TextKey::PreviewTruncated)),
        );
    }
    let text_body = if content.is_empty() {
        div()
            .id("preview-text-empty")
            .min_h(px(80.0))
            .text_xs()
            .text_color(rgb(theme.text_muted))
            .child(tr(locale, TextKey::PreviewEmptyFile))
    } else {
        let mut inner = div()
            .id("preview-text-body")
            .min_h(px(160.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .text_xs()
            .text_color(rgb(theme.text_primary))
            .overflow_y_scroll()
            .child(content.to_owned());
        inner = if metadata.is_some() {
            inner.max_h(px(300.0))
        } else {
            inner.flex_1()
        };
        inner
    };
    col = col
        .child(text_body)
        .child(render_preview_footer(kind, Some(size), None, theme, locale));
    if let Some(meta) = metadata {
        col = col.child(render_metadata_sections(&meta.sections, theme, locale));
    }
    col.into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Image/icon preview stage threads optional RenderImage, icon-vs-media sizing, subtitle, and optional metadata report"
)]
fn render_image_preview(
    rendered_image: Option<Arc<RenderImage>>,
    kind: TextKey,
    size: u64,
    subtitle: Option<&str>,
    is_icon_stage: bool,
    metadata: Option<&FileMetadataReport>,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let mut stage = div()
        .w_full()
        .p(px(10.0))
        .rounded(px(10.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden();

    stage = if is_icon_stage {
        stage.h(px(140.0)).flex_shrink_0()
    } else if metadata.is_some() {
        stage.h(px(260.0)).flex_shrink_0()
    } else {
        stage.flex_1().min_h(px(160.0))
    };

    if let Some(render_img) = rendered_image {
        if is_icon_stage {
            stage = stage.child(
                img(ImageSource::Render(render_img))
                    .w(px(76.0))
                    .h(px(76.0))
                    .object_fit(ObjectFit::Contain),
            );
        } else {
            stage = stage.child(
                img(ImageSource::Render(render_img))
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Contain),
            );
        }
    }

    let mut col = div()
        .id("preview-media-scroll")
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_y_scroll()
        .child(stage)
        .child(render_preview_footer(
            kind,
            Some(size),
            subtitle,
            theme,
            locale,
        ));

    if let Some(meta) = metadata {
        col = col.child(render_metadata_sections(&meta.sections, theme, locale));
    }

    col.into_any_element()
}

fn render_archive_listing(
    items: &[(CompactString, bool, u64)],
    total_count: usize,
    size: u64,
    metadata: Option<&FileMetadataReport>,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let mut list = div()
        .id("preview-archive-list")
        .min_h(px(140.0))
        .p(px(8.0))
        .rounded(px(8.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .overflow_y_scroll();

    list = if metadata.is_some() {
        list.max_h(px(280.0))
    } else {
        list.flex_1()
    };

    for (name, is_dir, item_size) in items {
        let icon = if *is_dir {
            render_icon(AppIcon::Folder, 13.0, palette::FOLDER)
        } else {
            render_icon(AppIcon::File, 13.0, theme.text_muted)
        };
        list = list.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(icon)
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .text_xs()
                                .text_color(rgb(theme.text_primary))
                                .child(name.to_string()),
                        ),
                )
                .when(!*is_dir, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .child(format_bytes(*item_size, locale).to_string()),
                    )
                }),
        );
    }

    let summary = format!(
        "{total_count} {}",
        tr(locale, TextKey::PreviewArchiveEntries)
    );
    let mut col = div()
        .id("preview-archive-scroll")
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_y_scroll()
        .child(list)
        .child(render_preview_footer(
            TextKey::PreviewZipArchive,
            Some(size),
            Some(&summary),
            theme,
            locale,
        ));
    if let Some(meta) = metadata {
        col = col.child(render_metadata_sections(&meta.sections, theme, locale));
    }
    col.into_any_element()
}

fn render_preview_footer(
    kind: TextKey,
    size: Option<u64>,
    subtitle: Option<&str>,
    theme: FluentTheme,
    locale: Locale,
) -> gpui_kit::Div {
    let mut row = div()
        .w_full()
        .flex_shrink_0()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(status_badge(tr(locale, kind), theme.accent))
                .when_some(size, |el, sz| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_secondary))
                            .child(format_bytes(sz, locale).to_string()),
                    )
                }),
        );
    if let Some(sub) = subtitle {
        row = row.child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .truncate()
                .child(sub.to_owned()),
        );
    }
    row
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Rich summary card renders native Windows Shell icon stage, live recursive folder size, detected format signature, and full metadata"
)]
fn render_summary_card(
    kind: TextKey,
    size: u64,
    is_dir: bool,
    rendered_icon: Option<Arc<RenderImage>>,
    signature: Option<&str>,
    details: &[(TextKey, CompactString)],
    folder_size: Option<&FolderSizeState>,
    metadata: Option<&FileMetadataReport>,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let fallback_badge = if is_dir {
        render_tinted_badge(AppIcon::Folder, 68.0, 34.0, palette::FOLDER, theme.dwm_dark)
    } else if kind == TextKey::WindowsSettingsCategory {
        render_tinted_badge(AppIcon::Settings, 68.0, 34.0, theme.accent, theme.dwm_dark)
    } else if kind == TextKey::KindAudio {
        render_tinted_badge(AppIcon::Music, 68.0, 34.0, palette::MUSIC, theme.dwm_dark)
    } else if kind == TextKey::KindVideo {
        render_tinted_badge(AppIcon::Video, 68.0, 34.0, palette::VIDEOS, theme.dwm_dark)
    } else {
        render_tinted_badge(AppIcon::File, 68.0, 34.0, theme.accent, theme.dwm_dark)
    };

    let icon_stage = div()
        .w_full()
        .h(px(136.0))
        .flex_shrink_0()
        .rounded(px(10.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .child(if let Some(render_img) = rendered_icon {
            img(ImageSource::Render(render_img))
                .w(px(72.0))
                .h(px(72.0))
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else {
            fallback_badge.into_any_element()
        })
        .when_some(signature, |el, sig| {
            el.child(
                div()
                    .max_w_full()
                    .px(px(10.0))
                    .truncate()
                    .text_xs()
                    .text_color(rgb(theme.text_secondary))
                    .child(sig.to_owned()),
            )
        });

    let size_line = if is_dir {
        if let Some(fsz) = folder_size {
            let formatted = format_bytes(fsz.total_bytes, locale);
            if fsz.calculating {
                format!("{formatted} ({})", tr(locale, TextKey::MetaCalculatingSize))
            } else {
                let items_text = match locale {
                    Locale::Tr => format!("{} dosya, {} klasör", fsz.file_count, fsz.folder_count),
                    Locale::En => format!("{} files, {} folders", fsz.file_count, fsz.folder_count),
                };
                format!("{formatted} · {items_text}")
            }
        } else if size > 0 {
            format_bytes(size, locale).to_string()
        } else {
            tr(locale, TextKey::MetaCalculatingSize).to_owned()
        }
    } else if kind == TextKey::WindowsSettingsCategory {
        String::new()
    } else {
        format_bytes(size, locale).to_string()
    };

    let mut card = div()
        .w_full()
        .flex_shrink_0()
        .p(px(12.0))
        .rounded(px(8.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(status_badge(tr(locale, kind), theme.accent)),
        );

    if !size_line.is_empty() {
        card = card.child(
            div()
                .text_xs()
                .font_medium()
                .text_color(rgb(theme.text_primary))
                .child(format!("{}: {size_line}", tr(locale, TextKey::ColumnSize))),
        );
    }

    for (label, value) in details {
        card = card.child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .child(format!("{}: {value}", tr(locale, *label))),
        );
    }

    let mut col = div()
        .id("preview-summary-scroll")
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_y_scroll()
        .child(icon_stage)
        .child(card);

    if let Some(meta) = metadata {
        col = col.child(render_metadata_sections(&meta.sections, theme, locale));
    }

    col.into_any_element()
}

fn section_title_key(kind: MetadataSectionKind) -> TextKey {
    match kind {
        MetadataSectionKind::General => TextKey::MetaSectionGeneral,
        MetadataSectionKind::Photo => TextKey::MetaSectionPhoto,
        MetadataSectionKind::Video => TextKey::MetaSectionVideo,
        MetadataSectionKind::Audio => TextKey::MetaSectionAudio,
        MetadataSectionKind::Document => TextKey::MetaSectionDocument,
        MetadataSectionKind::Application => TextKey::MetaSectionApplication,
    }
}

fn render_metadata_sections(
    sections: &[MetadataSection],
    theme: FluentTheme,
    locale: Locale,
) -> gpui_kit::Div {
    let mut wrap = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(8.0));

    for section in sections {
        if section.fields.is_empty() {
            continue;
        }
        let mut card = div()
            .w_full()
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border_subtle))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(rgb(theme.accent))
                    .child(tr(locale, section_title_key(section.kind))),
            );

        for row in &section.fields {
            let label = match locale {
                Locale::Tr => row.label_tr,
                Locale::En => row.label_en,
            };
            card = card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_start()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w(px(110.0))
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .truncate()
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_right()
                            .text_xs()
                            .text_color(rgb(theme.text_primary))
                            .truncate()
                            .child(row.value.to_string()),
                    ),
            );
        }

        wrap = wrap.child(card);
    }

    wrap
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use compact_str::CompactString;
    use explorer_fs::{EntryFlags, ExtId, FileEntry};
    use tempfile::TempDir;

    use super::{DEFAULT_MAX_TEXT_BYTES, PreviewPayload, load_preview};

    fn make_entry(name: &str, size: u64, flags: EntryFlags) -> FileEntry {
        FileEntry {
            name: CompactString::new(name),
            name_fold: CompactString::new(name.to_ascii_lowercase()),
            ext_id: ExtId::NONE,
            size,
            modified_ns: 0,
            created_ns: 0,
            flags,
        }
    }

    #[test]
    fn returns_cloud_placeholder_without_reading_disk() {
        let Ok(dir) = TempDir::new() else {
            panic!("failed to create temp dir");
        };
        let file_path = dir.path().join("cloud_only.txt");
        if let Err(err) = fs::write(&file_path, "this must never be read") {
            panic!("failed to write sentinel file: {err}");
        }

        let entry = make_entry("cloud_only.txt", 4096, EntryFlags::CLOUD_PLACEHOLDER);
        let payload = load_preview(&file_path, &entry, DEFAULT_MAX_TEXT_BYTES);
        assert_eq!(
            payload,
            PreviewPayload::CloudPlaceholder {
                name: CompactString::new("cloud_only.txt"),
                size: 4096,
            }
        );

        let missing_path = Path::new(r"Z:\__nonexistent__\cloud_sentinel.txt");
        let missing_payload = load_preview(missing_path, &entry, DEFAULT_MAX_TEXT_BYTES);
        assert_eq!(
            missing_payload,
            PreviewPayload::CloudPlaceholder {
                name: CompactString::new("cloud_only.txt"),
                size: 4096,
            }
        );
    }

    #[test]
    fn truncates_large_utf8_text_at_64kb_boundary() {
        let Ok(dir) = TempDir::new() else {
            panic!("failed to create temp dir");
        };
        let file_path = dir.path().join("large_utf8.txt");
        let mut text = String::with_capacity(100_000);
        while text.len() < 100_000 {
            text.push_str("ğüşiöç🚀");
        }
        if let Err(err) = fs::write(&file_path, text.as_bytes()) {
            panic!("failed to write large utf8 file: {err}");
        }

        let entry = make_entry(
            "large_utf8.txt",
            text.len() as u64,
            EntryFlags::from_win32_attrs(0),
        );
        let payload = load_preview(&file_path, &entry, DEFAULT_MAX_TEXT_BYTES);
        match payload {
            PreviewPayload::Text {
                content, truncated, ..
            } => {
                assert!(truncated, "expected truncated=true for 100 KB file");
                assert!(
                    content.len() <= DEFAULT_MAX_TEXT_BYTES,
                    "content len {} exceeded {}",
                    content.len(),
                    DEFAULT_MAX_TEXT_BYTES
                );
                assert_ne!(content, "");
                assert!(std::str::from_utf8(content.as_bytes()).is_ok());
            }
            other => panic!("expected PreviewPayload::Text, got {other:?}"),
        }
    }

    #[test]
    fn resolves_live_disk_size_when_entry_size_is_zero() {
        let Ok(dir) = TempDir::new() else {
            panic!("failed to create temp dir");
        };
        let file_path = dir.path().join("sample.bin");
        let bytes = vec![0x00, 0x01, 0x02, 0x03, 0xAA, 0xBB, 0xCC, 0xDD];
        if let Err(err) = fs::write(&file_path, &bytes) {
            panic!("failed to write binary file: {err}");
        }

        // Simulate stale `entry.size == 0` — preview must read fresh disk size (8 bytes).
        let entry = make_entry("sample.bin", 0, EntryFlags::from_win32_attrs(0));
        let payload = load_preview(&file_path, &entry, DEFAULT_MAX_TEXT_BYTES);
        match payload {
            PreviewPayload::SummaryCard { size, .. } => {
                assert_eq!(size, 8, "preview must resolve live on-disk size");
            }
            other => panic!("expected SummaryCard with live size, got {other:?}"),
        }
    }
}
