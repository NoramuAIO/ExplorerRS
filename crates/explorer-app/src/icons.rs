//! Embedded Fluent 2 / Lucide-style vector SVG icon asset source and rendering helpers.

use std::borrow::Cow;

use explorer_fs::{Location, QuickAccessKind};
use gpui_kit::{
    AssetSource, Div, ParentElement, SharedString, Styled, Svg, div, px, rgb, rgba, svg,
};

/// Logical icon identifiers served by [`ExplorerAssets`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppIcon {
    // Navigation & window chrome
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    Refresh,
    ChevronRight,
    ChevronDown,
    Search,
    Plus,
    Close,
    WindowMinimize,
    WindowMaximize,
    WindowRestore,
    WindowClose,

    // Command bar & context actions
    FolderPlus,
    Scissors,
    Copy,
    Clipboard,
    Pencil,
    Trash,
    ArrowUpDown,
    LayoutList,
    List,
    LayoutGrid,
    Columns,
    Sparkles,
    PanelRight,
    Settings,
    Terminal,
    Code,
    Info,
    FolderOpen,
    Layers,

    // Sidebar & location badges
    Monitor,
    Download,
    FileText,
    Image,
    Music,
    Video,
    Pc,
    HardDrive,
    Usb,
    Smartphone,
    Folder,
    Archive,
    Network,
    Linux,
    ShieldAlert,
    Keyboard,
    Recycle,
    ExternalLink,
    Cloud,
    File,
    Pin,
}

impl AppIcon {
    /// Returns the asset path registered in [`ExplorerAssets`].
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::ArrowLeft => "icons/arrow-left.svg",
            Self::ArrowRight => "icons/arrow-right.svg",
            Self::ArrowUp => "icons/arrow-up.svg",
            Self::Refresh => "icons/refresh.svg",
            Self::ChevronRight => "icons/chevron-right.svg",
            Self::ChevronDown => "icons/chevron-down.svg",
            Self::Search => "icons/search.svg",
            Self::Plus => "icons/plus.svg",
            Self::Close => "icons/x.svg",
            Self::WindowMinimize => "icons/win-minimize.svg",
            Self::WindowMaximize => "icons/win-maximize.svg",
            Self::WindowRestore => "icons/win-restore.svg",
            Self::WindowClose => "icons/win-close.svg",
            Self::FolderPlus => "icons/folder-plus.svg",
            Self::Scissors => "icons/scissors.svg",
            Self::Copy => "icons/copy.svg",
            Self::Clipboard => "icons/clipboard.svg",
            Self::Pencil => "icons/pencil.svg",
            Self::Trash => "icons/trash.svg",
            Self::ArrowUpDown => "icons/arrow-up-down.svg",
            Self::LayoutList => "icons/layout-list.svg",
            Self::List => "icons/list.svg",
            Self::LayoutGrid => "icons/layout-grid.svg",
            Self::Columns => "icons/columns.svg",
            Self::Sparkles => "icons/sparkles.svg",
            Self::PanelRight => "icons/panel-right.svg",
            Self::Settings => "icons/settings.svg",
            Self::Terminal => "icons/terminal.svg",
            Self::Code => "icons/code.svg",
            Self::Info => "icons/info.svg",
            Self::FolderOpen => "icons/folder-open.svg",
            Self::Layers => "icons/layers.svg",
            Self::Monitor => "icons/monitor.svg",
            Self::Download => "icons/download.svg",
            Self::FileText => "icons/file-text.svg",
            Self::Image => "icons/image.svg",
            Self::Music => "icons/music.svg",
            Self::Video => "icons/video.svg",
            Self::Pc => "icons/pc.svg",
            Self::HardDrive => "icons/hard-drive.svg",
            Self::Usb => "icons/usb.svg",
            Self::Smartphone => "icons/smartphone.svg",
            Self::Folder => "icons/folder.svg",
            Self::Archive => "icons/archive.svg",
            Self::Network => "icons/network.svg",
            Self::Linux => "icons/linux.svg",
            Self::ShieldAlert => "icons/shield-alert.svg",
            Self::Keyboard => "icons/keyboard.svg",
            Self::Recycle => "icons/recycle.svg",
            Self::ExternalLink => "icons/external-link.svg",
            Self::Cloud => "icons/cloud.svg",
            Self::File => "icons/file.svg",
            Self::Pin => "icons/pin.svg",
        }
    }
}

