//! Zero-allocation natural numeric string comparison and directory entry sorting.

use std::cmp::Ordering;
use std::collections::HashMap;

use compact_str::CompactString;
use explorer_fs::{ExtId, ExtInterner, FileEntry};
use serde::{Deserialize, Serialize};

/// Column by which directory entries are sorted.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortColumn {
    /// Natural numeric order on case-folded filenames (`file2` before `file10`).
    #[default]
    Name,
    /// Last modification timestamp (`FileEntry::modified_ns`).
    Modified,
    /// Interned file extension / entry kind resolved via [`ExtInterner`].
    Kind,
    /// File size in bytes (`FileEntry::size`).
    Size,
}

/// Ordering direction applied to a [`SortColumn`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    /// Ascending order (A-to-Z, oldest-to-newest, smallest-to-largest).
    #[default]
    Ascending,
    /// Descending order (Z-to-A, newest-to-oldest, largest-to-smallest).
    Descending,
}

/// Compares two strings in zero-allocation natural numeric order.
///
/// Contiguous ASCII digit runs (`'0'..='9'`) are compared by numeric magnitude without integer
/// parsing — stripping leading zeros, comparing remaining digit lengths, then comparing bytes
/// lexicographically — so arbitrarily long digit sequences never overflow `u64` or `u128`.
///
/// Strings with identical non-digit text and numerically equivalent digit runs are tie-broken
/// deterministically by leading-zero count (fewer leading zeros first, e.g., `"file2"` <
/// `"file02"`), guaranteeing a strict total order suitable for [`slice::sort_by`].
///
/// # Examples
///
/// ```
/// use std::cmp::Ordering;
/// use explorer_core::compare_natural;
///
/// assert_eq!(compare_natural("file2.txt", "file10.txt"), Ordering::Less);
/// assert_eq!(compare_natural("file2.txt", "file02.txt"), Ordering::Less);
/// ```
#[must_use]
pub fn compare_natural(a: &str, b: &str) -> Ordering {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let mut ia = 0;
    let mut ib = 0;
    let mut leading_zero_tie = Ordering::Equal;

    while ia < a_bytes.len() && ib < b_bytes.len() {
        let ba = a_bytes[ia];
        let bb = b_bytes[ib];

        if ba.is_ascii_digit() && bb.is_ascii_digit() {
            let ea = digit_run_end(a_bytes, ia);
            let eb = digit_run_end(b_bytes, ib);
            let a_run = &a_bytes[ia..ea];
            let b_run = &b_bytes[ib..eb];
            let a_trimmed = strip_leading_zeros(a_run);
            let b_trimmed = strip_leading_zeros(b_run);

            let num_ord = a_trimmed
                .len()
                .cmp(&b_trimmed.len())
                .then_with(|| a_trimmed.cmp(b_trimmed));
            if num_ord != Ordering::Equal {
                return num_ord;
            }

            if leading_zero_tie == Ordering::Equal {
                let a_zeros = a_run.len() - a_trimmed.len();
                let b_zeros = b_run.len() - b_trimmed.len();
                leading_zero_tie = a_zeros.cmp(&b_zeros);
            }

            ia = ea;
            ib = eb;
        } else if ba != bb {
            return ba.cmp(&bb);
        } else {
            ia += 1;
            ib += 1;
        }
    }

    (a_bytes.len() - ia)
        .cmp(&(b_bytes.len() - ib))
        .then(leading_zero_tie)
}

/// Sorts directory `entries` in place according to `column`, `direction`, and `folders_first`.
///
/// - When `folders_first` is `true`, directories always precede files regardless of `direction`.
/// - Ties in [`SortColumn::Modified`], [`SortColumn::Kind`], and [`SortColumn::Size`] are broken
///   by ascending natural filename order (`compare_natural(&a.name_fold, &b.name_fold)`).
/// - [`SortColumn::Kind`] resolves unique [`ExtId`]s from `interner` once before sorting so large
///   directories avoid repeated lock acquisitions inside the sort comparator.
pub fn sort_entries(
    entries: &mut [FileEntry],
    column: SortColumn,
    direction: SortDirection,
    folders_first: bool,
    interner: &ExtInterner,
) {
    sort_entries_by_key(entries, |e| e, column, direction, folders_first, interner);
}

