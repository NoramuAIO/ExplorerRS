//! Fluent 2 native Dark/Light Properties modal replacing the legacy white Win32 `shell32`
//! Properties sheet, with live background recursive folder size calculation, `.lnk` target
//! resolution, and Win32 Read-Only / Hidden attribute toggles.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use explorer_core::{Locale, TextKey, format_bytes, tr};
use explorer_fs::{EntryFlags, FileEntry, to_extended_win32_path, visit_directory_fast};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, App, ImageSource, InteractiveElement, IntoElement, MouseButton, ObjectFit,
    ParentElement, RenderImage, StatefulInteractiveElement, Styled, StyledImage, Window, deferred,
    div, img, px, rgb, rgba,
};

use crate::icons::{AppIcon, palette, render_icon, render_tinted_badge};
use crate::theme::FluentTheme;

const FILE_ATTRIBUTE_READONLY_BITS: u32 = 0x0000_0001;
const FILE_ATTRIBUTE_HIDDEN_BITS: u32 = 0x0000_0002;
const FILE_ATTRIBUTE_SYSTEM_BITS: u32 = 0x0000_0004;
const FILE_ATTRIBUTE_REPARSE_BITS: u32 = 0x0000_0400;
const FILE_ATTRIBUTE_CLOUD_BITS: u32 = 0x0040_0000 | 0x0004_0000;

/// Incremental progress emitted by [`compute_recursive_size`] while walking folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeProgress {
    /// Cumulative byte count across all regular files visited so far.
    pub total_bytes: u64,
    /// Cumulative regular file count visited so far.
    pub file_count: u64,
    /// Cumulative subdirectory count visited so far.
    pub folder_count: u64,
    /// `true` once traversal has completed.
    pub done: bool,
}

/// View state for the Fluent 2 Dark/Light Properties modal.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent item capability and Win32 attribute flags for Properties sheet"
)]
pub struct PropertiesModalState {
    pub title: String,
    pub kind_label: String,
    pub location_display: String,
    pub copy_path: Option<String>,
    pub full_path: Option<PathBuf>,
    pub shell_parsing_name: Option<String>,
    pub is_dir: bool,
    pub is_multi: bool,
    pub shortcut_target: Option<String>,
    pub total_bytes: u64,
    pub file_count: u64,
    pub folder_count: u64,
    pub calculating: bool,
    pub created_ns: i64,
    pub modified_ns: i64,
    pub accessed_ns: i64,
    pub read_only: bool,
    pub hidden: bool,
    pub system: bool,
    pub cloud_placeholder: bool,
    pub symlink: bool,
    pub can_edit_attrs: bool,
    pub attr_error: Option<String>,
    pub copied_feedback: bool,
    pub icon: Option<Arc<RenderImage>>,
    pub cancel_flag: Arc<AtomicBool>,
}

impl Drop for PropertiesModalState {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
    }
}

