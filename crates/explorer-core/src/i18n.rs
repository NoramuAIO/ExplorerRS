//! Compile-time bilingual (`tr`/`en`) localization and locale-aware byte formatting.

use compact_str::{CompactString, format_compact};
use serde::{Deserialize, Serialize};

/// Win32 primary language identifier mask (`LANGID & 0x03FF`).
const PRIMARY_LANG_MASK: u16 = 0x03FF;
/// Win32 primary language identifier for Turkish (`LANG_TURKISH`).
const LANG_TURKISH: u16 = 0x001F;

/// Binary unit labels used by [`format_bytes`].
const BYTE_UNITS: [&str; 7] = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];

/// Supported UI and formatting locales for `ExplorerRS`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Locale {
    /// Turkish (`tr-TR`).
    Tr,
    /// English (`en-US`).
    #[default]
    En,
}

impl Locale {
    /// Returns the BCP-47 short language code (`"tr"` or `"en"`).
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Tr => "tr",
            Self::En => "en",
        }
    }

    /// Returns the decimal separator character for this locale (`','` in Turkish, `'.'` in English).
    #[must_use]
    pub const fn decimal_separator(self) -> char {
        match self {
            Self::Tr => ',',
            Self::En => '.',
        }
    }
}

/// Maps a Win32 `LANGID` (as returned by `GetUserDefaultUILanguage`) to a supported [`Locale`].
///
/// Turkish primary language identifiers (`lang_id & 0x03FF == 0x001F`, such as `0x041F` for
/// `tr-TR`) map to [`Locale::Tr`]; all other language identifiers fall back to [`Locale::En`].
///
/// # Examples
///
/// ```
/// use explorer_core::{Locale, locale_from_lang_id};
///
/// assert_eq!(locale_from_lang_id(0x041F), Locale::Tr);
/// assert_eq!(locale_from_lang_id(0x0409), Locale::En);
/// ```
#[must_use]
pub const fn locale_from_lang_id(lang_id: u16) -> Locale {
    if (lang_id & PRIMARY_LANG_MASK) == LANG_TURKISH {
        Locale::Tr
    } else {
        Locale::En
    }
}

/// Detects the current Windows user's UI language and maps it to [`Locale::Tr`] or [`Locale::En`].
///
/// Queries the OS via [`explorer_fs::system_ui_language_id`] without requiring `unsafe` code in
/// `explorer-core`.
#[must_use]
pub fn detect_system_locale() -> Locale {
    locale_from_lang_id(explorer_fs::system_ui_language_id())
}

macro_rules! define_text_keys {
    (
        $(
            #[doc = $doc:literal]
            $variant:ident => ($tr_text:literal, $en_text:literal)
        ),* $(,)?
    ) => {
        /// Compile-time catalog of all localizable UI strings in `ExplorerRS`.
        #[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
        pub enum TextKey {
            $(
                #[doc = $doc]
                $variant,
            )*
        }

        impl TextKey {
            /// Exhaustive slice containing every [`TextKey`] variant.
            pub const ALL: &'static [Self] = &[
                $(Self::$variant,)*
            ];
        }

        const fn tr_turkish(key: TextKey) -> &'static str {
            match key {
                $(TextKey::$variant => $tr_text,)*
            }
        }

        const fn tr_english(key: TextKey) -> &'static str {
            match key {
                $(TextKey::$variant => $en_text,)*
            }
        }
    };
}

