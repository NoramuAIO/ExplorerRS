//! Dynamic Windows Registry discovery for Explorer context-menu shell verbs (7-Zip, `WinRAR`,
//! VS Code, `RSCode`, Visual Studio, Git Bash, Git GUI, Notepad++, `PowerToys`, Defender, etc.),
//! Windows `New >` (`ShellNew`) file templates, `.lnk` shortcut creation, and command execution.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoUninitialize, IPersistFile,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, KEY_READ, REG_BINARY, REG_EXPAND_SZ, REG_SZ,
    REG_VALUE_TYPE, RRF_RT_ANY, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{Interface, PCWSTR, PWSTR};

use crate::FsError;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// Minimal valid 22-byte empty ZIP End-of-Central-Directory record.
const EMPTY_ZIP_BYTES: [u8; 22] = [
    0x50, 0x4B, 0x05, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// Applicability scope for a discovered shell tool in the right-click context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellToolScope {
    /// Shown when right-clicking a file.
    FileOnly,
    /// Shown when right-clicking a folder.
    FolderOnly,
    /// Shown when right-clicking a file or a folder.
    FileOrFolder,
    /// Shown when right-clicking empty folder background space.
    BackgroundOnly,
    /// Shown on files, folders, and background space.
    Any,
}

impl ShellToolScope {
    /// Returns `true` if this scope matches the current right-click context.
    #[must_use]
    pub const fn matches(self, has_target: bool, is_folder: bool) -> bool {
        match self {
            Self::FileOnly => has_target && !is_folder,
            Self::FolderOnly => has_target && is_folder,
            Self::FileOrFolder => has_target,
            Self::BackgroundOnly => !has_target,
            Self::Any => true,
        }
    }
}

/// Discovered Windows Explorer context-menu tool / shell verb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredShellTool {
    /// Stable identifier persisted in `ContextMenuConfig` (e.g. `"tool:git_bash"`).
    pub id: String,
    /// Display text shown in the context menu and Settings.
    pub label: String,
    /// Raw command template (`"C:\...\app.exe" "%1"` or executable path).
    pub command: String,
    /// Optional explicit argument template (`"{path}"` / `"{dir}"`).
    pub args: String,
    /// Applicability scope.
    pub scope: ShellToolScope,
    /// Whether this item appears by default only on `Shift + Right-Click`.
    pub shift_only: bool,
    /// Optional semantic icon hint (`"code"`, `"terminal"`, `"archive"`, `"shield"`, `"tool"`).
    pub icon_hint: &'static str,
    /// Native Windows icon specification (`"C:\...\app.exe"`, `"C:\...\app.exe,0"`, or `.ico`)
    /// used to render the real application logo inside the context menu.
    pub icon_spec: Option<String>,
}

/// Payload backing a Windows `New >` (`ShellNew`) template entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewTemplatePayload {
    /// Built-in new folder creation.
    Folder,
    /// Built-in Windows `.lnk` shortcut creation.
    Shortcut,
    /// Empty file creation (`NullFile`).
    EmptyFile,
    /// Exact initial byte payload (`Data` binary value or built-in empty ZIP).
    Bytes(Vec<u8>),
    /// Copy from an existing template file on disk (`FileName`).
    TemplateFile(PathBuf),
}

/// Entry displayed inside the folder `New >` cascading submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewItemTemplate {
    /// Stable identifier (e.g. `"new:folder"`, `"new:.txt"`, `"new:.docx"`).
    pub id: String,
    /// Human-readable menu label (e.g. `"Text Document"`).
    pub label: String,
    /// File extension including leading dot (empty for Folder).
    pub extension: String,
    /// Default base stem used when creating the new item (e.g. `"New Text Document"`).
    pub default_stem: String,
    /// Creation strategy.
    pub payload: NewTemplatePayload,
}

struct RegGuard(HKEY);

impl Drop for RegGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            #[expect(unsafe_code, reason = "Closing Win32 HKEY handle on drop")]
            // SAFETY: `self.0` was opened via `RegOpenKeyExW`.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

/// Discovers installed Windows Explorer shell context-menu tools (7-Zip, `WinRAR`, `RSCode`,
/// VS Code, Visual Studio, Git Bash, Git GUI, Notepad++, `PowerToys` `PowerRename`/File Locksmith,
/// Microsoft Defender, plus any custom Registry shell verbs), cached for the process lifetime.
#[must_use]
pub fn discover_shell_tools() -> &'static [DiscoveredShellTool] {
    static CACHED_TOOLS: OnceLock<Vec<DiscoveredShellTool>> = OnceLock::new();
    CACHED_TOOLS.get_or_init(scan_shell_tools).as_slice()
}

