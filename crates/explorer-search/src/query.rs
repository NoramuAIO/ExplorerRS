//! Structured search query parser and Turkish-safe filter matcher.

use compact_str::CompactString;
use explorer_fs::{EntryFlags, ExtInterner, FileEntry};

const DAY_NS: i64 = 86_400 * 1_000_000_000;
const COMBINING_DOT_ABOVE: char = '\u{0307}';

const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "svg", "ico", "tif", "tiff", "avif", "heic",
];
const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "webm", "wmv", "flv", "m4v", "mpeg", "mpg",
];
const AUDIO_EXTS: &[&str] = &["mp3", "wav", "flac", "aac", "ogg", "m4a", "wma", "opus"];
const DOC_EXTS: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "rtf", "csv", "odt", "ods",
    "odp", "epub",
];
const CODE_EXTS: &[&str] = &[
    "rs", "py", "js", "ts", "tsx", "jsx", "c", "cpp", "h", "hpp", "go", "java", "cs", "json",
    "toml", "yaml", "yml", "html", "css", "scss", "sql", "sh", "ps1", "xml",
];
const ARCHIVE_EXTS: &[&str] = &[
    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst", "cab", "iso",
];

/// High-level file category filter used by `kind:<category>` queries.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// Raster or vector image files.
    Image,
    /// Video files.
    Video,
    /// Audio files.
    Audio,
    /// Document and office files.
    Doc,
    /// Source code and configuration files.
    Code,
    /// Compressed archive files.
    Archive,
    /// Directory entries.
    Folder,
}

impl FileKind {
    fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("image")
            || raw.eq_ignore_ascii_case("img")
            || raw.eq_ignore_ascii_case("images")
        {
            Some(Self::Image)
        } else if raw.eq_ignore_ascii_case("video") || raw.eq_ignore_ascii_case("videos") {
            Some(Self::Video)
        } else if raw.eq_ignore_ascii_case("audio") {
            Some(Self::Audio)
        } else if raw.eq_ignore_ascii_case("doc")
            || raw.eq_ignore_ascii_case("docs")
            || raw.eq_ignore_ascii_case("document")
            || raw.eq_ignore_ascii_case("documents")
        {
            Some(Self::Doc)
        } else if raw.eq_ignore_ascii_case("code") {
            Some(Self::Code)
        } else if raw.eq_ignore_ascii_case("archive") || raw.eq_ignore_ascii_case("archives") {
            Some(Self::Archive)
        } else if raw.eq_ignore_ascii_case("folder")
            || raw.eq_ignore_ascii_case("folders")
            || raw.eq_ignore_ascii_case("dir")
            || raw.eq_ignore_ascii_case("directory")
        {
            Some(Self::Folder)
        } else {
            None
        }
    }

    /// Returns the static list of lowercase file extensions associated with this category.
    #[must_use]
    pub const fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Image => IMAGE_EXTS,
            Self::Video => VIDEO_EXTS,
            Self::Audio => AUDIO_EXTS,
            Self::Doc => DOC_EXTS,
            Self::Code => CODE_EXTS,
            Self::Archive => ARCHIVE_EXTS,
            Self::Folder => &[],
        }
    }
}

/// Structured representation of a user search query.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedQuery {
    /// Remaining free-text search terms (including any malformed filter tokens).
    pub raw_text: CompactString,
    /// Turkish-safe case-folded form of `raw_text`.
    pub folded_text: CompactString,
    /// Normalized lowercase extensions requested via `ext:`.
    pub extensions: Vec<CompactString>,
    /// Inclusive minimum file size in bytes requested via `size:>`.
    pub min_size: Option<u64>,
    /// Inclusive maximum file size in bytes requested via `size:<`.
    pub max_size: Option<u64>,
    /// Inclusive minimum modification timestamp in Unix nanoseconds via `modified:`.
    pub modified_after_ns: Option<i64>,
    /// Optional file category filter requested via `kind:`.
    pub kind: Option<FileKind>,
}

