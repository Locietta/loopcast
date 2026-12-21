//! Isolated dialog gallery. Example: LOOPCAST_DEV_PROFILE=dialogs cargo run -p loopcast
//! --example dialogs -- windows compact. The source thumbnails show only this example's
//! own window. No settings are saved and no stream is published.

#[path = "../src/assets.rs"]
mod assets;
#[allow(dead_code)]
#[path = "../src/popout.rs"]
mod popout;
#[path = "../src/presets.rs"]
mod presets;
#[path = "../src/shell.rs"]
mod shell;
#[allow(dead_code)]
#[path = "../src/update.rs"]
mod update;
#[allow(dead_code)]
#[path = "../src/video_adapter.rs"]
mod video_adapter;
#[path = "../src/video_view.rs"]
mod video_view;
#[allow(dead_code)]
#[path = "../src/win32.rs"]
mod win32;

use gpui_kit::component::{ActiveTheme, Theme, ThemeMode, WindowExt, v_flex};
use gpui_kit::*;
use loopcast_core::room::RoomClient;
use loopcast_core::share::Thumbnailer;
use loopcast_core::sources::CaptureTarget;
use loopcast_core::view::VideoFrame;
use std::time::Duration;

#[allow(dead_code)]
mod settings_view {
    include!("../src/settings_view.rs");

    pub(super) fn show(scene: &str, client: RoomClient, window: &mut Window, cx: &mut App) -> Entity<SettingsView> {
        let settings = Settings {
            display_name: "小林".into(),
            ..Settings::default()
        };
        let view = cx.new(|cx| SettingsView::new(settings, client, None, window, cx));
        view.update(cx, |v, cx| {
            let tab = match scene {
                "share" | "bitrate" => SettingsTab::Share,
                "general" | "invalid" => SettingsTab::General,
                "hotkeys" | "capture" => SettingsTab::Hotkeys,
                "voice" => SettingsTab::Voice,
                _ => panic!("unknown settings scene: {scene}"),
            };
            v.select_tab(tab, cx);
            if scene == "capture" {
                v.begin_capture(HotkeyField::Mute, window, cx);
            }
            if scene == "bitrate" {
                v.advanced_video = true;
                v.bitrate.update(cx, |i, cx| i.replace_all("7", window, cx));
                let edited = v.bitrate.clone();
                window.on_next_frame(move |window, cx| {
                    edited.update(cx, |i, cx| i.replace_all("75", window, cx));
                });
            }
            if scene == "invalid" {
                v.server.update(cx, |i, cx| i.replace_all("draft.example", window, cx));
                let edited = v.server.clone();
                window.on_next_frame(move |window, cx| {
                    edited.update(cx, |i, cx| i.replace_all("https://", window, cx));
                });
            }
        });
        if scene == "general" && std::env::args().any(|arg| arg == "check") {
            let edited = view.clone();
            window.on_next_frame(move |window, cx| {
                edited.update(cx, |v, cx| {
                    v.server
                        .update(cx, |i, cx| i.replace_all("https://New.example.com:7885/", window, cx));
                    v.bitrate.update(cx, |i, cx| i.replace_all("4.75", window, cx));
                });
            });
        }
        use gpui_kit::component::WindowExt;
        let dialog = view.clone();
        window.open_dialog(cx, move |d, _, _| {
            let closing = dialog.clone();
            d.title("设置")
                .w(px(640.))
                .child(dialog.clone())
                .on_close(move |_, window, cx| {
                    closing.update(cx, |v, cx| v.finish_edits(window, cx));
                })
        });
        view
    }

    pub(super) fn check_text(view: &Entity<SettingsView>, scene: &str, closed: bool, cx: &App) {
        let v = view.read(cx);
        if closed && scene == "general" {
            assert_eq!(v.settings.relay_addr, "new.example.com");
            assert_eq!(v.settings.display_name, "小林");
            assert_eq!(v.settings.share.bitrate_mbps, Some(4.75));
        } else {
            assert_eq!(v.settings.relay_addr, loopcast_core::quic::DEFAULT_RELAY_SERVER);
            assert_eq!(v.settings.display_name, "小林");
            assert_eq!(v.settings.share.bitrate_mbps, None);
        }
        if !closed && scene == "bitrate" {
            assert_eq!(v.bitrate.read(cx).value().as_ref(), "75");
        }
        if !closed && scene == "invalid" {
            assert_eq!(v.server.read(cx).value().as_ref(), "https://");
        }
        if closed {
            assert_eq!(v.server.read(cx).value().as_ref(), v.settings.relay_addr);
            if scene == "bitrate" {
                assert!(v.bitrate.read(cx).value().is_empty());
            }
        }
    }

