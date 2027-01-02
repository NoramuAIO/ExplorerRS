//! Zero-allocation natural numeric string comparison, deterministic random sorting, and
//! Windows 11 File Explorer-style directory grouping (`Today`, `Yesterday`, `Last week`, ...).

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::Range;

use compact_str::{CompactString, format_compact};
use explorer_fs::{ExtId, ExtInterner, FileEntry};
use serde::{Deserialize, Serialize};

use crate::i18n::{Locale, TextKey, tr};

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
    /// Seeded deterministic random order (only active when explicitly selected by the user).
    Random,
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

/// Windows 11 File Explorer-style grouping mode applied to directory entries.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    /// Flat list without group section headers.
    None,
    /// Windows Explorer date buckets (`Today`, `Yesterday`, `Earlier this week`, `Last week`,
    /// `Earlier this month`, `Last month`, `Earlier this year`, `A long time ago`).
    #[default]
    DateModified,
    /// Alphabetical filename ranges (`0–9`, `A–H`, `I–P`, `Q–Z`, `Other`).
    Name,
    /// Entry kind / file extension buckets (`Folders`, `PDF`, `PNG`, ...).
    Kind,
    /// Windows Explorer file size buckets (`Folders`, `Empty`, `Tiny`, `Small`, `Medium`, `Large`,
    /// `Huge`, `Gigantic`).
    Size,
}

/// Windows 11 File Explorer date bucket for [`GroupBy::DateModified`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DateGroup {
    /// Modified today (local calendar day `>= today`).
    Today,
    /// Modified yesterday (`today - 1`).
    Yesterday,
    /// Earlier in the current Monday-based ISO week before yesterday.
    EarlierThisWeek,
    /// Modified during the previous Monday-based ISO week.
    LastWeek,
    /// Earlier in the current calendar month before last week.
    EarlierThisMonth,
    /// Modified during the previous calendar month (and earlier than last week).
    LastMonth,
    /// Earlier in the current calendar year before last month.
    EarlierThisYear,
    /// Modified in any previous calendar year.
    LongTimeAgo,
    /// Entry lacks a valid timestamp (`modified_ns <= 0`).
    Unspecified,
}

impl DateGroup {
    /// Returns the localized Windows-style section heading [`TextKey`] for this date bucket.
    #[must_use]
    pub const fn text_key(self) -> TextKey {
        match self {
            Self::Today => TextKey::GroupToday,
            Self::Yesterday => TextKey::GroupYesterday,
            Self::EarlierThisWeek => TextKey::GroupEarlierThisWeek,
            Self::LastWeek => TextKey::GroupLastWeek,
            Self::EarlierThisMonth => TextKey::GroupEarlierThisMonth,
            Self::LastMonth => TextKey::GroupLastMonth,
            Self::EarlierThisYear => TextKey::GroupEarlierThisYear,
            Self::LongTimeAgo => TextKey::GroupLongTimeAgo,
            Self::Unspecified => TextKey::GroupUnspecified,
        }
    }

    /// Returns a stable identifier string suitable for collapse-state persistence.
    #[must_use]
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::Today => "date:today",
            Self::Yesterday => "date:yesterday",
            Self::EarlierThisWeek => "date:earlier_week",
            Self::LastWeek => "date:last_week",
            Self::EarlierThisMonth => "date:earlier_month",
            Self::LastMonth => "date:last_month",
            Self::EarlierThisYear => "date:earlier_year",
            Self::LongTimeAgo => "date:long_ago",
            Self::Unspecified => "date:unspecified",
        }
    }
}

/// Alphabetical bucket for [`GroupBy::Name`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NameGroup {
    /// Leading digits `0–9`.
    ZeroToNine,
    /// Letters `A–H` (including Turkish `Ç`, `Ğ`).
    AToH,
    /// Letters `I–P` (including Turkish `İ`, `I`, `Ö`).
    IToP,
    /// Letters `Q–Z` (including Turkish `Ş`, `Ü`).
    QToZ,
    /// Symbols or non-Latin characters.
    Other,
}

impl NameGroup {
    /// Classifies a filename into its alphabetical bucket.
    #[must_use]
    pub fn classify(name: &str) -> Self {
        let Some(ch) = name.chars().next() else {
            return Self::Other;
        };
        if ch.is_ascii_digit() {
            return Self::ZeroToNine;
        }
        match ch {
            'a'..='h' | 'A'..='H' | 'ç' | 'Ç' | 'ğ' | 'Ğ' => Self::AToH,
            'i'..='p' | 'I'..='P' | 'ı' | 'İ' | 'ö' | 'Ö' => Self::IToP,
            'q'..='z' | 'Q'..='Z' | 'ş' | 'Ş' | 'ü' | 'Ü' => Self::QToZ,
            _ => Self::Other,
        }
    }