/// Parses a search query string into structured filters and free text.
///
/// Recognized filter tokens (`ext:`, `size:`, `modified:`, `kind:`) are extracted into
/// structured fields. Any malformed filter token is preserved as literal free text in
/// `raw_text` and `folded_text`.
#[must_use]
pub fn parse_query(input: &str, now_ns: i64) -> ParsedQuery {
    let mut query = ParsedQuery::default();

    for token in input.split_whitespace() {
        if let Some(rest) = strip_prefix_ignore_ascii_case(token, "ext:")
            && let Some(exts) = parse_ext_filter(rest)
        {
            for ext in exts {
                if !query.extensions.contains(&ext) {
                    query.extensions.push(ext);
                }
            }
            continue;
        }

        if let Some(rest) = strip_prefix_ignore_ascii_case(token, "size:")
            && let Some((op, bytes)) = parse_size_filter(rest)
        {
            match op {
                SizeOp::Min => query.min_size = Some(bytes),
                SizeOp::Max => query.max_size = Some(bytes),
            }
            continue;
        }

        if let Some(rest) = strip_prefix_ignore_ascii_case(token, "modified:")
            && let Some(after_ns) = parse_modified_filter(rest, now_ns)
        {
            query.modified_after_ns = Some(after_ns);
            continue;
        }

        if let Some(rest) = strip_prefix_ignore_ascii_case(token, "kind:")
            && let Some(kind) = FileKind::parse(rest)
        {
            query.kind = Some(kind);
            continue;
        }

        if !query.raw_text.is_empty() {
            query.raw_text.push(' ');
        }
        query.raw_text.push_str(token);
    }

    query.folded_text = fold_search_text(&query.raw_text);
    query
}

/// Case-folds text with Turkish `İ`/`i` and `I`/`ı` tolerant normalization.
///
/// Maps `İ` (`U+0130`), `I`, and `ı` (`U+0131`) to `'i'` and strips combining dot-above
/// (`U+0307`) so Turkish dotted and dotless `i` variants match consistently regardless of
/// keyboard layout or locale.
#[must_use]
pub fn fold_search_text(input: &str) -> CompactString {
    if input.is_empty() {
        return CompactString::const_new("");
    }
    if input.is_ascii() {
        let mut out = CompactString::with_capacity(input.len());
        for byte in input.bytes() {
            out.push(char::from(byte.to_ascii_lowercase()));
        }
        return out;
    }

    let mut out = CompactString::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            'İ' | 'I' | 'ı' => out.push('i'),
            COMBINING_DOT_ABOVE => {}
            _ if ch.is_ascii() => out.push(ch.to_ascii_lowercase()),
            _ => {
                for lower in ch.to_lowercase() {
                    if lower != COMBINING_DOT_ABOVE {
                        out.push(lower);
                    }
                }
            }
        }
    }
    out
}

/// Returns `true` if `entry` satisfies all structured filters in `query`.
#[must_use]
pub fn matches_filters(entry: &FileEntry, interner: &ExtInterner, query: &ParsedQuery) -> bool {
    if let Some(kind) = query.kind {
        if kind == FileKind::Folder {
            if !entry.flags.is_dir() {
                return false;
            }
        } else {
            if entry.flags.is_dir() {
                return false;
            }
            let Some(ext) = interner.resolve(entry.ext_id) else {
                return false;
            };
            if !kind.extensions().contains(&ext.as_str()) {
                return false;
            }
        }
    }

    if !query.extensions.is_empty() {
        if entry.flags.is_dir() {
            return false;
        }
        let Some(ext) = interner.resolve(entry.ext_id) else {
            return false;
        };
        if !query.extensions.iter().any(|wanted| wanted == ext.as_str()) {
            return false;
        }
    }

    if let Some(min_size) = query.min_size
        && entry.size < min_size
    {
        return false;
    }

    if let Some(max_size) = query.max_size
        && entry.size > max_size
    {
        return false;
    }

    if let Some(modified_after_ns) = query.modified_after_ns
        && entry.modified_ns < modified_after_ns
    {
        return false;
    }

    true
}