impl PropertiesModalState {
    /// Builds initial state for one or more local filesystem paths.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "Builds single-item and multi-selection Properties modal state with Win32 metadata"
    )]
    pub fn from_fs_paths(paths: &[PathBuf], locale: Locale) -> Self {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        if paths.len() == 1 {
            let path = &paths[0];
            let title = path.file_name().map_or_else(
                || path.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let location_display = path.parent().map_or_else(
                || path.to_string_lossy().into_owned(),
                |p| p.to_string_lossy().into_owned(),
            );

            let meta = std::fs::symlink_metadata(path).ok();
            let is_dir = meta.as_ref().is_some_and(std::fs::Metadata::is_dir);
            let attrs = meta.as_ref().map_or(0, MetadataExt::file_attributes);
            let size = if is_dir {
                0
            } else {
                meta.as_ref().map_or(0, std::fs::Metadata::len)
            };
            let created_ns = meta
                .as_ref()
                .and_then(|m| m.created().ok())
                .map_or(0, system_time_to_unix_ns);
            let modified_ns = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map_or(0, system_time_to_unix_ns);
            let accessed_ns = meta
                .as_ref()
                .and_then(|m| m.accessed().ok())
                .map_or(0, system_time_to_unix_ns);

            let kind_label = if is_dir {
                tr(locale, TextKey::KindFolder).to_owned()
            } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                format!(
                    "{} {}",
                    ext.to_ascii_uppercase(),
                    tr(locale, TextKey::KindFile)
                )
            } else {
                tr(locale, TextKey::KindFile).to_owned()
            };

            Self {
                title,
                kind_label,
                location_display,
                copy_path: Some(path.to_string_lossy().into_owned()),
                full_path: Some(path.clone()),
                shell_parsing_name: None,
                is_dir,
                is_multi: false,
                shortcut_target: None,
                total_bytes: size,
                file_count: u64::from(!is_dir),
                folder_count: 0,
                calculating: is_dir,
                created_ns,
                modified_ns,
                accessed_ns,
                read_only: (attrs & FILE_ATTRIBUTE_READONLY_BITS) != 0,
                hidden: (attrs & FILE_ATTRIBUTE_HIDDEN_BITS) != 0,
                system: (attrs & FILE_ATTRIBUTE_SYSTEM_BITS) != 0,
                cloud_placeholder: (attrs & FILE_ATTRIBUTE_CLOUD_BITS) != 0,
                symlink: (attrs & FILE_ATTRIBUTE_REPARSE_BITS) != 0,
                can_edit_attrs: true,
                attr_error: None,
                copied_feedback: false,
                icon: None,
                cancel_flag,
            }
        } else {
            let count = paths.len();
            let title = format!("{count} {}", tr(locale, TextKey::StatusItems));
            let location_display = paths
                .first()
                .and_then(|p| p.parent())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let copy_path = paths
                .first()
                .and_then(|p| p.parent())
                .map(|p| p.to_string_lossy().into_owned());
            Self {
                title: title.clone(),
                kind_label: title,
                location_display,
                copy_path,
                full_path: paths.first().cloned(),
                shell_parsing_name: None,
                is_dir: true,
                is_multi: true,
                shortcut_target: None,
                total_bytes: 0,
                file_count: 0,
                folder_count: 0,
                calculating: true,
                created_ns: 0,
                modified_ns: 0,
                accessed_ns: 0,
                read_only: false,
                hidden: false,
                system: false,
                cloud_placeholder: false,
                symlink: false,
                can_edit_attrs: false,
                attr_error: None,
                copied_feedback: false,
                icon: None,
                cancel_flag,
            }
        }
    }

    /// Builds state for a virtual Shell item (Network device, Media Server, Recycle Bin item) or
    /// archive entry.
    #[must_use]
    pub fn from_virtual_entry(
        entry: &FileEntry,
        location_display: String,
        shell_parsing_name: Option<String>,
        locale: Locale,
    ) -> Self {
        let is_dir = entry.flags.is_dir();
        let kind_label = if is_dir {
            tr(locale, TextKey::KindFolder).to_owned()
        } else {
            tr(locale, TextKey::KindFile).to_owned()
        };
        Self {
            title: entry.name.to_string(),
            kind_label,
            location_display,
            copy_path: shell_parsing_name.clone(),
            full_path: None,
            shell_parsing_name,
            is_dir,
            is_multi: false,
            shortcut_target: None,
            total_bytes: entry.size,
            file_count: u64::from(!is_dir),
            folder_count: 0,
            calculating: false,
            created_ns: entry.created_ns,
            modified_ns: entry.modified_ns,
            accessed_ns: 0,
            read_only: entry.flags.contains(EntryFlags::READONLY),
            hidden: entry.flags.contains(EntryFlags::HIDDEN),
            system: entry.flags.contains(EntryFlags::SYSTEM),
            cloud_placeholder: entry.flags.is_cloud_placeholder(),
            symlink: entry.flags.contains(EntryFlags::SYMLINK),
            can_edit_attrs: false,
            attr_error: None,
            copied_feedback: false,
            icon: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// Walks `roots` iteratively using `visit_directory_fast` (skipping reparse/symlink directories so
/// junctions cannot loop) and emits periodic [`SizeProgress`] updates until complete or `cancel`
/// becomes `true`.
pub fn compute_recursive_size(roots: Vec<PathBuf>, cancel: &AtomicBool, tx: &Sender<SizeProgress>) {
    let mut stack: Vec<PathBuf> = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut file_count: u64 = 0;
    let mut folder_count: u64 = 0;
    let mut last_emit = Instant::now();

    for root in roots {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let wide = to_extended_win32_path(&root);
        let root_ext = PathBuf::from(OsString::from_wide(
            wide.strip_suffix(&[0]).unwrap_or(&wide),
        ));
        match std::fs::symlink_metadata(&root_ext) {
            Ok(meta) if meta.is_dir() => {
                if !meta.file_type().is_symlink() {
                    stack.push(root);
                }
            }
            Ok(meta) => {
                total_bytes = total_bytes.saturating_add(meta.len());
                file_count = file_count.saturating_add(1);
            }
            Err(_) => {}
        }
    }

    let mut name_scratch = String::with_capacity(128);
    let mut fold_scratch = String::with_capacity(128);

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let _ = visit_directory_fast(
            &dir,
            &mut name_scratch,
            &mut fold_scratch,
            |name, _, flags, size, _| {
                if cancel.load(Ordering::Acquire) {
                    return false;
                }
                if flags.is_dir() {
                    folder_count = folder_count.saturating_add(1);
                    if !flags.contains(EntryFlags::REPARSE) && !flags.contains(EntryFlags::SYMLINK)
                    {
                        stack.push(dir.join(name));
                    }
                } else {
                    file_count = file_count.saturating_add(1);
                    total_bytes = total_bytes.saturating_add(size);
                }
                if last_emit.elapsed() >= Duration::from_millis(120) {
                    let _ = tx.send(SizeProgress {
                        total_bytes,
                        file_count,
                        folder_count,
                        done: false,
                    });
                    last_emit = Instant::now();
                }
                true
            },
        );
    }

    if !cancel.load(Ordering::Acquire) {
        let _ = tx.send(SizeProgress {
            total_bytes,
            file_count,
            folder_count,
            done: true,
        });
    }
}

/// Callback with no arguments wired from [`render_properties_modal`].
pub type PropsAction = Box<dyn Fn(&mut Window, &mut App)>;
/// Callback with a string payload wired from [`render_properties_modal`].
pub type PropsStringAction = Box<dyn Fn(String, &mut Window, &mut App)>;
/// Callback with a boolean payload wired from [`render_properties_modal`].
pub type PropsBoolAction = Box<dyn Fn(bool, &mut Window, &mut App)>;

/// Callbacks wired from [`render_properties_modal`] to `ExplorerWindow`.
#[expect(
    clippy::struct_field_names,
    reason = "Callback fields consistently use `on_` event handler naming"
)]
pub struct PropertiesModalCallbacks {
    pub on_close: PropsAction,
    pub on_copy_location: PropsStringAction,
    pub on_toggle_read_only: PropsBoolAction,
    pub on_toggle_hidden: PropsBoolAction,
    pub on_open_windows_props: PropsAction,
}

