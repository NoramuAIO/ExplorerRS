//! `ExplorerRS` GPUI desktop application entry point.

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod ai_drawer;
mod file_list;
mod icons;
mod ipc;
mod preview_drawer;
mod properties_modal;
mod settings_modal;
mod shell;
mod sidebar;
mod status_bar;
mod theme;
mod titlebar;
mod toolbar;
mod win32_chrome;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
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
    path: Option<PathBuf>,
}

impl CliArgs {
    fn parse() -> Self {
        let mut measure_idle_ram = false;
        let mut new_window = false;
        let mut path = None;

        for arg in std::env::args_os().skip(1) {
            if let Some(s) = arg.to_str() {
                match s {
                    "--measure-idle-ram" => measure_idle_ram = true,
                    "--new-window" => new_window = true,
                    _ if path.is_none() => path = Some(PathBuf::from(arg)),
                    _ => {}
                }
            } else if path.is_none() {
                path = Some(PathBuf::from(arg));
            }
        }

        if let Some(p) = path.as_mut()
            && p.is_relative()
            && let Ok(cwd) = std::env::current_dir()
        {
            *p = cwd.join(&*p);
        }

        Self {
            measure_idle_ram,
            new_window,
            path,
        }
    }
}

fn main() -> Result<()> {
    let cli = CliArgs::parse();
    if cli.measure_idle_ram {
        crate::win32_chrome::attach_parent_console_if_available();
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

    let ipc_server = if cli.measure_idle_ram {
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
        register_keybindings(cx);
        register_file_list_keybindings(cx);

        let initial_location = initial_path.map_or(Location::ThisPc, Location::Fs);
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

        open_explorer_window(app_state, registry, services, window_id, cx).detach_and_log_err(cx);
    });

    Ok(())
}