/// Lock-free filter matcher used by the parallel Win32 scanner without querying [`ExtInterner`].
#[must_use]
pub(crate) fn matches_filters_fast(
    folded_name: &str,
    flags: EntryFlags,
    size: u64,
    modified_ns: i64,
    query: &ParsedQuery,
) -> bool {
    let ext_opt = if flags.is_dir() {
        None
    } else {
        folded_name
            .rfind('.')
            .filter(|&dot| dot > 0)
            .map(|dot| &folded_name[dot + 1..])
            .filter(|ext| !ext.is_empty())
    };

    if let Some(kind) = query.kind {
        if kind == FileKind::Folder {
            if !flags.is_dir() {
                return false;
            }
        } else {
            if flags.is_dir() {
                return false;
            }
            let Some(ext) = ext_opt else {
                return false;
            };
            if !kind.extensions().contains(&ext) {
                return false;
            }
        }
    }

    if !query.extensions.is_empty() {
        if flags.is_dir() {
            return false;
        }
        let Some(ext) = ext_opt else {
            return false;
        };
        if !query.extensions.iter().any(|wanted| wanted == ext) {
            return false;
        }
    }

    if let Some(min_size) = query.min_size
        && size < min_size
    {
        return false;
    }

    if let Some(max_size) = query.max_size
        && size > max_size
    {
        return false;
    }

    if let Some(modified_after_ns) = query.modified_after_ns
        && modified_ns < modified_after_ns
    {
        return false;
    }

    true
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum SizeOp {
    Min,
    Max,
}

fn strip_prefix_ignore_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &input[prefix.len()..])
}

fn parse_ext_filter(rest: &str) -> Option<Vec<CompactString>> {
    let mut exts = Vec::new();
    for part in rest.split(',') {
        let trimmed = part.trim_start_matches('.');
        if trimmed.is_empty() {
            continue;
        }
        let normalized = fold_extension(trimmed);
        if !normalized.is_empty() && !exts.contains(&normalized) {
            exts.push(normalized);
        }
    }
    (!exts.is_empty()).then_some(exts)
}

fn fold_extension(ext: &str) -> CompactString {
    if ext.is_ascii() {
        let mut buf = CompactString::with_capacity(ext.len());
        for byte in ext.bytes() {
            buf.push(char::from(byte.to_ascii_lowercase()));
        }
        buf
    } else {
        ext.to_lowercase().into()
    }
}

fn parse_size_filter(rest: &str) -> Option<(SizeOp, u64)> {
    let (op, raw_val) = if let Some(val) = rest.strip_prefix(">=") {
        (SizeOp::Min, val)
    } else if let Some(val) = rest.strip_prefix("<=") {
        (SizeOp::Max, val)
    } else if let Some(val) = rest.strip_prefix('>') {
        (SizeOp::Min, val)
    } else {
        let val = rest.strip_prefix('<')?;
        (SizeOp::Max, val)
    };

    if !raw_val.is_ascii() || raw_val.is_empty() {
        return None;
    }

    let (digits, mult) = if raw_val.len() >= 2 {
        let (prefix, suffix) = raw_val.split_at(raw_val.len() - 2);
        if suffix.eq_ignore_ascii_case("gb") {
            (prefix, 1024_u64 * 1024 * 1024)
        } else if suffix.eq_ignore_ascii_case("mb") {
            (prefix, 1024_u64 * 1024)
        } else if suffix.eq_ignore_ascii_case("kb") {
            (prefix, 1024_u64)
        } else if raw_val.ends_with(['b', 'B']) {
            (&raw_val[..raw_val.len() - 1], 1_u64)
        } else {
            (raw_val, 1_u64)
        }
    } else if raw_val.ends_with(['b', 'B']) {
        (&raw_val[..raw_val.len() - 1], 1_u64)
    } else {
        (raw_val, 1_u64)
    };

    let num: u64 = digits.parse().ok()?;
    let bytes = num.checked_mul(mult)?;
    Some((op, bytes))
}

fn parse_modified_filter(rest: &str, now_ns: i64) -> Option<i64> {
    if rest.eq_ignore_ascii_case("today") {
        return Some(now_ns.saturating_sub(DAY_NS));
    }
    if rest.eq_ignore_ascii_case("week") {
        return Some(now_ns.saturating_sub(7 * DAY_NS));
    }
    if rest.eq_ignore_ascii_case("month") {
        return Some(now_ns.saturating_sub(30 * DAY_NS));
    }
    if rest.len() == 4
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(year) = rest.parse::<i64>()
        && (1970..=9999).contains(&year)
    {
        return days_from_civil(year, 1, 1).checked_mul(DAY_NS);
    }
    None
}

