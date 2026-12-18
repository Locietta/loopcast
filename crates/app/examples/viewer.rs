//! Standalone viewer: joins a room and shows every screen share in a grid.
//!
//! ```text
//! set LOOPCAST_RELAY_ADDR=relay.example.org:8443
//! cargo run -p loopcast --example viewer -- loopcast-dev-view-1
//! ```
//!
//! Click a tile to pop it out (double-click / F11 there for fullscreen, Esc to
//! leave). `LOOPCAST_NO_DOWNSCALE=1` disables the tile-size downscale hint.
//!
//! `LOOPCAST_SYNTHETIC=1920x1080@60x4` skips the network and feeds 4 tiles with
//! a generated 1080p60 test pattern, to measure the display path alone.
//! `LOOPCAST_AUTO_POPOUT=1` pops out the first tile automatically and
//! `LOOPCAST_VIEWER_SIZE=640x400` sets the window size (testing).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "../src/video_view.rs"]
mod video_view;

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::component::label::Label;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;
use loopcast_core::room::{ClientConfig, Command, Connection, Event, RoomClient};
use loopcast_core::view::{FrameMailbox, RemoteVideo, VideoFrame};
use video_view::{DisplaySizeChanged, Presentation, VideoInfo, VideoView};

enum Msg {
    Status(String),
    Added {
        sid: String,
        name: String,
        mailbox: FrameMailbox,
        video: Option<RemoteVideo>,
    },
    Removed(String),
}

struct Tile {
    sid: String,
    name: SharedString,
    mailbox: FrameMailbox,
    /// `None` for synthetic sources.
    video: Option<RemoteVideo>,
    view: Entity<VideoView>,
    /// Open pop-out window; while it exists the tile shows a placeholder, so
    /// the stream is not converted and uploaded twice.
    opening: bool,
    popout: Option<(AnyWindowHandle, WeakEntity<VideoView>)>,
}

impl Tile {
    fn popped_out(&self) -> bool {
        self.opening || self.popout.as_ref().is_some_and(|(_, v)| v.upgrade().is_some())
    }
}

struct Viewer {
    room: String,
    status: SharedString,
    tiles: Vec<Tile>,
    downscale: bool,
    _rt: Arc<tokio::runtime::Runtime>,
    _tasks: Vec<Task<()>>,
}

async fn run_room(server: String, room: String, tx: mpsc::UnboundedSender<Msg>) {
    let (client, mut events) = RoomClient::spawn(&tokio::runtime::Handle::current(), ClientConfig::default());
    client.send(Command::SetMuted(true));
    client.send(Command::Join {
        server,
        room,
        name: "loopcast-viewer".into(),
        cert_sha256: std::env::var("LOOPCAST_RELAY_CERT_SHA256").ok(),
        secret: std::env::var("LOOPCAST_ROOM_SECRET").unwrap_or_default(),
    });
    while let Some(ev) = events.recv().await {
        let msg = match ev {
            Event::StateChanged => {
                let state = client.state();
                for p in state
                    .participants
                    .iter()
                    .filter(|p| p.streaming && !p.watched && !p.is_local)
                {
                    client.send(Command::Watch(p.identity.clone()));
                }
                match state.connection {
                    Connection::Connected => Msg::Status(format!("已加入房间 {}", state.room)),
                    Connection::Reconnecting { .. } => Msg::Status("重新连接中…".into()),
                    Connection::Connecting => Msg::Status("连接中…".into()),
                    Connection::Idle => continue,
                }
            }
            Event::WatchStarted { identity, video } => {
                let name = client
                    .state()
                    .participant(&identity)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| identity.clone());
                Msg::Added {
                    sid: identity,
                    name,
                    mailbox: video.mailbox(),
                    video: Some(video),
                }
            }
            Event::WatchEnded { identity, .. } => Msg::Removed(identity),
            Event::Error(error) | Event::Notice(error) => Msg::Status(error),
            Event::Left { error } => {
                let _ = tx.unbounded_send(Msg::Status(error.unwrap_or_else(|| "已断开".into())));
                break;
            }
            _ => continue,
        };
        if tx.unbounded_send(msg).is_err() {
            break;
        }
    }
    client.shutdown().await;
}