fn scan_shell_tools() -> Vec<DiscoveredShellTool> {
    let mut tools: Vec<DiscoveredShellTool> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_labels: HashSet<String> = HashSet::new();

    // 1. Scan well-known installed applications & PowerToys / Windows Defender first so they get
    // clean canonical IDs, scopes, and icon hints matching Windows 11 Explorer.
    discover_known_installed_tools(&mut tools, &mut seen_ids, &mut seen_labels);

    // 2. Scan Windows Registry static shell verbs (`HKCR` + `HKCU\Software\Classes`) so user-
    // installed apps (RSCode, Git Bash, Git GUI, Visual Studio, Notepad++, custom tools) appear
    // automatically!
    let reg_sources: &[(HKEY, &str, ShellToolScope)] = &[
        (
            HKEY_CURRENT_USER,
            r"Software\Classes\*\shell",
            ShellToolScope::FileOnly,
        ),
        (
            HKEY_CURRENT_USER,
            r"Software\Classes\Directory\shell",
            ShellToolScope::FolderOnly,
        ),
        (
            HKEY_CURRENT_USER,
            r"Software\Classes\Directory\Background\shell",
            ShellToolScope::BackgroundOnly,
        ),
        (HKEY_CLASSES_ROOT, r"*\shell", ShellToolScope::FileOnly),
        (
            HKEY_CLASSES_ROOT,
            r"Directory\shell",
            ShellToolScope::FolderOnly,
        ),
        (
            HKEY_CLASSES_ROOT,
            r"Directory\Background\shell",
            ShellToolScope::BackgroundOnly,
        ),
    ];

    for &(root, subkey, scope) in reg_sources {
        scan_registry_shell_key(
            root,
            subkey,
            scope,
            &mut tools,
            &mut seen_ids,
            &mut seen_labels,
        );
    }

    tools
}

#[expect(
    clippy::too_many_lines,
    reason = "Probes canonical Windows tool paths for 7-Zip, WinRAR, VS Code, RSCode, Visual Studio, Git, Notepad++, PowerToys, and Defender"
)]
fn discover_known_installed_tools(
    out: &mut Vec<DiscoveredShellTool>,
    seen_ids: &mut HashSet<String>,
    seen_labels: &mut HashSet<String>,
) {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let pf86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

    let find_first = |candidates: &[Option<PathBuf>]| -> Option<PathBuf> {
        candidates.iter().flatten().find(|p| p.is_file()).cloned()
    };

    // 7-Zip
    if let Some(exe) = find_first(&[
        pf.as_ref().map(|p| p.join(r"7-Zip\7zFM.exe")),
        pf86.as_ref().map(|p| p.join(r"7-Zip\7zFM.exe")),
    ]) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:7zip".to_owned(),
                label: "7-Zip".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "\"{path}\"".to_owned(),
                scope: ShellToolScope::FileOrFolder,
                shift_only: false,
                icon_hint: "archive",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }

    // WinRAR
    if let Some(exe) = find_first(&[
        pf.as_ref().map(|p| p.join(r"WinRAR\WinRAR.exe")),
        pf86.as_ref().map(|p| p.join(r"WinRAR\WinRAR.exe")),
    ]) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:winrar".to_owned(),
                label: "WinRAR".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "\"{path}\"".to_owned(),
                scope: ShellToolScope::FileOrFolder,
                shift_only: false,
                icon_hint: "archive",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }

    // Git Bash & Git GUI
    if let Some(exe) = find_first(&[
        pf.as_ref().map(|p| p.join(r"Git\git-bash.exe")),
        pf86.as_ref().map(|p| p.join(r"Git\git-bash.exe")),
        local.as_ref().map(|p| p.join(r"Programs\Git\git-bash.exe")),
    ]) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:git_bash".to_owned(),
                label: "Open Git Bash here".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "--cd=\"{dir}\"".to_owned(),
                scope: ShellToolScope::Any,
                shift_only: false,
                icon_hint: "terminal",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }
    if let Some(exe) = find_first(&[
        pf.as_ref().map(|p| p.join(r"Git\cmd\git-gui.exe")),
        pf86.as_ref().map(|p| p.join(r"Git\cmd\git-gui.exe")),
        local
            .as_ref()
            .map(|p| p.join(r"Programs\Git\cmd\git-gui.exe")),
    ]) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:git_gui".to_owned(),
                label: "Open Git GUI here".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "--working-dir \"{dir}\"".to_owned(),
                scope: ShellToolScope::Any,
                shift_only: false,
                icon_hint: "code",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }

    // Notepad++
    if let Some(exe) = find_first(&[
        pf.as_ref().map(|p| p.join(r"Notepad++\notepad++.exe")),
        pf86.as_ref().map(|p| p.join(r"Notepad++\notepad++.exe")),
    ]) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:notepadpp".to_owned(),
                label: "Edit with Notepad++".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "\"{path}\"".to_owned(),
                scope: ShellToolScope::FileOnly,
                shift_only: false,
                icon_hint: "code",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }

    // Visual Studio Code
    if let Some(exe) = find_first(&[
        local
            .as_ref()
            .map(|p| p.join(r"Programs\Microsoft VS Code\Code.exe")),
        pf.as_ref().map(|p| p.join(r"Microsoft VS Code\Code.exe")),
    ]) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:vscode".to_owned(),
                label: "Open with Code".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "\"{path}\"".to_owned(),
                scope: ShellToolScope::Any,
                shift_only: false,
                icon_hint: "code",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }

    // Visual Studio (2022 / 2026 / Community / Pro / Enterprise)
    let mut vs_candidates: Vec<Option<PathBuf>> = Vec::with_capacity(24);
    for year in ["2026", "2022", "2019"] {
        for ed in ["Community", "Professional", "Enterprise", "Preview"] {
            let rel = format!(r"Microsoft Visual Studio\{year}\{ed}\Common7\IDE\devenv.exe");
            vs_candidates.push(pf.as_ref().map(|p| p.join(&rel)));
            vs_candidates.push(pf86.as_ref().map(|p| p.join(&rel)));
        }
    }
    if let Some(exe) = find_first(&vs_candidates) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:visual_studio".to_owned(),
                label: "Open with Visual Studio".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "\"{path}\"".to_owned(),
                scope: ShellToolScope::Any,
                shift_only: false,
                icon_hint: "code",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }

    // PowerToys PowerRename & File Locksmith
    if let Some(exe) = find_first(&[
        pf.as_ref()
            .map(|p| p.join(r"PowerToys\PowerToys.PowerRename.exe")),
        local
            .as_ref()
            .map(|p| p.join(r"PowerToys\PowerToys.PowerRename.exe")),
    ]) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:powerrename".to_owned(),
                label: "Rename with PowerRename".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "\"{path}\"".to_owned(),
                scope: ShellToolScope::FileOrFolder,
                shift_only: false,
                icon_hint: "tool",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }
    if let Some(exe) = find_first(&[
        pf.as_ref()
            .map(|p| p.join(r"PowerToys\WinUI3Apps\PowerToys.FileLocksmithUI.exe")),
        local
            .as_ref()
            .map(|p| p.join(r"PowerToys\WinUI3Apps\PowerToys.FileLocksmithUI.exe")),
    ]) {
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:file_locksmith".to_owned(),
                label: "Unlock with File Locksmith".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "\"{path}\"".to_owned(),
                scope: ShellToolScope::FileOrFolder,
                shift_only: false,
                icon_hint: "shield",
                icon_spec: Some(exe.to_string_lossy().into_owned()),
            },
        );
    }

    // Microsoft Defender Quick Scan
    if let Some(exe) = find_first(&[pf
        .as_ref()
        .map(|p| p.join(r"Windows Defender\MpCmdRun.exe"))])
    {
        let defender_icon = find_first(&[
            pf.as_ref()
                .map(|p| p.join(r"Windows Defender\MSASCuiL.exe")),
            pf.as_ref()
                .map(|p| p.join(r"Windows Defender\EppManifest.dll")),
            Some(exe.clone()),
        ])
        .map(|p| p.to_string_lossy().into_owned());
        push_tool(
            out,
            seen_ids,
            seen_labels,
            DiscoveredShellTool {
                id: "tool:defender".to_owned(),
                label: "Scan with Microsoft Defender...".to_owned(),
                command: exe.to_string_lossy().into_owned(),
                args: "-Scan -ScanType 3 -File \"{path}\"".to_owned(),
                scope: ShellToolScope::FileOrFolder,
                shift_only: false,
                icon_hint: "shield",
                icon_spec: defender_icon,
            },
        );
    }
}

