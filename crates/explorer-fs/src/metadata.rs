//! Rich, cloud-safe file metadata extraction combining:
//! - Live filesystem metadata (`fs::metadata`: exact bytes, timestamps, Win32 attributes)
//! - Magic-byte binary format signature detection (`PE x64`, `PNG`, `SQLite 3`, `MKV`, `PDF`, ...)
//! - Pure-Rust JPEG/TIFF EXIF parser (Camera Make/Model, Lens, Exposure, Aperture, ISO, Focal Length, Flash, GPS)
//! - Windows Shell Property System (`IShellItem2` + `PSGetPropertyKeyFromName`) for Video, Audio,
//!   Music, Photo, Office/PDF Document, and Executable/DLL version metadata.

use std::fs::{self, File};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use compact_str::{CompactString, format_compact};
use windows::Win32::Foundation::{FILETIME, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    GPS_DEFAULT, IPropertyStore, PDFF_DEFAULT, PSFormatForDisplayAlloc, PSGetPropertyKeyFromName,
};
use windows::Win32::UI::Shell::{IShellItem2, SHCreateItemFromParsingName};
use windows::core::{PCWSTR, PWSTR};

use crate::ops::{local_utc_offset_secs, to_shell_wide_path};

/// Maximum header prefix read for magic-byte + EXIF inspection (`256 KiB`).
const MAX_HEADER_READ_BYTES: usize = 256 * 1024;
/// Windows `FILETIME` 100-ns ticks between `1601-01-01` and Unix epoch `1970-01-01`.
const FILETIME_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

/// Category grouping for a structured file metadata section.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum MetadataSectionKind {
    /// General filesystem properties (exact bytes, timestamps, attributes, detected format).
    General,
    /// Photo & EXIF camera details (dimensions, megapixels, camera, lens, exposure, ISO, GPS).
    Photo,
    /// Video stream properties (duration, resolution, FPS, video/audio bitrate).
    Video,
    /// Audio & music metadata (duration, artist, album, title, genre, bitrate, sample rate, channels).
    Audio,
    /// Office & PDF document metadata (title, author, subject, pages, slides, words, app).
    Document,
    /// Executable & DLL version properties (description, product, version, company, copyright).
    Application,
}

/// One bilingual metadata key/value entry inside a [`MetadataSection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataField {
    /// Turkish display label.
    pub label_tr: &'static str,
    /// English display label.
    pub label_en: &'static str,
    /// Formatted metadata value.
    pub value: CompactString,
}

/// Categorized section of extracted metadata fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataSection {
    /// Section category.
    pub kind: MetadataSectionKind,
    /// Ordered metadata rows inside this section.
    pub fields: Vec<MetadataField>,
}

/// Comprehensive metadata report returned by [`extract_file_metadata`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileMetadataReport {
    /// Live on-disk file byte length (`fs::metadata(&path)`), ensuring files never report `0 B`
    /// when directory entries had stale or zero sizes.
    pub actual_size: Option<u64>,
    /// Detected file format signature from magic bytes (for example `"PE Executable (x64)"`).
    pub format_signature: Option<CompactString>,
    /// Categorized metadata sections (Photo, Video, Audio, Document, Application, General).
    pub sections: Vec<MetadataSection>,
}

fn field(
    label_tr: &'static str,
    label_en: &'static str,
    value: impl Into<CompactString>,
) -> MetadataField {
    MetadataField {
        label_tr,
        label_en,
        value: value.into(),
    }
}