    pub(super) fn commit_general_fields(view: &Entity<SettingsView>, cx: &mut App) {
        let server = view.read(cx).server.clone();
        server.update(cx, |_, cx| cx.emit(InputEvent::Blur));
        let edited = view.clone();
        cx.defer(move |cx| {
            let settings = &edited.read(cx).settings;
            assert_eq!(settings.display_name, "小林");
            assert_eq!(settings.relay_addr, "new.example.com");
            assert_eq!(settings.share.bitrate_mbps, None);
        });
    }

    pub(super) fn check_enter_and_rearm(view: &Entity<SettingsView>, window: &mut Window, cx: &mut App) {
        view.update(cx, |v, cx| {
            assert_eq!(v.settings.hotkeys.toggle_mute.as_deref(), Some("Enter"));
            assert!(v.capturing.is_none());
            v.begin_capture(HotkeyField::Deafen, window, cx);
        });
    }
}

#[allow(dead_code)]
mod share_picker {
    include!("../src/share_picker.rs");

    pub(super) fn show(
        scene: &str,
        frame: Option<VideoFrame>,
        window: &mut Window,
        cx: &mut App,
    ) -> std::rc::Rc<std::cell::Cell<u8>> {
        let hwnd = crate::win32::window_hwnd(window).unwrap();
        let slide = PickedSource {
            target: CaptureTarget::Window(hwnd),
            pid: Some(std::process::id()),
        };
        let scan = Arc::new(move |generation, mut tx: mpsc::Sender<Msg>, _: Arc<AtomicUsize>| {
            let Some(frame) = &frame else { return };
            let screen = SourceEntry {
                screen: true,
                title: "屏幕 1（主屏）".into(),
                subtitle: "1920×1080".into(),
                picked: PickedSource {
                    target: CaptureTarget::Monitor(1),
                    pid: None,
                },
            };
            let window = SourceEntry {
                screen: false,
                title: "会议演示".into(),
                subtitle: "dialogs.exe".into(),
                picked: slide,
            };
            let _ = tx.try_send(Msg::Sources {
                generation,
                list: vec![screen, window],
            });
            for index in [0, 1, 0, 1] {
                let _ = block_on(tx.send(Msg::Thumb {
                    generation,
                    index,
                    frame: Some(frame.clone()),
                }));
            }
            let _ = block_on(tx.send(Msg::Done { generation }));
        });
        let view = cx.new(|cx| {
            let mut picker = SharePicker::with_scanner(ShareSettings::default(), scan, window, cx);
            picker.switching = std::env::args().any(|arg| arg == "switch");
            assert_eq!(picker.tab, 0);
            assert_eq!(picker.selected, [None, None]);
            if matches!(scene, "screens" | "selected-screen") {
                picker.tab = 1;
                assert_eq!(picker.audio_choice(cx), ShareAudio::None);
            }
            if scene == "selected-screen" {
                picker.selected[1] = Some(PickedSource {
                    target: CaptureTarget::Monitor(1),
                    pid: None,
                });
            }
            if scene == "selected" {
                picker.selected[0] = Some(slide);
            }
            picker
        });
        let starts = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = starts.clone();
        cx.subscribe(&view, move |view, ev: &PickerEvent, cx| {
            let expected = view.read(cx).current().map(|s| s.picked.target);
            let PickerEvent::Start { options, .. } = ev;
            assert_eq!(Some(options.video.target), expected);
            count.set(count.get() + 1);
        })
        .detach();
        use gpui_kit::component::WindowExt;
        window.open_dialog(cx, move |d, _, _| d.title("共享屏幕").w(px(780.)).child(view.clone()));
        starts
    }
}