    /// Returns the localized header label for this bucket.
    #[must_use]
    pub fn label(self, locale: Locale) -> String {
        match self {
            Self::ZeroToNine => "0 – 9".to_owned(),
            Self::AToH => "A – H".to_owned(),
            Self::IToP => "I – P".to_owned(),
            Self::QToZ => "Q – Z".to_owned(),
            Self::Other => tr(locale, TextKey::GroupOther).to_owned(),
        }
    }

    /// Returns a stable identifier string for collapse state.
    #[must_use]
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::ZeroToNine => "name:0-9",
            Self::AToH => "name:a-h",
            Self::IToP => "name:i-p",
            Self::QToZ => "name:q-z",
            Self::Other => "name:other",
        }
    }
}

/// Windows 11 File Explorer size bucket for [`GroupBy::Size`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SizeGroup {
    /// Directory entry.
    Folder,
    /// Greater than 4 GB.
    Gigantic,
    /// 1 GB to 4 GB.
    Huge,
    /// 128 MB to 1 GB.
    Large,
    /// 1 MB to 128 MB.
    Medium,
    /// 16 KB to 1 MB.
    Small,
    /// 1 byte to 16 KB.
    Tiny,
    /// 0 bytes.
    Empty,
}

impl SizeGroup {
    /// Classifies an entry by size into a Windows Explorer size bucket.
    #[must_use]
    pub const fn classify(size: u64, is_dir: bool) -> Self {
        const KB_16: u64 = 16 * 1024;
        const MB_1: u64 = 1024 * 1024;
        const MB_128: u64 = 128 * 1024 * 1024;
        const GB_1: u64 = 1024 * 1024 * 1024;
        const GB_4: u64 = 4 * GB_1;

        if is_dir {
            Self::Folder
        } else if size == 0 {
            Self::Empty
        } else if size <= KB_16 {
            Self::Tiny
        } else if size <= MB_1 {
            Self::Small
        } else if size <= MB_128 {
            Self::Medium
        } else if size <= GB_1 {
            Self::Large
        } else if size <= GB_4 {
            Self::Huge
        } else {
            Self::Gigantic
        }
    }

    /// Returns the localized [`TextKey`] for this size bucket.
    #[must_use]
    pub const fn text_key(self) -> TextKey {
        match self {
            Self::Folder => TextKey::GroupFolders,
            Self::Empty => TextKey::GroupSizeEmpty,
            Self::Tiny => TextKey::GroupSizeTiny,
            Self::Small => TextKey::GroupSizeSmall,
            Self::Medium => TextKey::GroupSizeMedium,
            Self::Large => TextKey::GroupSizeLarge,
            Self::Huge => TextKey::GroupSizeHuge,
            Self::Gigantic => TextKey::GroupSizeGigantic,
        }
    }

    /// Returns a stable identifier string for collapse state.
    #[must_use]
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::Folder => "size:folder",
            Self::Gigantic => "size:gigantic",
            Self::Huge => "size:huge",
            Self::Large => "size:large",
            Self::Medium => "size:medium",
            Self::Small => "size:small",
            Self::Tiny => "size:tiny",
            Self::Empty => "size:empty",
        }
    }
}

/// Contiguous slice of grouped directory entries sharing a single header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryGroupRange {
    /// Stable identifier used to track collapsed/expanded state.
    pub id: CompactString,
    /// Localized header text (for example `"Bugün"` / `"Today"`).
    pub label: String,
    /// Contiguous range of indices inside the sorted entry slice.
    pub range: Range<usize>,
}

/// Converts days since the Unix epoch (`1970-01-01 = 0`) into a Gregorian `(year, month, day)` tuple.
#[must_use]
pub fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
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