fn push_tool(
    out: &mut Vec<DiscoveredShellTool>,
    seen_ids: &mut HashSet<String>,
    seen_labels: &mut HashSet<String>,
    tool: DiscoveredShellTool,
) {
    let label_key = tool.label.to_ascii_lowercase();
    if seen_ids.insert(tool.id.clone()) && seen_labels.insert(label_key) {
        out.push(tool);
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Scans Windows Registry shell verb subkeys and merges duplicate labels across File/Folder/Background scopes"
)]
fn scan_registry_shell_key(
    root: HKEY,
    subkey_path: &str,
    scope: ShellToolScope,
    out: &mut Vec<DiscoveredShellTool>,
    seen_ids: &mut HashSet<String>,
    seen_labels: &mut HashSet<String>,
) {
    let Some(parent) = open_reg_key(root, subkey_path) else {
        return;
    };
    for verb_name in enum_subkeys(parent.0) {
        let lower_verb = verb_name.to_ascii_lowercase();
        // Skip built-in Windows Explorer verbs that we already render cleanly ourselves.
        if matches!(
            lower_verb.as_str(),
            "open"
                | "opennewtab"
                | "opennewwindow"
                | "opennewprocess"
                | "explore"
                | "find"
                | "cmd"
                | "powershell"
                | "pintohome"
                | "pintostartscreen"
                | "properties"
                | "delete"
                | "rename"
                | "copy"
                | "cut"
                | "paste"
                | "copyaspath"
                | "windowsterminal"
                | "windowsterminaladmin"
                | "wsl"
                | "updateencryptionSettings"
                | "updateencryptionsettings"
                | "anycode"
        ) {
            continue;
        }
        let Some(verb_key) = open_reg_key(parent.0, &verb_name) else {
            continue;
        };
        if reg_value_exists(verb_key.0, "LegacyDisable")
            || reg_value_exists(verb_key.0, "ProgrammaticAccessOnly")
        {
            continue;
        }
        let Some(cmd_key) = open_reg_key(verb_key.0, "command") else {
            continue;
        };
        let Some(raw_cmd) = read_reg_string(cmd_key.0, "") else {
            continue;
        };
        if raw_cmd.trim().is_empty() {
            continue;
        }

        let raw_label = read_reg_string(verb_key.0, "MUIVerb")
            .or_else(|| read_reg_string(verb_key.0, ""))
            .unwrap_or_else(|| verb_name.clone());
        // Skip unresolved indirect `@dll,-123` resources we can't display cleanly.
        if raw_label.trim_start().starts_with('@') {
            continue;
        }
        let label = raw_label.replace('&', "").trim().to_owned();
        if label.is_empty() {
            continue;
        }

        let shift_only = reg_value_exists(verb_key.0, "Extended");
        let icon_spec = read_reg_string(verb_key.0, "Icon")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| extract_exe_path_from_command(&raw_cmd));
        let id = format!(
            "reg:{}",
            lower_verb
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>()
        );
        let label_lower = label.to_ascii_lowercase();
        if seen_labels.contains(&label_lower) {
            // Merge scope if the same tool appears in both `Directory\shell` and `Background\shell`!
            if let Some(existing) = out
                .iter_mut()
                .find(|t| t.label.eq_ignore_ascii_case(&label))
            {
                if existing.scope != scope {
                    existing.scope = ShellToolScope::Any;
                }
                if existing.icon_spec.is_none() {
                    existing.icon_spec = icon_spec;
                }
            }
            continue;
        }

        let icon_hint = if label_lower.contains("code")
            || label_lower.contains("studio")
            || label_lower.contains("edit")
            || label_lower.contains("git")
        {
            "code"
        } else if label_lower.contains("bash") || label_lower.contains("terminal") {
            "terminal"
        } else if label_lower.contains("zip") || label_lower.contains("rar") {
            "archive"
        } else {
            "tool"
        };

        seen_ids.insert(id.clone());
        seen_labels.insert(label_lower);
        out.push(DiscoveredShellTool {
            id,
            label,
            command: raw_cmd,
            args: String::new(),
            scope,
            shift_only,
            icon_hint,
            icon_spec,
        });
    }
}