/// Extracts comprehensive metadata for a local file or directory at `path`.
///
/// Callers must never invoke this on cloud-only (`OneDrive`) placeholders because header and
/// Shell Property System reads can trigger hydration.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "Aggregates filesystem metadata, magic-byte signatures, EXIF/TIFF tags, and Win32 IShellItem2 properties"
)]
pub fn extract_file_metadata(path: &Path) -> FileMetadataReport {
    let mut report = FileMetadataReport::default();
    let Ok(meta) = fs::metadata(path) else {
        return report;
    };

    let is_dir = meta.is_dir();
    let file_len = if is_dir { None } else { Some(meta.len()) };
    report.actual_size = file_len;

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let ext_ref = ext.as_deref();

    let header = if !is_dir && meta.len() > 0 {
        read_prefix_bytes(path, MAX_HEADER_READ_BYTES)
    } else {
        Vec::new()
    };

    if !is_dir {
        report.format_signature = detect_format_signature(&header, ext_ref);
    }

    // 1. Pure-Rust image/EXIF parser (fast, complete camera + lens + GPS extraction).
    let mut photo_fields: Vec<MetadataField> = Vec::new();
    let mut parsed_dims: Option<(u32, u32)> = None;
    let mut exif_tags = ExifSummary::default();

    if !is_dir && !header.is_empty() {
        parsed_dims = parse_image_dimensions_from_header(&header);
        if let Some(exif) = parse_exif_from_header(&header) {
            if parsed_dims.is_none()
                && let (Some(w), Some(h)) = (exif.pixel_width, exif.pixel_height)
            {
                parsed_dims = Some((w, h));
            }
            exif_tags = exif;
        }
    }

    // 2. Windows Shell Property System (`IShellItem2`) for Video, Audio, Music, Photo fallback,
    //    Office/PDF documents, and PE Executable/DLL version info.
    let shell_props = if is_dir {
        ShellPropertiesSummary::default()
    } else {
        read_shell_properties(path)
    };

    if parsed_dims.is_none()
        && let (Some(w), Some(h)) = (shell_props.image_width, shell_props.image_height)
        && w > 0
        && h > 0
    {
        parsed_dims = Some((w, h));
    }

    // Build Photo & EXIF section
    if let Some((w, h)) = parsed_dims {
        photo_fields.push(field(
            "Çözünürlük",
            "Dimensions",
            format_compact!("{w} × {h} px"),
        ));
        let mp = (f64::from(w) * f64::from(h)) / 1_000_000.0;
        if mp >= 0.1 {
            photo_fields.push(field(
                "Megapiksel",
                "Megapixels",
                format_compact!("{mp:.2} MP"),
            ));
        }
        let g = gcd(w, h).max(1);
        let ar_w = w / g;
        let ar_h = h / g;
        if ar_w <= 64 && ar_h <= 64 {
            photo_fields.push(field(
                "En-Boy Oranı",
                "Aspect Ratio",
                format_compact!("{ar_w}:{ar_h}"),
            ));
        }
    }
    if let Some(bpp) = shell_props.image_bit_depth.filter(|&b| b > 0) {
        photo_fields.push(field(
            "Bit Derinliği",
            "Bit Depth",
            format_compact!("{bpp}-bit"),
        ));
    }
    let camera_make = exif_tags.make.or(shell_props.camera_make);
    let camera_model = exif_tags.model.or(shell_props.camera_model);
    if let Some(v) = camera_make {
        photo_fields.push(field("Kamera Markası", "Camera Make", v));
    }
    if let Some(v) = camera_model {
        photo_fields.push(field("Kamera Modeli", "Camera Model", v));
    }
    if let Some(v) = exif_tags.lens.or(shell_props.lens_model) {
        photo_fields.push(field("Lens", "Lens", v));
    }
    if let Some(v) = exif_tags.date_taken.or(shell_props.date_taken) {
        photo_fields.push(field("Çekim Tarihi", "Date Taken", v));
    }
    if let Some(v) = exif_tags.exposure {
        photo_fields.push(field("Pozlama Süresi", "Exposure Time", v));
    }
    if let Some(v) = exif_tags.aperture {
        photo_fields.push(field("Diyafram", "Aperture", v));
    }
    if let Some(iso) = exif_tags.iso.or(shell_props.iso_speed) {
        photo_fields.push(field("ISO", "ISO Speed", format_compact!("ISO {iso}")));
    }
    if let Some(v) = exif_tags.focal_length {
        photo_fields.push(field("Odak Uzaklığı", "Focal Length", v));
    }
    if let Some(v) = exif_tags.flash {
        photo_fields.push(field("Flaş", "Flash", v));
    }
    if let Some(v) = exif_tags.white_balance {
        photo_fields.push(field("Beyaz Dengesi", "White Balance", v));
    }
    if let Some(v) = exif_tags.metering_mode {
        photo_fields.push(field("Ölçüm Modu", "Metering Mode", v));
    }
    if let Some(v) = exif_tags.color_space {
        photo_fields.push(field("Renk Uzayı", "Color Space", v));
    }
    if let Some(v) = exif_tags.orientation {
        photo_fields.push(field("Yönelim", "Orientation", v));
    }
    if let Some(v) = exif_tags.gps_coords {
        photo_fields.push(field("GPS Konumu", "GPS Coordinates", v));
    }
    if let Some(v) = exif_tags.gps_altitude {
        photo_fields.push(field("GPS Rakım", "GPS Altitude", v));
    }
    if let Some(v) = exif_tags.software {
        photo_fields.push(field("Yazılım", "Software", v));
    }
    if let Some(v) = exif_tags.artist {
        photo_fields.push(field("Fotoğrafçı", "Artist", v));
    }
    if let Some(v) = exif_tags.copyright {
        photo_fields.push(field("Telif Hakkı", "Copyright", v));
    }
    if !photo_fields.is_empty() {
        report.sections.push(MetadataSection {
            kind: MetadataSectionKind::Photo,
            fields: photo_fields,
        });
    }

    // Build Video section
    let mut video_fields: Vec<MetadataField> = Vec::new();
    let has_video = shell_props.video_width.is_some()
        || shell_props.video_frame_rate.is_some()
        || shell_props.video_bitrate.is_some();
    if has_video {
        if let Some(dur) = shell_props.duration_100ns {
            video_fields.push(field("Süre", "Duration", format_duration_100ns(dur)));
        }
        if let (Some(w), Some(h)) = (shell_props.video_width, shell_props.video_height)
            && w > 0
            && h > 0
        {
            video_fields.push(field(
                "Çözünürlük",
                "Resolution",
                format_compact!("{w} × {h}"),
            ));
        }
        if let Some(fps_milli) = shell_props.video_frame_rate.filter(|&v| v > 0) {
            let fps = f64::from(fps_milli) / 1000.0;
            let text = if (fps - fps.round()).abs() < 0.01 {
                format_compact!("{:.0} fps", fps.round())
            } else {
                format_compact!("{fps:.2} fps")
            };
            video_fields.push(field("Kare Hızı", "Frame Rate", text));
        }
        if let Some(bps) = shell_props.video_bitrate.filter(|&v| v > 0) {
            video_fields.push(field(
                "Video Bit Hızı",
                "Video Bitrate",
                format_bitrate(bps),
            ));
        }
        if let Some(bps) = shell_props.video_total_bitrate.filter(|&v| v > 0) {
            video_fields.push(field(
                "Toplam Bit Hızı",
                "Total Bitrate",
                format_bitrate(bps),
            ));
        }
        if let Some(codec) = shell_props.video_compression {
            video_fields.push(field("Kodek", "Codec", codec));
        }
        report.sections.push(MetadataSection {
            kind: MetadataSectionKind::Video,
            fields: video_fields,
        });
    }

    // Build Audio / Music section
    let mut audio_fields: Vec<MetadataField> = Vec::new();
    let has_audio = shell_props.audio_bitrate.is_some()
        || shell_props.audio_sample_rate.is_some()
        || shell_props.audio_channels.is_some()
        || shell_props.music_artist.is_some()
        || shell_props.music_album.is_some();
    if has_audio {
        if !has_video && let Some(dur) = shell_props.duration_100ns {
            audio_fields.push(field("Süre", "Duration", format_duration_100ns(dur)));
        }
        if let Some(v) = shell_props.title.clone() {
            audio_fields.push(field("Başlık", "Title", v));
        }
        if let Some(v) = shell_props.music_artist {
            audio_fields.push(field("Sanatçı", "Artist", v));
        }
        if let Some(v) = shell_props.music_album {
            audio_fields.push(field("Albüm", "Album", v));
        }
        if let Some(v) = shell_props.music_genre {
            audio_fields.push(field("Tür", "Genre", v));
        }
        if let Some(year) = shell_props.media_year.filter(|&y| y > 0) {
            audio_fields.push(field("Yıl", "Year", format_compact!("{year}")));
        }
        if let Some(track) = shell_props.track_number.filter(|&t| t > 0) {
            audio_fields.push(field("Parça No", "Track #", format_compact!("{track}")));
        }
        if let Some(bps) = shell_props.audio_bitrate.filter(|&v| v > 0) {
            audio_fields.push(field("Ses Bit Hızı", "Audio Bitrate", format_bitrate(bps)));
        }
        if let Some(hz) = shell_props.audio_sample_rate.filter(|&v| v > 0) {
            let khz = f64::from(hz) / 1000.0;
            audio_fields.push(field(
                "Örnekleme Hızı",
                "Sample Rate",
                format_compact!("{khz:.1} kHz"),
            ));
        }
        if let Some(ch) = shell_props.audio_channels.filter(|&v| v > 0) {
            let desc = match ch {
                1 => CompactString::const_new("1 (Mono)"),
                2 => CompactString::const_new("2 (Stereo)"),
                6 => CompactString::const_new("6 (5.1)"),
                8 => CompactString::const_new("8 (7.1)"),
                n => format_compact!("{n}"),
            };
            audio_fields.push(field("Kanallar", "Channels", desc));
        }
        if let Some(bits) = shell_props.audio_sample_size.filter(|&v| v > 0) {
            audio_fields.push(field(
                "Bit Derinliği",
                "Bit Depth",
                format_compact!("{bits}-bit"),
            ));
        }
        if let Some(rating) = shell_props.rating.filter(|&r| r > 0) {
            let stars = match rating {
                1..=12 => 1,
                13..=37 => 2,
                38..=62 => 3,
                63..=87 => 4,
                _ => 5,
            };
            audio_fields.push(field("Puan", "Rating", format_compact!("{stars} / 5 ★")));
        }
        report.sections.push(MetadataSection {
            kind: MetadataSectionKind::Audio,
            fields: audio_fields,
        });
    }

    // Build Document section
    let mut doc_fields: Vec<MetadataField> = Vec::new();
    let has_doc = shell_props.author.is_some()
        || shell_props.doc_pages.is_some()
        || shell_props.doc_slides.is_some()
        || shell_props.doc_words.is_some()
        || shell_props.subject.is_some()
        || shell_props.app_name.is_some();
    if has_doc {
        if !has_audio && let Some(v) = shell_props.title {
            doc_fields.push(field("Başlık", "Title", v));
        }
        if let Some(v) = shell_props.author {
            doc_fields.push(field("Yazar", "Author", v));
        }
        if let Some(v) = shell_props.subject {
            doc_fields.push(field("Konu", "Subject", v));
        }
        if let Some(pages) = shell_props.doc_pages.filter(|&p| p > 0) {
            doc_fields.push(field("Sayfa Sayısı", "Pages", format_compact!("{pages}")));
        }
        if let Some(slides) = shell_props.doc_slides.filter(|&s| s > 0) {
            doc_fields.push(field("Slayt Sayısı", "Slides", format_compact!("{slides}")));
        }
        if let Some(words) = shell_props.doc_words.filter(|&w| w > 0) {
            doc_fields.push(field(
                "Kelime Sayısı",
                "Word Count",
                format_compact!("{words}"),
            ));
        }
        if let Some(v) = shell_props.app_name {
            doc_fields.push(field("Uygulama", "Application", v));
        }
        report.sections.push(MetadataSection {
            kind: MetadataSectionKind::Document,
            fields: doc_fields,
        });
    }

    // Build Application (PE / DLL / MSI) section
    let mut app_fields: Vec<MetadataField> = Vec::new();
    if let Some(v) = shell_props.file_description {
        app_fields.push(field("Açıklama", "Description", v));
    }
    if let Some(v) = shell_props.product_name {
        app_fields.push(field("Ürün Adı", "Product Name", v));
    }
    if let Some(v) = shell_props.file_version {
        app_fields.push(field("Dosya Sürümü", "File Version", v));
    }
    if let Some(v) = shell_props.product_version {
        app_fields.push(field("Ürün Sürümü", "Product Version", v));
    }
    if let Some(v) = shell_props.company {
        app_fields.push(field("Şirket", "Company", v));
    }
    if let Some(v) = shell_props.copyright {
        app_fields.push(field("Telif Hakkı", "Copyright", v));
    }
    if !app_fields.is_empty() {
        report.sections.push(MetadataSection {
            kind: MetadataSectionKind::Application,
            fields: app_fields,
        });
    }

    // Build General filesystem section
    let mut general_fields: Vec<MetadataField> = Vec::new();
    if let Some(sig) = &report.format_signature {
        general_fields.push(field("Biçim", "Format", sig.clone()));
    }
    if let Some(bytes) = file_len {
        general_fields.push(field(
            "Tam Boyut",
            "Exact Size",
            format_compact!("{} B", format_thousands(bytes)),
        ));
    }
    if let Some(ts) = meta.modified().ok().and_then(format_system_time) {
        general_fields.push(field("Değiştirilme", "Modified", ts));
    }
    if let Some(ts) = meta.created().ok().and_then(format_system_time) {
        general_fields.push(field("Oluşturulma", "Created", ts));
    }
    if let Some(ts) = meta.accessed().ok().and_then(format_system_time) {
        general_fields.push(field("Son Erişim", "Accessed", ts));
    }
    let attrs_text = format_win32_attrs(meta.file_attributes());
    if !attrs_text.is_empty() {
        general_fields.push(field("Öznitelikler", "Attributes", attrs_text));
    }
    if !general_fields.is_empty() {
        report.sections.push(MetadataSection {
            kind: MetadataSectionKind::General,
            fields: general_fields,
        });
    }

    report
}

