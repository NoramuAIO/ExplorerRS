# ExplorerRS

Native Rust + GPU-accelerated (GPUI) Windows 11 File Explorer with Fluent 2 Mica Alt chrome, ~30 MB idle RAM footprint, multi-pane workflows, instant hybrid search, rich media metadata preview, and local/cloud AI file organization.

## Highlights

- **Ultra-Light Native Performance:** Built in Rust directly on Win32 + GPUI (`~30 MB` idle Private Working Set), streaming directory enumeration, fast Win32 file copy/move/delete, and parallel Recycle Bin operations.
- **Fluent 2 Windows 11 Experience:** Mica Alt translucency, floating tab pills with drag-reorder, customizable 1–6 split panes, Workspaces with tab/pane snapshots & bookmarks, smooth `Ctrl + Mouse Wheel` zoom, marquee drag selection, and localized Turkish (`tr`) + English (`en`) UI.
- **Windows Shell Integration:** Native Windows system clipboard (`CF_HDROP` + Cut/Copy), cross-app & `Alt+Tab` OLE drag-and-drop, native right-click menu & `New >` submenu with authentic Windows application/file-type logos, dark-mode Properties & classic Shell menu helper (`explorer-shell-helper.exe`), and one-click Default File Explorer registration.
- **Rich Preview & Metadata Inspector:** Previews images, video frames, audio artwork, PDFs, Office docs, archives (`.zip`, `.rar`, `.7z`, `.tar`), and 60+ text/code formats with live recursive folder size calculation, magic-byte format detection, pure-Rust EXIF/GPS parsing, and Windows Property System video/audio/document/PE metadata (toggleable in Settings).
- **Power User Navigation:** Instant hybrid search with built-in bilingual Windows 11 Settings search (`ms-settings:*`), top address bar commands (`cmd`, `powershell`, `pwsh`, `wt`, `wsl`, `code`, `rscode`, `*.msc`, `*.cpl`, plus custom user triggers), Windows-style collapsible date grouping (`Today`, `Yesterday`, ...), live USB/OTG/MTP hotplug detection, WSL Linux & Network Locations browsing, and FTP/SFTP support.
- **AI Organizer:** Privacy-first local (Ollama / OpenAI-compatible) or cloud (OpenAI, Gemini, Claude) folder organizer with secret redaction, atomic project protection, WAL crash-safe journals, and one-click Undo.

## Installation

Download the latest `ExplorerRS_<version>_x64-setup.exe` installer from [GitHub Releases](https://github.com/NoramuAIO/ExplorerRS/releases).

## Building from Source

Requires Rust (`1.96+`, MSVC target) on 64-bit Windows 10/11 and NSIS 3.x for packaging.

```powershell
# Build optimized release binaries
cargo build --release --workspace --locked

# Build NSIS installer into dist/ExplorerRS_<version>_x64-setup.exe
.\scripts\build-installer.ps1 -SkipBuild
```

## License

MIT — see [LICENSE](LICENSE).
