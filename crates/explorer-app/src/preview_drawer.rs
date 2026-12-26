//! Cloud-safe streaming preview drawer for selected files and folders.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use compact_str::{CompactString, format_compact};
use explorer_core::{Locale, TextKey, format_bytes, tr};
use explorer_fs::{
    ExtInterner, FileEntry, IconCache, RgbaImage, ThumbnailCache, is_per_file_icon_ext,
    is_supported_archive_ext, list_archive_dir,
};
use gpui_kit::base::StyledExt;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, Context, ImageSource, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    RenderImage, StatefulInteractiveElement, Styled, StyledImage, div, img, px, rgb,
};

use crate::file_list::rgba_to_render_image;
use crate::shell::ExplorerWindow;
use crate::theme::FluentTheme;

/// Maximum UTF-8 text preview size in bytes (`64 KB`).
pub const DEFAULT_MAX_TEXT_BYTES: usize = 65_536;
/// Thumbnail / image preview edge size in pixels.
const PREVIEW_IMAGE_EDGE_PX: u32 = 512;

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
    /// Bounded UTF-8 text preview.
    Text {
        /// Decoded UTF-8 text slice (at most `max_text_bytes`).
        content: String,
        /// Whether the file exceeded `max_text_bytes` and was truncated.
        truncated: bool,
    },
    /// Decoded RGBA8 image preview.
    Image(RgbaImage),
    /// Metadata summary card for directories, archives, and binary files.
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
        self.is_loading = false;
        self.payload = PreviewPayload::Empty;
        self.rendered_image = None;
    }

    /// Sets a metadata-only summary card without performing filesystem I/O (used for archive entries).
    pub fn set_summary_only(&mut self, virtual_path: PathBuf, entry: &FileEntry) {
        self.bump_generation();
        self.selected_path = Some(virtual_path);
        self.selected_name.clone_from(&entry.name);
        self.is_loading = false;
        self.rendered_image = None;
        self.payload = summary_for_entry(entry, None);
    }

    /// Schedules a generation-keyed background preview load for `entry` at `path`.
    pub fn request_preview(
        &mut self,
        path: PathBuf,
        entry: FileEntry,
        thumbnail_cache: Arc<ThumbnailCache>,
        icon_cache: Arc<IconCache>,
        cx: &mut Context<ExplorerWindow>,
    ) {
        if self.selected_path.as_ref() == Some(&path)
            && !self.is_loading
            && self.payload != PreviewPayload::Empty
        {
            return;
        }

        let generation = self.bump_generation();
        let latest_gen = Arc::clone(&self.latest_gen);
        self.selected_path = Some(path.clone());
        self.selected_name.clone_from(&entry.name);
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
                    PreviewPayload::Image(rgba) => rgba_to_render_image(rgba),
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
    load_preview_with_caches(path, entry, max_text_bytes, None, None)
}

/// Loads a bounded, cloud-safe preview for `entry` at `path`, optionally using `thumbnail_cache`
/// and `icon_cache` for image, video, PDF, and shortcut icon previews.
#[must_use]
pub fn load_preview_with_caches(
    path: &Path,
    entry: &FileEntry,
    max_text_bytes: usize,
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

    if ext.as_deref().is_some_and(is_supported_archive_ext) {
        let interner = ExtInterner::new();
        if let Ok(entries) = list_archive_dir(path, "", &interner) {
            return PreviewPayload::SummaryCard {
                kind: TextKey::PreviewZipArchive,
                size: entry.size,
                details: vec![(
                    TextKey::PreviewArchiveEntries,
                    format_compact!("{}", entries.len()),
                )],
            };
        }
    }

    if ext.as_deref().is_some_and(is_visual_preview_extension) {
        if let Some(cache) = thumbnail_cache
            && let Ok(Some(rgba)) = cache.get_or_load(path, entry.flags, PREVIEW_IMAGE_EDGE_PX)
        {
            return PreviewPayload::Image(rgba);
        }
        return PreviewPayload::SummaryCard {
            kind: TextKey::PreviewImage,
            size: entry.size,
            details: extension_details(ext.as_deref()),
        };
    }

    if ext.as_deref().is_some_and(is_per_file_icon_ext) {
        if let Some(cache) = icon_cache
            && let Ok(rgba) = cache.get_or_load_path(path, entry.flags)
        {
            return PreviewPayload::Image(rgba);
        }
        return summary_for_entry(entry, ext.as_deref());
    }

    if let Some(text_payload) = read_bounded_utf8_text(path, entry.size, max_text_bytes) {
        return text_payload;
    }

    summary_for_entry(entry, ext.as_deref())
}

fn is_visual_preview_extension(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "webp"
            | "ico"
            | "tif"
            | "tiff"
            | "avif"
            | "heic"
            | "mp4"
            | "mkv"
            | "avi"
            | "mov"
            | "webm"
            | "wmv"
            | "m4v"
            | "flv"
            | "pdf"
    )
}

fn is_image_extension(ext: &str) -> bool {
    is_visual_preview_extension(ext)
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
    } else if ext == Some("zip") {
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
        }),
        Err(err) if err.error_len().is_none() => {
            // Incomplete multi-byte UTF-8 sequence at the truncation boundary.
            let valid_prefix = &buf[..err.valid_up_to()];
            let content = std::str::from_utf8(valid_prefix).ok()?.to_owned();
            Some(PreviewPayload::Text {
                content,
                truncated: true,
            })
        }
        Err(_) => None,
    }
}

/// Renders the right-hand Fluent preview drawer.
pub fn render_preview_drawer(
    state: &PreviewState,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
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
                    .overflow_hidden()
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
            PreviewPayload::Text { content, truncated } => {
                render_text_preview(content, *truncated, theme, locale)
            }
            PreviewPayload::Image(_) => render_image_preview(state.rendered_image.clone(), theme),
            PreviewPayload::SummaryCard {
                kind,
                size,
                details,
            } => render_summary_card(*kind, *size, details, theme, locale),
        }
    };

    div()
        .w(px(380.0))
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
                .rounded(px(6.0))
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
                        .overflow_hidden()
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
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let mut col = div()
        .id("preview-text-col")
        .flex_1()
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
                .rounded(px(4.0))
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
            .text_xs()
            .text_color(rgb(theme.text_muted))
            .child(tr(locale, TextKey::PreviewEmptyFile))
    } else {
        div()
            .id("preview-text-body")
            .flex_1()
            .p(px(10.0))
            .rounded(px(6.0))
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .text_xs()
            .text_color(rgb(theme.text_primary))
            .overflow_y_scroll()
            .child(content.to_owned())
    };
    col.child(text_body).into_any_element()
}

fn render_image_preview(
    rendered_image: Option<Arc<RenderImage>>,
    theme: FluentTheme,
) -> AnyElement {
    let mut container = div()
        .flex_1()
        .w_full()
        .p(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .overflow_hidden();
    if let Some(render_img) = rendered_image {
        container = container.child(
            div()
                .w_full()
                .p(px(10.0))
                .rounded(px(10.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(ImageSource::Render(render_img))
                        .w_full()
                        .h(px(360.0))
                        .object_fit(ObjectFit::Contain),
                ),
        );
    }
    container.into_any_element()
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
        .rounded(px(6.0))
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
        // Repeat multi-byte UTF-8 characters so truncation lands cleanly on a char boundary.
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
            PreviewPayload::Text { content, truncated } => {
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