/// Detects a human-readable format signature from a file's magic header bytes and optional
/// lowercase extension.
#[expect(
    clippy::too_many_lines,
    reason = "Flat lookup table checking 30+ standard binary magic-byte signatures in priority order"
)]
#[must_use]
pub fn detect_format_signature(header: &[u8], ext: Option<&str>) -> Option<CompactString> {
    if header.len() >= 2 && &header[..2] == b"MZ" {
        if let Some(pe_arch) = detect_pe_architecture(header) {
            return Some(format_compact!("Windows PE ({pe_arch})"));
        }
        return Some(CompactString::const_new("DOS / Windows Executable (MZ)"));
    }
    if header.starts_with(b"\x7FELF") {
        return Some(CompactString::const_new("ELF Binary"));
    }
    if header.starts_with(b"\x89PNG\r\n\x1A\n") {
        return Some(CompactString::const_new("PNG Image"));
    }
    if header.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(CompactString::const_new("JPEG Image"));
    }
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        return Some(CompactString::const_new("GIF Image"));
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" {
        return match &header[8..12] {
            b"WEBP" => Some(CompactString::const_new("WebP Image")),
            b"WAVE" => Some(CompactString::const_new("WAV Audio")),
            b"AVI " => Some(CompactString::const_new("AVI Video")),
            _ => Some(CompactString::const_new("RIFF Media Container")),
        };
    }
    if header.starts_with(b"BM") && header.len() >= 18 {
        return Some(CompactString::const_new("BMP Bitmap Image"));
    }
    if header.starts_with(b"II*\0") || header.starts_with(b"MM\0*") {
        return Some(CompactString::const_new("TIFF Image"));
    }
    if header.len() >= 12 && &header[4..8] == b"ftyp" {
        return match &header[8..12] {
            b"heic" | b"heix" | b"mif1" => Some(CompactString::const_new("HEIF / HEIC Image")),
            b"avif" | b"avis" => Some(CompactString::const_new("AVIF Image")),
            b"qt  " => Some(CompactString::const_new("QuickTime Video (MOV)")),
            b"M4A " => Some(CompactString::const_new("MPEG-4 Audio (M4A)")),
            _ => Some(CompactString::const_new("MP4 / ISO Media")),
        };
    }
    if header.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(CompactString::const_new("Matroska / WebM Video"));
    }
    if header.starts_with(b"OggS") {
        return Some(CompactString::const_new("Ogg Media"));
    }
    if header.starts_with(b"fLaC") {
        return Some(CompactString::const_new("FLAC Lossless Audio"));
    }
    if header.starts_with(b"ID3")
        || (header.len() >= 2 && header[0] == 0xFF && (header[1] & 0xE0) == 0xE0)
    {
        return Some(CompactString::const_new("MP3 Audio"));
    }
    if header.starts_with(b"%PDF-") {
        let ver = header
            .get(5..8)
            .and_then(|b| std::str::from_utf8(b).ok())
            .filter(|s| s.chars().all(|c| c.is_ascii_digit() || c == '.'));
        return Some(match ver {
            Some(v) => format_compact!("PDF {v} Document"),
            None => CompactString::const_new("PDF Document"),
        });
    }
    if header.starts_with(b"PK\x03\x04") {
        return Some(match ext {
            Some("docx") => CompactString::const_new("Microsoft Word (OOXML)"),
            Some("xlsx") => CompactString::const_new("Microsoft Excel (OOXML)"),
            Some("pptx") => CompactString::const_new("Microsoft PowerPoint (OOXML)"),
            Some("jar") => CompactString::const_new("Java Archive (JAR)"),
            Some("apk") => CompactString::const_new("Android Package (APK)"),
            Some("epub") => CompactString::const_new("EPUB eBook"),
            Some("odt" | "ods" | "odp") => CompactString::const_new("OpenDocument"),
            _ => CompactString::const_new("ZIP Archive"),
        });
    }
    if header.starts_with(b"Rar!\x1A\x07") {
        return Some(CompactString::const_new("RAR Archive"));
    }
    if header.starts_with(b"7z\xBC\xAF\x27\x1C") {
        return Some(CompactString::const_new("7-Zip Archive"));
    }
    if header.starts_with(&[0x1F, 0x8B]) {
        return Some(CompactString::const_new("GZip Compressed Archive"));
    }
    if header.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Some(CompactString::const_new("Zstandard Archive (Zstd)"));
    }
    if header.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0x00]) {
        return Some(CompactString::const_new("XZ Compressed Archive"));
    }
    if header.starts_with(b"BZh") {
        return Some(CompactString::const_new("BZip2 Archive"));
    }
    if header.starts_with(b"SQLite format 3\0") {
        return Some(CompactString::const_new("SQLite 3 Database"));
    }
    if header.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        return Some(match ext {
            Some("msi") => CompactString::const_new("Windows Installer (MSI)"),
            Some("doc") => CompactString::const_new("Microsoft Word 97-2003"),
            Some("xls") => CompactString::const_new("Microsoft Excel 97-2003"),
            Some("ppt") => CompactString::const_new("Microsoft PowerPoint 97-2003"),
            _ => CompactString::const_new("OLE Compound Document"),
        });
    }
    if header.starts_with(b"OTTO") {
        return Some(CompactString::const_new("OpenType Font (OTF)"));
    }
    if header.starts_with(&[0x00, 0x01, 0x00, 0x00, 0x00]) {
        return Some(CompactString::const_new("TrueType Font (TTF)"));
    }
    if header.starts_with(b"wOFF") {
        return Some(CompactString::const_new("Web Font (WOFF)"));
    }
    if header.starts_with(b"wOF2") {
        return Some(CompactString::const_new("Web Font (WOFF2)"));
    }
    if header.starts_with(b"L\x00\x00\x00\x01\x14\x02\x00") {
        return Some(CompactString::const_new("Windows Shortcut (LNK)"));
    }
    if header.starts_with(&[0x00, 0x00, 0x01, 0x00]) && ext == Some("ico") {
        return Some(CompactString::const_new("Windows Icon (ICO)"));
    }
    if header.starts_with(b"MSCF") {
        return Some(CompactString::const_new("Windows Cabinet (CAB)"));
    }
    if header.starts_with(b"\x00asm") {
        return Some(CompactString::const_new("WebAssembly Binary (WASM)"));
    }
    if header.starts_with(b"regf") {
        return Some(CompactString::const_new("Windows Registry Hive"));
    }
    if !header.is_empty() && !header[..header.len().min(512)].contains(&0) {
        let sample = &header[..header.len().min(512)];
        if std::str::from_utf8(sample).is_ok() {
            return Some(CompactString::const_new("UTF-8 Text"));
        }
    }
    ext.filter(|e| !e.is_empty())
        .map(|e| format_compact!(".{} Binary", e.to_ascii_uppercase()))
}

