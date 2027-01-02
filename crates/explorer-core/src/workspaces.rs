//! Comprehensive Workspaces model and atomic TOML persistence (`workspaces.toml`).
//!
//! A [`Workspace`] captures an entire multi-tab, multi-pane (1..=6 split panes), drawer, view
//! mode, zoom, and workspace-bookmark environment so users can switch between projects or tasks
//! instantaneously without losing their layout.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use compact_str::CompactString;
use directories::ProjectDirs;
use explorer_fs::{Location, RemoteScheme};
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::settings::ViewMode;
use crate::sort::{GroupBy, SortColumn, SortDirection};

const MAX_TEMP_ATTEMPTS: usize = 1024;
static TEMP_WORKSPACE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Eight curated Fluent 2 accent colors selectable for workspace badges and bookmarks.
pub const WORKSPACE_COLOR_PALETTE: [u32; 8] = [
    0x0038_BDF8, // Sky Cyan
    0x0034_D399, // Emerald
    0x00FB_BF24, // Warm Amber
    0x00A7_8BFA, // Violet
    0x00FB_7185, // Rose Coral
    0x0060_A5FA, // Azure Blue
    0x002D_D4BF, // Teal
    0x00FB_923C, // Orange
];

/// Icon identity selectable for a [`Workspace`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceIcon {
    /// Layered workspace grid icon.
    #[default]
    Layers,
    /// Folder icon.
    Folder,
    /// Code / engineering icon.
    Code,
    /// Terminal / shell icon.
    Terminal,
    /// Sparkles / creative / AI icon.
    Sparkles,
    /// Monitor / desktop icon.
    Monitor,
    /// Music / media icon.
    Music,
    /// Hard drive / storage icon.
    HardDrive,
}

impl WorkspaceIcon {
    /// All selectable workspace icons in picker order.
    pub const ALL: &'static [Self] = &[
        Self::Layers,
        Self::Folder,
        Self::Code,
        Self::Terminal,
        Self::Sparkles,
        Self::Monitor,
        Self::Music,
        Self::HardDrive,
    ];
}

/// Lossless TOML-serializable representation of [`explorer_fs::Location`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SerializedLocation {
    /// Local or UNC filesystem directory.
    Fs {
        /// Filesystem path.
        path: PathBuf,
    },
    /// Virtual "This PC" view.
    ThisPc,
    /// Dedicated Linux / WSL distributions view.
    Linux,
    /// Dedicated Network Locations view.
    NetworkLocations,
    /// Directory inside an archive.
    ZipArchive {
        /// Archive path on disk.
        archive_path: PathBuf,
        /// Inner directory prefix.
        inner_dir: String,
    },
    /// Virtual Windows Shell namespace folder.
    Shell {
        /// Shell parsing name.
        parsing_name: String,
        /// Human-readable display title.
        display_name: String,
    },
    /// Remote FTP or SFTP directory.
    Remote {
        /// Protocol (`"ftp"` or `"sftp"`).
        scheme: String,
        /// Hostname or IP address.
        host: String,
        /// TCP port.
        port: u16,
        /// Optional username.
        #[serde(default)]
        username: Option<String>,
        /// Remote POSIX directory path.
        path: String,
    },
}

impl From<&Location> for SerializedLocation {
    fn from(loc: &Location) -> Self {
        match loc {
            Location::Fs(path) => Self::Fs { path: path.clone() },
            Location::ThisPc => Self::ThisPc,
            Location::Linux => Self::Linux,
            Location::NetworkLocations => Self::NetworkLocations,
            Location::ZipArchive {
                archive_path,
                inner_dir,
            } => Self::ZipArchive {
                archive_path: archive_path.clone(),
                inner_dir: inner_dir.to_string(),
            },
            Location::Shell {
                parsing_name,
                display_name,
            } => Self::Shell {
                parsing_name: parsing_name.clone(),
                display_name: display_name.to_string(),
            },
            Location::Remote {
                scheme,
                host,
                port,
                username,
                path,
            } => Self::Remote {
                scheme: scheme.as_str().to_owned(),
                host: host.to_string(),
                port: *port,
                username: username.as_ref().map(ToString::to_string),
                path: path.to_string(),
            },
        }
    }
}