struct Gallery {
    slide: bool,
}
impl Render for Gallery {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let background = if self.slide {
            rgb(0x174553).into()
        } else {
            cx.theme().background
        };
        let mut content = v_flex().size_full().bg(background).justify_center().px_12().gap_3();
        if self.slide {
            content = content
                .child(div().text_lg().text_color(rgb(0xc1dddd)).child("loopcast"))
                .child(
                    div()
                        .text_3xl()
                        .font_weight(FontWeight::BOLD)
                        .text_color(white())
                        .child("周末游戏计划"),
                )
                .child(div().text_color(white()).child("周五 20:00   ·   合作模式"));
        }
        content
    }
}

// Optional hardware smoke test. Encode only this gallery and discard all payloads.
fn check_live_quality(target: CaptureTarget) -> anyhow::Result<()> {
    use loopcast_core::encoder::EncodedFrame;
    use loopcast_core::video::{Profile, VideoOptions, VideoPipeline, VideoSink};
    use std::sync::{atomic::Ordering, mpsc};
    struct Sink(mpsc::Sender<(u32, u32)>);
    impl VideoSink for Sink {
        fn frame(&mut self, frame: &EncodedFrame, _: i64, w: u32, h: u32) {
            if frame.keyframe {
                let _ = self.0.send((w, h));
            }
        }
    }
    let (tx, rx) = mpsc::channel();
    let pipeline = VideoPipeline::start(
        VideoOptions {
            target,
            max_width: 640,
            max_height: 360,
            fps: 30,
            max_bitrate_bps: 3_000_000,
            min_bitrate_bps: 300_000,
            cursor: true,
            encoder: None,
            gpu: None,
        },
        Sink(tx),
    )?;
    let timeout = Duration::from_secs(8);
    let initial = rx.recv_timeout(timeout)?;
    pipeline.set_quality(Profile::Source60, 8_000_000);
    let larger = rx.recv_timeout(timeout)?;
    anyhow::ensure!(
        larger.0 > initial.0 && larger.1 > initial.1,
        "expected larger keyframe: {initial:?} -> {larger:?}"
    );
    anyhow::ensure!(pipeline.stats.target_fps.load(Ordering::Relaxed) == 60);
    pipeline.set_quality(Profile::Source30, 4_000_000);
    for _ in 0..100 {
        if pipeline.stats.target_fps.load(Ordering::Relaxed) == 30 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    anyhow::ensure!(pipeline.stats.target_fps.load(Ordering::Relaxed) == 30);
    anyhow::ensure!(pipeline.stats.target_bps.load(Ordering::Relaxed) == 4_000_000);
    eprintln!("gallery encoder {initial:?}@30 -> {larger:?}@60 -> {larger:?}@30");
    pipeline.stop()
}

fn main() {
    assert_eq!(std::env::var("LOOPCAST_DEV_PROFILE").as_deref(), Ok("dialogs"));
    let scene = std::env::args().nth(1).unwrap_or_else(|| "voice".into());
    let compact = std::env::args().nth(2).as_deref() == Some("compact");
    let picker = matches!(
        scene.as_str(),
        "loading" | "screens" | "windows" | "selected" | "selected-screen"
    );
    loopcast_core::sources::enable_dpi_awareness();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (client, _events) = RoomClient::spawn(runtime.handle(), Default::default());
    gpui_kit::application().with_assets(assets::AppAssets).run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        let (w, h) = if compact { (760., 520.) } else { (1000., 800.) };
        let title = format!("loopcast-dialogs-gallery-{scene}");
        let options = WindowOptions {
            focus: false,
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(w), px(h)), cx))),
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let opening = gpui_kit::open_window(options, cx, move |_, cx| cx.new(|_| Gallery { slide: picker }));
        cx.spawn(async move |cx| {
            let (handle, gallery) = opening.await.unwrap();
            cx.background_executor().timer(Duration::from_millis(550)).await;
            let frame: Option<VideoFrame> = if picker && scene != "loading" {
                let hwnd = handle
                    .update(cx, |_, window, _| win32::window_hwnd(window).unwrap())
                    .unwrap();
                Some(
                    cx.background_spawn(async move {
                        Thumbnailer::new().and_then(|mut t| {
                            let target = CaptureTarget::Window(hwnd);
                            let frame = t.poll(target, 320, 180)?.expect("first gallery thumbnail");
                            let _ = t.poll(target, 320, 180)?;
                            t.clear_sessions();
                            if std::env::args().any(|arg| arg == "quality") {
                                check_live_quality(target)?;
                            }
                            Ok(frame)
                        })
                    })
                    .await
                    .expect("preview of gallery window"),
                )
            } else {
                None
            };
            let (starts, settings) = handle
                .update(cx, |_, window, cx| {
                    gallery.update(cx, |v, cx| {
                        v.slide = false;
                        cx.notify();
                    });
                    if picker {
                        (Some(share_picker::show(&scene, frame, window, cx)), None)
                    } else {
                        (None, Some(settings_view::show(&scene, client, window, cx)))
                    }
                })
                .unwrap();
            cx.background_executor().timer(Duration::from_millis(450)).await;
            eprintln!("gallery ready");
            if std::env::args().any(|arg| arg == "check") {
                use gpui_kit::component::dialog::{Cancel, Confirm};
                if scene == "windows" && std::env::args().any(|arg| arg == "arrows") {
                    handle
                        .update(cx, |_, w, cx| {
                            w.dispatch_event(
                                PlatformInput::KeyDown(KeyDownEvent {
                                    keystroke: Keystroke::parse("right").unwrap(),
                                    is_held: false,
                                    prefer_character_input: false,
                                }),
                                cx,
                            );
                        })
                        .unwrap();
                }
                if std::env::args().any(|arg| arg == "cancel-switch") {
                    handle
                        .update(cx, |_, w, cx| w.dispatch_action(Box::new(Cancel), cx))
                        .unwrap();
                    cx.background_executor().timer(Duration::from_millis(300)).await;
                    handle.update(cx, |_, w, cx| assert!(!w.has_active_dialog(cx))).unwrap();
                    assert_eq!(starts.unwrap().get(), 0);
                    eprintln!("switch cancelled without starting a share");
                    cx.update(|cx| cx.quit());
                    return;
                }
                // Dispatch the same application actions as the dialog bindings, without OS input.
                handle
                    .update(cx, |_, w, cx| {
                        w.dispatch_action(Box::new(Confirm { secondary: false }), cx)
                    })
                    .unwrap();
                cx.background_executor().timer(Duration::from_millis(250)).await;
                handle
                    .update(cx, |_, w, cx| {
                        assert!(w.has_active_dialog(cx), "Confirm escaped the view")
                    })
                    .unwrap();
                if let Some(starts) = starts {
                    assert_eq!(
                        starts.get(),
                        u8::from(
                            matches!(scene.as_str(), "selected-screen" | "selected")
                                || (scene == "windows" && std::env::args().any(|arg| arg == "arrows"))
                        )
                    );
                }
                if scene == "capture" {
                    // Enter commits the first binding. Esc must cancel a fresh
                    // capture without closing the entire settings dialog.
                    handle
                        .update(cx, |_, w, cx| {
                            settings_view::check_enter_and_rearm(settings.as_ref().unwrap(), w, cx)
                        })
                        .unwrap();
                    cx.background_executor().timer(Duration::from_millis(120)).await;
                }
                if matches!(scene.as_str(), "general" | "invalid" | "bitrate") {
                    handle
                        .update(cx, |_, _, cx| {
                            let view = settings.as_ref().unwrap();
                            settings_view::check_text(view, &scene, false, cx);
                            if scene == "general" {
                                settings_view::commit_general_fields(view, cx);
                            }
                        })
                        .unwrap();
                }
                let advance_focus = std::env::args().any(|arg| arg == "tab");
                if advance_focus {
                    handle
                        .update(cx, |_, w, cx| {
                            w.dispatch_action(cx.build_action("root::Tab", None).unwrap(), cx)
                        })
                        .unwrap();
                    cx.background_executor().timer(Duration::from_millis(150)).await;
                }
                handle
                    .update(cx, |_, w, cx| w.dispatch_action(Box::new(Cancel), cx))
                    .unwrap();
                cx.background_executor().timer(Duration::from_millis(300)).await;
                handle
                    .update(cx, |_, w, cx| {
                        assert_eq!(w.has_active_dialog(cx), scene == "capture" && !advance_focus);
                        if matches!(scene.as_str(), "general" | "invalid" | "bitrate") {
                            settings_view::check_text(settings.as_ref().unwrap(), &scene, true, cx);
                        }
                    })
                    .unwrap();
                eprintln!("dialog actions passed: {scene}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });
}
