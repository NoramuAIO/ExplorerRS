//! Bounded Pass-2 content extraction (<= 4,096 bytes read, <= 300-char normalized summary).

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use compact_str::CompactString;
use explorer_fs::EntryFlags;

use crate::guard::is_secret_file;

const MAX_READ_BYTES: u64 = 4096;
const MAX_ZIP_XML_BYTES: u64 = 8192;
const MAX_PDF_BYTES: u64 = 20 * 1024 * 1024;
const MAX_SUMMARY_CHARS: usize = 300;

const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "markdown", "log", "csv", "tsv", "json", "toml", "yaml", "yml", "xml", "html",
    "htm", "ini", "cfg", "conf",
];

const OOXML_EXTENSIONS: &[&str] = &["docx", "xlsx", "pptx"];

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "tiff", "tif", "heic", "heif", "webp", "png"];

/// Extracts a bounded, normalized summary (<= 300 chars) from `path` for Pass-2 AI
/// classification, skipping cloud placeholders and secret files without opening them.
#[must_use]
pub fn extract_bounded_summary(path: &Path, flags: EntryFlags) -> Option<CompactString> {
    if flags.is_cloud_placeholder() || flags.is_dir() || is_secret_file(path) {
        return None;
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)?;

    if TEXT_EXTENSIONS.contains(&ext.as_str()) {
        extract_plain_text(path)
    } else if OOXML_EXTENSIONS.contains(&ext.as_str()) {
        extract_ooxml_core(path)
    } else if ext == "pdf" {
        extract_pdf_summary(path)
    } else if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        extract_exif_summary(path)
    } else {
        None
    }
}

fn extract_plain_text(path: &Path) -> Option<CompactString> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(usize::try_from(MAX_READ_BYTES).unwrap_or(4096));
    file.take(MAX_READ_BYTES).read_to_end(&mut buf).ok()?;
    if buf.contains(&0) {
        return None;
    }
    let text = String::from_utf8_lossy(&buf);
    normalize_and_cap(&text)
}

fn extract_ooxml_core(path: &Path) -> Option<CompactString> {
    let file = File::open(path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let entry = archive.by_name("docProps/core.xml").ok()?;
    let mut xml_bytes = Vec::with_capacity(usize::try_from(MAX_ZIP_XML_BYTES).unwrap_or(8192));
    entry
        .take(MAX_ZIP_XML_BYTES)
        .read_to_end(&mut xml_bytes)
        .ok()?;
    let xml = String::from_utf8_lossy(&xml_bytes);

    let mut parts = Vec::new();
    for tag in [
        "dc:title",
        "dc:subject",
        "dc:description",
        "cp:keywords",
        "dc:creator",
    ] {
        if let Some(val) = extract_xml_tag(&xml, tag) {
            parts.push(val);
        }
    }

    if parts.is_empty() {
        return None;
    }
    normalize_and_cap(&parts.join(" | "))
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let start_idx = xml.find(&open)?;
    let after_open = &xml[start_idx + open.len()..];
    let gt_idx = after_open.find('>')?;
    let content_start = &after_open[gt_idx + 1..];
    let close = format!("</{tag}>");
    let end_idx = content_start.find(&close)?;
    let inner = content_start[..end_idx].trim();
    if inner.is_empty() { None } else { Some(inner) }
}

fn extract_pdf_summary(path: &Path) -> Option<CompactString> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_PDF_BYTES {
        return None;
    }

    let doc = lopdf::Document::load(path).ok()?;
    if doc.is_encrypted() {
        return None;
    }

    let mut parts = Vec::new();
    if let Ok(info_ref) = doc
        .trailer
        .get(b"Info")
        .and_then(lopdf::Object::as_reference)
        && let Ok(lopdf::Object::Dictionary(dict)) = doc.get_object(info_ref)
    {
        for key in [b"Title".as_slice(), b"Subject", b"Author", b"Keywords"] {
            if let Ok(obj) = dict.get(key)
                && let Ok(bytes) = obj.as_str()
            {
                let s = String::from_utf8_lossy(bytes);
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
        }
    }

    if let Ok(page_text) = doc.extract_text(&[1]) {
        let trimmed = page_text.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }

    if parts.is_empty() {
        return None;
    }
    normalize_and_cap(&parts.join(" | "))
}

fn extract_exif_summary(path: &Path) -> Option<CompactString> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let exif = exif::Reader::new().read_from_container(&mut reader).ok()?;

    let mut parts = Vec::new();
    if let Some(field) = exif.get_field(exif::Tag::Model, exif::In::PRIMARY) {
        parts.push(format!(
            "Model: {}",
            field.display_value().to_string().trim_matches('"')
        ));
    }
    if let Some(field) = exif.get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY) {
        parts.push(format!(
            "Date: {}",
            field.display_value().to_string().trim_matches('"')
        ));
    }
    let width = exif
        .get_field(exif::Tag::PixelXDimension, exif::In::PRIMARY)
        .or_else(|| exif.get_field(exif::Tag::ImageWidth, exif::In::PRIMARY));
    let height = exif
        .get_field(exif::Tag::PixelYDimension, exif::In::PRIMARY)
        .or_else(|| exif.get_field(exif::Tag::ImageLength, exif::In::PRIMARY));
    if let (Some(w), Some(h)) = (width, height) {
        parts.push(format!("{}x{}", w.display_value(), h.display_value()));
    }

    if parts.is_empty() {
        return None;
    }
    normalize_and_cap(&parts.join(" | "))
}

