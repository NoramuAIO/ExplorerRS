//! Cloud-safe, resizable streaming preview drawer supporting images, video frame photos,
//! audio artwork, PDFs, Office documents, archives, 60+ code/text formats, shortcuts, and
//! Windows Shell preview handlers.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use compact_str::{CompactString, format_compact};
use explorer_core::{Locale, PreviewSize, TextKey, format_bytes, tr};
use explorer_fs::{
    ExtInterner, FileEntry, IconCache, RgbaImage, ThumbnailCache, extract_office_preview_text,
    is_per_file_icon_ext, is_supported_archive_ext, list_archive_dir, resolve_shortcut_target,
};
use gpui_kit::base::StyledExt;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, Context, ImageSource, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    RenderImage, StatefulInteractiveElement, Styled, StyledImage, div, img, px, rgb,
};
use image::imageops::FilterType;

use crate::file_list::rgba_to_render_image;
use crate::icons::{AppIcon, palette, render_icon};
use crate::shell::ExplorerWindow;
use crate::theme::FluentTheme;
use crate::ui_shared::status_badge;

/// Maximum UTF-8 text preview size in bytes (`64 KB`).
pub const DEFAULT_MAX_TEXT_BYTES: usize = 65_536;
/// Maximum raw image file size eligible for direct `image` crate fallback decoding (`24 MiB`).
const MAX_DIRECT_IMAGE_BYTES: u64 = 24 * 1024 * 1024;
/// Maximum number of archive entries shown inside the preview drawer.
const MAX_ARCHIVE_PREVIEW_ITEMS: usize = 40;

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
    /// Decoded RGBA8 visual preview (image, video frame photo, PDF page, album art, or icon).
    Image {
        /// Decoded pixel buffer.
        rgba: RgbaImage,
        /// Localized kind badge (`Image`, `Video`, `PDF Document`, `Audio`, `Application`, etc.).
        kind: TextKey,
        /// Entry size in bytes.
        size: u64,
        /// Optional extra detail line (for example `.lnk` target or image pixel dimensions).
        subtitle: Option<CompactString>,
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
    /// Metadata summary card for directories and binary files without a preview handler.
    SummaryCard {
        /// Localized kind label.
        kind: TextKey,
        /// Entry size in bytes.
        size: u64,
        /// Key-value detail rows.
        details: Vec<(TextKey, CompactString)>,
    },
}

/// Generation-keyed preview state owned by [`ExplorerWindow`].
pub struct PreviewState {
    generation: u64,
    latest_gen: Arc<AtomicU64>,
    selected_path: Option<PathBuf>,
    selected_name: CompactString,
    last_edge_px: u32,
    is_loading: bool,
    payload: PreviewPayload,
    rendered_image: Option<Arc<RenderImage>>,
}

