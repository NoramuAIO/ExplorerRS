//! Low-memory Win32 filesystem primitives, directory streaming, watching, archives, and
//! credential storage for `ExplorerRS`.

#![deny(missing_docs)]

pub mod archive;
pub mod clipboard;
pub mod credentials;
pub mod default_explorer;
pub mod device_monitor;
pub mod drag_drop;
pub mod error;
pub mod fast_ops;
pub mod icons;
pub mod metadata;
pub mod model;
pub mod ops;
pub mod path;
pub mod reader;
pub mod recycle_bin;
pub mod remote;
pub mod shell_extensions;
pub mod watcher;
pub mod wsl;

pub use archive::{
    extract_archive_all, extract_archive_entry_to_temp, extract_office_preview_text,
    extract_zip_entries, is_supported_archive_ext, list_archive_dir, list_zip_dir,
    stage_archive_entries_for_transfer,
};
pub use clipboard::{
    SystemClipboardFiles, SystemClipboardOp, clear_clipboard_if_sequence,
    clipboard_sequence_number, has_clipboard_files, read_clipboard_files, write_clipboard_files,
};
pub use credentials::{
    CREDENTIAL_TARGET_PREFIX, CredentialStore, MemoryCredentialStore, WindowsCredentialStore,
};
pub use default_explorer::{
    is_default_file_explorer, open_windows_default_apps_settings,
    register_app_in_windows_default_apps, restore_windows_default_explorer,
    set_as_default_file_explorer,
};
pub use device_monitor::{DeviceChangeEvent, DeviceMonitor};
pub use drag_drop::{
    DropEffect, DropSink, DropTargetRegistration, OleDragDropBridge, is_alt_or_win_key_down,
    is_left_mouse_button_down,
};
pub use error::FsError;
pub use fast_ops::{
    FastBatchOutcome, RecycleDeleteOutcome, delete_recycle_bin_item,
    delete_recycle_bin_items_parallel, fast_copy_paths, fast_copy_paths_with_copy_label,
    fast_delete_permanent, fast_move_paths, is_process_elevated, launch_executable_fast,
    open_folder_as_admin, pin_to_windows_quick_access, resolve_unique_copy_destination,
};
pub use icons::{
    DEFAULT_ICON_CACHE_BYTES, DEFAULT_THUMBNAIL_CACHE_BYTES, IconCache, RgbaImage, ThumbnailCache,
    is_per_file_icon_ext, thumbnail_flags_for,
};
pub use metadata::{
    FileMetadataReport, MetadataField, MetadataSection, MetadataSectionKind,
    detect_format_signature, extract_file_metadata,
};
pub use model::{
    DriveInfo, DriveKind, EntryFlags, ExtId, ExtInterner, FileEntry, Location, NetworkLocation,
    PortableDevice, QuickAccessKind, RemoteScheme, ShellEntry,
};
pub use ops::{
    ShellOpKind, ShellOpWorker, empty_recycle_bin, invoke_shell_item_verb,
    invoke_shell_item_verb_async, local_utc_offset_secs, move_cross_volume_safe,
    move_same_volume_atomic, open_path_default, open_path_default_async, open_properties_dialog,
    open_properties_dialog_async, open_shell_target, open_shell_target_async,
    open_system_recycle_bin, replace_file_atomic, set_file_read_only_hidden, system_ui_language_id,
    unpin_from_windows_quick_access,
};
pub use path::{canonicalize_win32, to_extended_win32_path};
pub use reader::{
    DirChunk, ReadOptions, active_logical_drives_mask, clear_network_discovery_cache,
    is_drive_accessible, is_filesystem_parsing_name, is_recycle_bin_disk_path,
    known_quick_access_dirs, list_drives, list_network_locations, list_portable_devices,
    list_shell_namespace, list_windows_pinned_folders, resolve_shortcut_target, stream_directory,
    stream_shell_namespace, visit_directory_fast,
};
pub use recycle_bin::{
    RecycleMetadata, cleanup_recycle_metadata_file, current_user_sid_string,
    find_most_recent_recycled_entry, list_recycle_bin_fast, parse_recycle_i_bytes,
    restore_most_recent_recycled_path, restore_recycle_bin_item_fast,
};
pub use remote::{
    ParsedRemoteUrl, RemoteError, create_remote_dir, delete_remote_entry,
    download_remote_file_to_temp, format_remote_uri, join_remote_path, list_remote_dir,
    load_remote_password, normalize_remote_path, parse_remote_url, remote_credential_key,
    save_remote_password, upload_remote_file,
};
pub use shell_extensions::{
    DiscoveredShellTool, NewItemTemplate, NewTemplatePayload, ShellToolScope,
    create_new_custom_file, create_new_from_template, create_windows_shortcut,
    discover_new_item_templates, discover_shell_tools, extract_exe_path_from_command,
    is_runnable_as_admin, launch_context_command, launch_with_shell_verb,
    resolve_powershell_icon_spec, resolve_terminal_icon_spec,
};
pub use watcher::{DirWatcher, WatchEvent};
pub use wsl::{WslDistro, clear_wsl_cache, is_wsl_unc_path, list_wsl_distros};
