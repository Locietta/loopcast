#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod shell;

use std::sync::Arc;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::label::Label;
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::{Disableable, IndexPath, h_flex, v_flex};
use gpui_kit::*;
use loopcast_core::Profile;
use loopcast_core::audio::AudioTarget;
use loopcast_core::session::{self, SessionConfig, SessionStatus};
use loopcast_core::sources::{self, CaptureTarget};
use loopcast_core::video::VideoOptions;
use tokio::sync::watch;

/// Default Meet site; override at build time with `LOOPCAST_DEFAULT_MEET`.
const DEFAULT_MEET: &str = match option_env!("LOOPCAST_DEFAULT_MEET") {
    Some(url) => url,
    None => "",
};

#[derive(Clone)]
struct Source {
    label: SharedString,
    target: CaptureTarget,
    /// Owning process of a window source.
    pid: Option<u32>,
}

#[derive(Clone, Copy, PartialEq)]
enum AudioChoice {
    App,
    System,
    SystemExcept(&'static str),
    Off,
}

const AUDIO_CHOICES: [(AudioChoice, &str); 5] = [
    (AudioChoice::App, "只要所选窗口的程序的声音"),
    (AudioChoice::System, "全部系统声音"),
    (
        AudioChoice::SystemExcept("msedge.exe"),
        "系统声音，但排除 Edge（避免回声）",
    ),
    (
        AudioChoice::SystemExcept("chrome.exe"),
        "系统声音，但排除 Chrome（避免回声）",
    ),
    (AudioChoice::Off, "不共享声音"),
];

enum Msg {
    Status(SessionStatus),
    Done(Option<String>),
}

struct LoopcastApp {
    rt: Arc<tokio::runtime::Runtime>,
    meet: Entity<InputState>,
    room: Entity<InputState>,
    name: Entity<InputState>,
    bitrate: Entity<InputState>,
    sources: Vec<Source>,
    source: Entity<SelectState<Vec<SharedString>>>,
    audio: Entity<SelectState<Vec<SharedString>>>,
    profile: Entity<SelectState<Vec<SharedString>>>,
    stop: Option<watch::Sender<bool>>,
    status: SharedString,
    stats: SharedString,
    error: Option<SharedString>,
}

fn list_sources() -> Vec<Source> {
    let mut out = Vec::new();
    for (i, m) in sources::monitors().into_iter().enumerate() {
        out.push(Source {
            label: format!(
                "屏幕 {}：{}×{}{}",
                i + 1,
                m.width,
                m.height,
                if m.primary { "（主屏）" } else { "" }
            )
            .into(),
            target: CaptureTarget::Monitor(m.handle),
            pid: None,
        });
    }
    for w in sources::windows() {
        out.push(Source {
            label: format!("窗口：{} — {}", w.title, w.exe).into(),
            target: CaptureTarget::Window(w.handle),
            pid: Some(w.pid),
        });
    }
    out
}

fn default_room() -> String {
    let user = std::env::var("USERNAME")
        .unwrap_or_else(|_| "room".into())
        .to_lowercase();
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() % 10_000)
        .unwrap_or(0);
    format!("{user}-{suffix:04}")
}