/// Classifies `modified_ns` (Unix nanoseconds) into its Windows 11 File Explorer [`DateGroup`]
/// relative to `now_unix_secs` adjusted by `local_offset_secs` (for example `+10800` for UTC+3).
#[must_use]
pub fn date_group_for_timestamp(
    modified_ns: i64,
    now_unix_secs: i64,
    local_offset_secs: i64,
) -> DateGroup {
    if modified_ns <= 0 {
        return DateGroup::Unspecified;
    }

    let now_local_secs = now_unix_secs.saturating_add(local_offset_secs);
    let today_day = now_local_secs.div_euclid(86_400);

    let entry_local_secs = (modified_ns / 1_000_000_000).saturating_add(local_offset_secs);
    let entry_day = entry_local_secs.div_euclid(86_400);

    if entry_day >= today_day {
        return DateGroup::Today;
    }
    if entry_day == today_day - 1 {
        return DateGroup::Yesterday;
    }

    // 1970-01-01 was Thursday (ISO Monday-based index 3), so `(day + 3) mod 7` yields 0=Mon..6=Sun.
    let weekday_mon0 = (today_day + 3).rem_euclid(7);
    let start_of_this_week = today_day - weekday_mon0;
    if entry_day >= start_of_this_week {
        return DateGroup::EarlierThisWeek;
    }
    let start_of_last_week = start_of_this_week - 7;
    if entry_day >= start_of_last_week {
        return DateGroup::LastWeek;
    }

    let (today_year, today_month, _) = civil_from_days(today_day);
    let (entry_year, entry_month, _) = civil_from_days(entry_day);

    if entry_year == today_year && entry_month == today_month {
        return DateGroup::EarlierThisMonth;
    }

    let (prev_month_year, prev_month) = if today_month == 1 {
        (today_year - 1, 12)
    } else {
        (today_year, today_month - 1)
    };
    if entry_year == prev_month_year && entry_month == prev_month {
        return DateGroup::LastMonth;
    }

    if entry_year == today_year {
        DateGroup::EarlierThisYear
    } else {
        DateGroup::LongTimeAgo
    }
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
    sort_entries_by_key_with_seed(
        entries,
        |e| e,
        column,
        direction,
        folders_first,
        interner,
        0,
    );
}

/// Sorts directory `entries` in place using `random_seed` when `column == SortColumn::Random`.
pub fn sort_entries_with_seed(
    entries: &mut [FileEntry],
    column: SortColumn,
    direction: SortDirection,
    folders_first: bool,
    interner: &ExtInterner,
    random_seed: u64,
) {
    sort_entries_by_key_with_seed(
        entries,
        |e| e,
        column,
        direction,
        folders_first,
        interner,
        random_seed,
    );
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
    sort_entries_by_key_with_seed(
        items,
        get_entry,
        column,
        direction,
        folders_first,
        interner,
        0,
    );
}

/// Sorts arbitrary `items` in place using `random_seed` when `column == SortColumn::Random`.
pub fn sort_entries_by_key_with_seed<T>(
    items: &mut [T],
    get_entry: impl Fn(&T) -> &FileEntry,
    column: SortColumn,
    direction: SortDirection,
    folders_first: bool,
    interner: &ExtInterner,
    random_seed: u64,
) {
    sort_and_group_entries_by_key(
        items,
        get_entry,
        column,
        direction,
        GroupBy::None,
        folders_first,
        interner,
        random_seed,
        0,
        0,
    );
}

/// Sorts and optionally groups arbitrary `items` in place so entries within each active
/// [`GroupBy`] bucket are contiguous and ordered by `(column, direction, folders_first)`.
///
/// Keeping grouped entries contiguous inside the backing slice guarantees `Shift+Click` range
/// selection, keyboard arrow navigation, type-ahead jump, and virtual Shell parsing-name alignment
/// remain 100% consistent with visual row order.
#[expect(
    clippy::too_many_arguments,
    reason = "Combines primary sort options, Windows-style GroupBy mode, random seed, and local clock parameters"
)]
pub fn sort_and_group_entries_by_key<T>(
    items: &mut [T],
    get_entry: impl Fn(&T) -> &FileEntry,
    column: SortColumn,
    direction: SortDirection,
    group_by: GroupBy,
    folders_first: bool,
    interner: &ExtInterner,
    random_seed: u64,
    now_unix_secs: i64,
    local_offset_secs: i64,
) {
    if items.len() <= 1 {
        return;
    }

    let need_ext_cache = column == SortColumn::Kind || group_by == GroupBy::Kind;
    let ext_cache = if need_ext_cache {
        build_ext_cache(items, &get_entry, interner)
    } else {
        HashMap::new()
    };

    let reverse_date_groups = group_by == GroupBy::DateModified
        && column == SortColumn::Modified
        && direction == SortDirection::Ascending;
    let reverse_size_groups = group_by == GroupBy::Size
        && column == SortColumn::Size
        && direction == SortDirection::Ascending;

    items.sort_by(|lhs, rhs| {
        let a = get_entry(lhs);
        let b = get_entry(rhs);

        if group_by != GroupBy::None {
            let group_ord = compare_groups(
                a,
                b,
                group_by,
                &ext_cache,
                now_unix_secs,
                local_offset_secs,
                reverse_date_groups,
                reverse_size_groups,
            );
            if group_ord != Ordering::Equal {
                return group_ord;
            }
        }

        compare_within_group(
            a,
            b,
            column,
            direction,
            folders_first,
            &ext_cache,
            random_seed,
        )
    });
}