/// Sorts arbitrary `items` in place by extracting a [`FileEntry`] reference via `get_entry` (for
/// example sorting `(FileEntry, String)` pairs for virtual Shell namespaces so per-row parsing
/// names stay aligned with duplicate display names).
pub fn sort_entries_by_key<T>(
    items: &mut [T],
    get_entry: impl Fn(&T) -> &FileEntry,
    column: SortColumn,
    direction: SortDirection,
    folders_first: bool,
    interner: &ExtInterner,
) {
    if items.len() <= 1 {
        return;
    }

    let ext_cache = if column == SortColumn::Kind {
        let mut cache = HashMap::new();
        for item in items.iter() {
            let entry = get_entry(item);
            if entry.flags.is_dir() || entry.ext_id == ExtId::NONE {
                continue;
            }
            cache.entry(entry.ext_id).or_insert_with(|| {
                interner
                    .resolve(entry.ext_id)
                    .map_or_else(CompactString::default, |ext| {
                        CompactString::new(ext.to_lowercase())
                    })
            });
        }
        cache
    } else {
        HashMap::new()
    };

    items.sort_by(|lhs, rhs| {
        let a = get_entry(lhs);
        let b = get_entry(rhs);
        if folders_first {
            let folder_ord = b.flags.is_dir().cmp(&a.flags.is_dir());
            if folder_ord != Ordering::Equal {
                return folder_ord;
            }
        }

        let primary = match column {
            SortColumn::Name => compare_name_entries(a, b),
            SortColumn::Modified => a.modified_ns.cmp(&b.modified_ns),
            SortColumn::Size => a.size.cmp(&b.size),
            SortColumn::Kind => compare_kind_entries(a, b, &ext_cache),
        };

        let directed = apply_direction(primary, direction);
        if directed != Ordering::Equal {
            return directed;
        }

        if column == SortColumn::Name {
            Ordering::Equal
        } else {
            compare_name_entries(a, b)
        }
    });
}

fn compare_name_entries(a: &FileEntry, b: &FileEntry) -> Ordering {
    compare_natural(&a.name_fold, &b.name_fold).then_with(|| a.name.cmp(&b.name))
}

fn compare_kind_entries(
    a: &FileEntry,
    b: &FileEntry,
    ext_cache: &HashMap<ExtId, CompactString>,
) -> Ordering {
    let dir_ord = b.flags.is_dir().cmp(&a.flags.is_dir());
    if dir_ord != Ordering::Equal || a.flags.is_dir() {
        return dir_ord;
    }
    if a.ext_id == b.ext_id {
        return Ordering::Equal;
    }

    let ext_a = ext_cache.get(&a.ext_id).map_or("", CompactString::as_str);
    let ext_b = ext_cache.get(&b.ext_id).map_or("", CompactString::as_str);
    ext_a.cmp(ext_b)
}

const fn apply_direction(ord: Ordering, direction: SortDirection) -> Ordering {
    match direction {
        SortDirection::Ascending => ord,
        SortDirection::Descending => ord.reverse(),
    }
}

fn digit_run_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    end
}

