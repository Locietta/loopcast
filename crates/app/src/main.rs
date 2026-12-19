#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod assets;
mod chat;
mod popout;
mod presets;
mod settings_view;
mod share_picker;
mod shell;
mod update;
mod video_adapter;
mod video_view;
mod win32;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;
use log::{info, warn};
use std::time::Duration;

use loopcast_core::room::RoomClient;
use loopcast_core::settings::{Settings, SettingsWriter};

use crate::app::LoopcastApp;

fn main() {
    shell::init_logging();
    let failed_update = update::wait_for_previous();
    info!("starting Loopcast {}", update::VERSION);
    loopcast_core::sources::enable_dpi_awareness();

    let activations = match shell::single_instance() {
        Ok(shell::Instance::Primary { activations }) => Some(activations),
        Ok(shell::Instance::Secondary) => {
            if shell::links::forward().is_err() {
                warn!("无法转发邀请链接");
            }
            info!("another instance is running; asked it to show itself");
            return;
        }
        Err(e) => {
            warn!("single-instance check failed: {e:#}");
            None
        }
    };

    let settings = Settings::load();
    let writer = SettingsWriter::new();
    let app_writer = writer.clone();
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(3, 6));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(workers)
        .thread_name("loopcast-rt")
        .build()
        .expect("tokio runtime");
    let (client, events) = RoomClient::spawn(runtime.handle(), app::client_config(&settings));
    let updates = update::Updater::start(runtime.handle(), settings.ui.auto_update);
    let gui_updates = updates.clone();
    let app_client = client.clone();
    let invitations = shell::links::listen(runtime.handle());

    gpui_kit::application().with_assets(assets::AppAssets).run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, initial_size(), cx))),
            window_min_size: Some(size(px(760.), px(520.))),
            // Keep GPUI's default unfocused frame-rate throttle (~30 fps):
            // DirectComposition video surfaces present at full 60 fps
            // independently of GPUI chrome repaints.
            // Self-drawn title bar (app/title_bar.rs). The title still names
            // the taskbar / Alt-Tab entry, so it must not be `None`.
            titlebar: Some(TitlebarOptions {
                title: Some(app::window_title(None).into()),
                appears_transparent: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let task = gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| {
                let mut app = LoopcastApp::new(app_client, events, settings, app_writer, activations, window, cx);
                app.attach_invites(invitations, window, cx);
                app.attach_updates(gui_updates, failed_update, window, cx);
                app
            })
        });
        cx.spawn(async move |cx| match task.await {
            Ok((handle, _)) => {
                // Closing the main window (not hidden to the tray) quits the app,
                // also closing any pop-out video windows.
                cx.update(|cx| {
                    cx.on_window_closed(move |cx, closed| {
                        if closed == handle.window_id() {
                            cx.quit();
                        }
                    })
                    .detach();
                });
            }
            Err(e) => log::error!("opening main window: {e:#}"),
        })
        .detach();
    });
    info!("GUI closed, shutting down media");
    // Leave properly (stop the share, then close the connection) so nobody
    // sees a ghost participant until the server times us out.
    let shutdown = client.shutdown();
    if runtime
        .block_on(async { tokio::time::timeout(Duration::from_secs(2), shutdown).await })
        .is_err()
    {
        warn!("leaving the room timed out");
    }
    runtime.shutdown_timeout(Duration::from_secs(1));
    if !writer.flush(Duration::from_secs(2)) {
        warn!("saving settings timed out");
    }
    if let Err(e) = updates.finish() {
        warn!("update on exit failed: {e:#}");
    }
    info!("shutdown complete");
}

/// Initial window size; debug builds take `LOOPCAST_DEV_SIZE=<w>x<h>` (UI
/// testing at small sizes).
fn initial_size() -> Size<Pixels> {
    let dev = cfg!(debug_assertions)
        .then(|| std::env::var("LOOPCAST_DEV_SIZE").ok())
        .flatten()
        .and_then(|v| {
            let (w, h) = v.split_once('x')?;
            Some(size(px(w.trim().parse().ok()?), px(h.trim().parse().ok()?)))
        });
    dev.unwrap_or(size(px(1200.), px(760.)))
}