/// Fluent 2 accent colors for sidebar and location icon badges.
pub mod palette {
    /// Sky Blue for Desktop.
    pub const DESKTOP: u32 = 0x0038_BDF8;
    /// Emerald Green for Downloads.
    pub const DOWNLOADS: u32 = 0x0034_D399;
    /// Warm Amber for Documents.
    pub const DOCUMENTS: u32 = 0x00FB_BF24;
    /// Soft Violet for Pictures.
    pub const PICTURES: u32 = 0x00A7_8BFA;
    /// Rose Coral for Music.
    pub const MUSIC: u32 = 0x00FB_7185;
    /// Indigo Blue for Videos.
    pub const VIDEOS: u32 = 0x0081_8CF8;
    /// Fluent Cyan for This PC.
    pub const THIS_PC: u32 = 0x0060_CDFF;
    /// Azure Blue for Drives.
    pub const DRIVE: u32 = 0x0060_A5FA;
    /// Golden Amber for regular folders.
    pub const FOLDER: u32 = 0x00F5_9E0B;
    /// Soft Purple for ZIP archives.
    pub const ARCHIVE: u32 = 0x00C0_84FC;
    /// Teal for Network / UNC shares.
    pub const NETWORK: u32 = 0x002D_D4BF;
    /// Warm Tangerine for Linux / WSL distributions.
    pub const LINUX: u32 = 0x00FB_923C;
    /// Cool Slate for Recycle Bin.
    pub const RECYCLE: u32 = 0x0094_A3B8;
    /// Luminous Cyan-Blue for AI Organizer.
    pub const AI: u32 = 0x0038_BDF8;
}

/// Returns the matching [`AppIcon`] and Fluent accent RGB color for a [`QuickAccessKind`].
#[must_use]
pub const fn quick_access_icon_and_color(kind: QuickAccessKind) -> (AppIcon, u32) {
    match kind {
        QuickAccessKind::Desktop => (AppIcon::Monitor, palette::DESKTOP),
        QuickAccessKind::Downloads => (AppIcon::Download, palette::DOWNLOADS),
        QuickAccessKind::Documents => (AppIcon::FileText, palette::DOCUMENTS),
        QuickAccessKind::Pictures => (AppIcon::Image, palette::PICTURES),
        QuickAccessKind::Music => (AppIcon::Music, palette::MUSIC),
        QuickAccessKind::Videos => (AppIcon::Video, palette::VIDEOS),
    }
}

/// Returns a contextual [`AppIcon`] and accent RGB color for any [`Location`].
#[must_use]
pub fn location_icon_and_color(loc: &Location) -> (AppIcon, u32) {
    match loc {
        Location::ThisPc => (AppIcon::Pc, palette::THIS_PC),
        Location::Linux => (AppIcon::Linux, palette::LINUX),
        Location::NetworkLocations => (AppIcon::Network, palette::NETWORK),
        Location::ZipArchive { .. } => (AppIcon::Archive, palette::ARCHIVE),
        Location::Remote { .. } => (AppIcon::Cloud, palette::NETWORK),
        Location::Shell { parsing_name, .. } => {
            let lower = parsing_name.to_ascii_lowercase();
            if lower == "shell:recyclebinfolder" {
                (AppIcon::Recycle, palette::RECYCLE)
            } else if lower.contains("f874310e-b6b7-47dc-bc84-b9e6b38f5903")
                || lower.contains("679f85cb-0220-4080-b29b-5540cc05aab6")
            {
                (AppIcon::Monitor, palette::DESKTOP)
            } else {
                (AppIcon::Network, palette::NETWORK)
            }
        }
        Location::Fs(path) => {
            if explorer_fs::is_wsl_unc_path(path) {
                (AppIcon::Linux, palette::LINUX)
            } else if path.parent().is_none() {
                (AppIcon::HardDrive, palette::DRIVE)
            } else if path.to_string_lossy().starts_with(r"\\") {
                (AppIcon::Network, palette::NETWORK)
            } else {
                let leaf = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_ascii_lowercase())
                    .unwrap_or_default();
                match leaf.as_str() {
                    "desktop" => (AppIcon::Monitor, palette::DESKTOP),
                    "downloads" => (AppIcon::Download, palette::DOWNLOADS),
                    "documents" => (AppIcon::FileText, palette::DOCUMENTS),
                    "pictures" => (AppIcon::Image, palette::PICTURES),
                    "music" => (AppIcon::Music, palette::MUSIC),
                    "videos" => (AppIcon::Video, palette::VIDEOS),
                    _ => (AppIcon::Folder, palette::FOLDER),
                }
            }
        }
    }
}

