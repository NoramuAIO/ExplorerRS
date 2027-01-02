//! `ExplorerRS` GPUI desktop application entry point.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod access_denied_modal;
mod ai_drawer;
mod context_menu;
mod file_list;
mod icons;
mod ipc;
mod preview_drawer;
mod properties_modal;
mod remote_modal;
mod settings_modal;
mod shell;
mod sidebar;
mod status_bar;
mod theme;
mod titlebar;
mod toolbar;
mod ui_shared;
mod win32_chrome;
mod windows_settings_search;
mod workspaces_modal;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use compact_str::CompactString;
use explorer_core::{AppSettings, AppState, default_settings_path, load_settings};
use explorer_fs::{
    DEFAULT_ICON_CACHE_BYTES, DEFAULT_THUMBNAIL_CACHE_BYTES, ExtInterner, IconCache, Location,
    ShellOpWorker, ThumbnailCache,
};
use explorer_search::{DEFAULT_HOT_INDEX_MAX_BYTES, SearchCoordinator};
use gpui_kit::{App, TaskExt};

use crate::file_list::register_file_list_keybindings;
use crate::icons::ExplorerAssets;
use crate::ipc::{InstanceRole, IpcCommand, acquire_or_forward, default_pipe_name};
use crate::shell::{SharedServices, WindowRegistry, open_explorer_window, spawn_ipc_listener};
use crate::titlebar::register_keybindings;
use crate::win32_chrome::query_process_memory_stats;

struct CliArgs {
    measure_idle_ram: bool,
    new_window: bool,
    elevated: bool,
    path: Option<PathBuf>,
}

impl CliArgs {
    fn parse() -> Self {
        let mut measure_idle_ram = false;
        let mut new_window = false;
        let mut elevated = false;
        let mut path = None;

        for arg in std::env::args_os().skip(1) {
            if let Some(raw) = arg.to_str() {
                let s = raw.trim();
                match s {
                    "--measure-idle-ram" => measure_idle_ram = true,
                    "--new-window" => new_window = true,
                    "--elevated" => elevated = true,
                    "/e" | "/e," | "/n" | "/n," | "/separate" => {}
                    _ if path.is_none() => {
                        let cleaned = s
                            .strip_prefix("/root,")
                            .or_else(|| s.strip_prefix("/e,"))
                            .or_else(|| s.strip_prefix("/select,"))
                            .unwrap_or(s)
                            .trim_matches('"');
                        if !cleaned.is_empty() {
                            path = Some(PathBuf::from(cleaned));
                        }
                    }
                    _ => {}
                }
            } else if path.is_none() {
                path = Some(PathBuf::from(arg));
            }
        }

        if let Some(p) = path.as_mut() {
            let raw = p.to_string_lossy();
            let is_virtual = raw.starts_with("::") || raw.starts_with("shell:");
            if !is_virtual
                && p.is_relative()
                && let Ok(cwd) = std::env::current_dir()
            {
                *p = cwd.join(&*p);
            }
        }

        Self {
            measure_idle_ram,
            new_window,
            elevated,
            path,
        }
    }
}

/// Maps a CLI or IPC path argument to the appropriate [`Location`] (ensuring virtual `::{...}` or
/// `shell:...` targets passed by Windows Explorer hooks never enter `Location::Fs`).
pub(crate) fn location_from_cli_path(path: Option<PathBuf>) -> Location {
    let Some(p) = path else {
        return Location::ThisPc;
    };
    let raw = p.to_string_lossy();
    if let Some(parsed) = explorer_fs::parse_remote_url(&raw) {
        if let Some(pass) = parsed.inline_password
            && let Location::Remote {
                scheme,
                ref host,
                port,
                ref username,
                ..
            } = parsed.location
        {
            let _ = explorer_fs::save_remote_password(
                scheme,
                host,
                port,
                username.as_deref().unwrap_or(""),
                &pass,
            );
        }
        return parsed.location;
    }
    if raw.starts_with("::") || raw.starts_with("shell:") {
        if raw.eq_ignore_ascii_case("::{20D04FE0-3AEA-1069-A2D8-08002B30309D}")
            || raw.eq_ignore_ascii_case("shell:MyComputerFolder")
        {
            return Location::ThisPc;
        }
        let lower = raw.to_ascii_lowercase();
        let friendly = if lower.contains("f874310e-b6b7-47dc-bc84-b9e6b38f5903")
            || lower.contains("679f85cb-0220-4080-b29b-5540cc05aab6")
        {
            CompactString::const_new("Home")
        } else {
            CompactString::new(raw.as_ref())
        };
        return Location::Shell {
            parsing_name: raw.into_owned(),
            display_name: friendly,
        };
    }
    if explorer_fs::is_recycle_bin_disk_path(&p) {
        return Location::Shell {
            parsing_name: "shell:RecycleBinFolder".to_owned(),
            display_name: CompactString::const_new("Recycle Bin"),
        };
    }
    if let Some(rest) = raw
        .strip_prefix("explorerrs://")
        .or_else(|| raw.strip_prefix("EXPLORERRS://"))
    {
        let decoded = rest.trim_matches(['/', '"']);
        if !decoded.is_empty() {
            return Location::Fs(PathBuf::from(decoded));
        }
        return Location::ThisPc;
    }
    if p.is_file() {
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(explorer_fs::is_supported_archive_ext)
        {
            return Location::ZipArchive {
                archive_path: p,
                inner_dir: CompactString::default(),
            };
        }
        if let Some(parent) = p.parent() {
            return Location::Fs(parent.to_path_buf());
        }
    }
    Location::Fs(p)
}