/// Renders the Fluent 2 Dark/Light Properties modal overlay.
#[expect(
    clippy::too_many_lines,
    reason = "Fluent 2 Properties modal composes header, metadata rows, interactive attributes, and footer"
)]
pub fn render_properties_modal(
    state: &PropertiesModalState,
    theme: FluentTheme,
    locale: Locale,
    cb: PropertiesModalCallbacks,
) -> AnyElement {
    let on_close = std::rc::Rc::new(cb.on_close);
    let on_close_bg = std::rc::Rc::clone(&on_close);
    let on_close_bg_r = std::rc::Rc::clone(&on_close);
    let on_close_x = std::rc::Rc::clone(&on_close);
    let on_copy = cb.on_copy_location;
    let on_ro = cb.on_toggle_read_only;
    let on_hid = cb.on_toggle_hidden;
    let on_win = cb.on_open_windows_props;

    let header_icon = if let Some(img_arc) = &state.icon {
        div()
            .w(px(44.0))
            .h(px(44.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                img(ImageSource::Render(Arc::clone(img_arc)))
                    .w(px(40.0))
                    .h(px(40.0))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element()
    } else if state.shell_parsing_name.is_some() {
        render_tinted_badge(
            AppIcon::Network,
            44.0,
            22.0,
            palette::NETWORK,
            theme.dwm_dark,
        )
        .into_any_element()
    } else if state.is_dir {
        render_tinted_badge(AppIcon::Folder, 44.0, 22.0, palette::FOLDER, theme.dwm_dark)
            .into_any_element()
    } else {
        render_tinted_badge(AppIcon::File, 44.0, 22.0, theme.accent, theme.dwm_dark)
            .into_any_element()
    };

    let size_value = if state.calculating && state.total_bytes == 0 {
        tr(locale, TextKey::PropsCalculating).to_owned()
    } else {
        let human = format_bytes(state.total_bytes, locale);
        let grouped = format_grouped_u64(state.total_bytes, locale);
        let suffix = if state.calculating {
            format!(" ({})", tr(locale, TextKey::PropsCalculating))
        } else {
            String::new()
        };
        format!(
            "{human} ({grouped} {}){suffix}",
            tr(locale, TextKey::PropsBytes)
        )
    };

    let mut details_card = div()
        .w_full()
        .p(px(14.0))
        .rounded(px(9.0))
        .bg(theme.bg_card())
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .flex()
        .flex_col()
        .gap(px(9.0))
        .child(prop_row(
            tr(locale, TextKey::PropsType),
            state.kind_label.clone(),
            theme,
        ));

    if !state.location_display.is_empty() {
        let copy_target = state
            .copy_path
            .clone()
            .unwrap_or_else(|| state.location_display.clone());
        let copy_label = if state.copied_feedback {
            tr(locale, TextKey::PropsCopied)
        } else {
            tr(locale, TextKey::Copy)
        };
        details_card = details_card.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(prop_label(tr(locale, TextKey::PropsLocation), theme))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_xs()
                        .text_color(rgb(theme.text_primary))
                        .truncate()
                        .child(state.location_display.clone()),
                )
                .child(
                    div()
                        .id("props-copy-loc")
                        .px(px(7.0))
                        .py(px(3.0))
                        .rounded(px(5.0))
                        .flex_shrink_0()
                        .bg(theme.bg_input())
                        .border_1()
                        .border_color(rgb(theme.border_subtle))
                        .text_xs()
                        .text_color(rgb(if state.copied_feedback {
                            theme.accent
                        } else {
                            theme.text_secondary
                        }))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.bg_card_hover()))
                        .on_click(move |_, window, cx| {
                            on_copy(copy_target.clone(), window, cx);
                        })
                        .child(copy_label),
                ),
        );
    }

    if let Some(target) = &state.shortcut_target {
        details_card = details_card.child(prop_row(
            tr(locale, TextKey::PropsTarget),
            target.clone(),
            theme,
        ));
    }

    details_card = details_card.child(prop_row(tr(locale, TextKey::PropsSize), size_value, theme));

    if state.is_dir || state.is_multi {
        let contains_val = format!(
            "{} {}, {} {}",
            format_grouped_u64(state.file_count, locale),
            tr(locale, TextKey::PropsFilesCount),
            format_grouped_u64(state.folder_count, locale),
            tr(locale, TextKey::PropsFoldersCount),
        );
        details_card = details_card.child(prop_row(
            tr(locale, TextKey::PropsContains),
            contains_val,
            theme,
        ));
    }

    if state.created_ns > 0 || state.modified_ns > 0 || state.accessed_ns > 0 {
        details_card = details_card.child(
            div()
                .w_full()
                .h(px(1.0))
                .my(px(2.0))
                .bg(rgb(theme.border_subtle)),
        );
        if state.created_ns > 0 {
            details_card = details_card.child(prop_row(
                tr(locale, TextKey::PropsCreated),
                format_timestamp_ns(state.created_ns),
                theme,
            ));
        }
        if state.modified_ns > 0 {
            details_card = details_card.child(prop_row(
                tr(locale, TextKey::PropsModified),
                format_timestamp_ns(state.modified_ns),
                theme,
            ));
        }
        if state.accessed_ns > 0 {
            details_card = details_card.child(prop_row(
                tr(locale, TextKey::PropsAccessed),
                format_timestamp_ns(state.accessed_ns),
                theme,
            ));
        }
    }

    let mut dialog = div()
        .id("properties-modal-dialog")
        .w(px(468.0))
        .p(px(20.0))
        .rounded(px(12.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(header_icon)
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .text_color(rgb(theme.text_primary))
                                        .truncate()
                                        .child(state.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .truncate()
                                        .child(tr(locale, TextKey::Properties)),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("props-close-x")
                        .w(px(28.0))
                        .h(px(28.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover_bg()))
                        .on_click(move |_, window, cx| {
                            on_close_x(window, cx);
                        })
                        .child(render_icon(AppIcon::Close, 13.0, theme.text_secondary)),
                ),
        )
        .child(details_card);

    if state.can_edit_attrs || state.system || state.cloud_placeholder || state.symlink {
        let next_ro = !state.read_only;
        let next_hid = !state.hidden;
        let mut attr_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(8.0));
        if state.can_edit_attrs {
            attr_row = attr_row
                .child(
                    attr_toggle_pill(
                        "props-attr-ro",
                        tr(locale, TextKey::PropsReadOnly),
                        state.read_only,
                        theme,
                    )
                    .on_click(move |_, window, cx| {
                        on_ro(next_ro, window, cx);
                    }),
                )
                .child(
                    attr_toggle_pill(
                        "props-attr-hidden",
                        tr(locale, TextKey::PropsHidden),
                        state.hidden,
                        theme,
                    )
                    .on_click(move |_, window, cx| {
                        on_hid(next_hid, window, cx);
                    }),
                );
        }
        if state.system {
            attr_row = attr_row.child(attr_badge(tr(locale, TextKey::PropsSystem), theme));
        }
        if state.cloud_placeholder {
            attr_row = attr_row.child(attr_badge("OneDrive", theme));
        }
        if state.symlink {
            attr_row = attr_row.child(attr_badge("Symlink", theme));
        }

        let mut attr_card = div()
            .w_full()
            .p(px(12.0))
            .rounded(px(9.0))
            .bg(theme.bg_card())
            .border_1()
            .border_color(rgb(theme.border_subtle))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(rgb(theme.text_muted))
                    .child(tr(locale, TextKey::PropsAttributes)),
            )
            .child(attr_row);

        if let Some(err) = &state.attr_error {
            attr_card = attr_card.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.danger))
                    .child(err.clone()),
            );
        }
        dialog = dialog.child(attr_card);
    }

    let has_windows_fallback = state.full_path.is_some() || state.shell_parsing_name.is_some();
    let confirm_text_color = if theme.dwm_dark {
        0x000F_172A
    } else {
        0x00FF_FFFF
    };
    let mut footer = div()
        .w_full()
        .pt(px(2.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0));

    if has_windows_fallback {
        footer = footer.child(
            div()
                .id("props-win-native")
                .px(px(11.0))
                .py(px(6.0))
                .rounded(px(7.0))
                .bg(theme.bg_card())
                .border_1()
                .border_color(rgb(theme.border))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .text_xs()
                .text_color(rgb(theme.text_secondary))
                .cursor_pointer()
                .hover(|s| s.bg(theme.bg_card_hover()))
                .on_click(move |_, window, cx| {
                    on_win(window, cx);
                })
                .child(render_icon(AppIcon::ExternalLink, 12.0, theme.text_muted))
                .child(tr(locale, TextKey::PropsWindowsDialog)),
        );
    } else {
        footer = footer.child(div());
    }

    footer = footer.child(
        div()
            .id("props-close-btn")
            .px(px(16.0))
            .py(px(7.0))
            .rounded(px(7.0))
            .bg(rgb(theme.accent))
            .text_xs()
            .font_semibold()
            .text_color(rgb(confirm_text_color))
            .cursor_pointer()
            .on_click(move |_, window, cx| {
                on_close(window, cx);
            })
            .child(tr(locale, TextKey::AiClose)),
    );

    dialog = dialog.child(footer);

    deferred(
        div()
            .id("properties-modal-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x0000_0088))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                on_close_bg(window, cx);
            })
            .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                on_close_bg_r(window, cx);
            })
            .child(dialog),
    )
    .into_any_element()
}