/// Renders a crisp vector SVG icon tinted with `color_rgb` (`0x00RR_GGBB`).
#[must_use]
pub fn render_icon(icon: AppIcon, size_px: f32, color_rgb: u32) -> Svg {
    svg()
        .path(icon.path())
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(rgb(color_rgb))
}

/// Renders a Fluent 2 tinted rounded icon tile (soft translucent tint + crisp colored vector icon).
#[must_use]
pub fn render_tinted_badge(
    icon: AppIcon,
    box_px: f32,
    icon_px: f32,
    accent_rgb: u32,
    dark_mode: bool,
) -> Div {
    let alpha = if dark_mode { 0x26 } else { 0x1F };
    let border_alpha = if dark_mode { 0x3D } else { 0x30 };
    let radius = (box_px * 0.28).clamp(5.0, 10.0);
    div()
        .w(px(box_px))
        .h(px(box_px))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(radius))
        .bg(rgba((accent_rgb << 8) | alpha))
        .border_1()
        .border_color(rgba((accent_rgb << 8) | border_alpha))
        .child(render_icon(icon, icon_px, accent_rgb))
}

/// Lightweight in-memory GPUI [`AssetSource`] serving embedded crisp SVG icons with zero disk I/O.
pub struct ExplorerAssets;

const SVG_ASSETS: &[(&str, &[u8])] = &[
    (
        "icons/arrow-left.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="m12 19-7-7 7-7"/><path d="M19 12H5"/></svg>"#,
    ),
    (
        "icons/arrow-right.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="m12 5 7 7-7 7"/></svg>"#,
    ),
    (
        "icons/arrow-up.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="m5 12 7-7 7 7"/><path d="M12 19V5"/></svg>"#,
    ),
    (
        "icons/refresh.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.64-6.36"/><path d="M21 3v6h-6"/></svg>"#,
    ),
    (
        "icons/chevron-right.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m9 18 6-6-6-6"/></svg>"#,
    ),
    (
        "icons/chevron-down.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="m4 6 4 4 4-4"/></svg>"#,
    ),
    (
        "icons/win-minimize.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"><path d="M3.5 8h9"/></svg>"#,
    ),
    (
        "icons/win-maximize.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="3.5" width="9" height="9" rx="1.6"/></svg>"#,
    ),
    (
        "icons/win-restore.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="5.2" width="7.6" height="7.6" rx="1.4"/><path d="M5.4 5.2V4.3A1.3 1.3 0 0 1 6.7 3h5a1.3 1.3 0 0 1 1.3 1.3v5a1.3 1.3 0 0 1-1.3 1.3h-.9"/></svg>"#,
    ),
    (
        "icons/win-close.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"><path d="M4 4l8 8"/><path d="M12 4l-8 8"/></svg>"#,
    ),
    (
        "icons/search.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="7"/><path d="m21 21-4.35-4.35"/></svg>"#,
    ),
    (
        "icons/plus.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="M12 5v14"/></svg>"#,
    ),
    (
        "icons/x.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></svg>"#,
    ),
    (
        "icons/folder-plus.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 10v6"/><path d="M9 13h6"/><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/></svg>"#,
    ),
    (
        "icons/scissors.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="6" cy="6" r="3"/><path d="M8.12 8.12 12 12"/><path d="M20 4 8.12 15.88"/><circle cx="6" cy="18" r="3"/><path d="M14.8 14.8 20 20"/></svg>"#,
    ),
    (
        "icons/copy.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="13" height="13" x="9" y="9" rx="2" ry="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/></svg>"#,
    ),
    (
        "icons/clipboard.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="8" height="4" x="8" y="2" rx="1" ry="1"/><path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"/></svg>"#,
    ),
    (
        "icons/pencil.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M17 3a2.85 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/><path d="m15 5 4 4"/></svg>"#,
    ),
    (
        "icons/trash.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/><line x1="10" x2="10" y1="11" y2="17"/><line x1="14" x2="14" y1="11" y2="17"/></svg>"#,
    ),
    (
        "icons/arrow-up-down.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="m21 16-4 4-4-4"/><path d="M17 20V4"/><path d="m3 8 4-4 4 4"/><path d="M7 4v16"/></svg>"#,
    ),
    (
        "icons/layout-list.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="7" height="7" x="3" y="3" rx="1"/><rect width="7" height="7" x="3" y="14" rx="1"/><path d="M14 4h7"/><path d="M14 9h7"/><path d="M14 15h7"/><path d="M14 20h7"/></svg>"#,
    ),
    (
        "icons/list.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M8 6h13"/><path d="M8 12h13"/><path d="M8 18h13"/><path d="M3 6h.01"/><path d="M3 12h.01"/><path d="M3 18h.01"/></svg>"#,
    ),
    (
        "icons/layout-grid.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="7" height="7" x="3" y="3" rx="1.5"/><rect width="7" height="7" x="14" y="3" rx="1.5"/><rect width="7" height="7" x="14" y="14" rx="1.5"/><rect width="7" height="7" x="3" y="14" rx="1.5"/></svg>"#,
    ),
    (
        "icons/sparkles.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z"/><path d="M20 3v4"/><path d="M22 5h-4"/></svg>"#,
    ),
    (
        "icons/panel-right.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="2"/><path d="M15 3v18"/></svg>"#,
    ),
    (
        "icons/settings.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/></svg>"#,
    ),
    (
        "icons/terminal.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><polyline points="4 17 10 11 4 5"/><line x1="12" x2="20" y1="19" y2="19"/></svg>"#,
    ),
    (
        "icons/code.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><polyline points="16 18 22 12 16 6"/><polyline points="8 6 2 12 8 18"/></svg>"#,
    ),
    (
        "icons/info.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 16v-4"/><path d="M12 8h.01"/></svg>"#,
    ),
    (
        "icons/folder-open.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="m6 14 1.5-2.9A2 2 0 0 1 9.24 10H20a2 2 0 0 1 1.94 2.5l-1.54 6a2 2 0 0 1-1.95 1.5H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H18a2 2 0 0 1 2 2v2"/></svg>"#,
    ),
    (
        "icons/layers.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>"#,
    ),
    (
        "icons/monitor.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="20" height="14" x="2" y="3" rx="2"/><line x1="8" x2="16" y1="21" y2="21"/><line x1="12" x2="12" y1="17" y2="21"/></svg>"#,
    ),
    (
        "icons/download.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" x2="12" y1="15" y2="3"/></svg>"#,
    ),
    (
        "icons/file-text.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/></svg>"#,
    ),
    (
        "icons/image.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="2" ry="2"/><circle cx="9" cy="9" r="2"/><path d="m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21"/></svg>"#,
    ),
    (
        "icons/music.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/></svg>"#,
    ),
    (
        "icons/video.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="2"/><path d="M7 3v18"/><path d="M17 3v18"/><path d="M3 7.5h4"/><path d="M3 12h18"/><path d="M3 16.5h4"/><path d="M17 7.5h4"/><path d="M17 16.5h4"/></svg>"#,
    ),
    (
        "icons/pc.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M2 20h20"/><path d="M10 16v4"/><path d="M14 16v4"/></svg>"#,
    ),
    (
        "icons/hard-drive.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><line x1="22" x2="2" y1="12" y2="12"/><path d="M5.45 5.11 2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z"/><line x1="6" x2="6.01" y1="16" y2="16"/><line x1="10" x2="10.01" y1="16" y2="16"/></svg>"#,
    ),
    (
        "icons/folder.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/></svg>"#,
    ),
    (
        "icons/archive.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="20" height="5" x="2" y="3" rx="1"/><path d="M4 8v11a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8"/><path d="M10 12h4"/></svg>"#,
    ),
    (
        "icons/network.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="16" y="16" width="6" height="6" rx="1"/><rect x="2" y="16" width="6" height="6" rx="1"/><rect x="9" y="2" width="6" height="6" rx="1"/><path d="M5 16v-3a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v3"/><path d="M12 12V8"/></svg>"#,
    ),
    (
        "icons/recycle.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/><path d="M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6"/></svg>"#,
    ),
    (
        "icons/external-link.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/></svg>"#,
    ),
    (
        "icons/cloud.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/></svg>"#,
    ),
    (
        "icons/file.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/></svg>"#,
    ),
    (
        "icons/pin.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/></svg>"#,
    ),
    (
        "icons/columns.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="2"/><path d="M12 3v18"/></svg>"#,
    ),
    (
        "icons/linux.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3c-2.5 0-4 2-4 5 0 2-1.5 4.2-2.5 6.5C4.5 16.8 5.5 19 8 19.5c.8.2 1.2 1.5 4 1.5s3.2-1.3 4-1.5c2.5-.5 3.5-2.7 2.5-5C17.5 12.2 16 10 16 8c0-3-1.5-5-4-5Z"/><circle cx="10.2" cy="7.8" r="0.8"/><circle cx="13.8" cy="7.8" r="0.8"/><path d="M10.5 10.5c.8.6 2.2.6 3 0"/></svg>"#,
    ),
    (
        "icons/shield-alert.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z"/><path d="M12 8v4"/><path d="M12 16h.01"/></svg>"#,
    ),
    (
        "icons/keyboard.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="20" height="16" x="2" y="4" rx="2"/><path d="M6 8h.01M10 8h.01M14 8h.01M18 8h.01M8 12h.01M12 12h.01M16 12h.01M7 16h10"/></svg>"#,
    ),
    (
        "icons/usb.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="10" cy="7" r="1"/><circle cx="4" cy="20" r="1"/><path d="M4.7 19.3 19 5"/><path d="m21 3-3 1 2 2Z"/><path d="M9.26 7.68 5 12l2 5"/><path d="m10 14 5 2 3.5-3.5"/><path d="m18 12 1-1 1 1-1 1Z"/></svg>"#,
    ),
    (
        "icons/smartphone.svg",
        br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect width="14" height="20" x="5" y="2" rx="2" ry="2"/><path d="M12 18h.01"/></svg>"#,
    ),
];

