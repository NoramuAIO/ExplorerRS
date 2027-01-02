//! Compact low-RAM filesystem data model and extension interning table.

use std::collections::HashMap;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign};
use std::path::PathBuf;

use compact_str::CompactString;
use parking_lot::RwLock;

// Win32 `FILE_ATTRIBUTE_*` bit values from `winnt.h`.
const WIN32_ATTR_READONLY: u32 = 0x0000_0001;
const WIN32_ATTR_HIDDEN: u32 = 0x0000_0002;
const WIN32_ATTR_SYSTEM: u32 = 0x0000_0004;
const WIN32_ATTR_DIRECTORY: u32 = 0x0000_0010;
const WIN32_ATTR_ARCHIVE: u32 = 0x0000_0020;
const WIN32_ATTR_REPARSE_POINT: u32 = 0x0000_0400;
const WIN32_ATTR_OFFLINE: u32 = 0x0000_1000;
const WIN32_ATTR_RECALL_ON_OPEN: u32 = 0x0004_0000;
const WIN32_ATTR_PINNED: u32 = 0x0008_0000;
const WIN32_ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

/// Supported remote network file-transfer protocols browsable natively in `ExplorerRS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RemoteScheme {
    /// RFC 959 File Transfer Protocol (`ftp://`).
    Ftp,
    /// SSH File Transfer Protocol (`sftp://`).
    Sftp,
}

impl RemoteScheme {
    /// Default TCP port for the protocol (`21` for FTP, `22` for SFTP).
    #[must_use]
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Ftp => 21,
            Self::Sftp => 22,
        }
    }

    /// Lowercase URI scheme prefix (`"ftp"` or `"sftp"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ftp => "ftp",
            Self::Sftp => "sftp",
        }
    }
}

/// Navigable location displayed in an explorer tab.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Location {
    /// A real local drive or UNC (`\\server\share`) Win32 filesystem path.
    Fs(PathBuf),
    /// The virtual "This PC" view displaying logical drives and capacity bars.
    ThisPc,
    /// The dedicated Linux / WSL distributions view displaying installed WSL distros.
    Linux,
    /// The dedicated Network Locations view displaying mapped drives, `NetHood` shortcuts,
    /// media/network locations, and pinned UNC shares separately from LAN `Network`.
    NetworkLocations,
    /// A read-only directory view inside an archive (`.zip`, `.rar`, `.7z`, `.tar`, etc.).
    ZipArchive {
        /// Path to the host archive on disk.
        archive_path: PathBuf,
        /// Forward-slash-delimited directory prefix inside the archive (empty for archive root).
        inner_dir: CompactString,
    },
    /// A virtual Windows Shell namespace folder (Recycle Bin, Network neighborhood, Media Servers,
    /// MTP devices, etc.) browsed natively inside `ExplorerRS`.
    Shell {
        /// Windows Shell parsing name (for example `"shell:RecycleBinFolder"` or `"::{...}"`).
        parsing_name: String,
        /// Human-readable display title shown in tabs and breadcrumbs.
        display_name: CompactString,
    },
    /// A remote FTP or SFTP directory browsed by IP address or domain name.
    Remote {
        /// Protocol (`Ftp` or `Sftp`).
        scheme: RemoteScheme,
        /// Hostname or IP address (e.g. `test.rebex.net` or `192.168.1.50`).
        host: CompactString,
        /// TCP port (default `21` for FTP, `22` for SFTP).
        port: u16,
        /// Optional username (`None` = anonymous FTP or OS default SSH user).
        username: Option<CompactString>,
        /// POSIX remote directory path starting with `/` (e.g. `"/"` or `"/pub/example"`).
        path: CompactString,
    },
}

/// Entry enumerated inside a virtual Windows Shell namespace ([`Location::Shell`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellEntry {
    /// Standardized file/folder metadata for sorting and list rendering.
    pub file: FileEntry,
    /// Windows Shell parsing name used to navigate deeper into subfolders or invoke shell verbs.
    pub parsing_name: String,
}

/// A USB, OTG, MTP, or PTP portable device (such as an Android phone, iPhone, tablet, or camera)
/// discovered under Windows `This PC` (`FOLDERID_ComputerFolder`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableDevice {
    /// Friendly Windows display name (for example `"Galaxy S24"` or `"Apple iPhone"`).
    pub name: CompactString,
    /// Windows Shell desktop parsing name used to browse the device inside `ExplorerRS`.
    pub parsing_name: String,
}