impl SerializedLocation {
    /// Converts back into a runtime [`Location`].
    #[must_use]
    pub fn to_location(&self) -> Location {
        match self {
            Self::Fs { path } => Location::Fs(path.clone()),
            Self::ThisPc => Location::ThisPc,
            Self::Linux => Location::Linux,
            Self::NetworkLocations => Location::NetworkLocations,
            Self::ZipArchive {
                archive_path,
                inner_dir,
            } => Location::ZipArchive {
                archive_path: archive_path.clone(),
                inner_dir: CompactString::new(inner_dir),
            },
            Self::Shell {
                parsing_name,
                display_name,
            } => Location::Shell {
                parsing_name: parsing_name.clone(),
                display_name: CompactString::new(display_name),
            },
            Self::Remote {
                scheme,
                host,
                port,
                username,
                path,
            } => {
                let parsed_scheme = if scheme.eq_ignore_ascii_case("sftp") {
                    RemoteScheme::Sftp
                } else {
                    RemoteScheme::Ftp
                };
                Location::Remote {
                    scheme: parsed_scheme,
                    host: CompactString::new(host),
                    port: *port,
                    username: username.as_deref().map(CompactString::new),
                    path: CompactString::new(if path.is_empty() { "/" } else { path }),
                }
            }
        }
    }
}

/// Snapshot of a single tab or split pane saved inside a [`Workspace`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspacePaneState {
    /// Saved location of the tab or pane.
    pub location: SerializedLocation,
    /// Saved view mode (`Details`, `List`, `LargeIcons`).
    pub view_mode: ViewMode,
    /// Saved sort column.
    pub sort_column: SortColumn,
    /// Saved sort direction.
    pub sort_direction: SortDirection,
    /// Saved grouping mode (`None`, `DateModified`, `Name`, `Kind`, `Size`).
    pub group_by: GroupBy,
    /// Saved zoom step (`0..=12`, default `1` = Details, `5` = standard `LargeIcons`).
    pub zoom_step: u8,
}

impl Default for WorkspacePaneState {
    fn default() -> Self {
        Self {
            location: SerializedLocation::ThisPc,
            view_mode: ViewMode::Details,
            sort_column: SortColumn::Modified,
            sort_direction: SortDirection::Descending,
            group_by: GroupBy::DateModified,
            zoom_step: 1,
        }
    }
}

/// Saved comprehensive workspace configuration capturing tabs, split panes (1..=6), drawers,
/// and workspace-specific bookmark folders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspace {
    /// Stable unique identifier.
    pub id: String,
    /// User-facing workspace name.
    pub name: String,
    /// Optional concise description or note.
    pub description: String,
    /// Accent color (`0x00RR_GGBB`).
    pub color: u32,
    /// Workspace badge icon.
    pub icon: WorkspaceIcon,
    /// Saved top-level tabs in tab-bar order.
    pub tabs: Vec<WorkspacePaneState>,
    /// Index of the active tab within `tabs`.
    pub active_tab_index: usize,
    /// Additional split panes (`0..=5` extra panes alongside the active tab).
    pub extra_panes: Vec<WorkspacePaneState>,
    /// Workspace-scoped quick-jump pinned folders shown in the sidebar while active.
    pub pinned_folders: Vec<PathBuf>,
    /// Whether the Preview drawer was open.
    pub preview_open: bool,
    /// Whether the AI Organizer drawer was open.
    pub ai_organizer_open: bool,
    /// Unix timestamp in seconds when this workspace was last updated.
    pub updated_at_epoch_s: u64,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            description: String::new(),
            color: WORKSPACE_COLOR_PALETTE[0],
            icon: WorkspaceIcon::Layers,
            tabs: vec![WorkspacePaneState::default()],
            active_tab_index: 0,
            extra_panes: Vec::new(),
            pinned_folders: Vec::new(),
            preview_open: false,
            ai_organizer_open: false,
            updated_at_epoch_s: current_unix_epoch_s(),
        }
    }
}

/// Persistent collection of user [`Workspace`]s stored in `workspaces.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceStore {
    /// Ordered list of saved workspaces.
    pub workspaces: Vec<Workspace>,
    /// Currently active workspace ID, if any.
    pub active_workspace_id: Option<String>,
}

impl WorkspaceStore {
    /// Returns the currently active [`Workspace`], if its ID matches a saved workspace.
    #[must_use]
    pub fn active_workspace(&self) -> Option<&Workspace> {
        let active_id = self.active_workspace_id.as_deref()?;
        self.workspaces.iter().find(|w| w.id == active_id)
    }

    /// Returns a mutable reference to the currently active [`Workspace`].
    pub fn active_workspace_mut(&mut self) -> Option<&mut Workspace> {
        let active_id = self.active_workspace_id.as_deref()?;
        self.workspaces.iter_mut().find(|w| w.id == active_id)
    }