fn detect_pe_architecture(header: &[u8]) -> Option<&'static str> {
    if header.len() < 0x40 {
        return None;
    }
    let pe_off =
        u32::from_le_bytes([header[0x3C], header[0x3D], header[0x3E], header[0x3F]]) as usize;
    if pe_off.checked_add(6)? > header.len() {
        return None;
    }
    if &header[pe_off..pe_off + 4] != b"PE\0\0" {
        return None;
    }
    let machine = u16::from_le_bytes([header[pe_off + 4], header[pe_off + 5]]);
    match machine {
        0x8664 => Some("x64"),
        0x014C => Some("x86"),
        0xAA64 => Some("ARM64"),
        _ => Some("PE"),
    }
}

fn read_prefix_bytes(path: &Path, max_bytes: usize) -> Vec<u8> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut buf = Vec::with_capacity(max_bytes.min(16_384));
    let _ = file.take(max_bytes as u64).read_to_end(&mut buf);
    buf
}

fn parse_image_dimensions_from_header(data: &[u8]) -> Option<(u32, u32)> {
    // PNG IHDR
    if data.len() >= 24 && data.starts_with(b"\x89PNG\r\n\x1A\n") && &data[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // GIF
    if data.len() >= 10 && (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        let w = u32::from(u16::from_le_bytes([data[6], data[7]]));
        let h = u32::from(u16::from_le_bytes([data[8], data[9]]));
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // BMP
    if data.len() >= 26 && data.starts_with(b"BM") {
        let w = i32::from_le_bytes([data[18], data[19], data[20], data[21]]).unsigned_abs();
        let h = i32::from_le_bytes([data[22], data[23], data[24], data[25]]).unsigned_abs();
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // WebP (VP8X / VP8L / VP8)
    if data.len() >= 30 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        match &data[12..16] {
            b"VP8X" if data.len() >= 30 => {
                let w = 1 + u32::from_le_bytes([data[24], data[25], data[26], 0]);
                let h = 1 + u32::from_le_bytes([data[27], data[28], data[29], 0]);
                return Some((w, h));
            }
            b"VP8L" if data.len() >= 25 && data[20] == 0x2F => {
                let bits = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                return Some((w, h));
            }
            b"VP8 " if data.len() >= 30 && data[23..26] == [0x9D, 0x01, 0x2A] => {
                let w = u32::from(u16::from_le_bytes([data[26], data[27]]) & 0x3FFF);
                let h = u32::from(u16::from_le_bytes([data[28], data[29]]) & 0x3FFF);
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            _ => {}
        }
    }
    // JPEG SOF0..SOF3 / SOF5..SOF7 / SOF9..SOF11 / SOF13..SOF15
    if data.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2usize;
        while i + 4 <= data.len() {
            if data[i] != 0xFF {
                break;
            }
            while i < data.len() && data[i] == 0xFF {
                i += 1;
            }
            if i >= data.len() {
                break;
            }
            let marker = data[i];
            i += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
                continue;
            }
            if i + 2 > data.len() {
                break;
            }
            let seg_len = usize::from(u16::from_be_bytes([data[i], data[i + 1]]));
            if seg_len < 2 || i + seg_len > data.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 7 {
                let h = u32::from(u16::from_be_bytes([data[i + 3], data[i + 4]]));
                let w = u32::from(u16::from_be_bytes([data[i + 5], data[i + 6]]));
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            i += seg_len;
        }
    }
    None
}

#[derive(Default)]
struct ExifSummary {
    make: Option<CompactString>,
    model: Option<CompactString>,
    lens: Option<CompactString>,
    software: Option<CompactString>,
    artist: Option<CompactString>,
    copyright: Option<CompactString>,
    date_taken: Option<CompactString>,
    exposure: Option<CompactString>,
    aperture: Option<CompactString>,
    iso: Option<u32>,
    focal_length: Option<CompactString>,
    flash: Option<CompactString>,
    white_balance: Option<CompactString>,
    metering_mode: Option<CompactString>,
    color_space: Option<CompactString>,
    orientation: Option<CompactString>,
    gps_coords: Option<CompactString>,
    gps_altitude: Option<CompactString>,
    pixel_width: Option<u32>,
    pixel_height: Option<u32>,
}

fn parse_exif_from_header(data: &[u8]) -> Option<ExifSummary> {
    if data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") {
        return parse_tiff_exif(data);
    }
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2usize;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            break;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([data[i], data[i + 1]]));
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        if marker == 0xE1 && seg_len > 8 && &data[i + 2..i + 8] == b"Exif\0\0" {
            let tiff_slice = &data[i + 8..i + seg_len];
            return parse_tiff_exif(tiff_slice);
        }
        i += seg_len;
    }
    None
}