/// Compact 2-byte handle identifying an interned lowercase file extension.
///
/// `ExtId(0)` ([`ExtId::NONE`]) is reserved for directories and files without an extension.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ExtId(pub u16);

impl ExtId {
    /// Sentinel identifier representing the absence of a file extension.
    pub const NONE: Self = Self(0);

    /// Returns `true` if this identifier represents no extension (`ExtId(0)`).
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

#[derive(Debug)]
struct ExtTable {
    by_id: Vec<CompactString>,
    by_name: HashMap<CompactString, ExtId>,
}

/// Thread-safe table that interns normalized lowercase file extensions into 2-byte [`ExtId`]s.
///
/// `ExtId(0)` is permanently reserved for "no extension", allowing [`FileEntry`] to stay compact
/// without allocating a separate extension string per file.
#[derive(Debug)]
pub struct ExtInterner {
    inner: RwLock<ExtTable>,
}

impl ExtInterner {
    /// Creates a new empty interner with `ExtId(0)` reserved for no extension.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(ExtTable {
                by_id: vec![CompactString::const_new("")],
                by_name: HashMap::new(),
            }),
        }
    }

    /// Interns a file extension (case-insensitive, stripping any leading `.`) and returns its
    /// compact [`ExtId`].
    ///
    /// Empty extensions (or `"."`) map to [`ExtId::NONE`] (`ExtId(0)`). If the internal `u16`
    /// table reaches capacity (`65,535` distinct extensions), new unknown extensions fall back to
    /// [`ExtId::NONE`] without panicking.
    ///
    /// # Examples
    ///
    /// ```
    /// use explorer_fs::{ExtId, ExtInterner};
    ///
    /// let interner = ExtInterner::new();
    /// let upper = interner.intern("PDF");
    /// let lower = interner.intern("pdf");
    ///
    /// assert_eq!(upper, lower);
    /// assert_ne!(upper, ExtId::NONE);
    /// assert_eq!(interner.resolve(upper).as_deref(), Some("pdf"));
    /// assert_eq!(interner.intern(""), ExtId::NONE);
    /// assert_eq!(interner.resolve(ExtId::NONE), None);
    /// ```
    #[must_use]
    pub fn intern(&self, ext: &str) -> ExtId {
        let normalized = normalize_extension(ext);
        if normalized.is_empty() {
            return ExtId::NONE;
        }

        if let Some(&id) = self.inner.read().by_name.get(&normalized) {
            return id;
        }

        let mut table = self.inner.write();
        if let Some(&id) = table.by_name.get(&normalized) {
            return id;
        }

        let Ok(raw_id) = u16::try_from(table.by_id.len()) else {
            return ExtId::NONE;
        };
        let id = ExtId(raw_id);
        table.by_id.push(normalized.clone());
        table.by_name.insert(normalized, id);
        id
    }

    /// Resolves an [`ExtId`] back to its normalized lowercase extension string.
    ///
    /// Returns `None` for [`ExtId::NONE`] (`ExtId(0)`) or unknown identifiers.
    #[must_use]
    pub fn resolve(&self, id: ExtId) -> Option<CompactString> {
        if id.is_none() {
            return None;
        }
        self.inner.read().by_id.get(usize::from(id.0)).cloned()
    }
}

impl Default for ExtInterner {
    fn default() -> Self {
        Self::new()
    }
}

fn normalize_extension(ext: &str) -> CompactString {
    let trimmed = ext.trim_start_matches('.');
    if trimmed.is_empty() {
        return CompactString::const_new("");
    }
    if trimmed.is_ascii() {
        let mut buf = CompactString::with_capacity(trimmed.len());
        for byte in trimmed.bytes() {
            buf.push(char::from(byte.to_ascii_lowercase()));
        }
        buf
    } else {
        trimmed.to_lowercase().into()
    }
}

/// Compact `u16` bitflags describing Win32 filesystem and cloud-placeholder attributes.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default)]
pub struct EntryFlags(u16);