/// Computes contiguous [`EntryGroupRange`] headers over an entry slice already sorted with
/// [`sort_and_group_entries_by_key`].
///
/// Returns an empty vector when `group_by == GroupBy::None` or `entries` is empty.
#[must_use]
pub fn compute_entry_groups(
    entries: &[FileEntry],
    group_by: GroupBy,
    interner: &ExtInterner,
    locale: Locale,
    now_unix_secs: i64,
    local_offset_secs: i64,
) -> Vec<EntryGroupRange> {
    if group_by == GroupBy::None || entries.is_empty() {
        return Vec::new();
    }

    let ext_cache = if group_by == GroupBy::Kind {
        build_ext_cache(entries, |e| e, interner)
    } else {
        HashMap::new()
    };

    let mut groups: Vec<EntryGroupRange> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        let (id, label) = entry_group_id_and_label(
            entry,
            group_by,
            &ext_cache,
            locale,
            now_unix_secs,
            local_offset_secs,
        );
        if let Some(last) = groups.last_mut()
            && last.id == id
        {
            last.range.end = idx + 1;
        } else {
            groups.push(EntryGroupRange {
                id,
                label,
                range: idx..(idx + 1),
            });
        }
    }
    groups
}

fn build_ext_cache<T>(
    items: &[T],
    get_entry: impl Fn(&T) -> &FileEntry,
    interner: &ExtInterner,
) -> HashMap<ExtId, CompactString> {
    let mut cache = HashMap::new();
    for item in items {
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
}

fn entry_group_id_and_label(
    entry: &FileEntry,
    group_by: GroupBy,
    ext_cache: &HashMap<ExtId, CompactString>,
    locale: Locale,
    now_unix_secs: i64,
    local_offset_secs: i64,
) -> (CompactString, String) {
    match group_by {
        GroupBy::None => (CompactString::default(), String::new()),
        GroupBy::DateModified => {
            let bucket =
                date_group_for_timestamp(entry.modified_ns, now_unix_secs, local_offset_secs);
            (
                CompactString::const_new(bucket.stable_id()),
                tr(locale, bucket.text_key()).to_owned(),
            )
        }
        GroupBy::Name => {
            let bucket = NameGroup::classify(entry.name.as_str());
            (
                CompactString::const_new(bucket.stable_id()),
                bucket.label(locale),
            )
        }
        GroupBy::Kind => {
            if entry.flags.is_dir() {
                (
                    CompactString::const_new("kind:folder"),
                    tr(locale, TextKey::GroupFolders).to_owned(),
                )
            } else if let Some(ext) = ext_cache.get(&entry.ext_id)
                && !ext.is_empty()
            {
                let upper = ext.to_ascii_uppercase();
                (
                    format_compact!("kind:{ext}"),
                    format!("{upper} {}", tr(locale, TextKey::KindFile)),
                )
            } else {
                (
                    CompactString::const_new("kind:file"),
                    tr(locale, TextKey::KindFile).to_owned(),
                )
            }
        }
        GroupBy::Size => {
            let bucket = SizeGroup::classify(entry.size, entry.flags.is_dir());
            (
                CompactString::const_new(bucket.stable_id()),
                tr(locale, bucket.text_key()).to_owned(),
            )
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Compares group buckets across DateModified, Name, Kind, and Size with direction awareness"
)]
fn compare_groups(
    a: &FileEntry,
    b: &FileEntry,
    group_by: GroupBy,
    ext_cache: &HashMap<ExtId, CompactString>,
    now_unix_secs: i64,
    local_offset_secs: i64,
    reverse_date_groups: bool,
    reverse_size_groups: bool,
) -> Ordering {
    match group_by {
        GroupBy::None => Ordering::Equal,
        GroupBy::DateModified => {
            let ga = date_group_for_timestamp(a.modified_ns, now_unix_secs, local_offset_secs);
            let gb = date_group_for_timestamp(b.modified_ns, now_unix_secs, local_offset_secs);
            if ga == gb {
                return Ordering::Equal;
            }
            // Keep `Unspecified` last regardless of date direction.
            if ga == DateGroup::Unspecified {
                return Ordering::Greater;
            }
            if gb == DateGroup::Unspecified {
                return Ordering::Less;
            }
            let ord = ga.cmp(&gb);
            if reverse_date_groups {
                ord.reverse()
            } else {
                ord
            }
        }
        GroupBy::Name => {
            let ga = NameGroup::classify(a.name.as_str());
            let gb = NameGroup::classify(b.name.as_str());
            ga.cmp(&gb)
        }
        GroupBy::Kind => compare_kind_entries(a, b, ext_cache),
        GroupBy::Size => {
            let ga = SizeGroup::classify(a.size, a.flags.is_dir());
            let gb = SizeGroup::classify(b.size, b.flags.is_dir());
            if ga == gb {
                return Ordering::Equal;
            }
            // Always place Folders first before file size buckets.
            if ga == SizeGroup::Folder {
                return Ordering::Less;
            }
            if gb == SizeGroup::Folder {
                return Ordering::Greater;
            }
            let ord = ga.cmp(&gb);
            if reverse_size_groups {
                ord.reverse()
            } else {
                ord
            }
        }
    }
}

fn compare_within_group(
    a: &FileEntry,
    b: &FileEntry,
    column: SortColumn,
    direction: SortDirection,
    folders_first: bool,
    ext_cache: &HashMap<ExtId, CompactString>,
    random_seed: u64,
) -> Ordering {
    if folders_first {
        let folder_ord = b.flags.is_dir().cmp(&a.flags.is_dir());
        if folder_ord != Ordering::Equal {
            return folder_ord;
        }
    }

    if column == SortColumn::Random {
        let ha = random_sort_hash(a, random_seed);
        let hb = random_sort_hash(b, random_seed);
        return ha.cmp(&hb).then_with(|| compare_name_entries(a, b));
    }

    let primary = match column {
        SortColumn::Name => compare_name_entries(a, b),
        SortColumn::Modified => a.modified_ns.cmp(&b.modified_ns),
        SortColumn::Size => a.size.cmp(&b.size),
        SortColumn::Kind => compare_kind_entries(a, b, ext_cache),
        SortColumn::Random => Ordering::Equal,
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
}

fn random_sort_hash(entry: &FileEntry, seed: u64) -> u64 {
    // Fast FNV-1a + SplitMix64 finalizer guaranteeing a strict total order without heap allocations.
    let mut h = 0xcbf2_9ce4_8422_2325_u64 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for &byte in entry.name_fold.as_bytes() {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= entry.size.rotate_left(17);
    h ^= entry.modified_ns.cast_unsigned().rotate_right(11);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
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

    use super::{
        DateGroup, GroupBy, SortColumn, SortDirection, compare_natural, compute_entry_groups,
        date_group_for_timestamp, sort_and_group_entries_by_key, sort_entries,
        sort_entries_with_seed,
    };
    use crate::i18n::Locale;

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

    #[test]
    fn date_group_classifies_all_windows_explorer_buckets_with_local_offset() {
        // Reference: Sunday 2026-12-27 12:00:00 UTC+3 (09:00:00 UTC)
        // Unix day for 2026-12-27 is 20814 (1970-01-01 = 0).
        let tz_tr: i64 = 3 * 3600;
        let now_utc: i64 = 20_814 * 86_400 + 9 * 3600;
        let ns = |utc_secs: i64| utc_secs * 1_000_000_000;

        // 01:00 AM local on Dec 27 (= 22:00 UTC on Dec 26) must still be Today in UTC+3!
        let local_1am_today_utc = 20_814 * 86_400 - 2 * 3600;
        assert_eq!(
            date_group_for_timestamp(ns(local_1am_today_utc), now_utc, tz_tr),
            DateGroup::Today
        );

        // Yesterday: Dec 26 12:00 local
        assert_eq!(
            date_group_for_timestamp(ns(now_utc - 86_400), now_utc, tz_tr),
            DateGroup::Yesterday
        );

        // Earlier this week: Dec 21 (Monday of the same week)
        assert_eq!(
            date_group_for_timestamp(ns(now_utc - 6 * 86_400), now_utc, tz_tr),
            DateGroup::EarlierThisWeek
        );

        // Last week: Dec 17 (Thursday of previous week)
        assert_eq!(
            date_group_for_timestamp(ns(now_utc - 10 * 86_400), now_utc, tz_tr),
            DateGroup::LastWeek
        );

        // Earlier this month: Dec 5 (before last week, still December 2026)
        assert_eq!(
            date_group_for_timestamp(ns(now_utc - 22 * 86_400), now_utc, tz_tr),
            DateGroup::EarlierThisMonth
        );

        // Last month: Nov 15, 2026
        assert_eq!(
            date_group_for_timestamp(ns(now_utc - 42 * 86_400), now_utc, tz_tr),
            DateGroup::LastMonth
        );

        // Earlier this year: Feb 10, 2026
        assert_eq!(
            date_group_for_timestamp(ns(now_utc - 320 * 86_400), now_utc, tz_tr),
            DateGroup::EarlierThisYear
        );

        // Long time ago: 2025
        assert_eq!(
            date_group_for_timestamp(ns(now_utc - 450 * 86_400), now_utc, tz_tr),
            DateGroup::LongTimeAgo
        );

        // Missing timestamp
        assert_eq!(
            date_group_for_timestamp(0, now_utc, tz_tr),
            DateGroup::Unspecified
        );
    }

    #[test]
    fn group_by_date_modified_keeps_buckets_contiguous_and_localized() {
        let interner = ExtInterner::new();
        let txt = interner.intern("txt");
        let now_utc: i64 = 20_814 * 86_400 + 9 * 3600;
        let ns = |days_ago: i64| (now_utc - days_ago * 86_400) * 1_000_000_000;

        let mut entries = vec![
            make_entry("old.txt", txt, 10, ns(400), false),
            make_entry("today_a.txt", txt, 10, ns(0) - 1000, false),
            make_entry("yesterday.txt", txt, 10, ns(1), false),
            make_entry("today_b.txt", txt, 10, ns(0), false),
        ];

        sort_and_group_entries_by_key(
            &mut entries,
            |e| e,
            SortColumn::Modified,
            SortDirection::Descending,
            GroupBy::DateModified,
            true,
            &interner,
            0,
            now_utc,
            0,
        );

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["today_b.txt", "today_a.txt", "yesterday.txt", "old.txt"]
        );

        let tr_groups = compute_entry_groups(
            &entries,
            GroupBy::DateModified,
            &interner,
            Locale::Tr,
            now_utc,
            0,
        );
        assert_eq!(tr_groups.len(), 3);
        assert_eq!(tr_groups[0].label, "Bugün");
        assert_eq!(tr_groups[0].range, 0..2);
        assert_eq!(tr_groups[1].label, "Dün");
        assert_eq!(tr_groups[1].range, 2..3);
        assert_eq!(tr_groups[2].label, "Uzun zaman önce");
        assert_eq!(tr_groups[2].range, 3..4);

        let en_groups = compute_entry_groups(
            &entries,
            GroupBy::DateModified,
            &interner,
            Locale::En,
            now_utc,
            0,
        );
        assert_eq!(en_groups[0].label, "Today");
        assert_eq!(en_groups[1].label, "Yesterday");
        assert_eq!(en_groups[2].label, "A long time ago");
    }

    #[test]
    fn random_sort_is_deterministic_per_seed_and_changes_across_seeds() {
        let interner = ExtInterner::new();
        let txt = interner.intern("txt");
        let base: Vec<FileEntry> = (0_u64..12)
            .map(|i| {
                make_entry(
                    &format!("file_{i:02}.txt"),
                    txt,
                    i * 10,
                    i.cast_signed() * 100,
                    false,
                )
            })
            .collect();

        let mut a = base.clone();
        let mut b = base.clone();
        let mut c = base;

        sort_entries_with_seed(
            &mut a,
            SortColumn::Random,
            SortDirection::Ascending,
            true,
            &interner,
            1,
        );
        sort_entries_with_seed(
            &mut b,
            SortColumn::Random,
            SortDirection::Ascending,
            true,
            &interner,
            1,
        );
        sort_entries_with_seed(
            &mut c,
            SortColumn::Random,
            SortDirection::Ascending,
            true,
            &interner,
            99,
        );

        assert_eq!(a, b);
        assert_ne!(a, c);
    }
}