#[expect(
    clippy::too_many_lines,
    reason = "Entry point handles OpenSSH askpass, CLI parsing, elevated IPC bypass, settings, services, and GPUI app run"
)]
fn main() -> Result<()> {
    // Fast-path OpenSSH `SSH_ASKPASS` responder used by native Windows `sftp.exe` connections.
    if let Ok(secret) = std::env::var("EXPLORERRS_ASKPASS_SECRET") {
        use std::io::Write as _;
        let _ = std::io::stdout().write_all(secret.as_bytes());
        let _ = std::io::stdout().write_all(b"\n");
        let _ = std::io::stdout().flush();
        return Ok(());
    }

    let cli = CliArgs::parse();
    if cli.measure_idle_ram {
        crate::win32_chrome::attach_parent_console_if_available();
    } else if let Err(err) = explorer_fs::register_app_in_windows_default_apps() {
        tracing::debug!(?err, "failed to refresh Windows Default Apps registration");
    }
    let settings = if let Some(settings_path) = default_settings_path() {
        match load_settings(&settings_path) {
            Ok(loaded) => loaded,
            Err(err) => {
                tracing::debug!(?err, path = %settings_path.display(), "using default settings");
                AppSettings::default()
            }
        }
    } else {
        AppSettings::default()
    };
    let initial_path = cli.path.clone();

    // Never forward elevated Administrator instances back to a non-elevated primary instance via
    // IPC — otherwise `Open as Administrator` would silently downgrade back to a standard token.
    let skip_ipc = cli.measure_idle_ram || cli.elevated || explorer_fs::is_process_elevated();
    let ipc_server = if skip_ipc {
        None
    } else {
        let cmd = if cli.new_window {
            IpcCommand::OpenWindow {
                path: cli.path.clone(),
            }
        } else {
            IpcCommand::OpenTab {
                path: cli.path.clone(),
            }
        };
        match acquire_or_forward(&default_pipe_name(), &cmd)? {
            InstanceRole::Primary(server) => Some(server),
            InstanceRole::Secondary => return Ok(()),
        }
    };

    let measure_idle_ram = cli.measure_idle_ram;
    let interner = Arc::new(ExtInterner::new());
    let search_coordinator = Arc::new(SearchCoordinator::new(
        Arc::clone(&interner),
        DEFAULT_HOT_INDEX_MAX_BYTES,
    )?);

    gpui_kit::application()
        .with_assets(ExplorerAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            crate::theme::FluentTheme::for_preference(settings.theme).sync_gpui_theme(cx);
            register_keybindings(cx, &settings.shortcuts);
            register_file_list_keybindings(cx, &settings.shortcuts);

            let initial_location = location_from_cli_path(initial_path);
            let app_state = Rc::new(RefCell::new(AppState::new(settings)));
            let registry: WindowRegistry = Rc::new(RefCell::new(HashMap::new()));
            let services = SharedServices {
                icon_cache: Arc::new(IconCache::new(DEFAULT_ICON_CACHE_BYTES)),
                thumbnail_cache: Arc::new(ThumbnailCache::new(DEFAULT_THUMBNAIL_CACHE_BYTES)),
                interner,
                shell_op_worker: ShellOpWorker::spawn().ok().map(Arc::new),
                search_coordinator,
            };
            let window_id = app_state.borrow_mut().open_window(initial_location);

            if let Some(server) = ipc_server {
                spawn_ipc_listener(
                    server,
                    Rc::clone(&app_state),
                    Rc::clone(&registry),
                    services.clone(),
                    cx,
                );
            }

            if measure_idle_ram {
                cx.spawn(async move |cx| {
                    // Wait 1 second after first paint before measuring working set.
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    match query_process_memory_stats() {
                        Ok(stats) => {
                            #[allow(clippy::cast_precision_loss)]
                            let pws_mb = stats.private_working_set as f64 / (1024.0 * 1024.0);
                            #[allow(clippy::cast_precision_loss)]
                            let tws_mb = stats.total_working_set as f64 / (1024.0 * 1024.0);
                            #[allow(clippy::cast_precision_loss)]
                            let commit_mb = stats.private_commit as f64 / (1024.0 * 1024.0);
                            println!(
                                "Private Working Set: {pws_mb:.2} MB ({} bytes) | Total Working Set: {tws_mb:.2} MB | Private Commit: {commit_mb:.2} MB",
                                stats.private_working_set
                            );
                        }
                        Err(err) => {
                            eprintln!("Failed to query Private Working Set: {err:#}");
                        }
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            }

            open_explorer_window(app_state, registry, services, window_id, cx)
                .detach_and_log_err(cx);
        });

    Ok(())
}