fn normalize_and_cap(raw: &str) -> Option<CompactString> {
    let mut out = CompactString::default();
    let mut count = 0usize;
    let mut prev_space = true;

    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_space && count < MAX_SUMMARY_CHARS {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
        } else {
            if count >= MAX_SUMMARY_CHARS {
                break;
            }
            out.push(ch);
            count += 1;
            prev_space = false;
        }
    }

    while out.ends_with(' ') {
        out.pop();
    }

    if out.is_empty() { None } else { Some(out) }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use std::io::Write;

    use tempfile::tempdir;
    use zip::write::SimpleFileOptions;

    use super::*;

    #[test]
    fn skips_cloud_placeholders_and_secret_files_without_reading() {
        let dir = tempdir().expect("tempdir");

        let cloud_path = dir.path().join("cloud_doc.txt");
        std::fs::write(&cloud_path, "This should never be read").expect("write cloud file");
        assert_eq!(
            extract_bounded_summary(&cloud_path, EntryFlags::CLOUD_PLACEHOLDER),
            None
        );

        let env_path = dir.path().join(".env");
        std::fs::write(&env_path, "OPENAI_API_KEY=sk-secret").expect("write .env");
        assert_eq!(extract_bounded_summary(&env_path, EntryFlags::EMPTY), None);

        let sifre_path = dir.path().join("sifreler.txt");
        std::fs::write(&sifre_path, "pin=1234").expect("write sifreler.txt");
        assert_eq!(
            extract_bounded_summary(&sifre_path, EntryFlags::EMPTY),
            None
        );
    }

    #[test]
    fn caps_plain_text_docx_and_exif_summaries_at_300_chars() {
        let dir = tempdir().expect("tempdir");

        // 1. Plain text > 4,096 bytes and > 300 chars
        let txt_path = dir.path().join("long_note.txt");
        let long_text = "Merhaba dunya! ".repeat(400);
        std::fs::write(&txt_path, &long_text).expect("write long_note.txt");
        let txt_summary =
            extract_bounded_summary(&txt_path, EntryFlags::EMPTY).expect("txt summary");
        assert!(!txt_summary.is_empty());
        assert!(txt_summary.chars().count() <= 300);

        // 2. DOCX with docProps/core.xml
        let docx_path = dir.path().join("Belge1.docx");
        {
            let file = std::fs::File::create(&docx_path).expect("create docx");
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("docProps/core.xml", SimpleFileOptions::default())
                .expect("start core.xml");
            let long_title = "Kira Sozlesmesi ".repeat(30);
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/">
  <dc:title>{long_title}</dc:title>
  <dc:subject>2026 Konut</dc:subject>
  <dc:description>Istanbul kira sozlesmesi metni</dc:description>
</cp:coreProperties>"#
            );
            zip.write_all(xml.as_bytes()).expect("write core.xml");
            zip.finish().expect("finish zip");
        }
        let docx_summary =
            extract_bounded_summary(&docx_path, EntryFlags::EMPTY).expect("docx summary");
        assert!(docx_summary.contains("Kira Sozlesmesi"));
        assert!(docx_summary.chars().count() <= 300);

        // 3. Minimal JPEG with EXIF IFD0 Model + DateTimeOriginal
        let jpg_path = dir.path().join("IMG_4021.jpg");
        let jpeg_bytes = build_minimal_exif_jpeg("2026:03:15 14:30:00", "Pixel 9 Pro");
        std::fs::write(&jpg_path, jpeg_bytes).expect("write jpg");
        let exif_summary =
            extract_bounded_summary(&jpg_path, EntryFlags::EMPTY).expect("exif summary");
        assert!(exif_summary.contains("Pixel 9 Pro"));
        assert!(exif_summary.contains("2026-03-15 14:30:00"));
        assert!(exif_summary.chars().count() <= 300);
    }

    fn build_minimal_exif_jpeg(datetime_orig: &str, model: &str) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());

        let mut model_bytes = model.as_bytes().to_vec();
        model_bytes.push(0);
        let mut dt_bytes = datetime_orig.as_bytes().to_vec();
        dt_bytes.push(0);

        let ifd0_count: u16 = 2;
        let model_offset: u32 = 38;
        let exif_ifd_offset: u32 = model_offset + u32::try_from(model_bytes.len()).expect("len");
        let dt_offset: u32 = exif_ifd_offset + 18;

        tiff.extend_from_slice(&ifd0_count.to_le_bytes());
        tiff.extend_from_slice(&0x0110u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&u32::try_from(model_bytes.len()).expect("len").to_le_bytes());
        tiff.extend_from_slice(&model_offset.to_le_bytes());
        tiff.extend_from_slice(&0x8769u16.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&exif_ifd_offset.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());

        tiff.extend_from_slice(&model_bytes);

        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x9003u16.to_le_bytes());
        tiff.extend_from_slice(&2u16.to_le_bytes());
        tiff.extend_from_slice(&u32::try_from(dt_bytes.len()).expect("len").to_le_bytes());
        tiff.extend_from_slice(&dt_offset.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());

        tiff.extend_from_slice(&dt_bytes);

        let app1_len = u16::try_from(2 + 6 + tiff.len()).expect("app1 len");
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&app1_len.to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }
}