const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use explorer_fs::{EntryFlags, ExtId, ExtInterner, FileEntry};

    use super::{DAY_NS, FileKind, fold_search_text, matches_filters, parse_query};

    fn make_entry(
        name: &str,
        ext_id: ExtId,
        size: u64,
        modified_ns: i64,
        flags: EntryFlags,
    ) -> FileEntry {
        FileEntry {
            name: name.into(),
            name_fold: fold_search_text(name),
            ext_id,
            size,
            modified_ns,
            created_ns: modified_ns,
            flags,
        }
    }

    #[test]
    fn parses_ext_size_modified_and_kind_filters_with_free_text() {
        let now_ns = 1_700_000_000 * 1_000_000_000;
        let query = parse_query(
            "fatura ext:pdf,docx size:>10mb modified:today kind:doc",
            now_ns,
        );

        assert_eq!(query.raw_text.as_str(), "fatura");
        assert_eq!(query.folded_text.as_str(), "fatura");
        assert_eq!(query.extensions, vec!["pdf", "docx"]);
        assert_eq!(query.min_size, Some(10 * 1024 * 1024));
        assert_eq!(query.max_size, None);
        assert_eq!(query.modified_after_ns, Some(now_ns - DAY_NS));
        assert_eq!(query.kind, Some(FileKind::Doc));
    }

    #[test]
    fn treats_malformed_filter_tokens_as_literal_text() {
        let query = parse_query("size:>notanumber ext: report", 1_700_000_000_000_000_000);

        assert!(query.raw_text.contains("report"));
        assert!(query.raw_text.contains("size:>notanumber"));
        assert!(query.raw_text.contains("ext:"));
        assert_eq!(query.extensions, Vec::<compact_str::CompactString>::new());
        assert_eq!(query.min_size, None);
        assert_eq!(query.max_size, None);
        assert_eq!(query.modified_after_ns, None);
        assert_eq!(query.kind, None);
    }

    #[test]
    fn folds_turkish_dotted_and_dotless_i_consistently() {
        let indirilenler = fold_search_text("İndirilenler");
        let indir = fold_search_text("indir");
        assert!(indirilenler.contains(indir.as_str()));

        let sifreler = fold_search_text("Şifreler");
        assert!(sifreler.contains("şifre"));

        assert_eq!(fold_search_text("IŞIK"), fold_search_text("ışık"));
    }

    #[test]
    fn matches_filters_checks_extension_size_and_folder_kind() {
        let interner = ExtInterner::new();
        let pdf_id = interner.intern("pdf");
        let png_id = interner.intern("png");
        let now_ns = 1_700_000_000 * 1_000_000_000;

        let pdf_entry = make_entry(
            "Fatura.pdf",
            pdf_id,
            12 * 1024 * 1024,
            now_ns,
            EntryFlags::EMPTY,
        );
        let small_pdf = make_entry("Not.pdf", pdf_id, 512, now_ns, EntryFlags::EMPTY);
        let png_entry = make_entry(
            "Resim.png",
            png_id,
            12 * 1024 * 1024,
            now_ns,
            EntryFlags::EMPTY,
        );
        let folder_entry = make_entry("Klasor", ExtId::NONE, 0, now_ns, EntryFlags::DIR);

        let doc_query = parse_query("ext:pdf size:>10mb kind:doc", now_ns);
        assert!(matches_filters(&pdf_entry, &interner, &doc_query));
        assert!(!matches_filters(&small_pdf, &interner, &doc_query));
        assert!(!matches_filters(&png_entry, &interner, &doc_query));
        assert!(!matches_filters(&folder_entry, &interner, &doc_query));

        let folder_query = parse_query("kind:folder", now_ns);
        assert!(matches_filters(&folder_entry, &interner, &folder_query));
        assert!(!matches_filters(&pdf_entry, &interner, &folder_query));
    }

    #[test]
    fn parses_week_month_year_and_case_insensitive_size_suffixes() {
        let now_ns = 1_700_000_000 * 1_000_000_000;
        let week = parse_query("modified:week size:<512KB", now_ns);
        assert_eq!(week.modified_after_ns, Some(now_ns - 7 * DAY_NS));
        assert_eq!(week.max_size, Some(512 * 1024));

        let month = parse_query("modified:MONTH size:>=2Gb", now_ns);
        assert_eq!(month.modified_after_ns, Some(now_ns - 30 * DAY_NS));
        assert_eq!(month.min_size, Some(2 * 1024 * 1024 * 1024));

        let year = parse_query("modified:1970", now_ns);
        assert_eq!(year.modified_after_ns, Some(0));
    }
}