impl AssetSource for ExplorerAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path.is_empty() {
            return Ok(None);
        }
        for (asset_path, bytes) in SVG_ASSETS {
            if *asset_path == path {
                return Ok(Some(Cow::Borrowed(bytes)));
            }
        }
        Ok(None)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        Ok(SVG_ASSETS
            .iter()
            .filter(|&&(asset_path, _)| asset_path.starts_with(path))
            .map(|(asset_path, _)| (*asset_path).into())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_embedded_svg_assets_load_cleanly() {
        let assets = ExplorerAssets;
        let all_icons = [
            AppIcon::ArrowLeft,
            AppIcon::ArrowRight,
            AppIcon::ArrowUp,
            AppIcon::Refresh,
            AppIcon::ChevronRight,
            AppIcon::ChevronDown,
            AppIcon::Search,
            AppIcon::Plus,
            AppIcon::Close,
            AppIcon::WindowMinimize,
            AppIcon::WindowMaximize,
            AppIcon::WindowRestore,
            AppIcon::WindowClose,
            AppIcon::FolderPlus,
            AppIcon::Scissors,
            AppIcon::Copy,
            AppIcon::Clipboard,
            AppIcon::Pencil,
            AppIcon::Trash,
            AppIcon::ArrowUpDown,
            AppIcon::LayoutList,
            AppIcon::List,
            AppIcon::LayoutGrid,
            AppIcon::Columns,
            AppIcon::Sparkles,
            AppIcon::PanelRight,
            AppIcon::Settings,
            AppIcon::Terminal,
            AppIcon::Code,
            AppIcon::Info,
            AppIcon::FolderOpen,
            AppIcon::Layers,
            AppIcon::Monitor,
            AppIcon::Download,
            AppIcon::FileText,
            AppIcon::Image,
            AppIcon::Music,
            AppIcon::Video,
            AppIcon::Pc,
            AppIcon::HardDrive,
            AppIcon::Usb,
            AppIcon::Smartphone,
            AppIcon::Folder,
            AppIcon::Archive,
            AppIcon::Network,
            AppIcon::Linux,
            AppIcon::ShieldAlert,
            AppIcon::Keyboard,
            AppIcon::Recycle,
            AppIcon::ExternalLink,
            AppIcon::Cloud,
            AppIcon::File,
            AppIcon::Pin,
        ];

        for icon in all_icons {
            let loaded = assets.load(icon.path()).ok().flatten();
            assert!(loaded.is_some(), "missing embedded icon {}", icon.path());
            if let Some(bytes) = loaded {
                assert!(
                    bytes.starts_with(b"<svg"),
                    "icon {} does not start with <svg",
                    icon.path()
                );
            }
        }
    }
}