/// Extracts the leading executable path token from a Windows Registry or custom command string
/// (for example `"\"C:\\Program Files\\RSCode\\rscode.exe\" \"%V\""` -> `"C:\\Program Files\\RSCode\\rscode.exe"`).
#[must_use]
pub fn extract_exe_path_from_command(raw_cmd: &str) -> Option<String> {
    let trimmed = raw_cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let token = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
    }
    .trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
    }
}

/// Resolves the native Windows icon path for **Open in Terminal** (`wt.exe` if installed, else
/// `cmd.exe`), cached for the process lifetime.
#[must_use]
pub fn resolve_terminal_icon_spec() -> Option<&'static str> {
    static CACHED: OnceLock<Option<String>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            if let Some(wt) = find_executable_on_path("wt.exe") {
                return Some(wt.to_string_lossy().into_owned());
            }
            if let Some(cmd) = find_executable_on_path("cmd.exe") {
                return Some(cmd.to_string_lossy().into_owned());
            }
            Some(r"C:\Windows\System32\cmd.exe".to_owned())
        })
        .as_deref()
}

/// Resolves the native Windows icon path for **Open PowerShell here** (`pwsh.exe` if installed,
/// else `powershell.exe`), cached for the process lifetime.
#[must_use]
pub fn resolve_powershell_icon_spec() -> Option<&'static str> {
    static CACHED: OnceLock<Option<String>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            if let Some(pwsh) = find_executable_on_path("pwsh.exe") {
                return Some(pwsh.to_string_lossy().into_owned());
            }
            if let Some(ps) = find_executable_on_path("powershell.exe") {
                return Some(ps.to_string_lossy().into_owned());
            }
            Some(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".to_owned())
        })
        .as_deref()
}

fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Discovers all Windows `New >` (`ShellNew`) file templates registered in `HKCR\.<ext>\ShellNew`,
/// always beginning with built-in **Folder** and **Shortcut** plus standard defaults.
#[must_use]
pub fn discover_new_item_templates() -> &'static [NewItemTemplate] {
    static CACHED_NEW: OnceLock<Vec<NewItemTemplate>> = OnceLock::new();
    CACHED_NEW.get_or_init(scan_new_item_templates).as_slice()
}

