//! Offline native smoke test, using a generated frame and a local room snapshot.
use super::{
    Connection, Event, FrameMailbox, LoopcastApp, ParticipantInfo, Preview, RoomClient, RoomState, Settings,
    SettingsWriter, dev_env, video_view,
};
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use loopcast_core::room::ShareState;
use loopcast_core::view::VideoFrame;
use std::sync::Arc;
use std::time::Duration;

#[test]
#[ignore = "opens an interactive window and briefly enters fullscreen"]
fn native_stage() {
    assert!(dev_env("LOOPCAST_DEV_AUTOJOIN").is_none());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (client, events) = RoomClient::spawn(rt.handle(), Default::default());
    let (tx, rx) = std::sync::mpsc::channel();
    gpui_kit::application()
        .with_assets(crate::assets::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            let options = WindowOptions {
                focus: false,
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(760.), px(520.)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("loopcast UI test".into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let opening = gpui_kit::open_window(options, cx, move |w, cx| {
                let mut settings = Settings::default();
                settings.ui.join_muted = true;
                settings.display_name = "小林".into();
                cx.new(|cx| LoopcastApp::new(client, events, settings, SettingsWriter::new(), None, w, cx))
            });
            cx.spawn(async move |cx| {
                let result: anyhow::Result<()> = async {
                    let (handle, app) = opening.await?;
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    handle.update(cx, |_, window, cx| {
                        app.update(cx, |a, cx| {
                            a.state = Arc::new(RoomState {
                                connection: Connection::Connected,
                                room: "周末游戏".into(),
                                local_identity: "me".into(),
                                participants: vec![
                                    ParticipantInfo {
                                        identity: "me".into(),
                                        name: "小林".into(),
                                        is_local: true,
                                        streaming: true,
                                        has_mic: true,
                                        mic_muted: true,
                                        ..Default::default()
                                    },
                                    ParticipantInfo {
                                        identity: "other".into(),
                                        name: "小周".into(),
                                        speaking: true,
                                        has_mic: true,
                                        ..Default::default()
                                    },
                                ],
                                share: ShareState::Starting,
                                muted: true,
                                voice_ok: true,
                                input_ok: true,
                                output_ok: true,
                                ..Default::default()
                            });
                            let mailbox = FrameMailbox::new();
                            a.preview = Some(Preview {
                                view: video_view(mailbox.clone(), window, cx),
                                mailbox: mailbox.clone(),
                            });
                            mailbox.push(VideoFrame {
                                width: 640,
                                height: 360,
                                bgra: [120, 80, 42, 255].repeat(640 * 360),
                                timestamp_us: 0,
                            });
                            cx.notify();
                        })
                    })?;
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    let grid = app.read_with(cx, |a, _| a.stage_size.get().unwrap());
                    app.update(cx, |a, cx| a.set_focus(Some("me".into()), cx));
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    let focus = app.read_with(cx, |a, _| a.stage_size.get().unwrap());
                    anyhow::ensure!(focus.width > grid.width, "member list did not collapse");
                    handle.update(cx, |_, w, cx| {
                        app.update(cx, |a, cx| a.toggle_video_fullscreen("me", w, cx))
                    })?;
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    let full = handle.update(cx, |_, w, _| w.is_fullscreen())?;
                    anyhow::ensure!(full, "fullscreen did not activate");
                    handle.update(cx, |_, w, cx| {
                        app.update(cx, |a, cx| a.on_event(Event::ShareStopped { reason: None }, w, cx))
                    })?;
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    anyhow::ensure!(
                        !handle.update(cx, |_, w, _| w.is_fullscreen())?,
                        "fullscreen survived stream end"
                    );
                    Ok(())
                }
                .await;
                let _ = tx.send(result);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    rx.recv().unwrap().unwrap();
}