fn read_u16_endian(buf: &[u8], off: usize, le: bool) -> Option<u16> {
    let b = buf.get(off..off + 2)?;
    Some(if le {
        u16::from_le_bytes([b[0], b[1]])
    } else {
        u16::from_be_bytes([b[0], b[1]])
    })
}

fn read_u32_endian(buf: &[u8], off: usize, le: bool) -> Option<u32> {
    let b = buf.get(off..off + 4)?;
    Some(if le {
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    } else {
        u32::from_be_bytes([b[0], b[1], b[2], b[3]])
    })
}

fn read_tiff_ascii(tiff: &[u8], entry_off: usize, count: usize, le: bool) -> Option<CompactString> {
    if count == 0 || count > 256 {
        return None;
    }
    let slice = if count <= 4 {
        tiff.get(entry_off + 8..entry_off + 8 + count)?
    } else {
        let val_off = read_u32_endian(tiff, entry_off + 8, le)? as usize;
        tiff.get(val_off..val_off.checked_add(count)?)?
    };
    let trimmed = slice
        .split(|&b| b == 0)
        .next()
        .and_then(|s| std::str::from_utf8(s).ok())?
        .trim();
    (!trimmed.is_empty()).then(|| CompactString::from(trimmed))
}

fn read_tiff_u32_val(tiff: &[u8], entry_off: usize, typ: u16, le: bool) -> Option<u32> {
    match typ {
        3 => read_u16_endian(tiff, entry_off + 8, le).map(u32::from),
        4 => read_u32_endian(tiff, entry_off + 8, le),
        _ => None,
    }
}

fn read_tiff_rational(tiff: &[u8], entry_off: usize, index: usize, le: bool) -> Option<(u32, u32)> {
    let base = read_u32_endian(tiff, entry_off + 8, le)? as usize;
    let off = base.checked_add(index.checked_mul(8)?)?;
    let num = read_u32_endian(tiff, off, le)?;
    let den = read_u32_endian(tiff, off + 4, le)?;
    (den != 0).then_some((num, den))
}