fn scan_new_item_templates() -> Vec<NewItemTemplate> {
    let mut items = vec![
        NewItemTemplate {
            id: "new:folder".to_owned(),
            label: "Folder".to_owned(),
            extension: String::new(),
            default_stem: "New Folder".to_owned(),
            payload: NewTemplatePayload::Folder,
        },
        NewItemTemplate {
            id: "new:shortcut".to_owned(),
            label: "Shortcut".to_owned(),
            extension: ".lnk".to_owned(),
            default_stem: "New Shortcut".to_owned(),
            payload: NewTemplatePayload::Shortcut,
        },
    ];

    // Check common Windows extensions first in natural Windows Explorer order, then scan all other
    // `.ext\ShellNew` keys in `HKCR`.
    let priority_exts = [
        ".txt", ".bmp", ".rtf", ".zip", ".docx", ".xlsx", ".pptx", ".pub", ".accdb", ".odt",
        ".ods", ".odp", ".ps1", ".bat", ".py", ".md", ".json",
    ];
    let mut seen_exts: HashSet<String> = HashSet::new();

    for ext in priority_exts {
        if let Some(tpl) = probe_shell_new_for_ext(ext) {
            seen_exts.insert(ext.to_ascii_lowercase());
            items.push(tpl);
        }
    }

    // Ensure Text Document (.txt) and Compressed Folder (.zip) are always available even on minimal
    // Windows installs where HKCR entries were customized.
    if seen_exts.insert(".txt".to_owned()) {
        items.push(NewItemTemplate {
            id: "new:.txt".to_owned(),
            label: "Text Document".to_owned(),
            extension: ".txt".to_owned(),
            default_stem: "New Text Document".to_owned(),
            payload: NewTemplatePayload::EmptyFile,
        });
    }
    if seen_exts.insert(".zip".to_owned()) {
        items.push(NewItemTemplate {
            id: "new:.zip".to_owned(),
            label: "Compressed (zipped) Folder".to_owned(),
            extension: ".zip".to_owned(),
            default_stem: "New Compressed (zipped) Folder".to_owned(),
            payload: NewTemplatePayload::Bytes(EMPTY_ZIP_BYTES.to_vec()),
        });
    }

    // Scan top-level `.ext` subkeys under `HKCR` for additional installed `ShellNew` entries
    // (capped cleanly to avoid traversing tens of thousands of ProgIDs once dot-prefixed keys end).
    let mut index = 0_u32;
    let mut name_buf = [0_u16; 128];
    let mut saw_dot = false;
    loop {
        #[allow(clippy::cast_possible_truncation)]
        let mut len = name_buf.len() as u32;
        #[expect(
            unsafe_code,
            reason = "Enumerating HKCR dot-extension keys for ShellNew"
        )]
        // SAFETY: `HKEY_CLASSES_ROOT` is a predefined root handle and `name_buf` has capacity `len`.
        let status = unsafe {
            RegEnumKeyExW(
                HKEY_CLASSES_ROOT,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &raw mut len,
                None,
                None,
                None,
                None,
            )
        };
        index = index.saturating_add(1);
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
            break;
        }
        let key_name = OsString::from_wide(&name_buf[..len as usize])
            .to_string_lossy()
            .into_owned();
        if key_name.starts_with('.') {
            saw_dot = true;
            let lower = key_name.to_ascii_lowercase();
            if lower.len() <= 12
                && !matches!(lower.as_str(), ".lnk" | ".library-ms" | ".contact" | ".jnt")
                && !seen_exts.contains(&lower)
                && let Some(tpl) = probe_shell_new_for_ext(&lower)
            {
                seen_exts.insert(lower);
                items.push(tpl);
                if items.len() >= 24 {
                    break;
                }
            }
        } else if saw_dot && !key_name.starts_with('*') {
            // HKCR is sorted lexicographically; once past `.` extensions we can stop immediately!
            break;
        }
    }

    items
}

fn probe_shell_new_for_ext(ext: &str) -> Option<NewItemTemplate> {
    let ext_key = open_reg_key(HKEY_CLASSES_ROOT, ext)?;
    let prog_id = read_reg_string(ext_key.0, "");
    let shell_new = open_reg_key(ext_key.0, "ShellNew").or_else(|| {
        prog_id
            .as_deref()
            .and_then(|pid| open_reg_key(ext_key.0, &format!(r"{pid}\ShellNew")))
    })?;

    let payload = if ext.eq_ignore_ascii_case(".zip") {
        NewTemplatePayload::Bytes(EMPTY_ZIP_BYTES.to_vec())
    } else if let Some(data) = read_reg_binary(shell_new.0, "Data") {
        NewTemplatePayload::Bytes(data)
    } else if let Some(fname) = read_reg_string(shell_new.0, "FileName") {
        resolve_shell_new_template_file(&fname).map_or(
            NewTemplatePayload::EmptyFile,
            NewTemplatePayload::TemplateFile,
        )
    } else if reg_value_exists(shell_new.0, "NullFile") {
        NewTemplatePayload::EmptyFile
    } else {
        return None;
    };

    let friendly = prog_id
        .as_deref()
        .and_then(|pid| open_reg_key(HKEY_CLASSES_ROOT, pid))
        .and_then(|k| read_reg_string(k.0, ""))
        .filter(|s| !s.trim().is_empty() && !s.trim_start().starts_with('@'))
        .unwrap_or_else(|| format!("{} File", ext.trim_start_matches('.').to_ascii_uppercase()));

    let ext_lower = ext.to_ascii_lowercase();
    Some(NewItemTemplate {
        id: format!("new:{ext_lower}"),
        label: friendly.clone(),
        extension: ext_lower,
        default_stem: format!("New {friendly}"),
        payload,
    })
}