fn prop_label(label: &'static str, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .w(px(108.0))
        .flex_shrink_0()
        .text_xs()
        .text_color(rgb(theme.text_muted))
        .child(label)
}

fn prop_row(label: &'static str, value: String, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .child(prop_label(label, theme))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_xs()
                .text_color(rgb(theme.text_primary))
                .truncate()
                .child(value),
        )
}

fn attr_toggle_pill(
    id: &'static str,
    label: &'static str,
    checked: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let mut pill = div()
        .id(id)
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(6.0))
        .border_1()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .text_xs()
        .cursor_pointer()
        .text_color(rgb(if checked {
            theme.text_primary
        } else {
            theme.text_secondary
        }))
        .child(
            div()
                .w(px(14.0))
                .h(px(14.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(rgb(if checked { theme.accent } else { theme.border }))
                .bg(if checked {
                    rgb(theme.accent)
                } else {
                    theme.bg_input()
                })
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(if theme.dwm_dark {
                    0x000F_172A
                } else {
                    0x00FF_FFFF
                }))
                .child(if checked { "✓" } else { "" }),
        )
        .child(label);

    if checked {
        pill = pill
            .bg(theme.selection_bg())
            .border_color(theme.selection_border());
    } else {
        pill = pill
            .bg(theme.bg_input())
            .border_color(rgb(theme.border_subtle))
            .hover(|s| s.bg(theme.bg_card_hover()));
    }
    pill
}

