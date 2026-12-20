//! Native UI tests for invite prefill and the simulated QUIC stage.
use super::{
    Connection, Event, FrameMailbox, LoopcastApp, ParticipantInfo, Preview, RoomClient, RoomState, Settings,
    SettingsWriter, dev_env,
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
    run_simulated_window(false);
}

#[test]
#[ignore = "opens a local join form without connecting"]
fn native_invite_prefill() {
    run_simulated_window(true);
}

fn run_simulated_window(join_only: bool) {
    assert!(dev_env("LOOPCAST_DEV_AUTOJOIN").is_none());
    assert!(dev_env("LOOPCAST_DEV_ROOM_INPUT").is_none());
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
                settings.recent_relay_rooms = (0..6).map(|n| format!("最近的长房间名测试 {n}")).collect();
                cx.new(|cx| LoopcastApp::new(client, events, settings, SettingsWriter::new(), None, w, cx))
            });
            cx.spawn(async move |cx| {
                let result: anyhow::Result<()> = async {
                    let (handle, app) = opening.await?;
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    if join_only {
                        let addr = "relay.example.org:8443";
                        let room = "游戏".repeat(25);
                        let relay = super::format_relay_invite(addr, &room);
                        handle.update(cx, |_, w, cx| {
                            app.update(cx, |a, cx| {
                                a.room_input.update(cx, |i, cx| i.replace_all(relay, w, cx));
                            })
                        })?;
                        cx.background_executor().timer(Duration::from_millis(300)).await;
                        handle.update(cx, |_, w, cx| {
                            app.update(cx, |a, cx| {
                                assert!(!a.editing_relay);
                                assert_eq!(a.relay_input.read(cx).value().to_string(), addr.to_string());
                                assert_eq!(a.room_input.read(cx).value().to_string(), room);
                                assert!(!a.is_joining() && !a.state.in_room());
                                a.relay_secret.update(cx, |i, cx| i.set_value("test-only", w, cx));
                                a.join_recent("另一个房间".into(), false, w, cx);
                                assert!(a.relay_secret.read(cx).value().is_empty());
                                a.join_recent("无需密码".into(), false, w, cx);
                                assert!(!a.is_joining());
                                a.join_recent("另一个房间".into(), false, w, cx);
                                assert!(!a.is_joining());
                                assert_eq!(a.room_input.read(cx).value().to_string(), "另一个房间");
                                assert!(!serde_json::to_string(&a.settings).unwrap().contains("test-only"));
                                assert!(!a.take_invite("loopcast://relay/example.org:7885/周末", w, cx));
                                a.pending_join = true;
                                a.relay_secret.update(cx, |i, cx| i.set_value("test-only", w, cx));
                                a.on_event(
                                    Event::Left {
                                        error: Some("测试".into()),
                                    },
                                    w,
                                    cx,
                                );
                                assert!(!a.editing_relay && a.relay_secret.read(cx).value().is_empty());
                                assert_eq!(a.join_error.as_deref(), Some("无法连接服务器"));
                                assert!(!a.is_joining());
                            })
                        })?;
                        cx.background_executor().timer(Duration::from_millis(200)).await;
                        handle.update(cx, |_, w, cx| {
                            app.update(cx, |a, cx| {
                                a.pending_join = true;
                                a.on_event(
                                    Event::Left {
                                        error: Some("房间密钥不匹配".into()),
                                    },
                                    w,
                                    cx,
                                );
                                assert_eq!(a.join_error.as_deref(), Some("房间密码不正确"));
                            })
                        })?;
                        return Ok(());
                    }
                    handle.update(cx, |_, window, cx| {
                        app.update(cx, |a, cx| {
                            a.state = Arc::new(RoomState {
                                connection: Connection::Connected,
                                room: "周末游戏".into(),
                                relay_server: Some("relay.example.org:8443".into()),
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
                                mic_muted: true,
                                voice_ok: true,
                                input_ok: true,
                                output_ok: true,
                                ..Default::default()
                            });
                            let mailbox = FrameMailbox::new();
                            a.preview = Some(Preview {
                                view: LoopcastApp::stage_video(mailbox.clone(), window, cx),
                                max_size: None,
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
                cx.update(|cx| {
                    for handle in cx.windows() {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    }
                    cx.quit();
                });
            })
            .detach();
        });
    rx.recv().unwrap().unwrap();
}