fn resolve_shell_new_template_file(fname: &str) -> Option<PathBuf> {
    let p = PathBuf::from(fname);
    if p.is_file() {
        return Some(p);
    }
    if let Some(windir) = std::env::var_os("WINDIR") {
        let candidate = PathBuf::from(windir).join("ShellNew").join(fname);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let candidate = PathBuf::from(appdata)
            .join(r"Microsoft\Windows\Templates")
            .join(fname);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Creates a new file, folder, or empty `.lnk` shortcut in `dir` from `template`, returning the
/// newly created unique path (ready to select & inline-rename).
///
/// # Errors
///
/// Returns [`FsError::Io`] if writing or creating the target fails.
pub fn create_new_from_template(
    dir: &Path,
    template: &NewItemTemplate,
) -> Result<PathBuf, FsError> {
    let safe_stem = sanitize_stem(&template.default_stem);
    let ext = template.extension.as_str();
    let target = pick_unique_child(dir, &safe_stem, ext);

    match &template.payload {
        NewTemplatePayload::Folder => {
            fs::create_dir(&target).map_err(|source| FsError::Io {
                path: target.clone(),
                source,
            })?;
        }
        NewTemplatePayload::Shortcut => {
            create_windows_shortcut(dir, &target)?;
        }
        NewTemplatePayload::EmptyFile => {
            fs::write(&target, b"").map_err(|source| FsError::Io {
                path: target.clone(),
                source,
            })?;
        }
        NewTemplatePayload::Bytes(bytes) => {
            fs::write(&target, bytes).map_err(|source| FsError::Io {
                path: target.clone(),
                source,
            })?;
        }
        NewTemplatePayload::TemplateFile(src) => {
            if src.is_file() {
                fs::copy(src, &target).map_err(|source| FsError::Io {
                    path: target.clone(),
                    source,
                })?;
            } else {
                fs::write(&target, b"").map_err(|source| FsError::Io {
                    path: target.clone(),
                    source,
                })?;
            }
        }
    }
    Ok(target)
}

/// Creates a custom new empty file with `label` and `extension` in `dir`.
///
/// # Errors
///
/// Returns [`FsError::Io`] if file creation fails.
pub fn create_new_custom_file(
    dir: &Path,
    label: &str,
    extension: &str,
) -> Result<PathBuf, FsError> {
    let clean_ext = if extension.starts_with('.') {
        extension.to_owned()
    } else if extension.is_empty() {
        String::new()
    } else {
        format!(".{extension}")
    };
    let tpl = NewItemTemplate {
        id: format!("custom_new:{clean_ext}"),
        label: label.to_owned(),
        extension: clean_ext.clone(),
        default_stem: format!("New {label}"),
        payload: if clean_ext.eq_ignore_ascii_case(".zip") {
            NewTemplatePayload::Bytes(EMPTY_ZIP_BYTES.to_vec())
        } else {
            NewTemplatePayload::EmptyFile
        },
    };
    create_new_from_template(dir, &tpl)
}

/// Creates a native Windows `.lnk` shortcut at `dst_lnk` pointing to `target_path` via `IShellLinkW`.
///
/// # Errors
///
/// Returns [`FsError::Win32`] if COM or `IPersistFile::Save` fails.
pub fn create_windows_shortcut(target_path: &Path, dst_lnk: &Path) -> Result<(), FsError> {
    #[expect(
        unsafe_code,
        reason = "Initializing STA COM to create IShellLinkW shortcut"
    )]
    // SAFETY: Balanced with `CoUninitialize` below if `hr.is_ok()`.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let should_uninit = hr.is_ok();

    let res = (|| -> Result<(), FsError> {
        #[expect(
            unsafe_code,
            reason = "Creating ShellLink COM object via CoCreateInstance"
        )]
        // SAFETY: STA COM is initialized on this thread.
        let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
            .map_err(|err| FsError::Win32 {
                api: "CoCreateInstance(ShellLink)",
                code: err.code().0.cast_unsigned(),
                path: Some(dst_lnk.to_path_buf()),
            })?;

        let target_wide: Vec<u16> = target_path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        #[expect(
            unsafe_code,
            reason = "Setting shortcut target via IShellLinkW::SetPath"
        )]
        // SAFETY: `target_wide` is NUL-terminated UTF-16.
        unsafe { link.SetPath(PCWSTR(target_wide.as_ptr())) }.map_err(|err| FsError::Win32 {
            api: "IShellLinkW::SetPath",
            code: err.code().0.cast_unsigned(),
            path: Some(target_path.to_path_buf()),
        })?;

        if let Some(parent) = target_path.parent() {
            let dir_wide: Vec<u16> = parent
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            #[expect(unsafe_code, reason = "Setting working directory on IShellLinkW")]
            // SAFETY: `dir_wide` is NUL-terminated UTF-16.
            let _ = unsafe { link.SetWorkingDirectory(PCWSTR(dir_wide.as_ptr())) };
        }

        let persist: IPersistFile = link.cast().map_err(|err| FsError::Win32 {
            api: "IShellLinkW::cast(IPersistFile)",
            code: err.code().0.cast_unsigned(),
            path: Some(dst_lnk.to_path_buf()),
        })?;
        let dst_wide: Vec<u16> = dst_lnk
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        #[expect(unsafe_code, reason = "Saving .lnk shortcut via IPersistFile::Save")]
        // SAFETY: `dst_wide` is NUL-terminated UTF-16.
        unsafe { persist.Save(PCWSTR(dst_wide.as_ptr()), true) }.map_err(|err| FsError::Win32 {
            api: "IPersistFile::Save",
            code: err.code().0.cast_unsigned(),
            path: Some(dst_lnk.to_path_buf()),
        })?;
        Ok(())
    })();

    if should_uninit {
        #[expect(unsafe_code, reason = "Balancing CoInitializeEx")]
        // SAFETY: `CoInitializeEx` succeeded above.
        unsafe {
            CoUninitialize();
        }
    }
    res
}