impl LoopcastApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
                .expect("tokio runtime"),
        );
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "我".into());
        let input = |value: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).default_value(value))
        };
        let meet = input(DEFAULT_MEET.into(), window, cx);
        let room = input(default_room(), window, cx);
        let name = input(format!("{user} 的屏幕"), window, cx);
        let bitrate = input("6".into(), window, cx);

        let sources = list_sources();
        let labels: Vec<SharedString> = sources.iter().map(|s| s.label.clone()).collect();
        let source = cx.new(|cx| SelectState::new(labels, Some(IndexPath::new(0)), window, cx));
        let audio_labels: Vec<SharedString> = AUDIO_CHOICES.iter().map(|(_, l)| SharedString::from(*l)).collect();
        let audio = cx.new(|cx| SelectState::new(audio_labels, Some(IndexPath::new(1)), window, cx));
        let profile_labels: Vec<SharedString> = Profile::ALL
            .iter()
            .map(|p| {
                SharedString::from(match p {
                    Profile::P1080_30 => "1080p 30 帧（文字、桌面）",
                    Profile::P720_60 => "720p 60 帧（游戏、视频）",
                    Profile::P1080_60 => "1080p 60 帧（需要好网络）",
                })
            })
            .collect();
        let profile = cx.new(|cx| SelectState::new(profile_labels, Some(IndexPath::new(0)), window, cx));

        Self {
            rt,
            meet,
            room,
            name,
            bitrate,
            sources,
            source,
            audio,
            profile,
            stop: None,
            status: "未开始".into(),
            stats: "".into(),
            error: None,
        }
    }

    fn refresh_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sources = list_sources();
        let labels: Vec<SharedString> = self.sources.iter().map(|s| s.label.clone()).collect();
        self.source.update(cx, |s, cx| {
            s.set_items(labels, window, cx);
            s.set_selected_index(Some(IndexPath::new(0)), window, cx);
        });
    }

    fn build_config(&self, cx: &App) -> Result<SessionConfig, String> {
        let row = |s: &Entity<SelectState<Vec<SharedString>>>| s.read(cx).selected_index(cx).map(|i| i.row);
        let source = row(&self.source)
            .and_then(|i| self.sources.get(i))
            .ok_or("请选择要共享的屏幕或窗口")?;
        let profile = Profile::ALL[row(&self.profile).unwrap_or(0).min(Profile::ALL.len() - 1)];
        let (w, h, fps, _) = profile.params();
        let mbps: f64 = self
            .bitrate
            .read(cx)
            .value()
            .trim()
            .parse()
            .map_err(|_| "码率请填数字，单位 Mbps")?;
        if !(0.5..=50.0).contains(&mbps) {
            return Err("码率范围 0.5–50 Mbps".into());
        }
        let max = (mbps * 1_000_000.0) as u32;
        let room = self.room.read(cx).value().trim().to_string();
        if room.is_empty() {
            return Err("请填写房间名".into());
        }
        let own = std::process::id();
        let audio = match AUDIO_CHOICES[row(&self.audio).unwrap_or(1).min(AUDIO_CHOICES.len() - 1)].0 {
            AudioChoice::Off => None,
            AudioChoice::System => Some(AudioTarget::ExcludeTree(own)),
            AudioChoice::App => match source.pid {
                Some(pid) => Some(AudioTarget::IncludeTree(pid)),
                None => Some(AudioTarget::ExcludeTree(own)),
            },
            AudioChoice::SystemExcept(exe) => match sources::process_roots(exe).first() {
                Some(&pid) => Some(AudioTarget::ExcludeTree(pid)),
                None => Some(AudioTarget::ExcludeTree(own)),
            },
        };
        Ok(SessionConfig {
            meet_url: self.meet.read(cx).value().trim().to_string(),
            room,
            name: self.name.read(cx).value().trim().to_string(),
            video: VideoOptions {
                target: source.target,
                max_width: w,
                max_height: h,
                fps,
                max_bitrate_bps: max,
                min_bitrate_bps: 300_000.min(max),
                cursor: true,
                encoder: None,
            },
            audio,
            audio_bitrate_bps: 128_000,
        })
    }

    fn start(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let config = match self.build_config(cx) {
            Ok(c) => c,
            Err(e) => {
                self.error = Some(e.into());
                cx.notify();
                return;
            }
        };
        self.error = None;
        self.status = "连接中…".into();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::unbounded::<Msg>();
        let done_tx = tx.clone();
        self.rt.spawn(async move {
            let r = session::run(config, stop_rx, move |s| {
                let _ = tx.unbounded_send(Msg::Status(s));
            })
            .await;
            let _ = done_tx.unbounded_send(Msg::Done(r.err().map(|e| format!("{e:#}"))));
        });
        self.stop = Some(stop_tx);
        cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.next().await {
                if this.update(cx, |this, cx| this.on_msg(msg, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(true);
            self.status = "正在停止…".into();
            cx.notify();
        }
    }

    fn on_msg(&mut self, msg: Msg, cx: &mut Context<Self>) {
        match msg {
            Msg::Status(SessionStatus::Connecting) => self.status = "连接中…".into(),
            Msg::Status(SessionStatus::Live { video, audio }) => {
                self.status = format!(
                    "直播中：{}×{}，{}，声音{}",
                    video.width,
                    video.height,
                    video.encoder,
                    if audio { "开" } else { "关" }
                )
                .into()
            }
            Msg::Status(SessionStatus::Stats(s)) => {
                self.stats = format!(
                    "{:.0} 帧/秒 · {:.1} Mbps（网络允许 {:.1} Mbps）",
                    s.fps,
                    s.video_kbps / 1000.0,
                    s.target_kbps as f64 / 1000.0
                )
                .into()
            }
            Msg::Status(SessionStatus::Ended(_)) => {}
            Msg::Done(err) => {
                self.stop = None;
                self.stats = "".into();
                self.status = "已停止".into();
                self.error = err.map(Into::into);
            }
        }
        cx.notify();
    }

    fn watch_url(&self, cx: &App) -> String {
        format!(
            "{}/rooms/{}",
            self.meet.read(cx).value().trim().trim_end_matches('/'),
            self.room.read(cx).value().trim()
        )
    }
}

fn row(label: &'static str, field: impl IntoElement) -> impl IntoElement {
    v_flex().gap_1().child(Label::new(label).text_sm()).child(field)
}

impl Render for LoopcastApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let live = self.stop.is_some();
        let url = self.watch_url(cx);
        v_flex()
            .size_full()
            .p_5()
            .gap_3()
            .child(Label::new("loopcast").text_xl())
            .child(row(
                "服务器（LiveKit Meet 地址）",
                Input::new(&self.meet).disabled(live),
            ))
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .child(row("房间名", Input::new(&self.room).disabled(live))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(row("在房间里显示的名字", Input::new(&self.name).disabled(live))),
                    ),
            )
            .child(row(
                "共享内容",
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Select::new(&self.source).disabled(live)))
                    .child(
                        Button::new("refresh")
                            .label("刷新")
                            .disabled(live)
                            .on_click(cx.listener(|this, _, window, cx| this.refresh_sources(window, cx))),
                    ),
            ))
            .child(row("声音", Select::new(&self.audio).disabled(live)))
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .child(row("画质", Select::new(&self.profile).disabled(live))),
                    )
                    .child(
                        div()
                            .w(px(140.))
                            .child(row("码率上限（Mbps）", Input::new(&self.bitrate).disabled(live))),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(if live {
                        Button::new("stop")
                            .danger()
                            .label("停止共享")
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                    } else {
                        Button::new("start")
                            .primary()
                            .label("开始共享")
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)))
                    })
                    .child(
                        Button::new("copy")
                            .label("复制观看链接")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let url = this.watch_url(cx);
                                cx.write_to_clipboard(ClipboardItem::new_string(url));
                            })),
                    ),
            )
            .child(Label::new(format!("观看链接：{url}")).text_sm())
            .child(Label::new(self.status.clone()))
            .child(Label::new(self.stats.clone()).text_sm())
            .children(self.error.clone().map(|e| Label::new(e).text_sm().text_color(red())))
    }
}

fn main() {
    // SAFETY: first thing in main, no other threads yet.
    unsafe { loopcast_core::clear_proxy_env() };
    loopcast_core::sources::enable_dpi_awareness();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,libwebrtc=off,livekit=warn"))
        .init();

    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(|cx| {
        gpui_kit::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(560.), px(640.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("loopcast".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| LoopcastApp::new(window, cx))).detach();
    });
}