#[expect(
    clippy::too_many_lines,
    reason = "Parses TIFF IFD0, ExifIFD, and GPSInfoIFD camera/lens/exposure/GPS tags in pure Rust"
)]
fn parse_tiff_exif(tiff: &[u8]) -> Option<ExifSummary> {
    if tiff.len() < 8 {
        return None;
    }
    let le = match &tiff[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    if read_u16_endian(tiff, 2, le)? != 42 {
        return None;
    }
    let ifd0_off = read_u32_endian(tiff, 4, le)? as usize;
    let mut out = ExifSummary::default();
    let mut exif_ifd_off: Option<usize> = None;
    let mut gps_ifd_off: Option<usize> = None;

    // Walk IFD0
    if let Some(count) = read_u16_endian(tiff, ifd0_off, le) {
        for idx in 0..usize::from(count).min(128) {
            let off = ifd0_off + 2 + idx * 12;
            let Some(tag) = read_u16_endian(tiff, off, le) else {
                break;
            };
            let Some(typ) = read_u16_endian(tiff, off + 2, le) else {
                break;
            };
            let Some(cnt) = read_u32_endian(tiff, off + 4, le) else {
                break;
            };
            match tag {
                0x0100 => out.pixel_width = read_tiff_u32_val(tiff, off, typ, le),
                0x0101 => out.pixel_height = read_tiff_u32_val(tiff, off, typ, le),
                0x010F if typ == 2 => out.make = read_tiff_ascii(tiff, off, cnt as usize, le),
                0x0110 if typ == 2 => out.model = read_tiff_ascii(tiff, off, cnt as usize, le),
                0x0112 => {
                    out.orientation = read_tiff_u32_val(tiff, off, typ, le).map(|o| match o {
                        1 => CompactString::const_new("Normal (0°)"),
                        3 => CompactString::const_new("Rotated 180°"),
                        6 => CompactString::const_new("Rotated 90° CW"),
                        8 => CompactString::const_new("Rotated 90° CCW"),
                        other => format_compact!("Orientation {other}"),
                    });
                }
                0x0131 if typ == 2 => out.software = read_tiff_ascii(tiff, off, cnt as usize, le),
                0x013B if typ == 2 => out.artist = read_tiff_ascii(tiff, off, cnt as usize, le),
                0x8298 if typ == 2 => out.copyright = read_tiff_ascii(tiff, off, cnt as usize, le),
                0x8769 => {
                    exif_ifd_off = read_tiff_u32_val(tiff, off, typ, le).map(|v| v as usize);
                }
                0x8825 => {
                    gps_ifd_off = read_tiff_u32_val(tiff, off, typ, le).map(|v| v as usize);
                }
                _ => {}
            }
        }
    }

    // Walk Exif SubIFD
    if let Some(exif_off) = exif_ifd_off
        && let Some(count) = read_u16_endian(tiff, exif_off, le)
    {
        let mut focal_35: Option<u32> = None;
        let mut focal_raw: Option<f64> = None;
        for idx in 0..usize::from(count).min(128) {
            let off = exif_off + 2 + idx * 12;
            let Some(tag) = read_u16_endian(tiff, off, le) else {
                break;
            };
            let Some(typ) = read_u16_endian(tiff, off + 2, le) else {
                break;
            };
            let Some(cnt) = read_u32_endian(tiff, off + 4, le) else {
                break;
            };
            match tag {
                0x829A if typ == 5 => {
                    if let Some((num, den)) = read_tiff_rational(tiff, off, 0, le) {
                        out.exposure = Some(if num > 0 && num < den {
                            let inv = (f64::from(den) / f64::from(num)).round();
                            format_compact!("1/{inv:.0} s")
                        } else {
                            let secs = f64::from(num) / f64::from(den);
                            format_compact!("{secs:.2} s")
                        });
                    }
                }
                0x829D if typ == 5 => {
                    if let Some((num, den)) = read_tiff_rational(tiff, off, 0, le) {
                        let fstop = f64::from(num) / f64::from(den);
                        out.aperture = Some(format_compact!("f/{fstop:.1}"));
                    }
                }
                0x8827 => out.iso = read_tiff_u32_val(tiff, off, typ, le),
                0x9003 if typ == 2 => out.date_taken = read_tiff_ascii(tiff, off, cnt as usize, le),
                0x9207 => {
                    out.metering_mode = read_tiff_u32_val(tiff, off, typ, le).map(|m| match m {
                        1 => CompactString::const_new("Average"),
                        2 => CompactString::const_new("Center-Weighted"),
                        3 => CompactString::const_new("Spot"),
                        5 => CompactString::const_new("Multi-Segment / Matrix"),
                        6 => CompactString::const_new("Partial"),
                        other => format_compact!("Mode {other}"),
                    });
                }
                0x9209 => {
                    out.flash = read_tiff_u32_val(tiff, off, typ, le).map(|f| {
                        if (f & 1) != 0 {
                            CompactString::const_new("Fired")
                        } else {
                            CompactString::const_new("Did not fire")
                        }
                    });
                }
                0x920A if typ == 5 => {
                    if let Some((num, den)) = read_tiff_rational(tiff, off, 0, le) {
                        focal_raw = Some(f64::from(num) / f64::from(den));
                    }
                }
                0xA001 => {
                    out.color_space = read_tiff_u32_val(tiff, off, typ, le).map(|c| match c {
                        1 => CompactString::const_new("sRGB"),
                        0xFFFF => CompactString::const_new("Uncalibrated / Wide"),
                        other => format_compact!("Space {other}"),
                    });
                }
                0xA002 => {
                    out.pixel_width = out
                        .pixel_width
                        .or_else(|| read_tiff_u32_val(tiff, off, typ, le));
                }
                0xA003 => {
                    out.pixel_height = out
                        .pixel_height
                        .or_else(|| read_tiff_u32_val(tiff, off, typ, le));
                }
                0xA403 => {
                    out.white_balance = read_tiff_u32_val(tiff, off, typ, le).map(|w| match w {
                        0 => CompactString::const_new("Auto"),
                        1 => CompactString::const_new("Manual"),
                        other => format_compact!("WB {other}"),
                    });
                }
                0xA405 => focal_35 = read_tiff_u32_val(tiff, off, typ, le),
                0xA434 if typ == 2 => out.lens = read_tiff_ascii(tiff, off, cnt as usize, le),
                _ => {}
            }
        }
        if let Some(mm) = focal_raw {
            out.focal_length = Some(match focal_35.filter(|&v| v > 0) {
                Some(eq) => format_compact!("{mm:.1} mm ({eq} mm eq.)"),
                None => format_compact!("{mm:.1} mm"),
            });
        }
    }

    // Walk GPS SubIFD
    if let Some(gps_off) = gps_ifd_off
        && let Some(count) = read_u16_endian(tiff, gps_off, le)
    {
        let mut lat_ref: Option<CompactString> = None;
        let mut lon_ref: Option<CompactString> = None;
        let mut lat_deg: Option<f64> = None;
        let mut lon_deg: Option<f64> = None;
        let mut alt_ref: u32 = 0;
        let mut alt_m: Option<f64> = None;

        for idx in 0..usize::from(count).min(64) {
            let off = gps_off + 2 + idx * 12;
            let Some(tag) = read_u16_endian(tiff, off, le) else {
                break;
            };
            let Some(typ) = read_u16_endian(tiff, off + 2, le) else {
                break;
            };
            let Some(cnt) = read_u32_endian(tiff, off + 4, le) else {
                break;
            };
            match tag {
                0x0001 if typ == 2 => lat_ref = read_tiff_ascii(tiff, off, cnt as usize, le),
                0x0002 if typ == 5 && cnt >= 3 => {
                    if let (Some((d_n, d_d)), Some((m_n, m_d)), Some((s_n, s_d))) = (
                        read_tiff_rational(tiff, off, 0, le),
                        read_tiff_rational(tiff, off, 1, le),
                        read_tiff_rational(tiff, off, 2, le),
                    ) {
                        lat_deg = Some(
                            f64::from(d_n) / f64::from(d_d)
                                + (f64::from(m_n) / f64::from(m_d)) / 60.0
                                + (f64::from(s_n) / f64::from(s_d)) / 3600.0,
                        );
                    }
                }
                0x0003 if typ == 2 => lon_ref = read_tiff_ascii(tiff, off, cnt as usize, le),
                0x0004 if typ == 5 && cnt >= 3 => {
                    if let (Some((d_n, d_d)), Some((m_n, m_d)), Some((s_n, s_d))) = (
                        read_tiff_rational(tiff, off, 0, le),
                        read_tiff_rational(tiff, off, 1, le),
                        read_tiff_rational(tiff, off, 2, le),
                    ) {
                        lon_deg = Some(
                            f64::from(d_n) / f64::from(d_d)
                                + (f64::from(m_n) / f64::from(m_d)) / 60.0
                                + (f64::from(s_n) / f64::from(s_d)) / 3600.0,
                        );
                    }
                }
                0x0005 => {
                    alt_ref = u32::from(tiff.get(off + 8).copied().unwrap_or(0));
                }
                0x0006 if typ == 5 => {
                    if let Some((num, den)) = read_tiff_rational(tiff, off, 0, le) {
                        alt_m = Some(f64::from(num) / f64::from(den));
                    }
                }
                _ => {}
            }
        }
        if let (Some(lat), Some(lon)) = (lat_deg, lon_deg) {
            let ns = lat_ref.as_deref().unwrap_or("N");
            let ew = lon_ref.as_deref().unwrap_or("E");
            out.gps_coords = Some(format_compact!("{lat:.5}° {ns}, {lon:.5}° {ew}"));
        }
        if let Some(alt) = alt_m {
            let signed = if alt_ref == 1 { -alt } else { alt };
            out.gps_altitude = Some(format_compact!("{signed:.1} m"));
        }
    }

    Some(out)
}

#[derive(Default)]
struct ShellPropertiesSummary {
    image_width: Option<u32>,
    image_height: Option<u32>,
    image_bit_depth: Option<u32>,
    camera_make: Option<CompactString>,
    camera_model: Option<CompactString>,
    lens_model: Option<CompactString>,
    iso_speed: Option<u32>,
    date_taken: Option<CompactString>,
    duration_100ns: Option<u64>,
    video_width: Option<u32>,
    video_height: Option<u32>,
    video_frame_rate: Option<u32>,
    video_bitrate: Option<u32>,
    video_total_bitrate: Option<u32>,
    video_compression: Option<CompactString>,
    audio_bitrate: Option<u32>,
    audio_sample_rate: Option<u32>,
    audio_channels: Option<u32>,
    audio_sample_size: Option<u32>,
    title: Option<CompactString>,
    music_artist: Option<CompactString>,
    music_album: Option<CompactString>,
    music_genre: Option<CompactString>,
    media_year: Option<u32>,
    track_number: Option<u32>,
    rating: Option<u32>,
    author: Option<CompactString>,
    subject: Option<CompactString>,
    doc_pages: Option<u32>,
    doc_slides: Option<u32>,
    doc_words: Option<u32>,
    app_name: Option<CompactString>,
    file_description: Option<CompactString>,
    product_name: Option<CompactString>,
    file_version: Option<CompactString>,
    product_version: Option<CompactString>,
    company: Option<CompactString>,
    copyright: Option<CompactString>,
}

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        #[expect(
            unsafe_code,
            reason = "Initializing COM for IShellItem2 Windows Property System reads on worker thread"
        )]
        // SAFETY: Balanced with `CoUninitialize` in `Drop` when `S_OK` or `S_FALSE` is returned.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        let should_uninit = hr == S_OK || hr == S_FALSE;
        if !should_uninit && hr != RPC_E_CHANGED_MODE {
            tracing::debug!(
                ?hr,
                "CoInitializeEx returned non-standard HRESULT for metadata"
            );
        }
        Self(should_uninit)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            #[expect(
                unsafe_code,
                reason = "Balancing CoInitializeEx on metadata worker thread"
            )]
            // SAFETY: Paired with `CoInitializeEx` returning `S_OK`/`S_FALSE`.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

