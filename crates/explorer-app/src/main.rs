//! `ExplorerRS` GPUI desktop application entry point.

mod ipc;
mod theme;
mod win32_chrome;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use explorer_core::{AppSettings, AppState};
use explorer_fs::Location;
use gpui_kit::{
    App, AppContext, Context, IntoElement, ParentElement, Render, Styled, TaskExt, Window,
    WindowBackgroundAppearance, WindowOptions, div, px, rgb,
};

use crate::ipc::{InstanceRole, IpcCommand, IpcServer, acquire_or_forward, default_pipe_name};
use crate::theme::FluentTheme;
use crate::win32_chrome::{apply_mica_alt_to_window, query_process_memory_stats};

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

        Self {
            measure_idle_ram,
            new_window,
            path,
        }
    }
}

struct ShellView {
    theme: FluentTheme,
    _app_state: AppState,
    _ipc_server: Option<IpcServer>,
}

impl Render for ShellView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .bg(rgb(self.theme.background))
            .text_color(rgb(self.theme.text_primary))
            .p(px(16.0))
            .child("ExplorerRS")
    }
}

fn main() -> Result<()> {
    let cli = CliArgs::parse();
    let settings = AppSettings::default();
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

    let active_theme = FluentTheme::for_preference(settings.theme);
    let measure_idle_ram = cli.measure_idle_ram;

    gpui_kit::application().run(move |cx: &mut App| {
        gpui_kit::init(cx);

        let options = WindowOptions {
            window_background: WindowBackgroundAppearance::MicaBackdrop,
            ..WindowOptions::default()
        };

        let mut app_state = AppState::new(settings);
        if let Some(path) = initial_path {
            let _ = app_state.open_window(Location::Fs(path));
        }

        let mut ipc_server = ipc_server;
        gpui_kit::open_window(options, cx, move |window, cx| {
            if let Err(err) = apply_mica_alt_to_window(window, active_theme.dwm_dark) {
                tracing::debug!(?err, "failed to apply Mica Alt chrome");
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

            let server = ipc_server.take();
            cx.new(|_| ShellView {
                theme: active_theme,
                _app_state: app_state,
                _ipc_server: server,
            })
        })
        .detach_and_log_err(cx);
    });

    Ok(())
}
