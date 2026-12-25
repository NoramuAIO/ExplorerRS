//! Bilingual (Turkish and English) ambiguous filename detection heuristics.

const AMBIGUOUS_PREFIXES: &[&str] = &[
    "img_",
    "img-",
    "dsc_",
    "dscn",
    "dcim",
    "pxl_",
    "mvimg_",
    "vid_",
    "mov_",
    "photo_",
    "pic_",
    "whatsapp image",
    "whatsapp video",
    "whatsapp audio",
    "whatsapp document",
    "screenshot",
    "screen shot",
    "ekran goruntusu",
    "ekran alintisi",
    "scan_",
    "scan-",
    "tarama_",
    "tarama-",
    "camscanner",
];

const GENERIC_EXACT_STEMS: &[&str] = &[
    "untitled",
    "new document",
    "new text document",
    "document",
    "doc",
    "file",
    "note",
    "notes",
    "temp",
    "tmp",
    "test",
    "draft",
    "copy",
    "download",
    "attachment",
    "export",
    "scan",
    "image",
    "photo",
    "yeni metin belgesi",
    "yeni belge",
    "yeni klasor",
    "belge",
    "adsiz",
    "isimsiz",
    "dosya",
    "not",
    "notlar",
    "taslak",
    "kopya",
    "indirilen",
    "ek",
    "tarama",
    "resim",
    "fotograf",
    "goruntu",
];

/// Returns `true` if `name` is generic, camera-generated, hash-like, or otherwise ambiguous
/// enough to warrant bounded Pass-2 content inspection.
#[must_use]
pub fn is_ambiguous_filename(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }

    let raw_stem = match trimmed.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => trimmed,
    };

    let normalized = fold_turkish_lower(raw_stem.trim());
    if normalized.is_empty() {
        return true;
    }

    if AMBIGUOUS_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return true;
    }

    if is_hex_hash_or_uuid(&normalized) {
        return true;
    }

    let stripped = strip_trailing_counters(&normalized);
    if stripped.is_empty() {
        return true;
    }

    GENERIC_EXACT_STEMS.contains(&stripped)
}

fn is_hex_hash_or_uuid(stem: &str) -> bool {
    let mut hex_count = 0usize;
    for b in stem.bytes() {
        if b.is_ascii_hexdigit() {
            hex_count += 1;
        } else if b != b'-' && b != b'_' {
            return false;
        }
    }
    hex_count >= 8
}

fn strip_trailing_counters(stem: &str) -> &str {
    let mut s = stem.trim();
    loop {
        let trimmed = s.trim_end_matches(|c: char| {
            c.is_ascii_digit() || c == ' ' || c == '_' || c == '-' || c == '(' || c == ')'
        });
        if trimmed.len() == s.len() {
            return s;
        }
        s = trimmed;
    }
}

fn fold_turkish_lower(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            'Ş' | 'ş' => out.push('s'),
            'Ğ' | 'ğ' => out.push('g'),
            'İ' | 'I' | 'ı' => out.push('i'),
            'Ö' | 'ö' => out.push('o'),
            'Ü' | 'ü' => out.push('u'),
            'Ç' | 'ç' => out.push('c'),
            c if c.is_ascii() => out.push(c.to_ascii_lowercase()),
            c => {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("IMG_4021.jpg", true)]
    #[case("WhatsApp Image 2026-01-01.jpeg", true)]
    #[case("scan_001.pdf", true)]
    #[case("Yeni Metin Belgesi.txt", true)]
    #[case("Belge1.docx", true)]
    #[case("Untitled.md", true)]
    #[case("a1b2c3d4e5f6a7b8.pdf", true)]
    #[case("2026_Mart_Kira_Faturasi.pdf", false)]
    #[case("Cargo.toml", false)]
    fn detects_turkish_and_english_generic_filenames(#[case] name: &str, #[case] expected: bool) {
        assert_eq!(is_ambiguous_filename(name), expected, "name={name}");
    }
}