define_text_keys! {
    /// Application window title.
    AppTitle => ("ExplorerRS", "ExplorerRS"),
    /// Open a new tab button or shortcut label.
    NewTab => ("Yeni Sekme", "New Tab"),
    /// Close tab button or menu item label.
    CloseTab => ("Sekmeyi Kapat", "Close Tab"),
    /// Navigate back button label.
    Back => ("Geri", "Back"),
    /// Navigate forward button label.
    Forward => ("İleri", "Forward"),
    /// Navigate to parent folder button label.
    Up => ("Yukarı", "Up"),
    /// Refresh current folder button label.
    Refresh => ("Yenile", "Refresh"),
    /// Placeholder text shown in the editable address bar.
    AddressBarPlaceholder => ("Yol girin...", "Enter path..."),
    /// Placeholder text shown in the search bar.
    SearchPlaceholder => ("Ara...", "Search..."),
    /// Search scope pill label when searching only the active folder.
    SearchScopeActiveFolder => ("Bu Klasör", "This Folder"),
    /// Search scope pill label when searching across pinned folders.
    SearchScopePinnedFolders => ("Sabitlenen Klasörler", "Pinned Folders"),
    /// Search results parent location column header.
    ColumnLocation => ("Konum", "Location"),
    /// Progress state message while a search is running.
    Searching => ("Aranıyor...", "Searching..."),
    /// Empty-state message when a search yields no matches.
    SearchNoResults => ("Dosya bulunamadı", "No files found"),
    /// Context menu action to open the parent folder of a search result.
    OpenFileLocation => ("Dosya konumunu aç", "Open file location"),
    /// Status bar badge when the current folder's hot search index is warm.
    IndexStatusReady => ("İndeks: Güncel", "Index: Ready"),
    /// Status bar badge when the current folder's hot search index is warming up.
    IndexStatusIndexing => ("İndeks: Hazırlanıyor", "Index: Indexing"),

    /// Sidebar section header for Quick Access folders.
    QuickAccess => ("Hızlı Erişim", "Quick Access"),
    /// Desktop known folder label.
    Desktop => ("Masaüstü", "Desktop"),
    /// Downloads known folder label.
    Downloads => ("İndirilenler", "Downloads"),
    /// Documents known folder label.
    Documents => ("Belgeler", "Documents"),
    /// Pictures known folder label.
    Pictures => ("Resimler", "Pictures"),
    /// Music known folder label.
    Music => ("Müzik", "Music"),
    /// Videos known folder label.
    Videos => ("Videolar", "Videos"),
    /// Virtual "This PC" view label.
    ThisPc => ("Bu Bilgisayar", "This PC"),
    /// Fallback label for an unlabeled local disk drive.
    DriveLocal => ("Yerel Disk", "Local Disk"),
    /// Suffix for drive free space display.
    DriveFree => ("boş", "free"),
    /// Sidebar section header for pinned network shares.
    NetworkShares => ("Ağ Paylaşımları", "Network Shares"),
    /// Section header for Windows Network Locations (mapped drives, `NetHood`, media/network servers).
    NetworkLocations => ("Ağ Konumları", "Network locations"),
    /// Windows Network neighborhood browsing entry.
    Network => ("Ağ", "Network"),
    /// System Recycle Bin shortcut label.
    RecycleBin => ("Geri Dönüşüm Kutusu", "Recycle Bin"),
    /// Context menu action to empty the Windows Recycle Bin.
    EmptyRecycleBin => ("Geri Dönüşüm Kutusu'nu Boşalt", "Empty Recycle Bin"),
    /// Context menu action to restore a deleted item from Recycle Bin.
    RestoreItem => ("Geri Yükle", "Restore"),

    /// Create a new folder action.
    NewFolder => ("Yeni Klasör", "New Folder"),
    /// Open selected item action.
    Open => ("Aç", "Open"),
    /// Open selected folder in a new explorer tab.
    OpenInNewTab => ("Yeni Sekmede Aç", "Open in New Tab"),
    /// Copy selected file or folder path to the clipboard.
    CopyPath => ("Yolu Kopyala", "Copy Path"),
    /// Extract selected archive in place.
    ExtractHere => ("Buraya Ayıkla", "Extract Here"),
    /// Cut selected items action.
    Cut => ("Kes", "Cut"),
    /// Copy selected items action.
    Copy => ("Kopyala", "Copy"),
    /// Paste items from clipboard action.
    Paste => ("Yapıştır", "Paste"),
    /// Inline rename (`F2`) action.
    Rename => ("Yeniden Adlandır", "Rename"),
    /// Delete selected items action.
    Delete => ("Sil", "Delete"),
    /// Confirmation modal heading when moving items to the Recycle Bin.
    DeleteConfirmTitleRecycle => ("Geri Dönüşüm Kutusu'na Taşı", "Move to Recycle Bin"),
    /// Confirmation modal heading when permanently deleting items.
    DeleteConfirmTitlePermanent => ("Kalıcı Olarak Sil", "Permanently Delete"),
    /// Confirmation modal body message when moving items to the Recycle Bin.
    DeleteConfirmMessageRecycle => (
        "Seçili öğeleri Geri Dönüşüm Kutusu'na taşımak istiyor musunuz?",
        "Move the selected items to the Recycle Bin?"
    ),
    /// Confirmation modal body message when permanently deleting items.
    DeleteConfirmMessagePermanent => (
        "Seçili öğeleri kalıcı olarak silmek istiyor musunuz? Bu işlem geri alınamaz.",
        "Permanently delete the selected items? This action cannot be undone."
    ),
    /// Primary confirmation button for sending items to the Recycle Bin.
    DeleteConfirmButtonRecycle => ("Geri Dönüşüm'e Taşı", "Move to Recycle Bin"),
    /// Primary confirmation button for permanent deletion.
    DeleteConfirmButtonPermanent => ("Kalıcı Olarak Sil", "Delete Permanently"),
    /// Context menu action to pin a folder to Quick Access.
    PinToQuickAccess => ("Hızlı Erişime Sabitle", "Pin to Quick Access"),
    /// Context menu action to unpin a folder from Quick Access.
    UnpinFromQuickAccess => ("Hızlı Erişimden Kaldır", "Unpin from Quick Access"),
    /// Open native Windows Properties dialog action.
    Properties => ("Özellikler", "Properties"),
    /// Launch Windows Terminal / PowerShell in the target directory.
    OpenInTerminal => ("Terminalde Aç", "Open in Terminal"),
    /// Launch Visual Studio Code in the target directory.
    OpenInVsCode => ("VS Code ile Aç", "Open in VS Code"),
    /// Open the isolated classic Windows Shell context menu (`Shift+Right Click`).
    WindowsShellMenu => ("Windows Kabuk Menüsü", "Windows Shell Menu"),

    /// Sort menu button label.
    Sort => ("Sırala", "Sort"),
    /// View mode menu button label.
    View => ("Görünüm", "View"),
    /// Details table view mode label.
    ViewDetails => ("Ayrıntılar", "Details"),
    /// Compact list view mode label.
    ViewList => ("Liste", "List"),
    /// Large icons grid view mode label.
    ViewLargeIcons => ("Büyük Simgeler", "Large Icons"),
    /// File list Name column header.
    ColumnName => ("Ad", "Name"),
    /// File list Date Modified column header.
    ColumnModified => ("Değiştirme Tarihi", "Date Modified"),
    /// File list Type / Kind column header.
    ColumnKind => ("Tür", "Type"),
    /// File list Size column header.
    ColumnSize => ("Boyut", "Size"),
    /// Generic folder kind label.
    KindFolder => ("Klasör", "Folder"),
    /// Generic extensionless file kind label.
    KindFile => ("Dosya", "File"),
    /// Empty directory placeholder message.
    EmptyFolder => ("Bu klasör boş", "This folder is empty"),
    /// Filename validation error when the name is empty or whitespace-only.
    InvalidFilenameEmpty => ("Dosya adı boş olamaz", "Filename cannot be empty"),
    /// Filename validation error when the name contains illegal Win32 characters.
    InvalidFilenameChars => (
        "Dosya adı şu karakterleri içeremez: < > : \" / \\ | ? *",
        "Filename cannot contain: < > : \" / \\ | ? *"
    ),
    /// Filename validation error when the name ends with a space or dot.
    InvalidFilenameTrailing => (
        "Dosya adı boşluk veya nokta ile bitemez",
        "Filename cannot end with a space or dot"
    ),
    /// Filename validation error when the name matches a reserved Windows device name.
    InvalidFilenameReserved => (
        "Bu ad Windows tarafından ayrılmıştır",
        "This name is reserved by Windows"
    ),

    /// Preview drawer toggle label.
    Preview => ("Önizleme", "Preview"),
    /// Empty-state prompt shown in the preview drawer when nothing is selected.
    PreviewSelectPrompt => ("Önizlemek için bir dosya seçin", "Select a file to preview"),
    /// Banner shown when a text preview is truncated at 64 KB.
    PreviewTruncated => ("İlk 64 KB gösteriliyor", "Showing first 64 KB"),
    /// Summary card kind label for ZIP archives.
    PreviewZipArchive => ("ZIP Arşivi", "ZIP Archive"),
    /// Summary card detail label for ZIP archive entry count.
    PreviewArchiveEntries => ("Arşiv Öğeleri", "Archive Entries"),
    /// Summary card kind label for image files.
    PreviewImage => ("Görsel", "Image"),
    /// Summary card kind label for binary files.
    PreviewBinaryFile => ("İkili Dosya", "Binary File"),
    /// Summary card detail label for file extension.
    PreviewExtension => ("Uzantı", "Extension"),
    /// Notice shown when a text file has zero bytes.
    PreviewEmptyFile => ("Boş dosya", "Empty file"),
    /// Warning notice shown for cloud-only placeholders that are not hydrated.
    CloudPlaceholderNotice => (
        "Yalnızca bulutta depolanıyor (indirilmedi)",
        "Stored in cloud only (not downloaded)"
    ),
    /// Settings dialog title and button label.
    Settings => ("Ayarlar", "Settings"),
    /// Follow OS theme option label.
    ThemeSystem => ("Sistem", "System"),
    /// Light theme option label.
    ThemeLight => ("Açık", "Light"),
    /// Dark theme option label.
    ThemeDark => ("Koyu", "Dark"),
    /// Language preference label.
    Language => ("Dil", "Language"),
    /// Show hidden files toggle label.
    ShowHiddenFiles => ("Gizli Dosyaları Göster", "Show Hidden Files"),
    /// Status bar item count suffix.
    StatusItems => ("öğe", "items"),
    /// Status bar selected count suffix.
    StatusSelected => ("seçili", "selected"),
    /// Status bar loading indicator.
    Loading => ("Yükleniyor...", "Loading..."),

    /// AI Organizer panel title and toolbar button label.
    AiOrganizer => ("AI Organizer", "AI Organizer"),
    /// Context menu action to organize a folder with AI.
    AiOrganizeWithAi => ("AI ile Düzenle", "Organize with AI"),
    /// Default single-folder AI Organizer scope label.
    AiScopeCurrentFolder => ("Aktif Klasör", "Current Folder"),
    /// Step-1 local folder scan button label.
    AiScanFolder => ("Klasörü Tara", "Scan Folder"),
    /// Option allowing AI Organizer to rename ambiguous filenames.
    AiRenameAmbiguous => ("Belirsiz adları düzelt", "Rename ambiguous files"),
    /// Option excluding cloud-only placeholders from AI moves.
    AiExcludeCloudPlaceholders => (
        "Sadece bulutta duran dosyaları plan dışı bırak",
        "Exclude cloud-only placeholders from plan"
    ),
    /// Optional custom instruction input placeholder in AI Organizer.
    AiInstructionPlaceholder => ("Talimat (opsiyonel)", "Instruction (optional)"),
    /// Heading for the proposed AI organization plan.
    AiProposedPlan => ("Önerilen Plan", "Proposed Plan"),
    /// Badge shown on protected atomic project/app folders.
    AiProtectedProject => ("Korundu", "Protected"),
    /// Title of the mandatory 2-step cloud privacy confirmation gate.
    AiPrivacyGateTitle => ("Bulut Gizlilik Onayı", "Cloud Privacy Confirmation"),
    /// Checkbox controlling whether bounded summaries are sent to cloud AI.
    AiIncludeSnippets => (
        "Belirsiz dosya özetlerini buluta dahil et",
        "Include ambiguous file summaries to cloud"
    ),
    /// Button opening the outbound cloud payload inspection view.
    AiInspectPayload => ("Gönderilecek Özeti İncele", "Inspect Outbound Summary"),
    /// Button to execute the user-approved AI organization plan.
    AiApplyPlan => ("Uygula", "Apply"),
    /// Button to roll back the last committed AI transaction.
    AiUndo => ("Geri Al", "Undo"),
    /// Generic cancel action button label.
    AiCancel => ("İptal", "Cancel"),
    /// Startup banner prompting recovery of an incomplete AI WAL transaction.
    AiIncompleteRecoveryBanner => (
        "Yarım Kalan AI İşlemini Geri Al",
        "Undo Incomplete AI Operation"
    ),
    /// AI folder naming option matching the active UI language.
    AiLanguageUi => ("Arayüz dili", "UI language"),
    /// AI folder naming option matching existing folders in the target directory.
    AiLanguageExistingFolder => ("Mevcut klasör dili", "Existing folder language"),
    /// Multi-folder AI scope badge label.
    AiScopeMultiFolder => ("Çoklu Klasör", "Multi-Folder"),
    /// Button to add the active tab folder to AI scan roots.
    AiAddCurrentFolder => ("+ Aktif Klasörü Ekle", "+ Add Current Folder"),
    /// Heading for allowed target root folders in AI Organizer.
    AiTargetFolders => ("Hedef Klasörler", "Target Folders"),
    /// Button to reset allowed target roots to match source roots.
    AiResetTargets => ("Kaynağa Sıfırla", "Reset to Source"),
    /// Label for AI scan recursion depth selector.
    AiScanDepth => ("Tarama Derinliği", "Scan Depth"),
    /// Top-level only scan depth option.
    AiDepthTop => ("Yalnızca Üst", "Top Level"),
    /// Two-level scan depth option.
    AiDepthTwo => ("2 Seviye", "2 Levels"),
    /// Unlimited scan depth option.
    AiDepthUnlimited => ("Tümü", "All"),
    /// Label for AI organization style preset selector.
    AiPreset => ("Düzenleme Stili", "Preset"),
    /// General cleanup preset label.
    AiPresetGeneral => ("Genel", "General"),
    /// Downloads organizer preset label.
    AiPresetDownloads => ("İndirilenler", "Downloads"),
    /// Developer workspace preset label.
    AiPresetDeveloper => ("Geliştirici", "Developer"),
    /// Media and documents preset label.
    AiPresetMedia => ("Medya & Belge", "Media & Docs"),
    /// Option enabling Pass-2 bounded summaries for non-ambiguous files.
    AiDeepSummary => ("Derin Özet", "Deep Summary"),
    /// Label for AI destination folder naming language policy.
    AiFolderLanguageLabel => ("Klasör adları", "Folder names"),
    /// Progress message while scanning folders locally.
    AiScanning => ("Klasör taranıyor...", "Scanning folder..."),
    /// Progress message while waiting for AI provider plan response.
    AiPlanning => ("AI planı oluşturuluyor...", "Generating AI plan..."),
    /// Progress message while executing approved plan operations.
    AiExecuting => ("Plan uygulanıyor...", "Applying plan..."),
    /// Button to proceed from Cloud Privacy Gate to AI planning.
    AiProceedToPlan => ("Plana Geç", "Continue to Plan"),
    /// Label for estimated outbound prompt tokens.
    AiEstimatedTokens => ("Tahmini Girdi", "Estimated Input"),
    /// Label for scanned item count.
    AiItemsCount => ("Öğe", "Items"),
    /// Label for included snippet count.
    AiSnippetsCount => ("Özet", "Snippets"),
    /// Warning banner when `OneDrive` cloud-only placeholders are detected.
    AiCloudPlaceholderWarning => (
        "Bulut-yalnızca dosyalar algılandı (OneDrive)",
        "Cloud-only placeholders detected (OneDrive)"
    ),
    /// Badge for operations automatically renamed to avoid collisions.
    AiAutoRenamed => ("Otomatik adlandırıldı", "Auto-renamed"),
    /// Badge for operations skipped because an identical target already exists.
    AiSkippedExisting => ("Mevcut atlandı", "Skipped existing"),
    /// Heading shown after AI plan execution completes.
    AiDoneTitle => ("Düzenleme Tamamlandı", "Organization Complete"),
    /// Summary label for created directories count.
    AiCreatedDirs => ("Oluşturulan klasör", "Created folders"),
    /// Summary label for committed move count.
    AiCommittedMoves => ("Taşınan öğe", "Moved items"),
    /// Summary label for failed operations count.
    AiFailedOps => ("Başarısız işlem", "Failed operations"),
    /// Section heading for recent AI transactions that can be undone.
    AiRecentHistory => ("Son İşlemler (Geri Al)", "Recent Operations (Undo)"),
    /// Empty-state message when no AI transactions are recorded.
    AiNoHistory => ("Henüz kayıtlı AI işlemi yok", "No recorded AI operations yet"),
    /// Button to return to Idle configuration for a new AI scan.
    AiNewScan => ("Yeni Tarama", "New Scan"),
    /// Generic close button label.
    AiClose => ("Kapat", "Close"),
    /// Title of the outbound cloud payload inspection modal.
    AiPayloadPreviewTitle => (
        "Giden Bulut Özeti Önizlemesi",
        "Outbound Cloud Payload Preview"
    ),
    /// Tooltip/label for editing a proposed destination folder name.
    AiEditFolderName => ("Klasör adını düzenle", "Edit folder name"),
    /// Button to dismiss a notification banner.
    AiDismiss => ("Kapat", "Dismiss"),
    /// Unit label for committed/restored move counts in AI history and recovery banners.
    AiMovesCount => ("taşıma", "moves"),
    /// Unit label for removed/created directory counts in AI undo banners.
    AiDirsCount => ("klasör", "dirs"),
    /// Badge shown when AI plan execution was cancelled early.
    AiCancelled => ("İşlem kullanıcı tarafından iptal edildi", "Operation cancelled by user"),
    /// Label for system instruction in the outbound payload preview modal.
    AiSystemInstruction => ("Sistem Talimatı", "System Instruction"),
    /// Truncation notice when outbound payload preview exceeds 120 items.
    AiPayloadTruncated => ("Önizleme sınırlandı (ilk 120 öğe)", "Preview truncated (first 120 items)"),

    /// Settings section heading for AI provider profiles.
    SettingsProviderProfiles => ("AI Sağlayıcı Profilleri", "AI Provider Profiles"),
    /// Label for AI provider wire protocol selector.
    SettingsProviderKind => ("Sağlayıcı Türü", "Provider Type"),
    /// Label for AI provider base URL input.
    SettingsBaseUrl => ("Temel URL", "Base URL"),
    /// Label for AI model identifier input.
    SettingsModel => ("Model", "Model"),
    /// Label for Windows Credential Manager API key input.
    SettingsApiKey => (
        "API Anahtarı (Windows Kimlik Bilgisi)",
        "API Key (Windows Credential Manager)"
    ),
    /// Placeholder for API key input.
    SettingsApiKeyPlaceholder => (
        "Anahtar girin (yalnızca kasada saklanır)",
        "Enter key (stored in vault only)"
    ),
    /// Status badge when an API key is stored in Windows Credential Manager.
    SettingsApiKeySaved => ("Anahtar kasada kayıtlı", "Key saved in vault"),
    /// Button to store the entered API key in Windows Credential Manager.
    SettingsSaveKey => ("Anahtarı Kaydet", "Save Key"),
    /// Button to remove the stored API key from Windows Credential Manager.
    SettingsClearKey => ("Anahtarı Sil", "Clear Key"),
    /// Toggle label marking a provider profile as a local endpoint.
    SettingsLocalEndpoint => (
        "Yerel uç nokta (Ollama / LM Studio)",
        "Local endpoint (Ollama / LM Studio)"
    ),
    /// Button to add a new AI provider profile.
    SettingsAddProfile => ("+ Yeni Profil", "+ New Profile"),
    /// Settings section label for UI theme.
    SettingsTheme => ("Tema", "Theme"),
    /// Settings label for thumbnail cache RAM cap in MB.
    SettingsThumbCacheMb => ("Küçük Resim Önbelleği (MB)", "Thumbnail Cache (MB)"),
    /// Settings label for hot search index RAM cap in MB.
    SettingsSearchIndexMb => ("Arama İndeksi (MB)", "Search Index (MB)"),
    /// Settings label for retained AI undo journal count.
    SettingsJournalRetention => ("AI Geri Alma Günlüğü Limiti", "AI Undo Journal Limit"),
    /// Button to persist settings atomically.
    SettingsSave => ("Kaydet", "Save"),

    /// Properties modal label for item type/kind.
    PropsType => ("Tür", "Type"),
    /// Properties modal label for parent folder location.
    PropsLocation => ("Konum", "Location"),
    /// Properties modal label for total size.
    PropsSize => ("Boyut", "Size"),
    /// Properties modal label for folder item counts.
    PropsContains => ("İçerik", "Contains"),
    /// Properties modal label for creation timestamp.
    PropsCreated => ("Oluşturulma", "Created"),
    /// Properties modal label for last modification timestamp.
    PropsModified => ("Değiştirilme", "Modified"),
    /// Properties modal label for last access timestamp.
    PropsAccessed => ("Son Erişim", "Accessed"),
    /// Properties modal label for shortcut target path.
    PropsTarget => ("Hedef", "Target"),
    /// Properties modal label for Win32 file attributes section.
    PropsAttributes => ("Öznitelikler", "Attributes"),
    /// Properties modal checkbox label for Read-only attribute.
    PropsReadOnly => ("Salt okunur", "Read-only"),
    /// Properties modal checkbox label for Hidden attribute.
    PropsHidden => ("Gizli", "Hidden"),
    /// Properties modal badge label for System attribute.
    PropsSystem => ("Sistem", "System"),
    /// Properties modal progress text while calculating recursive folder size.
    PropsCalculating => ("Hesaplanıyor...", "Calculating..."),
    /// Properties modal plural files unit label.
    PropsFilesCount => ("dosya", "files"),
    /// Properties modal plural folders unit label.
    PropsFoldersCount => ("klasör", "folders"),
    /// Properties modal button to open the classic Win32 Properties dialog.
    PropsWindowsDialog => ("Windows Özellikleri", "Windows Properties"),
    /// Properties modal bytes unit label.
    PropsBytes => ("bayt", "bytes"),
    /// Properties modal feedback after copying path to clipboard.
    PropsCopied => ("Kopyalandı", "Copied"),

    /// Toolbar button label to add a simultaneous split pane (up to 6).
    SplitPane => ("Böl", "Split"),
    /// Context menu action to open a folder in a new simultaneous split pane.
    OpenInSplitPane => ("Yeni Panelde Aç", "Open in Split Pane"),
    /// Tooltip/label for closing a split pane.
    CloseSplitPane => ("Paneli Kapat", "Close Pane"),

    /// Dedicated sidebar category for Linux / WSL distributions.
    Linux => ("Linux", "Linux"),
    /// Heading on the Linux / WSL landing page.
    WslDistributions => ("WSL Dağıtımları", "WSL Distributions"),
    /// Empty-state hint shown when no WSL distributions are installed.
    LinuxEmptyHint => (
        "Kurulu WSL Linux dağıtımı bulunamadı.",
        "No installed WSL Linux distributions found."
    ),
    /// Empty-state hint on the dedicated Network Locations view.
    NetworkLocationsEmpty => (
        "Kayıtlı ağ konumu veya eşlenmiş sürücü bulunamadı.",
        "No network locations or mapped drives found."
    ),

    /// Fluent 2 Access Denied modal heading.
    AccessDeniedTitle => ("Klasör Erişimi Engellendi", "Folder Access Denied"),
    /// Fluent 2 Access Denied modal body explanation.
    AccessDeniedMessage => (
        "Bu konuma erişmek veya bu işlemi gerçekleştirmek için yönetici izni gerekiyor.",
        "Administrator permission is required to access this location or complete this operation."
    ),
    /// Action button to launch an elevated `ExplorerRS` window for the restricted path.
    AccessDeniedOpenAsAdmin => ("Yönetici Olarak Aç", "Open as Administrator"),
    /// Action button to retry the failed file operation with Windows UAC elevation.
    AccessDeniedRetryElevated => ("Yönetici İzniyle Dene", "Retry as Administrator"),
    /// Generic Close button label.
    Close => ("Kapat", "Close"),

    /// Context menu action to permanently delete selected items inside Recycle Bin.
    RecycleBinDeletePermanent => ("Kalıcı Olarak Sil", "Delete Permanently"),

    /// Settings tab: General preferences & default file explorer.
    SettingsTabGeneral => ("Genel", "General"),
    /// Settings tab: Customizable keyboard shortcuts.
    SettingsTabShortcuts => ("Kısayollar", "Shortcuts"),
    /// Settings tab: AI providers & credentials.
    SettingsTabAi => ("Yapay Zeka", "AI Providers"),
    /// Settings section heading for Windows default file manager registration.
    SettingsDefaultExplorer => ("Varsayılan Dosya Gezgini", "Default File Explorer"),
    /// Settings explanation for HKCU default explorer registration.
    SettingsDefaultExplorerDesc => (
        "Klasörleri ve sürücüleri otomatik olarak ExplorerRS ile aç (yönetici izni gerekmez, tek tıkla geri alınabilir).",
        "Open folders and drives with ExplorerRS automatically (no admin required, reversible in one click)."
    ),
    /// Button to register `ExplorerRS` as the default file explorer.
    SettingsSetDefaultExplorer => ("ExplorerRS'yi Varsayılan Yap", "Set ExplorerRS as Default"),
    /// Button to restore Windows File Explorer as default.
    SettingsRestoreWindowsExplorer => ("Windows Gezgini'ne Dön", "Restore Windows Explorer"),
    /// Button to open Windows 11 Default Apps Settings directly on `ExplorerRS`.
    SettingsOpenWindowsDefaultApps => ("Windows Varsayılan Uygulamalar", "Windows Default Apps"),
    /// Status badge when `ExplorerRS` is registered as default file explorer.
    SettingsDefaultExplorerActive => ("Varsayılan olarak etkin", "Active as default"),
    /// Status badge when standard Windows Explorer is the default handler.
    SettingsDefaultExplorerInactive => ("Windows Gezgini varsayılan", "Windows Explorer is default"),

    /// Prompt shown while listening for a new shortcut key combination.
    ShortcutPressKeys => ("Yeni tuşlara basın...", "Press new keys..."),
    /// Button to reset a single shortcut back to its default binding.
    ShortcutReset => ("Sıfırla", "Reset"),
    /// Button to reset all custom shortcuts back to defaults.
    ShortcutResetAll => ("Tümünü Sıfırla", "Reset All"),
    /// Shortcut label for cycling to the next tab.
    ShortcutNextTab => ("Sonraki Sekme", "Next Tab"),
    /// Shortcut label for opening a new window.
    ShortcutNewWindow => ("Yeni Pencere", "New Window"),
    /// Shortcut label for focusing the address bar.
    ShortcutFocusAddress => ("Adres Çubuğuna Odaklan", "Focus Address Bar"),
    /// Shortcut label for focusing the search box.
    ShortcutFocusSearch => ("Arama Kutusuna Odaklan", "Focus Search"),
    /// Shortcut label for focusing the next split pane.
    ShortcutFocusNextPane => ("Sonraki Panele Geç", "Focus Next Pane"),

    /// Workspaces feature title and switcher label.
    Workspaces => ("Çalışma Alanları", "Workspaces"),
    /// Button to create a new workspace from the current window layout.
    WorkspaceNew => ("Yeni Çalışma Alanı", "New Workspace"),
    /// Button to confirm creating a workspace.
    WorkspaceCreate => ("Oluştur", "Create"),
    /// Button to switch to a saved workspace.
    WorkspaceSwitch => ("Geç", "Switch"),
    /// Button to snapshot the current window layout into the active workspace.
    WorkspaceSaveCurrent => ("Mevcut Düzeni Kaydet", "Save Current Layout"),
    /// Button to duplicate a saved workspace.
    WorkspaceDuplicate => ("Çoğalt", "Duplicate"),
    /// Button to edit a workspace's name, color, icon, or description.
    WorkspaceEdit => ("Düzenle", "Edit"),
    /// Input placeholder for workspace name.
    WorkspaceNamePlaceholder => ("Çalışma alanı adı...", "Workspace name..."),
    /// Input placeholder for workspace description.
    WorkspaceDescPlaceholder => ("Açıklama (opsiyonel)...", "Description (optional)..."),
    /// Label for workspace color picker.
    WorkspaceColor => ("Renk", "Color"),
    /// Label for workspace icon picker.
    WorkspaceIconLabel => ("Simge", "Icon"),
    /// Sidebar section header for active workspace bookmarks.
    WorkspaceBookmarks => ("Alan Yer İmleri", "Workspace Bookmarks"),
    /// Button to pin the currently open folder to the active workspace.
    WorkspacePinCurrent => ("Bu Klasörü Alana Ekle", "Pin Folder to Workspace"),
    /// Active workspace indicator badge.
    WorkspaceActive => ("Aktif", "Active"),
    /// Empty-state message in the Workspaces manager.
    WorkspaceEmpty => (
        "Henüz kayıtlı çalışma alanı yok. Sekmelerinizi, bölünmüş panellerinizi ve yer imlerinizi tek tıkla kaydedin.",
        "No saved workspaces yet. Save your tabs, split panes, and folder bookmarks in one click."
    ),
    /// Tab count unit label inside workspace cards.
    WorkspaceTabsCount => ("sekme", "tabs"),
    /// Split pane count unit label inside workspace cards.
    WorkspacePanesCount => ("panel", "panes"),
    /// Placeholder label when no workspace is currently active.
    WorkspaceNoActive => ("Çalışma Alanı Yok", "No Workspace"),

    /// Visual badge shown when dragging items to move them.
    TransferMoving => ("Taşınıyor", "Moving"),
    /// Visual badge shown when dragging items to copy them.
    TransferCopying => ("Kopyalanıyor", "Copying"),
    /// Live progress badge shown while files or Recycle Bin items are being deleted.
    DeletingProgress => ("Siliniyor", "Deleting"),
    /// Live progress badge shown while extracting archive entries for copy or drag-and-drop.
    ExtractingProgress => ("Çıkarılıyor", "Extracting"),
    /// Live progress badge shown while emptying the entire Recycle Bin.
    EmptyingRecycleBin => ("Geri Dönüşüm Kutusu boşaltılıyor...", "Emptying Recycle Bin..."),

    /// Settings label for Preview pane width preset.
    SettingsPreviewSize => ("Önizleme Boyutu", "Preview Size"),
    /// Small preview pane preset.
    PreviewSizeSmall => ("Küçük", "Small"),
    /// Medium preview pane preset.
    PreviewSizeMedium => ("Orta", "Medium"),
    /// Large preview pane preset.
    PreviewSizeLarge => ("Büyük", "Large"),
    /// Settings toggle for displaying file extensions.
    SettingsShowFileExtensions => ("Dosya Uzantılarını Göster", "Show File Extensions"),
    /// Settings label for maximum pinned folders in Quick Access (`None` = unlimited).
    SettingsMaxPinnedFolders => ("Maks. Sabitlenen Klasör", "Max Pinned Folders"),
    /// Label indicating unlimited pinned folders.
    Unlimited => ("Sınırsız", "Unlimited"),
    /// Settings toggle for asking confirmation before moving items to Recycle Bin.
    SettingsConfirmMoveToRecycle => ("Geri Dönüşüm Kutusuna Taşırken Sor", "Confirm Move to Recycle Bin"),
    /// Settings toggle for asking confirmation before permanently deleting items in Recycle Bin.
    SettingsConfirmRecycleDelete => ("Geri Dönüşüm Kutusunda Kalıcı Silerken Sor", "Confirm Permanent Delete in Recycle Bin"),
    /// Settings tab for customizing Right-Click, Shift+Right-Click, and `New >` menus.
    SettingsTabContextMenu => ("Sağ Tık & Yeni", "Context & New"),
    /// Section heading for normal Right-Click items in Settings.
    ContextMenuNormalItems => ("Sağ Tık Menüsü Öğeleri", "Right-Click Menu Items"),
    /// Section heading for Shift + Right-Click extra items in Settings.
    ContextMenuShiftItems => ("Shift + Sağ Tık Ekstra Öğeler", "Shift + Right-Click Extra Items"),
    /// Section heading for user-defined custom Right-Click commands.
    ContextMenuCustomItems => ("Özel Sağ Tık Öğeleri", "Custom Right-Click Items"),
    /// Section heading for `New >` submenu items in Settings.
    NewMenuItems => ("Yeni > Menüsü Öğeleri", "New > Menu Items"),
    /// Button to add a custom item to context menu or `New >` menu.
    AddCustomItem => ("Ekle", "Add"),
    /// Right-click `New >` cascading submenu label.
    ContextMenuNew => ("Yeni", "New"),
    /// `New > Text Document` default label.
    NewTextDocument => ("Metin Belgesi", "Text Document"),
    /// Shift + Right-Click `Open PowerShell here` action.
    OpenPowerShellHere => ("PowerShell'i Burada Aç", "Open PowerShell here"),
    /// Context menu action to run an executable as Windows Administrator.
    RunAsAdmin => ("Yönetici olarak çalıştır", "Run as administrator"),
    /// Shift + Right-Click action to run an executable as a different Windows user.
    RunAsDifferentUser => ("Farklı kullanıcı olarak çalıştır", "Run as different user"),
    /// Context menu action to create a `.lnk` Windows shortcut beside the selected item.
    CreateShortcut => ("Kısayol oluştur", "Create shortcut"),
    /// Context menu action to undo the last rename, move, or recycle deletion.
    UndoAction => ("Geri Al", "Undo"),
    /// Toolbar button to pin the active folder to Quick Access.
    PinFolder => ("Klasörü Sabitle", "Pin Folder"),
    /// Toolbar button state when the active folder is already pinned.
    PinnedFolder => ("Sabitlendi", "Pinned"),
    /// Sidebar divider heading for user-pinned folders below Videos.
    PinnedFolders => ("Sabitlenenler", "Pinned"),
    /// Remote FTP/SFTP connection dialog title.
    RemoteConnectTitle => ("FTP / SFTP Bağlantısı", "FTP / SFTP Connection"),
    /// Remote FTP/SFTP username input label.
    RemoteUsername => ("Kullanıcı Adı", "Username"),
    /// Remote FTP/SFTP password input label.
    RemotePassword => ("Parola", "Password"),
    /// Remote FTP/SFTP connect button.
    RemoteConnect => ("Bağlan", "Connect"),
    /// Anonymous FTP login button.
    RemoteAnonymous => ("Anonim Bağlan", "Connect Anonymously"),
    /// Friendly name for Windows Home virtual shell folder (`::{F874310E-...}`).
    WindowsHome => ("Giriş", "Home"),
    /// Elevated Administrator window indicator badge.
    AdminBadge => ("Yönetici", "Admin"),
    /// Video preview frame badge label.
    KindVideo => ("Video", "Video"),
    /// Audio file preview badge label.
    KindAudio => ("Ses Dosyası", "Audio"),
    /// PDF document preview badge label.
    KindPdf => ("PDF Belgesi", "PDF Document"),
    /// Office document preview badge label.
    KindDocument => ("Belge", "Document"),
    /// Source code / text preview badge label.
    KindCode => ("Kod / Metin", "Code / Text"),
    /// Shortcut preview badge label.
    KindShortcut => ("Kısayol", "Shortcut"),
    /// Executable preview badge label.
    KindApplication => ("Uygulama", "Application"),
    /// Shift-only badge toggle label for custom context menu items.
    ShiftOnlyLabel => ("Sadece Shift", "Shift only"),
    /// Generic enabled state label.
    EnabledLabel => ("Açık", "On"),
    /// Generic disabled state label.
    DisabledLabel => ("Kapalı", "Off"),
    /// Settings heading for default directory sort order.
    SettingsDefaultSort => ("Varsayılan Dosya Sıralaması", "Default File Sort"),
    /// Settings heading for default Windows-style grouping.
    SettingsDefaultGroupBy => ("Varsayılan Gruplandırma", "Default Group By"),
    /// Sort preset: Date Modified descending (newest first).
    SortNewestFirst => ("Önce En Yeni", "Newest First"),
    /// Sort preset: Date Modified ascending (oldest first).
    SortOldestFirst => ("Önce En Eski", "Oldest First"),
    /// Sort preset: Name ascending (A-Z).
    SortNameAsc => ("Ad (A–Z)", "Name (A–Z)"),
    /// Sort preset: Name descending (Z-A).
    SortNameDesc => ("Ad (Z–A)", "Name (Z–A)"),
    /// Sort preset: Size descending (largest first).
    SortLargestFirst => ("Önce En Büyük", "Largest First"),
    /// Sort column: Random shuffled order.
    SortRandom => ("Rastgele", "Random"),
    /// Sort direction: Ascending.
    SortAscending => ("Artan", "Ascending"),
    /// Sort direction: Descending.
    SortDescending => ("Azalan", "Descending"),
    /// Toolbar/Settings grouping section title.
    GroupByTitle => ("Gruplandır", "Group by"),
    /// Group By: None (flat list).
    GroupByNone => ("Yok", "None"),
    /// Group By: Date Modified with Windows-style bucket example.
    GroupByDateModified => (
        "Değiştirme Tarihi (Bugün, Dün...)",
        "Date Modified (Today, Yesterday...)"
    ),
    /// Group By: Date Modified short label for toolbar popover.
    GroupByDateShort => ("Değiştirme Tarihi", "Date Modified"),
    /// Windows-style date group header: Today.
    GroupToday => ("Bugün", "Today"),
    /// Windows-style date group header: Yesterday.
    GroupYesterday => ("Dün", "Yesterday"),
    /// Windows-style date group header: Earlier this week.
    GroupEarlierThisWeek => ("Bu haftanın başlarında", "Earlier this week"),
    /// Windows-style date group header: Last week.
    GroupLastWeek => ("Geçen hafta", "Last week"),
    /// Windows-style date group header: Earlier this month.
    GroupEarlierThisMonth => ("Bu ayın başlarında", "Earlier this month"),
    /// Windows-style date group header: Last month.
    GroupLastMonth => ("Geçen ay", "Last month"),
    /// Windows-style date group header: Earlier this year.
    GroupEarlierThisYear => ("Bu yılın başlarında", "Earlier this year"),
    /// Windows-style date group header: A long time ago.
    GroupLongTimeAgo => ("Uzun zaman önce", "A long time ago"),
    /// Windows-style date group header: Unspecified date.
    GroupUnspecified => ("Belirtilmemiş", "Unspecified"),
    /// Size group header: Empty (0 KB).
    GroupSizeEmpty => ("Boş (0 KB)", "Empty (0 KB)"),
    /// Size group header: Tiny (0 - 16 KB).
    GroupSizeTiny => ("Çok Küçük (0 – 16 KB)", "Tiny (0 – 16 KB)"),
    /// Size group header: Small (16 KB - 1 MB).
    GroupSizeSmall => ("Küçük (16 KB – 1 MB)", "Small (16 KB – 1 MB)"),
    /// Size group header: Medium (1 - 128 MB).
    GroupSizeMedium => ("Orta (1 – 128 MB)", "Medium (1 – 128 MB)"),
    /// Size group header: Large (128 MB - 1 GB).
    GroupSizeLarge => ("Büyük (128 MB – 1 GB)", "Large (128 MB – 1 GB)"),
    /// Size group header: Huge (1 - 4 GB).
    GroupSizeHuge => ("Çok Büyük (1 – 4 GB)", "Huge (1 – 4 GB)"),
    /// Size group header: Gigantic (> 4 GB).
    GroupSizeGigantic => ("Devasa (> 4 GB)", "Gigantic (> 4 GB)"),
    /// Group header for folders when grouped by type or size.
    GroupFolders => ("Klasörler", "Folders"),
    /// Group header for symbols/other names.
    GroupOther => ("Diğer", "Other"),
    /// Action to re-randomize order when Random sort is active.
    ReshuffleRandom => ("Yeniden Karıştır", "Reshuffle"),
    /// Localized word appended on copy collisions (`Folder - Copy`, `Klasör - Kopya`).
    CopySuffixWord => ("Kopya", "Copy"),
    /// Section heading for USB / OTG / MTP / PTP portable devices under This PC.
    PortableDevices => ("USB & Taşınabilir Cihazlar", "USB & Portable Devices"),
    /// Fallback label for removable USB / OTG storage drives.
    RemovableDrive => ("USB / Çıkarılabilir Disk", "USB / Removable Drive"),
    /// Subtitle label for a connected portable device (phone, camera, OTG).
    PortableDevice => ("Taşınabilir Cihaz", "Portable Device"),
    /// Category label shown in Search results for Windows 11 Settings pages (`ms-settings:*`).
    WindowsSettingsCategory => ("Windows Ayarları", "Windows Settings"),
    /// Settings toggle to show/hide detailed EXIF, video, audio, document, and app metadata in Preview.
    SettingsShowPreviewMetadata => (
        "Önizlemede Detaylı Metadata Göster (EXIF, Video, Ses, Belge)",
        "Show Detailed Preview Metadata (EXIF, Video, Audio, Docs)"
    ),
    /// Settings section heading for custom top address bar commands (`cmd`, `pwsh`, etc.).
    SettingsAddressBarCommands => ("Adres Çubuğu Komutları", "Address Bar Commands"),
    /// Explanatory description under Address Bar Commands in Settings.
    SettingsAddressBarCommandsDesc => (
        "Üst adres çubuğuna \"cmd\", \"powershell\", \"wt\", \"code\", \"wsl\" veya kendi özel komutunuzu yazıp Enter'a basarak açık klasörde çalıştırın.",
        "Type \"cmd\", \"powershell\", \"wt\", \"code\", \"wsl\", or your own trigger in the address bar and press Enter to launch in the open folder."
    ),
    /// Preview metadata section: General file properties.
    MetaSectionGeneral => ("Genel Bilgiler", "General"),
    /// Preview metadata section: Photo & EXIF camera data.
    MetaSectionPhoto => ("Fotoğraf & EXIF", "Photo & EXIF"),
    /// Preview metadata section: Video stream technical details.
    MetaSectionVideo => ("Video Özellikleri", "Video Details"),
    /// Preview metadata section: Audio / music stream & tag details.
    MetaSectionAudio => ("Ses & Müzik", "Audio & Music"),
    /// Preview metadata section: Office / PDF document properties.
    MetaSectionDocument => ("Belge Bilgileri", "Document Info"),
    /// Preview metadata section: Executable / DLL version properties.
    MetaSectionApplication => ("Uygulama Bilgileri", "Application Info"),
    /// Preview metadata section: Folder contents summary.
    MetaSectionFolder => ("Klasör Özeti", "Folder Summary"),
    /// Preview status while recursively calculating a folder's real byte size.
    MetaCalculatingSize => ("Boyut hesaplanıyor...", "Calculating size..."),
    /// Preview metadata label for detected binary magic-byte format signature.
    MetaFormatSignature => ("Algılanan Biçim", "Detected Format"),
    /// Preview metadata toggle pill label in the Preview header.
    PreviewMetadataLabel => ("Metadata", "Metadata"),
}