impl PreviewState {
    /// Creates an empty [`PreviewState`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            generation: 0,
            latest_gen: Arc::new(AtomicU64::new(0)),
            selected_path: None,
            selected_name: CompactString::const_new(""),
            last_edge_px: 0,
            is_loading: false,
            payload: PreviewPayload::Empty,
            rendered_image: None,
        }
    }

    fn bump_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.latest_gen.store(self.generation, Ordering::Release);
        self.generation
    }

    /// Clears the preview and invalidates any in-flight background load.
    pub fn clear(&mut self) {
        self.bump_generation();
        self.selected_path = None;
        self.selected_name.clear();
        self.last_edge_px = 0;
        self.is_loading = false;
        self.payload = PreviewPayload::Empty;
        self.rendered_image = None;
    }

    /// Sets a metadata-only summary card without performing filesystem I/O (used for archive/remote entries).
    pub fn set_summary_only(&mut self, virtual_path: PathBuf, entry: &FileEntry) {
        self.bump_generation();
        self.selected_path = Some(virtual_path);
        self.selected_name.clone_from(&entry.name);
        self.is_loading = false;
        self.rendered_image = None;
        let ext = Path::new(entry.name.as_str())
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        self.payload = summary_for_entry(entry, ext.as_deref());
    }

    /// Schedules a generation-keyed background preview load for `entry` at `path`.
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

        self.is_loading = true;
        cx.spawn(async move |weak, cx| {
            let payload = cx
                .background_executor()
                .spawn(async move {
                    if latest_gen.load(Ordering::Acquire) != generation {
                        return None;
                    }
                    Some(load_preview_with_caches(
                        &path,
                        &entry,
                        DEFAULT_MAX_TEXT_BYTES,
                        edge_px,
                        Some(&thumbnail_cache),
                        Some(&icon_cache),
                    ))
                })
                .await;

            let _ = weak.update(cx, |win, cx| {
                let Some(payload) = payload else {
                    return;
                };
                if win.preview.generation != generation {
                    return;
                }
                win.preview.is_loading = false;
                win.preview.rendered_image = match &payload {
                    PreviewPayload::Image { rgba, .. } => rgba_to_render_image(rgba),
                    _ => None,
                };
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
    load_preview_with_caches(path, entry, max_text_bytes, 512, None, None)
}

/// Loads a bounded, cloud-safe preview for `entry` at `path`, covering images, video frame photos,
/// audio artwork, PDFs, Office documents, archives, code/text, shortcuts, and Windows Shell
/// thumbnail providers.
#[expect(
    clippy::too_many_lines,
    reason = "Dispatches comprehensive preview decoding across images, videos, Office, PDFs, archives, audio, text, and Shell handlers"
)]
#[must_use]
pub fn load_preview_with_caches(
    path: &Path,
    entry: &FileEntry,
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
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindFolder,
            size: entry.size,
            details: Vec::new(),
        };
    }

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let ext_ref = ext.as_deref();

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
                size: entry.size,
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
                size: entry.size,
                subtitle: Some(dims),
            };
        }
        return summary_for_entry(entry, ext_ref);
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
                size: entry.size,
                subtitle: Some(dims),
            };
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindVideo,
            size: entry.size,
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
                size: entry.size,
                subtitle: None,
            };
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindPdf,
            size: entry.size,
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
                size: entry.size,
            };
        }
        if let Some(cache) = thumbnail_cache
            && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, edge_px)
        {
            return PreviewPayload::Image {
                rgba,
                kind: TextKey::KindDocument,
                size: entry.size,
                subtitle: None,
            };
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindDocument,
            size: entry.size,
            details: extension_details(ext_ref),
        };
    }

    // 6. Audio files -> embedded album artwork via Shell thumbnail, or Audio summary card.
    if ext_ref.is_some_and(is_audio_extension) {
        if let Some(cache) = thumbnail_cache
            && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, edge_px.min(512))
        {
            return PreviewPayload::Image {
                rgba,
                kind: TextKey::KindAudio,
                size: entry.size,
                subtitle: ext_ref.map(|e| format_compact!(".{}", e.to_ascii_uppercase())),
            };
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::KindAudio,
            size: entry.size,
            details: extension_details(ext_ref),
        };
    }

    // 7. Shortcuts & executables (.lnk, .exe, .msi, .ico, .url) -> per-file icon + target.
    if ext_ref.is_some_and(is_per_file_icon_ext) {
        let kind = if ext_ref == Some("lnk") || ext_ref == Some("url") {
            TextKey::KindShortcut
        } else {
            TextKey::KindApplication
        };
        let subtitle = if ext_ref == Some("lnk") {
            resolve_shortcut_target(path).map(|p| CompactString::new(p.to_string_lossy().as_ref()))
        } else {
            ext_ref.map(|e| format_compact!(".{e}"))
        };
        if let Some(cache) = icon_cache
            && let Ok(rgba) = cache.get_or_load_path(path, entry.flags)
        {
            return PreviewPayload::Image {
                rgba,
                kind,
                size: entry.size,
                subtitle,
            };
        }
        return summary_for_entry(entry, ext_ref);
    }

    // 8. Code, config, logs, and any valid UTF-8 text file.
    if let Some(text_payload) = read_bounded_utf8_text(path, entry.size, max_text_bytes) {
        return text_payload;
    }

    // 9. Universal fallback: try Windows Shell thumbnail provider (e.g. .psd, .svg, .stl, .ai).
    if let Some(cache) = thumbnail_cache
        && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, edge_px.min(512))
    {
        return PreviewPayload::Image {
            rgba,
            kind: TextKey::PreviewBinaryFile,
            size: entry.size,
            subtitle: ext_ref.map(|e| format_compact!(".{e}")),
        };
    }

    summary_for_entry(entry, ext_ref)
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

