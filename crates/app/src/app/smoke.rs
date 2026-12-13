//! Native UI tests for the simulated stage and a pair of local EasyTier clients.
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

/// Real window capture and decoding, scoped to this test's own window. No
/// monitor capture, system audio, clipboard writes or normal profile access.
#[test]
#[ignore = "requires EasyTier, a desktop, hardware H.264 and LOOPCAST_DEV_PROFILE=p2p-smoke"]
fn native_mesh() {
    use crate::presets::{PRESETS, PickedSource, share_options};
    use anyhow::{Context as _, ensure};
    use loopcast_core::room::{ClientConfig, Command};
    use loopcast_core::{settings::ShareAudio, sources::CaptureTarget};
    assert_eq!(loopcast_core::settings::dev_profile().as_deref(), Some("p2p-smoke"));
    for key in [
        "LOOPCAST_DEV_AUTOJOIN",
        "LOOPCAST_DEV_ROOM_INPUT",
        "LOOPCAST_DEV_CHAT",
        "LOOPCAST_DEV_SHARE",
    ] {
        assert!(dev_env(key).is_none());
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let config = ClientConfig {
        cues: false,
        ..Default::default()
    };
    let (host, events) = RoomClient::spawn(rt.handle(), config.clone());
    let (guest, mut remote) = RoomClient::spawn(rt.handle(), config);
    let host_ui = host.clone();
    let host_state = host.clone();
    let guest_ui = guest.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    gpui_kit::application()
        .with_assets(crate::assets::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            let opening = gpui_kit::open_window(
                WindowOptions {
                    focus: false,
                    titlebar: Some(TitlebarOptions {
                        title: Some("loopcast P2P test".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                        None,
                        size(px(800.), px(540.)),
                        cx,
                    ))),
                    ..Default::default()
                },
                cx,
                move |w, cx| {
                    let mut settings = Settings::default();
                    settings.ui.join_muted = true;
                    settings.ui.notification_sounds = false;
                    settings.display_name = "测试".into();
                    cx.new(|cx| LoopcastApp::new(host_ui, events, settings, SettingsWriter::new(), None, w, cx))
                },
            );
            cx.spawn(async move |cx| {
                let result: anyhow::Result<()> = async {
                    let (handle, app) = opening.await?;
                    let deadline = std::time::Instant::now() + Duration::from_secs(35);
                    macro_rules! wait_for {
                        ($condition:expr) => {
                            while !$condition {
                                ensure!(
                                    std::time::Instant::now() < deadline,
                                    "timeout at {}",
                                    stringify!($condition)
                                );
                                cx.background_executor()
                                    .timer(Duration::from_millis(60))
                                    .await;
                            }
                        };
                    }
                    cx.background_executor().timer(Duration::from_millis(400)).await;
                    let hwnd = handle
                        .update(cx, |_, w, cx| {
                            app.update(cx, |a, cx| {
                                assert!(a.p2p);
                                a.join(w, cx);
                            });
                            crate::win32::window_hwnd(w)
                        })?
                        .context("test window missing")?;
                    wait_for!(app.read_with(cx, |a, _| a.state.connection == Connection::Connected));
                    let invite = app
                        .read_with(cx, |a, _| a.state.p2p_invite.clone())
                        .context("invite missing")?;
                    guest_ui.send(Command::SetMuted(true));
                    guest_ui.send(Command::P2p {
                        name: "观众".into(),
                        room: String::new(),
                        invite: Some(invite),
                    });
                    wait_for!(guest_ui.state().participants.len() == 2);
                    let source = PickedSource {
                        target: CaptureTarget::Window(hwnd),
                        pid: Some(std::process::id()),
                    };
                    let options = share_options(&source, &PRESETS[0], None, None, false, ShareAudio::None);
                    app.read_with(cx, |a, _| a.client.send(Command::StartShare(options)));
                    wait_for!(guest_ui.state().participants.iter().any(|p| p.streaming));
                    let id = app.read_with(cx, |a, _| a.state.local_identity.clone());
                    wait_for!(app.read_with(cx, |a, _| {
                        a.preview.as_ref().is_some_and(|p| p.mailbox.latest().is_some())
                    }));
                    guest_ui.send(Command::Watch(id.clone()));
                    let mut video = None;
                    wait_for!({
                        while let Ok(e) = remote.try_recv() {
                            if let Event::WatchStarted { video: v, .. } = e {
                                video = Some(v);
                            }
                        }
                        video.as_ref().is_some_and(|v| v.stats().width > 0)
                    });
                    let stats = video.unwrap().stats();
                    println!("GPU capture -> peer decoded {}x{}", stats.width, stats.height);
                    wait_for!(host_state.state().participants.iter().any(|p| p.watching_me));
                    guest_ui.send(Command::Unwatch(id.clone()));
                    wait_for!(host_state.state().participants.iter().all(|p| !p.watching_me));
                    wait_for!(matches!(&host_state.state().share, ShareState::Live { stats, .. }
                        if stats.fps == 0. && stats.target_kbps == 0));
                    guest_ui.send(Command::Watch(id));
                    let mut resumed = None;
                    wait_for!({
                        while let Ok(e) = remote.try_recv() {
                            if let Event::WatchStarted { video, .. } = e {
                                resumed = Some(video);
                            }
                        }
                        resumed.as_ref().is_some_and(|v| v.stats().width > 0)
                    });
                    app.read_with(cx, |a, _| a.client.send(Command::StopShare));
                    wait_for!(guest_ui.state().participants.iter().all(|p| !p.watched && !p.streaming));
                    app.read_with(cx, |a, _| a.client.send(Command::Leave));
                    wait_for!(app.read_with(cx, |a, _| !a.state.in_room()));
                    let new_link = guest_ui.state().p2p_invite.clone().context("survivor invite missing")?;
                    handle.update(cx, |_, w, cx| {
                        app.update(cx, |a, cx| {
                            a.peer_input.update(cx, |i, cx| i.set_value(new_link.0, w, cx));
                        })
                    })?;
                    cx.background_executor().timer(Duration::from_millis(300)).await;
                    handle.update(cx, |_, w, cx| app.update(cx, |a, cx| a.join(w, cx)))?;
                    wait_for!(app.read_with(cx, |a, _| a.state.participants.len() == 2));
                    ensure!(app.read_with(cx, |a, _| a.settings.recent_rooms.is_empty() && a.state.muted));
                    Ok(())
                }
                .await;
                let _ = tx.send(result);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    rt.block_on(async {
        tokio::join!(host.shutdown(), guest.shutdown());
    });
    rx.recv().unwrap().unwrap();
}