    /// Looks up a workspace by `id`.
    #[must_use]
    pub fn find(&self, id: &str) -> Option<&Workspace> {
        self.workspaces.iter().find(|w| w.id == id)
    }

    /// Looks up a mutable workspace by `id`.
    pub fn find_mut(&mut self, id: &str) -> Option<&mut Workspace> {
        self.workspaces.iter_mut().find(|w| w.id == id)
    }

    /// Inserts a new workspace or replaces an existing workspace with the same `id`.
    pub fn upsert(&mut self, mut workspace: Workspace) {
        if workspace.tabs.is_empty() {
            workspace.tabs.push(WorkspacePaneState::default());
        }
        if workspace.active_tab_index >= workspace.tabs.len() {
            workspace.active_tab_index = 0;
        }
        workspace.extra_panes.truncate(5);
        workspace.updated_at_epoch_s = current_unix_epoch_s();

        if let Some(existing) = self.workspaces.iter_mut().find(|w| w.id == workspace.id) {
            *existing = workspace;
        } else {
            self.workspaces.push(workspace);
        }
    }

    /// Removes the workspace with `id`, clearing `active_workspace_id` if it was active.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.workspaces.len();
        self.workspaces.retain(|w| w.id != id);
        if self.active_workspace_id.as_deref() == Some(id) {
            self.active_workspace_id = None;
        }
        self.workspaces.len() != before
    }

    /// Duplicates the workspace identified by `source_id` under `new_id` and `new_name`.
    pub fn duplicate(&mut self, source_id: &str, new_id: String, new_name: String) -> bool {
        let Some(mut cloned) = self.find(source_id).cloned() else {
            return false;
        };
        cloned.id = new_id;
        cloned.name = new_name;
        cloned.updated_at_epoch_s = current_unix_epoch_s();
        self.workspaces.push(cloned);
        true
    }
}

/// Returns the current Unix epoch timestamp in seconds.
#[must_use]
pub fn current_unix_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Resolves the default per-user `workspaces.toml` path under the `ExplorerRS` config directory.
#[must_use]
pub fn default_workspaces_path() -> Option<PathBuf> {
    ProjectDirs::from("", "", "ExplorerRS").map(|dirs| dirs.config_dir().join("workspaces.toml"))
}