impl EntryFlags {
    /// No attributes set.
    pub const EMPTY: Self = Self(0);
    /// Entry is a directory.
    pub const DIR: Self = Self(1 << 0);
    /// Entry has the Win32 `FILE_ATTRIBUTE_HIDDEN` attribute.
    pub const HIDDEN: Self = Self(1 << 1);
    /// Entry has the Win32 `FILE_ATTRIBUTE_SYSTEM` attribute.
    pub const SYSTEM: Self = Self(1 << 2);
    /// Entry is a symbolic link (`IO_REPARSE_TAG_SYMLINK`).
    pub const SYMLINK: Self = Self(1 << 3);
    /// Entry has the Win32 `FILE_ATTRIBUTE_READONLY` attribute.
    pub const READONLY: Self = Self(1 << 4);
    /// Entry has the Win32 `FILE_ATTRIBUTE_ARCHIVE` attribute.
    pub const ARCHIVE: Self = Self(1 << 5);
    /// Entry is a reparse point (junction, symlink, mount point, or cloud filter stub).
    pub const REPARSE: Self = Self(1 << 6);
    /// Entry is a cloud-only placeholder (for example `OneDrive` Files On-Demand) whose contents
    /// must not be hydrated accidentally.
    pub const CLOUD_PLACEHOLDER: Self = Self(1 << 7);
    /// Entry is pinned locally (`FILE_ATTRIBUTE_PINNED`).
    pub const CLOUD_PINNED: Self = Self(1 << 8);

    /// Converts raw Win32 `dwFileAttributes` bits into compact [`EntryFlags`].
    ///
    /// Tags `FILE_ATTRIBUTE_OFFLINE`, `FILE_ATTRIBUTE_RECALL_ON_OPEN`, and
    /// `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` with [`EntryFlags::CLOUD_PLACEHOLDER`].
    #[must_use]
    pub const fn from_win32_attrs(attrs: u32) -> Self {
        let mut bits = 0_u16;
        if attrs & WIN32_ATTR_DIRECTORY != 0 {
            bits |= Self::DIR.0;
        }
        if attrs & WIN32_ATTR_HIDDEN != 0 {
            bits |= Self::HIDDEN.0;
        }
        if attrs & WIN32_ATTR_SYSTEM != 0 {
            bits |= Self::SYSTEM.0;
        }
        if attrs & WIN32_ATTR_READONLY != 0 {
            bits |= Self::READONLY.0;
        }
        if attrs & WIN32_ATTR_ARCHIVE != 0 {
            bits |= Self::ARCHIVE.0;
        }
        if attrs & WIN32_ATTR_REPARSE_POINT != 0 {
            bits |= Self::REPARSE.0;
        }
        if attrs
            & (WIN32_ATTR_OFFLINE | WIN32_ATTR_RECALL_ON_OPEN | WIN32_ATTR_RECALL_ON_DATA_ACCESS)
            != 0
        {
            bits |= Self::CLOUD_PLACEHOLDER.0;
        }
        if attrs & WIN32_ATTR_PINNED != 0 {
            bits |= Self::CLOUD_PINNED.0;
        }
        Self(bits)
    }

    /// Returns `true` if all bits in `other` are set in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Returns `true` if any bit in `other` is set in `self`.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns `true` if the entry represents a directory.
    #[must_use]
    pub const fn is_dir(self) -> bool {
        self.contains(Self::DIR)
    }

    /// Returns `true` if the entry is a cloud-only placeholder that must not be hydrated.
    #[must_use]
    pub const fn is_cloud_placeholder(self) -> bool {
        self.contains(Self::CLOUD_PLACEHOLDER)
    }

    /// Returns the raw underlying `u16` bitmask.
    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Returns `true` if no flag bits are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for EntryFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for EntryFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for EntryFlags {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for EntryFlags {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

/// Low-memory representation of a single directory entry.
///
/// Uses [`CompactString`] for inline storage of filenames up to 24 UTF-8 bytes and an interned
/// 2-byte [`ExtId`] so 50,000-entry directories stay within a tight RAM budget (`<= 96` bytes per
/// struct).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// Original display filename.
    pub name: CompactString,
    /// Case-folded filename key for fast sorting and search matching.
    pub name_fold: CompactString,
    /// Interned lowercase extension identifier ([`ExtId::NONE`] for directories or extensionless
    /// files).
    pub ext_id: ExtId,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Last modification timestamp in nanoseconds since the Unix epoch.
    pub modified_ns: i64,
    /// Creation timestamp in nanoseconds since the Unix epoch.
    pub created_ns: i64,
    /// Compact Win32 and cloud attribute bitflags.
    pub flags: EntryFlags,
}

/// Storage media category of a logical Windows drive reported by `GetDriveTypeW`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum DriveKind {
    /// Fixed local disk (SSD or HDD).
    Fixed,
    /// Removable storage device (USB flash drive, SD card).
    Removable,
    /// Mapped network drive.
    Network,
    /// Optical CD/DVD/Blu-ray drive.
    CdRom,
    /// In-memory RAM disk.
    RamDisk,
    /// Drive type could not be determined or has no mounted root directory.
    Unknown,
}

/// Metadata and storage capacity summary for a mounted Windows logical drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    /// Root path of the drive (for example `C:\`).
    pub root: PathBuf,
    /// Volume label reported by Windows (empty if unlabeled).
    pub label: CompactString,
    /// Filesystem name such as `"NTFS"`, `"FAT32"`, or `"exFAT"` (empty if unavailable).
    pub fs_name: CompactString,
    /// Storage media category.
    pub kind: DriveKind,
    /// Total capacity of the volume in bytes.
    pub total_bytes: u64,
    /// Free space available to the current user in bytes.
    pub free_bytes: u64,
}

