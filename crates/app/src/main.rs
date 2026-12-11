#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod assets;
mod chat;
mod popout;
mod presets;
mod settings_view;
mod share_picker;
mod shell;
mod video_adapter;
mod video_view;
mod win32;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;
use log::{info, warn};
use std::time::Duration;

use loopcast_core::room::RoomClient;
use loopcast_core::settings::Settings;

use crate::app::LoopcastApp;

fn main() {
    shell::init_logging();
    // SAFETY: logging has not spawned threads that read the environment; no
    // other threads exist yet.
    unsafe { loopcast_core::clear_proxy_env() };
    loopcast_core::sources::enable_dpi_awareness();

    let activations = match shell::single_instance() {
        Ok(shell::Instance::Primary { activations }) => Some(activations),
        Ok(shell::Instance::Secondary) => {
            info!("another instance is running; asked it to show itself");
            return;
        }
        Err(e) => {
            warn!("single-instance check failed: {e:#}");
            None
        }
    };

    let settings = Settings::load();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(3)
        .thread_name("loopcast-rt")
        .build()
        .expect("tokio runtime");
    let (client, events) = RoomClient::spawn(runtime.handle(), app::client_config(&settings));
    let app_client = client.clone();

    gpui_kit::application().with_assets(assets::AppAssets).run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1200.), px(760.)),
                cx,
            ))),
            window_min_size: Some(size(px(760.), px(520.))),
            // Video tiles must not drop to ~30 fps while another app has focus.
            inactive_frame_interval: None,
            titlebar: Some(TitlebarOptions {
                title: Some("loopcast".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let task = gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| LoopcastApp::new(app_client, events, settings, activations, window, cx))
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
}