/// Executes a discovered or user-configured context menu command with `{path}` / `{dir}` / `%1` /
/// `%V` / `%L` / `%W` placeholder expansion without flashing a spurious console window.
pub fn launch_context_command(
    command: &str,
    args_template: &str,
    target_path: &Path,
    target_dir: &Path,
) {
    let path_str = target_path.to_string_lossy();
    let dir_str = target_dir.to_string_lossy();

    let expanded_cmd = expand_env_vars(command);
    if !args_template.trim().is_empty() {
        let expanded_args = args_template
            .replace("{path}", &path_str)
            .replace("{dir}", &dir_str)
            .replace("%1", &path_str)
            .replace("%V", &dir_str)
            .replace("%v", &dir_str)
            .replace("%L", &path_str);
        let tokens = split_windows_args(&expanded_args);
        let mut cmd = Command::new(expanded_cmd.trim().trim_matches('"'));
        cmd.args(tokens).current_dir(target_dir);
        let is_console_tool = command.to_ascii_lowercase().contains("mpcmdrun");
        if is_console_tool {
            cmd.creation_flags(CREATE_NEW_CONSOLE);
        }
        if let Err(err) = cmd.spawn() {
            tracing::warn!(?err, command, "failed to launch context command");
        }
        return;
    }

    // Registry command string format: `"C:\Program Files\App\app.exe" "%1"` or `app.exe "%V"`
    let substituted = expanded_cmd
        .replace("{path}", &path_str)
        .replace("{dir}", &dir_str)
        .replace("%1", &path_str)
        .replace("%L", &path_str)
        .replace("%V", &dir_str)
        .replace("%v", &dir_str)
        .replace("%W", &dir_str);

    let tokens = split_windows_args(&substituted);
    let Some((exe, rest)) = tokens.split_first() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.args(rest).current_dir(target_dir);
    if !exe.to_ascii_lowercase().ends_with("cmd.exe")
        && !exe.to_ascii_lowercase().ends_with("powershell.exe")
        && !exe.to_ascii_lowercase().ends_with("pwsh.exe")
        && !exe.to_ascii_lowercase().ends_with("bash.exe")
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Err(err) = cmd.spawn() {
        tracing::warn!(?err, %exe, "failed to launch registry shell command");
    }
}

/// Launches `path` with the Windows `"runas"` (Administrator) or `"runasuser"` (Different User)
/// verb via `ShellExecuteExW`.
///
/// # Errors
///
/// Returns [`FsError::Win32`] if `ShellExecuteExW` fails or is cancelled.
pub fn launch_with_shell_verb(
    path: &Path,
    verb: &str,
    owner_hwnd: Option<isize>,
) -> Result<(), FsError> {
    let mut verb_wide: Vec<u16> = verb.encode_utf16().collect();
    verb_wide.push(0);
    crate::fast_ops::launch_via_shell_execute_fast(
        path,
        Some(PCWSTR(verb_wide.as_ptr())),
        owner_hwnd,
    )
}

fn pick_unique_child(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}{ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..1000_u32 {
        let cand = dir.join(format!("{stem} ({n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    first
}

fn sanitize_stem(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        "New Item".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            let mut var = String::new();
            let mut closed = false;
            for next in chars.by_ref() {
                if next == '%' {
                    closed = true;
                    break;
                }
                var.push(next);
            }
            if closed && !var.is_empty() {
                if let Ok(val) = std::env::var(&var) {
                    out.push_str(&val);
                } else {
                    out.push('%');
                    out.push_str(&var);
                    out.push('%');
                }
            } else {
                out.push('%');
                out.push_str(&var);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_windows_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn open_reg_key(root: HKEY, subkey: &str) -> Option<RegGuard> {
    let wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let mut handle = HKEY::default();
    #[expect(
        unsafe_code,
        reason = "Opening read-only Win32 registry key via RegOpenKeyExW"
    )]
    // SAFETY: `wide` is NUL-terminated UTF-16 and `handle` receives the opened key.
    let status = unsafe {
        RegOpenKeyExW(
            root,
            PCWSTR(wide.as_ptr()),
            Some(0),
            KEY_READ,
            &raw mut handle,
        )
    };
    (status == ERROR_SUCCESS).then_some(RegGuard(handle))
}

fn enum_subkeys(key: HKEY) -> Vec<String> {
    let mut out = Vec::new();
    let mut idx = 0_u32;
    let mut buf = [0_u16; 256];
    loop {
        #[allow(clippy::cast_possible_truncation)]
        let mut len = buf.len() as u32;
        #[expect(unsafe_code, reason = "Enumerating registry subkeys via RegEnumKeyExW")]
        // SAFETY: `key` is an open registry key and `buf` has capacity `len`.
        let status = unsafe {
            RegEnumKeyExW(
                key,
                idx,
                Some(PWSTR(buf.as_mut_ptr())),
                &raw mut len,
                None,
                None,
                None,
                None,
            )
        };
        idx = idx.saturating_add(1);
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
            break;
        }
        out.push(
            OsString::from_wide(&buf[..len as usize])
                .to_string_lossy()
                .into_owned(),
        );
    }
    out
}

fn reg_value_exists(key: HKEY, name: &str) -> bool {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut byte_len = 0_u32;
    let mut kind = REG_VALUE_TYPE::default();
    #[expect(
        unsafe_code,
        reason = "Checking Win32 registry value presence via RegGetValueW"
    )]
    // SAFETY: `key` is an open registry key and `wide` is NUL-terminated UTF-16.
    let status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            PCWSTR(wide.as_ptr()),
            RRF_RT_ANY,
            Some(&raw mut kind),
            None,
            Some(&raw mut byte_len),
        )
    };
    status == ERROR_SUCCESS || status == ERROR_MORE_DATA
}