impl Viewer {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
                .expect("tokio runtime"),
        );
        let room = std::env::args().nth(1).unwrap_or_else(|| "loopcast-dev-view-1".into());
        let server = std::env::var("LOOPCAST_RELAY_ADDR").unwrap_or_default();
        let (tx, mut rx) = mpsc::unbounded();
        let mut status: SharedString = "".into();
        if let Some(spec) = std::env::var("LOOPCAST_SYNTHETIC")
            .ok()
            .and_then(|s| parse_synthetic(&s))
        {
            status = format!("合成测试画面 {}×{}@{} ×{}", spec.0, spec.1, spec.2, spec.3).into();
            for i in 0..spec.3 {
                let mailbox = FrameMailbox::new();
                synthetic_source(mailbox.clone(), spec.0, spec.1, spec.2, i);
                let _ = tx.unbounded_send(Msg::Added {
                    sid: format!("synthetic-{i}"),
                    name: format!("测试画面 {}", i + 1),
                    mailbox,
                    video: None,
                });
            }
        } else if server.is_empty() {
            status = "请设置环境变量 LOOPCAST_RELAY_ADDR".into();
        } else {
            rt.spawn(run_room(server, room.clone(), tx));
        }
        let messages = cx.spawn_in(window, async move |this, cx| {
            while let Some(msg) = rx.next().await {
                if this
                    .update_in(cx, |this, window, cx| this.on_msg(msg, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        // Periodic diagnostics only. Layout and window events update video sizes.
        let diagnostics = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                if this.read_with(cx, |this, cx| this.log_stats(cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            room,
            status,
            tiles: Vec::new(),
            downscale: std::env::var_os("LOOPCAST_NO_DOWNSCALE").is_none(),
            _rt: rt,
            _tasks: vec![messages, diagnostics],
        }
    }

    fn on_msg(&mut self, msg: Msg, window: &mut Window, cx: &mut Context<Self>) {
        match msg {
            Msg::Status(s) => self.status = s.into(),
            Msg::Added {
                sid,
                name,
                mailbox,
                video,
            } => {
                self.tiles.retain(|t| t.sid != sid);
                let stats_source = video.clone();
                let label: SharedString = name.into();
                let view = cx.new(|cx| {
                    let mut v = VideoView::new(mailbox.clone(), window, cx);
                    let label = label.clone();
                    v.set_overlay(
                        Some(Box::new(move |info: &VideoInfo, _, _| {
                            let s = stats_source.as_ref().map(|v| v.stats()).unwrap_or_default();
                            let text = format!(
                                "{label} · 源 {}×{} 解码 {:.0} 帧/秒 · 显示 {}×{} {:.0} 帧/秒",
                                s.width, s.height, s.decoded_fps, info.width, info.height, info.fps
                            );
                            div()
                                .absolute()
                                .left_2()
                                .bottom_2()
                                .px_2()
                                .rounded_md()
                                .bg(rgba(0x000000a0))
                                .text_color(white())
                                .text_xs()
                                .child(text)
                                .into_any_element()
                        })),
                        cx,
                    );
                    v
                });
                if self.downscale
                    && let Some(video) = video.clone()
                {
                    cx.subscribe(&view, move |this, view, _: &DisplaySizeChanged, cx| {
                        if this.tiles.iter().any(|t| t.view == view && !t.popped_out()) {
                            video.set_max_size(view.read(cx).display_size());
                        }
                    })
                    .detach();
                }
                let auto_popout = self.tiles.is_empty() && std::env::var_os("LOOPCAST_AUTO_POPOUT").is_some();
                self.tiles.push(Tile {
                    sid,
                    name: label,
                    mailbox,
                    video,
                    view,
                    opening: false,
                    popout: None,
                });
                if auto_popout {
                    self.pop_out(0, cx);
                }
            }
            Msg::Removed(sid) => {
                for t in self.tiles.iter().filter(|t| t.sid == sid) {
                    if let Some((window, _)) = &t.popout {
                        let _ = window.update(cx, |_, window, _| window.remove_window());
                    }
                    if let Some(v) = &t.video {
                        v.end();
                    }
                }
                self.tiles.retain(|t| t.sid != sid);
            }
        }
        cx.notify();
    }

    fn log_stats(&self, cx: &App) {
        for t in &self.tiles {
            let info = t.view.read(cx).info();
            let s = t.video.as_ref().map(|v| v.stats()).unwrap_or_default();
            log::info!(
                "{}: shown {}x{} {:.1} fps; source {}x{} decoded {:.1} fps converted {:.1} fps",
                t.name,
                info.width,
                info.height,
                info.fps,
                s.width,
                s.height,
                s.decoded_fps,
                s.fps
            );
        }
    }

    fn restore_tile(&mut self, id: EntityId, cx: &mut Context<Self>) {
        if let Some(tile) = self.tiles.iter_mut().find(|t| t.view.entity_id() == id) {
            tile.opening = false;
            tile.popout = None;
            tile.view
                .update(cx, |view, cx| view.set_presentation(Presentation::Visible, cx));
            if self.downscale
                && let Some(video) = &tile.video
            {
                video.set_max_size(tile.view.read(cx).display_size());
            }
            cx.notify();
        }
    }

    fn pop_out(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tile) = self.tiles.get_mut(index) else { return };
        if tile.opening {
            return;
        }
        if let Some((window, _)) = tile.popout.as_ref().filter(|_| tile.popped_out()) {
            let _ = window.update(cx, |_, window, _| window.activate_window());
            return;
        }
        if let Some(v) = &tile.video {
            v.set_max_size(None);
        }
        tile.opening = true;
        tile.view
            .update(cx, |view, cx| view.set_presentation(Presentation::PoppedOut, cx));
        let id = tile.view.entity_id();
        let task = video_view::open_popout(tile.mailbox.clone(), tile.name.clone(), cx);
        cx.spawn(async move |this, cx| {
            let opened = task.await;
            let _ = this.update(cx, |this, cx| {
                let Ok((window, view)) = opened else {
                    this.restore_tile(id, cx);
                    return;
                };
                let Some(tile) = this.tiles.iter_mut().find(|t| t.view.entity_id() == id) else {
                    let _ = window.update(cx, |_, window, _| window.remove_window());
                    return;
                };
                tile.opening = false;
                tile.popout = Some((window, view.downgrade()));
                cx.observe_release(&view, move |this, _, cx| this.restore_tile(id, cx))
                    .detach();
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for Viewer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let n = self.tiles.len();
        let cols = (n as f64).sqrt().ceil().max(1.0) as usize;
        let rows = n.div_ceil(cols).max(1);
        let grid = h_flex()
            .flex_1()
            .flex_wrap()
            .min_h_0()
            .children(self.tiles.iter().enumerate().map(|(i, t)| {
                div()
                    .w(relative(1.0 / cols as f32))
                    .h(relative(1.0 / rows as f32))
                    .p_1()
                    .child(
                        div()
                            .id(("tile", i))
                            .size_full()
                            .rounded_md()
                            .overflow_hidden()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.pop_out(i, cx)))
                            .child(if t.popped_out() {
                                div()
                                    .size_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .bg(rgb(0x111214))
                                    .text_color(rgb(0x9a9a9a))
                                    .child(format!("{} · 正在独立窗口中观看", t.name))
                                    .into_any_element()
                            } else {
                                t.view.clone().into_any_element()
                            }),
                    )
            }));
        v_flex()
            .size_full()
            .bg(rgb(0x1e1f22))
            .text_color(white())
            .child(
                h_flex()
                    .p_2()
                    .gap_3()
                    .child(Label::new(format!("房间：{}", self.room)))
                    .child(Label::new(self.status.clone()).text_sm())
                    .child(Label::new(format!("{n} 路直播 · 点击画面弹出")).text_sm()),
            )
            .child(if n == 0 {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child("房间里还没有人在直播")
                    .into_any_element()
            } else {
                grid.into_any_element()
            })
    }
}

/// `WxH@FPSxN`, e.g. `1920x1080@60x4`.
fn parse_synthetic(s: &str) -> Option<(u32, u32, u32, usize)> {
    let (size, rest) = s.split_once('@')?;
    let (w, h) = size.split_once('x')?;
    let (fps, n) = rest.split_once('x').unwrap_or((rest, "1"));
    Some((w.parse().ok()?, h.parse().ok()?, fps.parse().ok()?, n.parse().ok()?))
}

/// Pushes a test pattern (colour bars: red, green, blue, white, black, plus a
/// moving grey bar) at `fps` from its own thread, like a decoder would.
fn synthetic_source(mailbox: FrameMailbox, w: u32, h: u32, fps: u32, seed: usize) {
    let mut base = vec![0u8; (w * h * 4) as usize];
    const BARS: [[u8; 4]; 5] = [
        [0, 0, 255, 255],     // red   (B, G, R, A)
        [0, 255, 0, 255],     // green
        [255, 0, 0, 255],     // blue
        [255, 255, 255, 255], // white
        [0, 0, 0, 255],       // black
    ];
    for (i, px) in base.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = i as u32 % w;
        px.copy_from_slice(&BARS[(x * 5 / w) as usize]);
    }
    std::thread::Builder::new()
        .name(format!("synthetic-{seed}"))
        .spawn(move || {
            let interval = Duration::from_secs_f64(1.0 / fps as f64);
            let mut next = std::time::Instant::now();
            let bar = (w / 40).max(4) as usize;
            let mut n = seed * 37;
            loop {
                n += 1;
                let mut bgra = base.clone();
                let x0 = (n * 8) % (w as usize - bar);
                for row in bgra.chunks_exact_mut(w as usize * 4) {
                    for px in row[x0 * 4..(x0 + bar) * 4].as_chunks_mut::<4>().0 {
                        px.copy_from_slice(&[128, 128, 128, 255]);
                    }
                }
                mailbox.push(VideoFrame {
                    width: w,
                    height: h,
                    bgra,
                    timestamp_us: 0,
                });
                next += interval;
                let now = std::time::Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now;
                }
            }
        })
        .expect("spawn synthetic source");
}

fn main() {
    loopcast_core::sources::enable_dpi_awareness();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(|cx| {
        gpui_kit::init(cx);
        let (w, h) = std::env::var("LOOPCAST_VIEWER_SIZE")
            .ok()
            .and_then(|s| {
                let (w, h) = s.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            })
            .unwrap_or((1280.0, 760.0));
        let options = video_view::video_window_options("loopcast viewer".into(), size(px(w), px(h)), cx);
        gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Viewer::new(window, cx))).detach();
    });
}
