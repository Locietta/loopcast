//! Native UI tests for invite prefill and the simulated QUIC stage.
use super::{
    Connection, Event, FrameMailbox, LoopcastApp, ParticipantInfo, Preview, RoomClient, RoomState, Settings,
    SettingsWriter, dev_env,
};
use gpui_kit::component::{Theme, ThemeMode, WindowExt};
use gpui_kit::{AppContext, Bounds, Focusable, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use loopcast_core::audio::AudioTarget;
use loopcast_core::room::{ChatMessage, ShareState};
use loopcast_core::video::VideoInfo;
use loopcast_core::view::VideoFrame;
use std::sync::Arc;
use std::time::Duration;

/// Measure the actual label and avatar, excluding the edit affordance.
pub(super) fn check_center(element: gpui_kit::Div, label: &'static str) -> gpui_kit::Div {
    use gpui_kit::{ParentElement, Styled, canvas};
    element.relative().child(
        canvas(
            move |bounds, window, _| {
                let x = bounds.origin.x + bounds.size.width * 0.5;
                let center = window.viewport_size().width * 0.5;
                assert!(
                    (f32::from(x - center)).abs() <= 1.,
                    "{label} center {x:?} differs from {center:?}"
                );
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0(),
    )
}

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
                settings.recent_relay_rooms = (0..6)
                    .map(|n| super::RecentRoom {
                        server: settings.relay_addr.clone(),
                        room: format!("最近的长房间名测试 {n}"),
                    })
                    .collect();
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
                                assert!(a.join_scroll.max_offset().y <= px(1.), "compact join form overflowed");
                                let editor = a.open_profile(w, cx);
                                editor
                                    .read(cx)
                                    .name
                                    .clone()
                                    .update(cx, |i, cx| i.set_value("临时昵称", w, cx));
                                cx.notify();
                            })
                        })?;
                        cx.background_executor().timer(Duration::from_millis(200)).await;
                        handle.update(cx, |_, w, cx| {
                            w.dispatch_event(
                                gpui_kit::PlatformInput::KeyDown(gpui_kit::KeyDownEvent {
                                    keystroke: gpui_kit::Keystroke::parse("escape").unwrap(),
                                    is_held: false,
                                    prefer_character_input: false,
                                }),
                                cx,
                            );
                        })?;
                        handle.update(cx, |_, w, cx| {
                            assert_eq!(app.read(cx).settings.display_name, "小林");
                            assert!(!w.has_active_dialog(cx));
                        })?;
                        let editor = handle.update(cx, |_, w, cx| app.update(cx, |a, cx| a.open_profile(w, cx)))?;
                        cx.background_executor().timer(Duration::from_millis(180)).await;
                        handle.update(cx, |_, w, cx| {
                            let input = editor.read(cx).name.clone();
                            input.update(cx, |i, cx| i.set_value("  ", w, cx));
                            editor.update(cx, |e, cx| e.save(w, cx));
                            assert!(w.has_active_dialog(cx));
                            input.update(cx, |i, cx| i.set_value("  小周  ", w, cx));
                            editor.update(cx, |e, cx| e.save(w, cx));
                            assert!(!w.has_active_dialog(cx));
                            app.update(cx, |a, cx| {
                                assert_eq!(a.settings.display_name, "小周");
                                a.room_input.update(cx, |i, cx| i.replace_all(relay, w, cx));
                            })
                        })?;
                        cx.background_executor().timer(Duration::from_millis(300)).await;
                        handle.update(cx, |_, w, cx| {
                            app.update(cx, |a, cx| {
                                assert!(a.relay_before_edit.is_none());
                                assert_eq!(a.relay_input.read(cx).value().to_string(), addr.to_string());
                                assert_eq!(a.room_input.read(cx).value().to_string(), room);
                                a.relay_before_edit = Some(a.relay_input.read(cx).value());
                                a.relay_input.update(cx, |i, cx| {
                                    i.set_value("temporary.example.org", w, cx);
                                    i.focus(w, cx);
                                });
                                assert!(a.cancel_join_edit(w, cx));
                                assert_eq!(a.relay_input.read(cx).value().as_ref(), addr);
                                assert!(!a.is_joining() && !a.state.in_room());
                                a.relay_secret.update(cx, |i, cx| i.set_value("test-only", w, cx));
                                let recent = |name: &str| super::RecentRoom {
                                    server: "other.example.org".into(),
                                    room: name.into(),
                                };
                                a.join_recent(&recent(&room), false, w, cx);
                                assert_eq!(a.relay_input.read(cx).value().as_ref(), "other.example.org");
                                assert!(a.relay_secret.read(cx).value().is_empty());
                                a.relay_secret.update(cx, |i, cx| i.set_value("test-only", w, cx));
                                a.join_recent(&recent(&room), false, w, cx);
                                assert!(!a.relay_secret.read(cx).value().is_empty());
                                a.join_recent(&recent("另一个房间"), false, w, cx);
                                assert!(a.relay_secret.read(cx).value().is_empty());
                                a.join_recent(&recent("无需密码"), false, w, cx);
                                assert!(!a.is_joining());
                                a.join_recent(&recent("另一个房间"), false, w, cx);
                                assert!(!a.is_joining());
                                assert_eq!(a.room_input.read(cx).value().to_string(), "另一个房间");
                                assert!(!serde_json::to_string(&a.settings).unwrap().contains("test-only"));
                                assert!(!a.take_invite("loopcast://relay/example.org:7885/周末", w, cx));
                                a.pending_join = Some(addr.into());
                                a.relay_secret.update(cx, |i, cx| i.set_value("test-only", w, cx));
                                a.on_event(
                                    Event::Left {
                                        error: Some("连接被重置".into()),
                                    },
                                    w,
                                    cx,
                                );
                                assert!(a.relay_before_edit.is_none() && !a.relay_secret.read(cx).value().is_empty());
                                assert_eq!(a.join_error.as_deref(), Some("无法连接服务器"));
                                assert!(!a.is_joining());
                            })
                        })?;
                        cx.background_executor().timer(Duration::from_millis(200)).await;
                        handle.update(cx, |_, w, cx| {
                            app.update(cx, |a, cx| {
                                a.pending_join = Some(addr.into());
                                a.on_event(
                                    Event::Left {
                                        error: Some("房间密钥不匹配".into()),
                                    },
                                    w,
                                    cx,
                                );
                                assert!(a.relay_secret.read(cx).value().is_empty());
                                assert_eq!(a.join_error.as_deref(), Some("房间密码不正确"));
                                assert!(a.relay_secret.read(cx).focus_handle(cx).is_focused(w));
                                assert!(a.join_scroll.max_offset().y <= px(1.), "retry form overflowed");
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
                                watchers: 2,
                                live_share_id: Some(7),
                                viewer_names: vec!["小周".into(), "小李".into()],
                                share: ShareState::Live {
                                    info: VideoInfo {
                                        width: 640,
                                        height: 360,
                                        fps: 30,
                                        encoder: "test".into(),
                                        gpu: "test".into(),
                                        supported_codecs: Vec::new(),
                                    },
                                    stats: Default::default(),
                                },
                                mic_muted: true,
                                voice_ok: true,
                                input_ok: true,
                                output_ok: true,
                                ..Default::default()
                            });
                            a.share_source = Some("窗口标题很长的共享演示".repeat(10));
                            a.share_audio_target = Some(AudioTarget::IncludeTree(42));
                            assert_eq!(a.share_audio_labels().0, "仅画面");
                            Arc::make_mut(&mut a.state).participants[0].stream_audio = true;
                            assert_eq!(a.share_audio_labels().0, "应用声音");
                            a.share_audio_target = Some(AudioTarget::ExcludeTree(42));
                            assert_eq!(a.share_audio_labels().0, "系统声音");
                            assert_eq!(super::controls::viewer_label(&a.state), "2 人观看");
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
                    let (voice, stream) = app.read_with(cx, |a, _| {
                        let sliders = &a.sliders["other"];
                        (sliders.voice.clone(), sliders.stream.clone())
                    });
                    handle.update(cx, |_, w, cx| {
                        voice.set(75., w, cx);
                        stream.set(150., w, cx);
                    })?;
                    handle.update(cx, |_, w, cx| voice.toggle_mute(w, cx))?;
                    app.read_with(cx, |a, _| {
                        let volume = a.settings.volumes["小周"];
                        assert_eq!((volume.voice, volume.stream), (0., 1.5));
                    });
                    handle.update(cx, |_, w, cx| {
                        voice.toggle_mute(w, cx);
                        stream.toggle_mute(w, cx);
                    })?;
                    app.read_with(cx, |a, _| {
                        let volume = a.settings.volumes["小周"];
                        assert_eq!((volume.voice, volume.stream), (0.75, 0.));
                    });
                    handle.update(cx, |_, w, cx| {
                        voice.set(100., w, cx);
                        stream.set(100., w, cx);
                    })?;
                    app.read_with(cx, |a, _| assert_eq!(a.settings.volumes["小周"], Default::default()));
                    let grid = app.read_with(cx, |a, _| a.stage_size.get().unwrap());
                    app.update(cx, |a, cx| a.pop_out_stream("me", cx));
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    let (popup, view) = loop {
                        if let Some(pair) =
                            app.read_with(cx, |a, _| a.popouts.get("me").map(|p| (p.handle, p.view.clone())))
                        {
                            break pair;
                        }
                        anyhow::ensure!(std::time::Instant::now() < deadline, "preview did not pop out");
                        cx.background_executor().timer(Duration::from_millis(20)).await;
                    };
                    popup.update(cx, |_, window, cx| {
                        view.update(cx, |p, cx| p.test_return_to_main(window, cx));
                    })?;
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    let focus = app.read_with(cx, |a, _| {
                        assert!(a.popouts.is_empty() && a.preview.is_some());
                        assert_eq!(a.focus.as_deref(), Some("me"));
                        a.stage_size.get().unwrap()
                    });
                    anyhow::ensure!(focus.width > grid.width, "member list did not collapse");
                    let message = |id: usize| ChatMessage {
                        id: id.to_string(),
                        identity: "other".into(),
                        name: "小周".into(),
                        text: format!("消息 {id}"),
                        timestamp_ms: 1_700_000_000_000 + id as i64,
                        is_local: false,
                    };
                    let chat = handle.update(cx, |_, w, cx| {
                        app.update(cx, |a, cx| {
                            a.settings.ui.chat_open = true;
                            a.settings.ui.chat_notifications = false;
                            a.chat.update(cx, |chat, cx| {
                                chat.set_visible(true, w, cx);
                                for id in 0..40 {
                                    chat.push(message(id), true, cx);
                                }
                            });
                            cx.notify();
                            a.chat.clone()
                        })
                    })?;
                    cx.background_executor().timer(Duration::from_millis(300)).await;
                    let scroll = chat.read_with(cx, |chat, _| chat.test_scroll());
                    anyhow::ensure!(scroll.max_offset().y > px(100.), "chat history did not overflow");
                    scroll.set_offset(gpui_kit::point(px(0.), px(-80.)));
                    chat.update(cx, |chat, cx| {
                        assert!(chat.push(message(40), true, cx));
                        assert!(!chat.push(message(40), true, cx));
                        assert_eq!(chat.unread, 1);
                    });
                    cx.background_executor().timer(Duration::from_millis(250)).await;
                    anyhow::ensure!(scroll.offset().y == px(-80.), "message moved the reader");
                    chat.update(cx, |chat, cx| chat.jump_to_latest(cx));
                    cx.background_executor().timer(Duration::from_millis(250)).await;
                    anyhow::ensure!(
                        scroll.offset().y + scroll.max_offset().y <= px(2.),
                        "jump missed latest"
                    );
                    handle.update(cx, |_, w, cx| {
                        app.update(cx, |a, cx| a.toggle_video_fullscreen("me", w, cx))
                    })?;
                    cx.background_executor().timer(Duration::from_millis(500)).await;
                    let full = handle.update(cx, |_, w, _| w.is_fullscreen())?;
                    anyhow::ensure!(full, "fullscreen did not activate");
                    handle.update(cx, |_, w, cx| {
                        app.update(cx, |a, cx| {
                            a.chat.update(cx, |chat, cx| {
                                assert!(!chat.has_failed());
                                chat.send_failed(7, "测试".into(), "未连接".into(), cx);
                                assert!(chat.has_failed());
                            });
                            a.share_target = Some(super::CaptureTarget::Monitor(1));
                            a.on_event(Event::Chat(message(41)), w, cx);
                            assert_eq!(a.chat.read(cx).unread, 1);
                            a.on_event(Event::ShareStopped { reason: None }, w, cx);
                            assert!(
                                a.share_source.is_none() && a.share_audio_target.is_none() && a.share_target.is_none()
                            );
                        })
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