/// Returns the static localized UI string for `(locale, key)` with zero heap allocation.
///
/// # Examples
///
/// ```
/// use explorer_core::{Locale, TextKey, tr};
///
/// assert_eq!(tr(Locale::Tr, TextKey::ThisPc), "Bu Bilgisayar");
/// assert_eq!(tr(Locale::En, TextKey::ThisPc), "This PC");
/// ```
#[must_use]
pub const fn tr(locale: Locale, key: TextKey) -> &'static str {
    match locale {
        Locale::Tr => tr_turkish(key),
        Locale::En => tr_english(key),
    }
}

/// Formats a byte count into a human-readable string using binary (`1024`-based) units and the
/// locale's decimal separator (`','` for [`Locale::Tr`], `'.'` for [`Locale::En`]).
///
/// Values below `1024` are rendered as whole bytes (for example `"512 B"`). Larger values are
/// rounded half-up to one decimal place using exact integer arithmetic without floating-point
/// precision loss (for example `1536` -> `"1,5 KB"` in Turkish and `"1.5 KB"` in English).
///
/// # Examples
///
/// ```
/// use explorer_core::{Locale, format_bytes};
///
/// assert_eq!(format_bytes(512, Locale::En), "512 B");
/// assert_eq!(format_bytes(1536, Locale::Tr), "1,5 KB");
/// assert_eq!(format_bytes(1536, Locale::En), "1.5 KB");
/// ```
#[must_use]
pub fn format_bytes(bytes: u64, locale: Locale) -> CompactString {
    if bytes < 1024 {
        return format_compact!("{bytes} B");
    }

    let mut unit_idx: usize = 1;
    let mut divisor: u64 = 1024;
    while unit_idx + 1 < BYTE_UNITS.len() {
        let Some(next_divisor) = divisor.checked_mul(1024) else {
            break;
        };
        if bytes < next_divisor {
            break;
        }
        divisor = next_divisor;
        unit_idx += 1;
    }

    let mut whole = bytes / divisor;
    let rem = bytes % divisor;
    // Exact half-up rounding to 1 decimal place using `u128` to prevent overflow for all `u64`.
    let mut tenths = ((u128::from(rem) * 10) + u128::from(divisor / 2)) / u128::from(divisor);
    if tenths >= 10 {
        whole += 1;
        tenths = 0;
    }

    // Promote values that rounded up to `1024.0` into the next unit when available.
    if whole >= 1024 && unit_idx + 1 < BYTE_UNITS.len() {
        whole = 1;
        tenths = 0;
        unit_idx += 1;
    }

    let sep = locale.decimal_separator();
    let unit = BYTE_UNITS[unit_idx];
    format_compact!("{whole}{sep}{tenths} {unit}")
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{Locale, TextKey, detect_system_locale, format_bytes, locale_from_lang_id, tr};

    #[test]
    fn all_text_keys_return_non_empty_strings_for_tr_and_en() {
        assert_ne!(TextKey::ALL, []);
        for &key in TextKey::ALL {
            let tr_str = tr(Locale::Tr, key);
            let en_str = tr(Locale::En, key);
            assert!(
                !tr_str.trim().is_empty(),
                "Turkish translation for {key:?} must be non-empty"
            );
            assert!(
                !en_str.trim().is_empty(),
                "English translation for {key:?} must be non-empty"
            );
        }
        // Spot-check distinct Turkish vs English labels so locales cannot silently alias.
        assert_eq!(tr(Locale::Tr, TextKey::ThisPc), "Bu Bilgisayar");
        assert_eq!(tr(Locale::En, TextKey::ThisPc), "This PC");
        assert_eq!(tr(Locale::Tr, TextKey::Downloads), "İndirilenler");
        assert_eq!(tr(Locale::En, TextKey::Downloads), "Downloads");
        assert_eq!(tr(Locale::Tr, TextKey::AiApplyPlan), "Uygula");
        assert_eq!(tr(Locale::En, TextKey::AiApplyPlan), "Apply");
        assert_eq!(Locale::Tr.code(), "tr");
        assert_eq!(Locale::En.code(), "en");
    }

    #[test]
    fn format_bytes_respects_locale_decimal_separator() {
        assert_eq!(format_bytes(1536, Locale::Tr), "1,5 KB");
        assert_eq!(format_bytes(1536, Locale::En), "1.5 KB");
    }

    #[rstest]
    #[case(0, Locale::En, "0 B")]
    #[case(0, Locale::Tr, "0 B")]
    #[case(512, Locale::En, "512 B")]
    #[case(512, Locale::Tr, "512 B")]
    #[case(1023, Locale::En, "1023 B")]
    #[case(1024, Locale::En, "1.0 KB")]
    #[case(1024, Locale::Tr, "1,0 KB")]
    #[case(1_048_575, Locale::En, "1.0 MB")]
    #[case(1_048_575, Locale::Tr, "1,0 MB")]
    #[case(1_048_576, Locale::En, "1.0 MB")]
    #[case(3_355_443, Locale::En, "3.2 MB")]
    #[case(3_355_443, Locale::Tr, "3,2 MB")]
    #[case(1_610_612_736, Locale::En, "1.5 GB")]
    #[case(1_610_612_736, Locale::Tr, "1,5 GB")]
    #[case(1_099_511_627_776, Locale::En, "1.0 TB")]
    #[case(1_099_511_627_776, Locale::Tr, "1,0 TB")]
    #[case(u64::MAX, Locale::En, "16.0 EB")]
    #[case(u64::MAX, Locale::Tr, "16,0 EB")]
    fn format_bytes_scales_units_and_rounds_without_overflow(
        #[case] bytes: u64,
        #[case] locale: Locale,
        #[case] expected: &str,
    ) {
        assert_eq!(format_bytes(bytes, locale), expected);
    }

    #[rstest]
    #[case(0x041F, Locale::Tr)]
    #[case(0x001F, Locale::Tr)]
    #[case(0x081F, Locale::Tr)]
    #[case(0x0409, Locale::En)]
    #[case(0x0809, Locale::En)]
    #[case(0x0407, Locale::En)]
    #[case(0x0000, Locale::En)]
    #[case(0xFFFF, Locale::En)]
    fn locale_from_lang_id_maps_turkish_primary_language_only(
        #[case] lang_id: u16,
        #[case] expected: Locale,
    ) {
        assert_eq!(locale_from_lang_id(lang_id), expected);
    }

    #[test]
    fn detect_system_locale_matches_win32_ui_language_id() {
        let expected = locale_from_lang_id(explorer_fs::system_ui_language_id());
        assert_eq!(detect_system_locale(), expected);
    }
}