fn read_reg_string(key: HKEY, name: &str) -> Option<String> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let val_ptr = if name.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(wide.as_ptr())
    };
    let mut byte_len = 0_u32;
    let mut kind = REG_VALUE_TYPE::default();
    #[expect(
        unsafe_code,
        reason = "Querying Win32 registry string length via RegGetValueW"
    )]
    // SAFETY: `key` is an open registry key.
    let status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            val_ptr,
            RRF_RT_REG_SZ,
            Some(&raw mut kind),
            None,
            Some(&raw mut byte_len),
        )
    };
    if status != ERROR_SUCCESS || byte_len < 2 {
        return None;
    }
    let units = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0_u16; units];
    #[expect(unsafe_code, reason = "Reading Win32 registry string via RegGetValueW")]
    // SAFETY: `buf` has capacity at least `byte_len` bytes.
    let read_status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            val_ptr,
            RRF_RT_REG_SZ,
            Some(&raw mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut byte_len),
        )
    };
    if read_status != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
        return None;
    }
    let nul = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
    Some(
        OsString::from_wide(&buf[..nul])
            .to_string_lossy()
            .into_owned(),
    )
}

fn read_reg_binary(key: HKEY, name: &str) -> Option<Vec<u8>> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut byte_len = 0_u32;
    let mut kind = REG_VALUE_TYPE::default();
    #[expect(
        unsafe_code,
        reason = "Querying Win32 registry binary length via RegGetValueW"
    )]
    // SAFETY: `key` is an open registry key.
    let status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            PCWSTR(wide.as_ptr()),
            RRF_RT_ANY,
            Some(&raw mut kind),
            None,
            Some(&raw mut byte_len),
        )
    };
    if status != ERROR_SUCCESS || byte_len == 0 || byte_len > 65_536 || kind != REG_BINARY {
        return None;
    }
    let mut buf = vec![0_u8; byte_len as usize];
    #[expect(
        unsafe_code,
        reason = "Reading Win32 registry binary value via RegGetValueW"
    )]
    // SAFETY: `buf` has length `byte_len`.
    let read_status = unsafe {
        RegGetValueW(
            key,
            PCWSTR::null(),
            PCWSTR(wide.as_ptr()),
            RRF_RT_ANY,
            Some(&raw mut kind),
            Some(buf.as_mut_ptr().cast()),
            Some(&raw mut byte_len),
        )
    };
    if read_status != ERROR_SUCCESS {
        return None;
    }
    buf.truncate(byte_len as usize);
    Some(buf)
}

/// Returns `true` when `path` is an executable or runnable script suitable for "Run as
/// administrator" / "Run as different user".
#[must_use]
pub fn is_runnable_as_admin(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "exe" | "com" | "bat" | "cmd" | "msi" | "ps1" | "msc" | "vbs"
            )
        })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::{
        create_new_custom_file, create_new_from_template, discover_new_item_templates,
        discover_shell_tools, split_windows_args,
    };

    #[test]
    fn discovers_windows_new_templates_and_creates_unique_files() {
        let templates = discover_new_item_templates();
        assert!(templates.iter().any(|t| t.id == "new:folder"));
        assert!(templates.iter().any(|t| t.id == "new:.txt"));

        let tmp = TempDir::new().unwrap();
        let txt_tpl = templates.iter().find(|t| t.id == "new:.txt").unwrap();
        let first = create_new_from_template(tmp.path(), txt_tpl).unwrap();
        let second = create_new_from_template(tmp.path(), txt_tpl).unwrap();
        assert!(first.is_file());
        assert!(second.is_file());
        assert_ne!(first, second);

        let custom = create_new_custom_file(tmp.path(), "Rust File", "rs").unwrap();
        assert_eq!(custom.extension().and_then(|e| e.to_str()), Some("rs"));
    }

    #[test]
    fn shell_tool_discovery_and_arg_splitting_work_cleanly() {
        let _tools = discover_shell_tools();
        let args = split_windows_args(r#""C:\Program Files\App\app.exe" --dir "C:\My Folder""#);
        assert_eq!(
            args,
            vec![r"C:\Program Files\App\app.exe", "--dir", r"C:\My Folder"]
        );
    }
}