fn attr_badge(label: &'static str, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(theme.bg_input())
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .text_xs()
        .text_color(rgb(theme.text_muted))
        .child(label)
}

fn system_time_to_unix_ns(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(err) => {
            let neg = i64::try_from(err.duration().as_nanos()).unwrap_or(i64::MAX);
            neg.saturating_neg()
        }
    }
}

/// Formats a `u64` with locale-appropriate thousands separators (`'.'` in Turkish, `','` in English).
#[must_use]
pub fn format_grouped_u64(value: u64, locale: Locale) -> String {
    let sep = match locale {
        Locale::Tr => '.',
        Locale::En => ',',
    };
    let digits = value.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

fn format_timestamp_ns(ns: i64) -> String {
    if ns <= 0 {
        return String::new();
    }
    let secs = ns / 1_000_000_000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (
        year,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use explorer_core::Locale;

    use super::{format_grouped_u64, format_timestamp_ns};

    #[test]
    fn format_grouped_u64_uses_locale_thousands_separator() {
        assert_eq!(format_grouped_u64(0, Locale::En), "0");
        assert_eq!(format_grouped_u64(999, Locale::Tr), "999");
        assert_eq!(format_grouped_u64(1_234_567, Locale::En), "1,234,567");
        assert_eq!(format_grouped_u64(1_234_567, Locale::Tr), "1.234.567");
    }

    #[test]
    fn format_timestamp_ns_formats_utc_calendar_date() {
        // 2026-01-01 00:00:00 UTC = 1_767_225_600 s
        assert_eq!(
            format_timestamp_ns(1_767_225_600_i64 * 1_000_000_000),
            "2026-01-01 00:00:00"
        );
    }
}