fn summary_for_entry(entry: &FileEntry, ext: Option<&str>) -> PreviewPayload {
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

/// Renders the right-hand Fluent 2 preview drawer sized according to `preview_size`.
pub fn render_preview_drawer(
    state: &PreviewState,
    preview_size: PreviewSize,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let drawer_width = preview_size.width_px();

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
                .text_xs()
                .font_semibold()
                .text_color(rgb(theme.text_muted))
                .child(tr(locale, TextKey::Preview)),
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
            } => render_text_preview(content, *truncated, *kind, *size, theme, locale),
            PreviewPayload::Image {
                kind,
                size,
                subtitle,
                ..
            } => render_image_preview(
                state.rendered_image.clone(),
                *kind,
                *size,
                subtitle.as_deref(),
                theme,
                locale,
            ),
            PreviewPayload::ArchiveListing {
                items,
                total_count,
                size,
            } => render_archive_listing(items, *total_count, *size, theme, locale),
            PreviewPayload::SummaryCard {
                kind,
                size,
                details,
            } => render_summary_card(*kind, *size, details, theme, locale),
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
        .overflow_hidden();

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
            .flex_1()
            .text_xs()
            .text_color(rgb(theme.text_muted))
            .child(tr(locale, TextKey::PreviewEmptyFile))
    } else {
        div()
            .id("preview-text-body")
            .flex_1()
            .min_h(px(0.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .text_xs()
            .text_color(rgb(theme.text_primary))
            .overflow_y_scroll()
            .child(content.to_owned())
    };
    col.child(text_body)
        .child(render_preview_footer(kind, size, None, theme, locale))
        .into_any_element()
}

fn render_image_preview(
    rendered_image: Option<Arc<RenderImage>>,
    kind: TextKey,
    size: u64,
    subtitle: Option<&str>,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let mut stage = div()
        .flex_1()
        .min_h(px(0.0))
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

    if let Some(render_img) = rendered_image {
        stage = stage.child(
            img(ImageSource::Render(render_img))
                .w_full()
                .h_full()
                .object_fit(ObjectFit::Contain),
        );
    }

    div()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_hidden()
        .child(stage)
        .child(render_preview_footer(kind, size, subtitle, theme, locale))
        .into_any_element()
}

fn render_archive_listing(
    items: &[(CompactString, bool, u64)],
    total_count: usize,
    size: u64,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let mut list = div()
        .id("preview-archive-list")
        .flex_1()
        .min_h(px(0.0))
        .p(px(8.0))
        .rounded(px(8.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_col()
        .gap(px(4.0))
        .overflow_y_scroll();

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
    div()
        .flex_1()
        .min_h(px(0.0))
        .w_full()
        .p(px(12.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .overflow_hidden()
        .child(list)
        .child(render_preview_footer(
            TextKey::PreviewZipArchive,
            size,
            Some(&summary),
            theme,
            locale,
        ))
        .into_any_element()
}

fn render_preview_footer(
    kind: TextKey,
    size: u64,
    subtitle: Option<&str>,
    theme: FluentTheme,
    locale: Locale,
) -> gpui_kit::Div {
    let mut row = div()
        .w_full()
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
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_secondary))
                        .child(format_bytes(size, locale).to_string()),
                ),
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

fn render_summary_card(
    kind: TextKey,
    size: u64,
    details: &[(TextKey, CompactString)],
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let mut card = div()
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
                .text_sm()
                .font_semibold()
                .text_color(rgb(theme.text_primary))
                .child(tr(locale, kind)),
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
        );

    for (label, value) in details {
        card = card.child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .child(format!("{}: {value}", tr(locale, *label))),
        );
    }

    div()
        .flex_1()
        .p(px(14.0))
        .flex()
        .flex_col()
        .child(card)
        .into_any_element()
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
}