/// Well-known Windows user profile directories displayed in Quick Access.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum QuickAccessKind {
    /// User Desktop directory (`FOLDERID_Desktop`).
    Desktop,
    /// User Downloads directory (`FOLDERID_Downloads`).
    Downloads,
    /// User Documents directory (`FOLDERID_Documents`).
    Documents,
    /// User Pictures directory (`FOLDERID_Pictures`).
    Pictures,
    /// User Music directory (`FOLDERID_Music`).
    Music,
    /// User Videos directory (`FOLDERID_Videos`).
    Videos,
}

/// Windows "Network locations" entry discovered from the Shell (`This PC` / `NetHood`) or
/// user-pinned UNC shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkLocation {
    /// Human-readable display name (for example `"NAS (Z:)"` or `"MS(192.168.1.10)"`).
    pub name: CompactString,
    /// Filesystem path (`Z:\`, `\\server\share`) or Windows Shell parsing name (`::{...}`).
    pub target: String,
    /// `true` when `target` is a browsable filesystem path (`\\server\share` or mapped drive);
    /// `false` for virtual shell, media server, or URI locations opened via Windows Shell.
    pub is_fs_path: bool,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;

    use compact_str::CompactString;

    use super::{
        DriveInfo, DriveKind, EntryFlags, ExtId, ExtInterner, FileEntry, Location, QuickAccessKind,
    };

    #[test]
    fn ext_interner_normalizes_case_and_deduplicates_ids() {
        let interner = ExtInterner::new();
        let a = interner.intern("PDF");
        let b = interner.intern("pdf");
        assert_eq!(a, b);
        assert_eq!(interner.resolve(a).as_deref(), Some("pdf"));
    }

    #[test]
    fn ext_interner_reserves_zero_for_empty_and_strips_leading_dot() {
        let interner = ExtInterner::default();
        assert_eq!(interner.intern(""), ExtId::NONE);
        assert!(ExtId::NONE.is_none());
        assert_eq!(interner.intern("."), ExtId(0));
        assert_eq!(interner.resolve(ExtId(0)), None);
        assert_eq!(interner.resolve(ExtId(u16::MAX)), None);

        let dotted = interner.intern(".DOCX");
        let plain = interner.intern("docx");
        assert!(!dotted.is_none());
        assert_eq!(dotted, plain);
        assert_eq!(interner.resolve(dotted).as_deref(), Some("docx"));

        let unicode_upper = interner.intern("ÖÇ");
        let unicode_lower = interner.intern("öç");
        assert_eq!(unicode_upper, unicode_lower);
        assert_eq!(interner.resolve(unicode_upper).as_deref(), Some("öç"));
    }

    #[test]
    fn ext_interner_is_thread_safe_under_concurrent_interning() {
        let interner = Arc::new(ExtInterner::new());
        let mut handles = Vec::new();
        for idx in 0..8 {
            let shared = Arc::clone(&interner);
            handles.push(thread::spawn(move || {
                let pdf = shared.intern(if idx % 2 == 0 { "PDF" } else { "pdf" });
                let ext = format!("ext{idx}");
                let unique = shared.intern(&ext);
                (pdf, unique, ext)
            }));
        }

        let mut pdf_ids = Vec::new();
        for handle in handles {
            let (pdf, unique, ext) = handle.join().unwrap();
            pdf_ids.push(pdf);
            assert_eq!(interner.resolve(unique).as_deref(), Some(ext.as_str()));
        }

        assert!(pdf_ids.windows(2).all(|pair| pair[0] == pair[1]));
    }

    #[test]
    fn entry_flags_tags_onedrive_recall_attributes_as_cloud_placeholder() {
        const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
        const OFFLINE: u32 = 0x0000_1000;
        assert!(EntryFlags::from_win32_attrs(RECALL_ON_DATA_ACCESS).is_cloud_placeholder());
        assert!(EntryFlags::from_win32_attrs(OFFLINE).is_cloud_placeholder());
    }

    #[test]
    fn entry_flags_maps_win32_attributes_and_supports_bitops() {
        const READONLY: u32 = 0x0000_0001;
        const HIDDEN: u32 = 0x0000_0002;
        const SYSTEM: u32 = 0x0000_0004;
        const DIRECTORY: u32 = 0x0000_0010;
        const ARCHIVE: u32 = 0x0000_0020;
        const REPARSE_POINT: u32 = 0x0000_0400;
        const RECALL_ON_OPEN: u32 = 0x0004_0000;
        const PINNED: u32 = 0x0008_0000;

        let default_flags = EntryFlags::default();
        assert!(default_flags.is_empty());
        assert_eq!(default_flags.bits(), 0);
        assert!(!default_flags.is_dir());
        assert!(!default_flags.is_cloud_placeholder());

        let all = EntryFlags::from_win32_attrs(
            READONLY | HIDDEN | SYSTEM | DIRECTORY | ARCHIVE | REPARSE_POINT | PINNED,
        );
        assert!(!all.is_empty());
        assert!(all.is_dir());
        assert!(all.contains(EntryFlags::READONLY));
        assert!(all.contains(EntryFlags::HIDDEN));
        assert!(all.contains(EntryFlags::SYSTEM));
        assert!(all.contains(EntryFlags::DIR));
        assert!(all.contains(EntryFlags::ARCHIVE));
        assert!(all.contains(EntryFlags::REPARSE));
        assert!(all.contains(EntryFlags::CLOUD_PINNED));
        assert!(!all.is_cloud_placeholder());

        assert!(EntryFlags::from_win32_attrs(RECALL_ON_OPEN).is_cloud_placeholder());

        let mut symlink_dir = EntryFlags::DIR | EntryFlags::SYMLINK;
        symlink_dir |= EntryFlags::REPARSE;
        assert!(symlink_dir.contains(EntryFlags::DIR | EntryFlags::SYMLINK));
        assert!(symlink_dir.intersects(EntryFlags::REPARSE | EntryFlags::HIDDEN));
        assert_eq!(symlink_dir & EntryFlags::SYMLINK, EntryFlags::SYMLINK);
        symlink_dir &= EntryFlags::DIR | EntryFlags::REPARSE;
        assert!(!symlink_dir.contains(EntryFlags::SYMLINK));
        assert!(symlink_dir.contains(EntryFlags::DIR | EntryFlags::REPARSE));
    }

    #[test]
    fn file_entry_stays_compact_for_low_ram_budget() {
        assert!(std::mem::size_of::<FileEntry>() <= 96);
    }

    #[test]
    fn model_types_cover_locations_drives_quick_access_and_entries() {
        let entry = FileEntry {
            name: CompactString::new("Report.pdf"),
            name_fold: CompactString::new("report.pdf"),
            ext_id: ExtId(1),
            size: 4096,
            modified_ns: 1_700_000_000_000_000_000,
            created_ns: 1_699_000_000_000_000_000,
            flags: EntryFlags::ARCHIVE,
        };
        assert_eq!(entry.name, "Report.pdf");
        assert_eq!(entry.ext_id, ExtId(1));

        let fs_loc = Location::Fs(PathBuf::from(r"C:\Users"));
        let this_pc = Location::ThisPc;
        let zip_loc = Location::ZipArchive {
            archive_path: PathBuf::from(r"C:\archive.zip"),
            inner_dir: CompactString::new("docs/"),
        };
        assert_ne!(fs_loc, this_pc);
        assert_ne!(this_pc, zip_loc);

        let drive = DriveInfo {
            root: PathBuf::from(r"C:\"),
            label: CompactString::new("Windows"),
            fs_name: CompactString::new("NTFS"),
            kind: DriveKind::Fixed,
            total_bytes: 1_000_000,
            free_bytes: 500_000,
        };
        assert_eq!(drive.kind, DriveKind::Fixed);

        let all_drive_kinds = [
            DriveKind::Fixed,
            DriveKind::Removable,
            DriveKind::Network,
            DriveKind::CdRom,
            DriveKind::RamDisk,
            DriveKind::Unknown,
        ];
        assert_eq!(all_drive_kinds.len(), 6);

        let all_quick_access = [
            QuickAccessKind::Desktop,
            QuickAccessKind::Downloads,
            QuickAccessKind::Documents,
            QuickAccessKind::Pictures,
            QuickAccessKind::Music,
            QuickAccessKind::Videos,
        ];
        assert_eq!(all_quick_access.len(), 6);
    }
}