fn strip_leading_zeros(digits: &[u8]) -> &[u8] {
    let first_nonzero = digits
        .iter()
        .position(|&byte| byte != b'0')
        .unwrap_or(digits.len());
    &digits[first_nonzero..]
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use compact_str::CompactString;
    use explorer_fs::{EntryFlags, ExtId, ExtInterner, FileEntry};

    use super::{SortColumn, SortDirection, compare_natural, sort_entries};

    fn make_entry(
        name: &str,
        ext_id: ExtId,
        size: u64,
        modified_ns: i64,
        is_dir: bool,
    ) -> FileEntry {
        FileEntry {
            name: CompactString::new(name),
            name_fold: CompactString::new(name.to_lowercase()),
            ext_id,
            size,
            modified_ns,
            created_ns: modified_ns,
            flags: if is_dir {
                EntryFlags::DIR
            } else {
                EntryFlags::EMPTY
            },
        }
    }

    #[test]
    fn natural_order_places_file2_before_file10_and_keeps_folders_first() {
        let interner = ExtInterner::new();
        let txt = interner.intern("txt");

        let mut entries = vec![
            make_entry("file10.txt", txt, 100, 10, false),
            make_entry("file2.txt", txt, 200, 20, false),
            make_entry("file1.txt", txt, 300, 30, false),
            make_entry("folder10", ExtId::NONE, 0, 5, true),
            make_entry("folder2", ExtId::NONE, 0, 15, true),
        ];

        sort_entries(
            &mut entries,
            SortColumn::Name,
            SortDirection::Ascending,
            true,
            &interner,
        );
        let asc_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            asc_names,
            vec![
                "folder2",
                "folder10",
                "file1.txt",
                "file2.txt",
                "file10.txt"
            ]
        );

        // Descending still keeps folders first when `folders_first == true`.
        sort_entries(
            &mut entries,
            SortColumn::Name,
            SortDirection::Descending,
            true,
            &interner,
        );
        let desc_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            desc_names,
            vec![
                "folder10",
                "folder2",
                "file10.txt",
                "file2.txt",
                "file1.txt"
            ]
        );

        // With `folders_first == false`, folders and files interleave naturally.
        sort_entries(
            &mut entries,
            SortColumn::Name,
            SortDirection::Ascending,
            false,
            &interner,
        );
        let mixed_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            mixed_names,
            vec![
                "file1.txt",
                "file2.txt",
                "file10.txt",
                "folder2",
                "folder10"
            ]
        );
    }

    #[test]
    fn compare_natural_handles_huge_digit_runs_without_u64_overflow() {
        let a = "item_9999999999999999999999999999999999999999";
        let b = "item_10000000000000000000000000000000000000000";
        let c = "item_00009999999999999999999999999999999999999999";
        assert_eq!(compare_natural(a, b), Ordering::Less);
        assert_eq!(compare_natural(b, a), Ordering::Greater);
        assert_eq!(compare_natural(a, c), Ordering::Less);
        assert_eq!(compare_natural(c, b), Ordering::Less);
    }

    #[test]
    fn compare_natural_breaks_leading_zero_ties_and_is_strict_total_order() {
        let samples = [
            "",
            "0",
            "00",
            "01",
            "1",
            "01a",
            "1a",
            "01b",
            "1b",
            "2",
            "10",
            "a-1",
            "a0",
            "a_1",
            "file2",
            "file02",
            "file10",
            "file2a",
            "file02b",
            "dosya2",
            "dosya10",
            "öğrenci2",
            "öğrenci10",
        ];

        assert_eq!(compare_natural("file2", "file02"), Ordering::Less);
        assert_eq!(compare_natural("0", "00"), Ordering::Less);
        assert_eq!(compare_natural("file02a", "file2b"), Ordering::Less);

        for &x in &samples {
            assert_eq!(compare_natural(x, x), Ordering::Equal, "reflexivity: {x:?}");
            for &y in &samples {
                let xy = compare_natural(x, y);
                let yx = compare_natural(y, x);
                assert_eq!(xy, yx.reverse(), "antisymmetry: {x:?} vs {y:?}");
                for &z in &samples {
                    let yz = compare_natural(y, z);
                    let xz = compare_natural(x, z);
                    if xy != Ordering::Greater && yz != Ordering::Greater {
                        assert_ne!(
                            xz,
                            Ordering::Greater,
                            "transitivity failed for ({x:?}, {y:?}, {z:?})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn sort_entries_supports_kind_size_and_modified_with_natural_tie_breaker() {
        let interner = ExtInterner::new();
        let pdf = interner.intern("pdf");
        let docx = interner.intern("docx");
        let txt = interner.intern("txt");

        let mut entries = vec![
            make_entry("doc10.pdf", pdf, 500, 100, false),
            make_entry("doc2.pdf", pdf, 500, 100, false),
            make_entry("notes.txt", txt, 100, 300, false),
            make_entry("brief.docx", docx, 900, 200, false),
            make_entry("README", ExtId::NONE, 100, 300, false),
        ];

        // Kind ascending: extensionless -> docx -> pdf (natural tie-break) -> txt
        sort_entries(
            &mut entries,
            SortColumn::Kind,
            SortDirection::Ascending,
            true,
            &interner,
        );
        let by_kind: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            by_kind,
            vec!["README", "brief.docx", "doc2.pdf", "doc10.pdf", "notes.txt"]
        );

        // Size descending: 900 -> 500 (doc2 before doc10) -> 100 (notes before README)
        sort_entries(
            &mut entries,
            SortColumn::Size,
            SortDirection::Descending,
            true,
            &interner,
        );
        let by_size: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            by_size,
            vec!["brief.docx", "doc2.pdf", "doc10.pdf", "notes.txt", "README"]
        );

        // Modified ascending: 100 (doc2 before doc10) -> 200 -> 300 (notes before README)
        sort_entries(
            &mut entries,
            SortColumn::Modified,
            SortDirection::Ascending,
            true,
            &interner,
        );
        let by_modified: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            by_modified,
            vec!["doc2.pdf", "doc10.pdf", "brief.docx", "notes.txt", "README"]
        );
    }

    #[test]
    fn sort_entries_handles_empty_single_and_kind_with_folders_mixed() {
        let interner = ExtInterner::new();
        let pdf = interner.intern("pdf");

        let mut empty: Vec<FileEntry> = Vec::new();
        sort_entries(
            &mut empty,
            SortColumn::Kind,
            SortDirection::Ascending,
            true,
            &interner,
        );
        assert_eq!(empty, Vec::<FileEntry>::new());

        let mut entries = vec![
            make_entry("report.pdf", pdf, 42, 10, false),
            make_entry("alpha", ExtId::NONE, 0, 20, true),
            make_entry("zeta", ExtId::NONE, 0, 5, true),
        ];

        sort_entries(
            &mut entries,
            SortColumn::Kind,
            SortDirection::Descending,
            false,
            &interner,
        );
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["report.pdf", "alpha", "zeta"]);
    }
}