fn prop_key(name: &str) -> Option<windows::Win32::Foundation::PROPERTYKEY> {
    let mut wide: Vec<u16> = name.encode_utf16().collect();
    wide.push(0);
    let mut pk = windows::Win32::Foundation::PROPERTYKEY::default();
    #[expect(
        unsafe_code,
        reason = "Resolving canonical Windows Property System key name via PSGetPropertyKeyFromName"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `pk` is a stack-allocated `PROPERTYKEY`.
    unsafe { PSGetPropertyKeyFromName(PCWSTR(wide.as_ptr()), &raw mut pk) }.ok()?;
    Some(pk)
}

fn read_prop_string(
    item: &IShellItem2,
    store: Option<&IPropertyStore>,
    canonical_name: &str,
) -> Option<CompactString> {
    let pk = prop_key(canonical_name)?;
    #[expect(
        unsafe_code,
        reason = "Reading string property via IShellItem2::GetString with IPropertyStore + PSFormatForDisplayAlloc fallback"
    )]
    // SAFETY: `item` and `store` are valid COM interfaces on this thread; any returned `PWSTR`
    // is allocated via COM task memory and freed with `CoTaskMemFree`.
    let raw_pwstr: PWSTR = unsafe {
        if let Ok(pw) = item.GetString(&raw const pk) {
            pw
        } else if let Some(ps) = store
            && let Ok(pv) = ps.GetValue(&raw const pk)
        {
            PSFormatForDisplayAlloc(&raw const pk, &raw const pv, PDFF_DEFAULT).ok()?
        } else {
            return None;
        }
    };
    if raw_pwstr.is_null() {
        return None;
    }
    #[expect(
        unsafe_code,
        reason = "Converting Win32 CoTaskMem-allocated PWSTR to Rust string and freeing it"
    )]
    // SAFETY: `raw_pwstr` is non-null, NUL-terminated UTF-16 allocated by COM task allocator.
    let text = unsafe {
        let s = raw_pwstr.to_string().ok();
        CoTaskMemFree(Some(raw_pwstr.0.cast()));
        s
    }?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| CompactString::from(trimmed))
}

fn read_prop_u32(item: &IShellItem2, canonical_name: &str) -> Option<u32> {
    let pk = prop_key(canonical_name)?;
    #[expect(
        unsafe_code,
        reason = "Reading u32 Windows Shell property via IShellItem2::GetUInt32"
    )]
    // SAFETY: `item` is a valid COM `IShellItem2`.
    unsafe { item.GetUInt32(&raw const pk) }.ok()
}

fn read_prop_u64(item: &IShellItem2, canonical_name: &str) -> Option<u64> {
    let pk = prop_key(canonical_name)?;
    #[expect(
        unsafe_code,
        reason = "Reading u64 Windows Shell property via IShellItem2::GetUInt64"
    )]
    // SAFETY: `item` is a valid COM `IShellItem2`.
    unsafe { item.GetUInt64(&raw const pk) }.ok()
}

fn read_prop_filetime(item: &IShellItem2, canonical_name: &str) -> Option<CompactString> {
    let pk = prop_key(canonical_name)?;
    #[expect(
        unsafe_code,
        reason = "Reading FILETIME property via IShellItem2::GetFileTime"
    )]
    // SAFETY: `item` is a valid COM `IShellItem2`.
    let ft: FILETIME = unsafe { item.GetFileTime(&raw const pk) }.ok()?;
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    if ticks <= FILETIME_UNIX_EPOCH_TICKS {
        return None;
    }
    let unix_secs = ((ticks - FILETIME_UNIX_EPOCH_TICKS) / 10_000_000).cast_signed();
    Some(format_unix_local(unix_secs))
}

fn read_shell_properties(path: &Path) -> ShellPropertiesSummary {
    let _com = ComGuard::init();
    let Ok(wide) = to_shell_wide_path(path) else {
        return ShellPropertiesSummary::default();
    };
    #[expect(
        unsafe_code,
        reason = "Binding file path to IShellItem2 to query Windows Property System metadata"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and COM is initialized on this thread.
    let Ok(item) =
        (unsafe { SHCreateItemFromParsingName::<_, _, IShellItem2>(PCWSTR(wide.as_ptr()), None) })
    else {
        return ShellPropertiesSummary::default();
    };

    #[expect(
        unsafe_code,
        reason = "Opening read-only IPropertyStore for multi-value Shell properties (Author, Artist, Genre)"
    )]
    // SAFETY: `item` is a valid COM `IShellItem2` on this thread.
    let store: Option<IPropertyStore> = unsafe { item.GetPropertyStore(GPS_DEFAULT) }.ok();
    let store_ref = store.as_ref();

    ShellPropertiesSummary {
        image_width: read_prop_u32(&item, "System.Image.HorizontalSize"),
        image_height: read_prop_u32(&item, "System.Image.VerticalSize"),
        image_bit_depth: read_prop_u32(&item, "System.Image.BitDepth"),
        camera_make: read_prop_string(&item, store_ref, "System.Photo.CameraManufacturer"),
        camera_model: read_prop_string(&item, store_ref, "System.Photo.CameraModel"),
        lens_model: read_prop_string(&item, store_ref, "System.Photo.LensModel"),
        iso_speed: read_prop_u32(&item, "System.Photo.ISOSpeed"),
        date_taken: read_prop_filetime(&item, "System.Photo.DateTaken"),
        duration_100ns: read_prop_u64(&item, "System.Media.Duration").filter(|&d| d > 0),
        video_width: read_prop_u32(&item, "System.Video.FrameWidth").filter(|&v| v > 0),
        video_height: read_prop_u32(&item, "System.Video.FrameHeight").filter(|&v| v > 0),
        video_frame_rate: read_prop_u32(&item, "System.Video.FrameRate").filter(|&v| v > 0),
        video_bitrate: read_prop_u32(&item, "System.Video.EncodingBitrate").filter(|&v| v > 0),
        video_total_bitrate: read_prop_u32(&item, "System.Video.TotalBitrate").filter(|&v| v > 0),
        video_compression: read_prop_string(&item, store_ref, "System.Video.Compression"),
        audio_bitrate: read_prop_u32(&item, "System.Audio.EncodingBitrate").filter(|&v| v > 0),
        audio_sample_rate: read_prop_u32(&item, "System.Audio.SampleRate").filter(|&v| v > 0),
        audio_channels: read_prop_u32(&item, "System.Audio.ChannelCount").filter(|&v| v > 0),
        audio_sample_size: read_prop_u32(&item, "System.Audio.SampleSize").filter(|&v| v > 0),
        title: read_prop_string(&item, store_ref, "System.Title"),
        music_artist: read_prop_string(&item, store_ref, "System.Music.Artist"),
        music_album: read_prop_string(&item, store_ref, "System.Music.AlbumTitle"),
        music_genre: read_prop_string(&item, store_ref, "System.Music.Genre"),
        media_year: read_prop_u32(&item, "System.Media.Year").filter(|&y| y > 0),
        track_number: read_prop_u32(&item, "System.Music.TrackNumber").filter(|&t| t > 0),
        rating: read_prop_u32(&item, "System.Rating").filter(|&r| r > 0),
        author: read_prop_string(&item, store_ref, "System.Author"),
        subject: read_prop_string(&item, store_ref, "System.Subject"),
        doc_pages: read_prop_u32(&item, "System.Document.PageCount").filter(|&p| p > 0),
        doc_slides: read_prop_u32(&item, "System.Document.SlideCount").filter(|&s| s > 0),
        doc_words: read_prop_u32(&item, "System.Document.WordCount").filter(|&w| w > 0),
        app_name: read_prop_string(&item, store_ref, "System.ApplicationName"),
        file_description: read_prop_string(&item, store_ref, "System.FileDescription"),
        product_name: read_prop_string(&item, store_ref, "System.Software.ProductName"),
        file_version: read_prop_string(&item, store_ref, "System.FileVersion"),
        product_version: read_prop_string(&item, store_ref, "System.Software.ProductVersion"),
        company: read_prop_string(&item, store_ref, "System.Company"),
        copyright: read_prop_string(&item, store_ref, "System.Copyright"),
    }
}