/// Loads [`WorkspaceStore`] from `path`, returning an empty store when `path` does not exist.
///
/// # Errors
///
/// - Returns [`CoreError::Io`] if reading fails for any reason other than `NotFound`.
/// - Returns [`CoreError::SettingsParse`] if the TOML file is malformed.
pub fn load_workspaces(path: &Path) -> Result<WorkspaceStore, CoreError> {
    let raw = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(WorkspaceStore::default()),
        Err(source) => {
            return Err(CoreError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let mut store: WorkspaceStore = toml::from_str(&raw)?;
    for ws in &mut store.workspaces {
        if ws.tabs.is_empty() {
            ws.tabs.push(WorkspacePaneState::default());
        }
        if ws.active_tab_index >= ws.tabs.len() {
            ws.active_tab_index = 0;
        }
        ws.extra_panes.truncate(5);
    }
    if let Some(active_id) = &store.active_workspace_id
        && !store.workspaces.iter().any(|w| &w.id == active_id)
    {
        store.active_workspace_id = None;
    }
    Ok(store)
}

/// Atomically persists `store` as pretty-printed TOML at `path`.
///
/// # Errors
///
/// - Returns [`CoreError::InvalidSettingsPath`] if `path` is empty or has no filename.
/// - Returns [`CoreError::SettingsSerialize`], [`CoreError::Io`], or [`CoreError::Fs`] on failure.
pub fn save_workspaces_atomic(path: &Path, store: &WorkspaceStore) -> Result<(), CoreError> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return Err(CoreError::InvalidSettingsPath(path.to_path_buf()));
    }

    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if parent != Path::new(".") {
        fs::create_dir_all(parent).map_err(|source| CoreError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let payload = toml::to_string_pretty(store)?;
    let mut temp_guard = create_unique_sibling_temp(parent)?;
    let tmp_path = temp_guard.path().to_path_buf();

    {
        let Some(file) = temp_guard.file_mut() else {
            return Err(CoreError::Io {
                path: tmp_path,
                source: io::Error::other("temporary workspace file handle unavailable"),
            });
        };
        file.write_all(payload.as_bytes())
            .map_err(|source| CoreError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        file.sync_data().map_err(|source| CoreError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    temp_guard.close_file();
    explorer_fs::replace_file_atomic(&tmp_path, path)?;
    temp_guard.disarm();
    Ok(())
}

struct TempWorkspaceGuard {
    path: PathBuf,
    file: Option<File>,
    armed: bool,
}

impl TempWorkspaceGuard {
    const fn new(path: PathBuf, file: File) -> Self {
        Self {
            path,
            file: Some(file),
            armed: true,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn file_mut(&mut self) -> Option<&mut File> {
        self.file.as_mut()
    }

    fn close_file(&mut self) {
        self.file.take();
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempWorkspaceGuard {
    fn drop(&mut self) {
        self.file.take();
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_unique_sibling_temp(parent_dir: &Path) -> Result<TempWorkspaceGuard, CoreError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let seq = TEMP_WORKSPACE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent_dir.join(format!(".workspaces-{pid}-{seq:x}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok(TempWorkspaceGuard::new(candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(CoreError::Io {
                    path: parent_dir.to_path_buf(),
                    source,
                });
            }
        }
    }
    Err(CoreError::Io {
        path: parent_dir.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "unable to allocate unique temporary workspaces file",
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use compact_str::CompactString;
    use explorer_fs::Location;
    use tempfile::TempDir;

    use super::{
        SerializedLocation, WORKSPACE_COLOR_PALETTE, Workspace, WorkspaceIcon, WorkspacePaneState,
        WorkspaceStore, load_workspaces, save_workspaces_atomic,
    };
    use crate::settings::ViewMode;
    use crate::sort::{SortColumn, SortDirection};

    #[test]
    fn workspaces_store_atomic_roundtrips_tabs_split_panes_and_bookmarks() {
        let tmp = TempDir::new().unwrap();
        let file = tmp.path().join("workspaces.toml");

        let mut store = WorkspaceStore::default();
        let ws = Workspace {
            id: "ws-rust".to_owned(),
            name: "Rust Dev".to_owned(),
            description: "ExplorerRS + WSL builds".to_owned(),
            color: WORKSPACE_COLOR_PALETTE[1],
            icon: WorkspaceIcon::Code,
            tabs: vec![
                WorkspacePaneState {
                    location: SerializedLocation::from(&Location::Fs(PathBuf::from(
                        r"F:\Projeler\Noramu",
                    ))),
                    view_mode: ViewMode::Details,
                    sort_column: SortColumn::Modified,
                    sort_direction: SortDirection::Descending,
                    group_by: crate::sort::GroupBy::DateModified,
                    zoom_step: 1,
                },
                WorkspacePaneState {
                    location: SerializedLocation::from(&Location::Linux),
                    view_mode: ViewMode::LargeIcons,
                    sort_column: SortColumn::Name,
                    sort_direction: SortDirection::Ascending,
                    group_by: crate::sort::GroupBy::None,
                    zoom_step: 6,
                },
            ],
            active_tab_index: 1,
            extra_panes: vec![WorkspacePaneState {
                location: SerializedLocation::from(&Location::ZipArchive {
                    archive_path: PathBuf::from(r"C:\test.zip"),
                    inner_dir: CompactString::new("docs"),
                }),
                view_mode: ViewMode::List,
                sort_column: SortColumn::Size,
                sort_direction: SortDirection::Descending,
                group_by: crate::sort::GroupBy::None,
                zoom_step: 0,
            }],
            pinned_folders: vec![PathBuf::from(r"F:\Projeler")],
            preview_open: true,
            ai_organizer_open: true,
            updated_at_epoch_s: 0,
        };
        store.upsert(ws);
        store.active_workspace_id = Some("ws-rust".to_owned());

        assert!(store.duplicate(
            "ws-rust",
            "ws-copy".to_owned(),
            "Rust Dev (Copy)".to_owned()
        ));
        save_workspaces_atomic(&file, &store).unwrap();

        let loaded = load_workspaces(&file).unwrap();
        assert_eq!(loaded.workspaces.len(), 2);
        assert_eq!(loaded.active_workspace_id.as_deref(), Some("ws-rust"));
        let active = loaded.active_workspace().unwrap();
        assert_eq!(active.tabs.len(), 2);
        assert_eq!(active.tabs[1].location.to_location(), Location::Linux);
        assert_eq!(active.extra_panes.len(), 1);
        assert!(active.preview_open && active.ai_organizer_open);
    }
}