fn format_duration_100ns(ticks: u64) -> CompactString {
    let total_secs = ticks / 10_000_000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format_compact!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format_compact!("{mins:02}:{secs:02}")
    }
}

fn format_bitrate(bps: u32) -> CompactString {
    if bps >= 1_000_000 {
        let mbps = f64::from(bps) / 1_000_000.0;
        format_compact!("{mbps:.2} Mbps")
    } else if bps >= 1_000 {
        let kbps = bps / 1_000;
        format_compact!("{kbps} kbps")
    } else {
        format_compact!("{bps} bps")
    }
}

fn format_thousands(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx).is_multiple_of(3) {
            out.push('.');
        }
        out.push(char::from(b));
    }
    out
}

fn format_system_time(st: SystemTime) -> Option<CompactString> {
    let secs = match st.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok()?,
        Err(err) => -i64::try_from(err.duration().as_secs()).ok()?,
    };
    Some(format_unix_local(secs))
}

fn format_unix_local(unix_secs: i64) -> CompactString {
    let local_secs = unix_secs.saturating_add(local_utc_offset_secs());
    let days = local_secs.div_euclid(86_400);
    let rem = local_secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format_compact!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    #[allow(clippy::cast_possible_truncation)]
    (year, m as u32, d as u32)
}

fn format_win32_attrs(attrs: u32) -> CompactString {
    let mut parts: Vec<&'static str> = Vec::new();
    if (attrs & 0x0001) != 0 {
        parts.push("R");
    }
    if (attrs & 0x0002) != 0 {
        parts.push("H");
    }
    if (attrs & 0x0004) != 0 {
        parts.push("S");
    }
    if (attrs & 0x0020) != 0 {
        parts.push("A");
    }
    if (attrs & 0x0800) != 0 {
        parts.push("Compressed");
    }
    if (attrs & 0x4000) != 0 {
        parts.push("Encrypted");
    }
    if (attrs & 0x0400) != 0 {
        parts.push("Link");
    }
    CompactString::from(parts.join(", "))
}

const fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_magic_byte_signatures() {
        assert_eq!(
            detect_format_signature(b"\x89PNG\r\n\x1A\n\x00\x00\x00\x0DIHDR", Some("png"))
                .as_deref(),
            Some("PNG Image")
        );
        assert_eq!(
            detect_format_signature(b"SQLite format 3\0extra", Some("db")).as_deref(),
            Some("SQLite 3 Database")
        );
        assert_eq!(
            detect_format_signature(b"%PDF-1.7\n", Some("pdf")).as_deref(),
            Some("PDF 1.7 Document")
        );
        assert_eq!(
            detect_format_signature(b"PK\x03\x04...", Some("docx")).as_deref(),
            Some("Microsoft Word (OOXML)")
        );
        assert_eq!(
            detect_format_signature(b"\x1A\x45\xDF\xA3\x9F", Some("mkv")).as_deref(),
            Some("Matroska / WebM Video")
        );
    }

    #[test]
    fn extracts_live_size_and_pe_application_metadata_for_notepad() {
        let notepad = Path::new(r"C:\Windows\System32\notepad.exe");
        if !notepad.is_file() {
            return;
        }
        let report = extract_file_metadata(notepad);
        assert!(
            report.actual_size.is_some_and(|sz| sz > 0),
            "expected non-zero actual_size for notepad.exe, got {:?}",
            report.actual_size
        );
        assert!(
            report
                .format_signature
                .as_deref()
                .is_some_and(|s| s.starts_with("Windows PE")),
            "expected Windows PE format signature, got {:?}",
            report.format_signature
        );
        assert!(
            report
                .sections
                .iter()
                .any(|s| s.kind == MetadataSectionKind::General),
            "expected General metadata section"
        );
    }

    #[test]
    fn parses_synthetic_jpeg_exif_camera_and_exposure() {
        // Minimal TIFF (little-endian) with IFD0: Make="Nikon", Model="Z8", ExifIFD pointer
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II"); // LE
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at offset 8
        // IFD0 count = 3 entries (3*12 = 36 bytes -> ends at 8 + 2 + 36 + 4 = 50)
        tiff.extend_from_slice(&3u16.to_le_bytes());
        // Entry 1: Make (0x010F), ASCII (2), count 6, offset 50
        tiff.extend_from_slice(&0x010Fu16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&6u32.to_le_bytes());
        tiff.extend_from_slice(&50u32.to_le_bytes());
        // Entry 2: Model (0x0110), ASCII (2), count 3 (inline "Z8\0\0")
        tiff.extend_from_slice(&0x0110u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&3u32.to_le_bytes());
        tiff.extend_from_slice(b"Z8\0\0");
        // Entry 3: ExifIFD (0x8769), LONG (4), count 1, offset 56
        tiff.extend_from_slice(&0x8769u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&56u32.to_le_bytes());
        // Next IFD = 0
        tiff.extend_from_slice(&0u32.to_le_bytes());
        // Offset 50: "Nikon\0" (6 bytes)
        tiff.extend_from_slice(b"Nikon\0");
        // Offset 56: ExifIFD count = 2 (ends at 56 + 2 + 24 + 4 = 86)
        tiff.extend_from_slice(&2u16.to_le_bytes());
        // ISO (0x8827), SHORT (3), count 1, value 400
        tiff.extend_from_slice(&0x8827u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&400u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        // ExposureTime (0x829A), RATIONAL (5), count 1, offset 86
        tiff.extend_from_slice(&0x829Au16.to_le_bytes());
        tiff.extend_from_slice(&5u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&86u32.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());
        // Offset 86: 1/250 s
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&250u32.to_le_bytes());

        let parsed = parse_tiff_exif(&tiff).expect("expected valid EXIF parse");
        assert_eq!(parsed.make.as_deref(), Some("Nikon"));
        assert_eq!(parsed.model.as_deref(), Some("Z8"));
        assert_eq!(parsed.iso, Some(400));
        assert_eq!(parsed.exposure.as_deref(), Some("1/250 s"));
    }
}
