// "共享屏幕" dialog: screens / windows with thumbnails, quality preset and
// audio choice. Enumeration and thumbnails run on a worker thread.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures::StreamExt;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::dialog::Confirm;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, IndexPath, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use log::warn;
use loopcast_core::settings::{ShareAudio, ShareSettings};
use loopcast_core::share::{ShareOptions, Thumbnailer};
use loopcast_core::sources::{self, CaptureTarget};
use loopcast_core::view::VideoFrame;

use crate::presets::{AUDIO_CHOICES, PRESETS, PickedSource, audio_index, preset_index, share_options};
use crate::video_adapter::frame_to_image;

const THUMB_W: u32 = 320;
const THUMB_H: u32 = 180;

#[derive(Debug, Clone)]
struct SourceEntry {
    screen: bool,
    primary: bool,
    title: String,
    subtitle: String,
    picked: PickedSource,
}

enum Msg {
    Sources {
        generation: u64,
        list: Vec<SourceEntry>,
        encoder: Option<usize>,
    },
    Thumb {
        generation: u64,
        index: usize,
        frame: VideoFrame,
    },
    Done {
        generation: u64,
    },
}

type ScanSources = dyn Fn(u64, Option<String>, futures::channel::mpsc::UnboundedSender<Msg>) + Send + Sync;

pub enum PickerEvent {
    Start {
        options: ShareOptions,
        profile: String,
        audio: ShareAudio,
    },
}

impl EventEmitter<PickerEvent> for SharePicker {}

pub struct SharePicker {
    settings: ShareSettings,
    scan: Arc<ScanSources>,
    tab: usize,
    sources: Vec<SourceEntry>,
    thumbs: HashMap<usize, Arc<RenderImage>>,
    selected: [Option<PickedSource>; 2],
    focus: FocusHandle,
    focus_on_open: bool,
    scanning: bool,
    encoder: Option<usize>,
    loading: bool,
    generation: u64,
    quality: Entity<SelectState<Vec<SharedString>>>,
    audio: Entity<SelectState<Vec<SharedString>>>,
    screen_audio: Entity<SelectState<Vec<SharedString>>>,
    _subscriptions: Vec<Subscription>,
    _task: Option<Task<()>>,
}

impl SharePicker {
    pub fn new(settings: ShareSettings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_scanner(settings, Arc::new(enumerate), window, cx)
    }

    fn with_scanner(
        settings: ShareSettings,
        scan: Arc<ScanSources>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let quality_labels = PRESETS
            .iter()
            .map(|p| {
                let description = match p.key {
                    "720p30" => "节省带宽",
                    "720p60" => "适合游戏",
                    "1080p30" => "文字清晰",
                    "1080p60" => "高清游戏",
                    _ => "保留更多细节",
                };
                format!("{} · {description}", p.title).into()
            })
            .collect::<Vec<SharedString>>();
        let quality_ix = preset_index(&settings.profile);
        let quality = cx.new(|cx| SelectState::new(quality_labels, Some(IndexPath::new(quality_ix)), window, cx));
        let audio_labels: Vec<SharedString> = AUDIO_CHOICES.iter().map(|(_, l)| (*l).into()).collect();
        let audio_ix = audio_index(settings.audio);
        let audio = cx.new(|cx| SelectState::new(audio_labels, Some(IndexPath::new(audio_ix)), window, cx));
        let screen_audio = cx.new(|cx| {
            SelectState::new(
                vec!["系统声音".into(), "不共享声音".into()],
                Some(IndexPath::new(usize::from(settings.audio == ShareAudio::None))),
                window,
                cx,
            )
        });
        let subscriptions = [&audio, &screen_audio]
            .into_iter()
            .map(|select| cx.subscribe(select, |_, _, _: &SelectEvent<Vec<SharedString>>, cx| cx.notify()))
            .collect();
        // Closing the dialog by starting a share skips `Dialog::on_close`;
        // release the thumbnails whichever way the picker goes away.
        cx.on_release_in(window, |this: &mut Self, window, _| {
            for image in this.take_images() {
                let _ = window.drop_image(image);
            }
        })
        .detach();
        let mut picker = Self {
            settings,
            scan,
            tab: 0,
            sources: Vec::new(),
            thumbs: HashMap::new(),
            selected: [None, None],
            focus: cx.focus_handle(),
            focus_on_open: true,
            scanning: true,
            encoder: None,
            loading: false,
            generation: 0,
            quality,
            audio,
            screen_audio,
            _subscriptions: subscriptions,
            _task: None,
        };
        picker.refresh(window, cx);
        picker
    }

    /// Thumbnail images, for the owner to release with `Window::drop_image`.
    pub fn take_images(&mut self) -> Vec<Arc<RenderImage>> {
        self.thumbs.drain().map(|(_, v)| v).collect()
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (_, img) in self.thumbs.drain() {
            let _ = window.drop_image(img);
        }
        self.generation += 1;
        self.loading = true;
        self.scanning = true;
        let generation = self.generation;
        let encoder_name = self.settings.encoder.clone();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Msg>();
        let scan = self.scan.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("loopcast-thumbs".into())
            .spawn(move || scan(generation, encoder_name, tx))
        {
            warn!("source scan: {error}");
            self.loading = false;
            self.scanning = false;
            self.sources.clear();
            self.selected = [None, None];
        }
        self._task = Some(cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.next().await {
                if this.update(cx, |this, cx| this.on_msg(msg, cx)).is_err() {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn on_msg(&mut self, msg: Msg, cx: &mut Context<Self>) {
        match msg {
            Msg::Sources {
                generation,
                list,
                encoder,
            } if generation == self.generation => {
                for selection in &mut self.selected {
                    *selection = selection.filter(|p| list.iter().any(|s| s.picked == *p));
                }
                if self.selected[0].is_none() {
                    self.selected[0] = list
                        .iter()
                        .find(|s| s.primary)
                        .or_else(|| list.iter().find(|s| s.screen))
                        .map(|s| s.picked);
                }
                self.sources = list;
                self.scanning = false;
                self.encoder = encoder;
            }
            Msg::Thumb {
                generation,
                index,
                frame,
            } if generation == self.generation => {
                if let Some(img) = frame_to_image(&frame) {
                    self.thumbs.insert(index, img);
                }
            }
            Msg::Done { generation } if generation == self.generation => self.loading = false,
            _ => return,
        }
        cx.notify();
    }

    fn current(&self) -> Option<&SourceEntry> {
        let selection = self.selected[self.tab]?;
        self.sources
            .iter()
            .find(|s| !self.scanning && s.picked == selection && s.screen == (self.tab == 0))
    }

    fn audio_choice(&self, cx: &App) -> ShareAudio {
        if self.tab == 0 {
            if self
                .screen_audio
                .read(cx)
                .selected_index(cx)
                .is_some_and(|i| i.row == 1)
            {
                ShareAudio::None
            } else if self.settings.audio == ShareAudio::System {
                ShareAudio::System
            } else {
                ShareAudio::App // Monitors use system audio; keep the default window preference.
            }
        } else {
            let ix = self.audio.read(cx).selected_index(cx).map(|i| i.row).unwrap_or(0);
            AUDIO_CHOICES[ix].0
        }
    }

    pub fn try_start(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.current() else {
            return;
        };
        let q = self.quality.read(cx).selected_index(cx).map(|i| i.row).unwrap_or(2);
        let preset = &PRESETS[q.min(PRESETS.len() - 1)];
        let audio = self.audio_choice(cx);
        let mut options = share_options(
            &source.picked,
            preset,
            self.settings.bitrate_mbps,
            self.encoder,
            self.settings.cursor,
            audio,
        );
        if let Some(mbps) = self.settings.p2p_upload_mbps.filter(|v| v.is_finite()) {
            options.p2p_upload_bps = (mbps.clamp(2., 200.) * 1_000_000.) as u32;
        }
        cx.emit(PickerEvent::Start {
            options,
            profile: preset.key.to_string(),
            audio,
        });
    }

    fn source_card(&self, index: usize, s: &SourceEntry, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let selected = self.selected[self.tab] == Some(s.picked);
        let picked = s.picked;
        let thumb = match self.thumbs.get(&index) {
            Some(image) => img(ImageSource::Render(image.clone()))
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element(),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(t.muted_foreground)
                .child(if self.loading { "加载中…" } else { "无预览" })
                .into_any_element(),
        };
        v_flex()
            .id(("source", index))
            .w_full()
            .min_w_0()
            .gap_1()
            .p_1p5()
            .rounded_md()
            .border_2()
            .bg(if selected { t.secondary } else { t.background })
            .border_color(if selected { t.primary } else { t.border })
            .hover(|d| d.bg(t.secondary))
            .cursor_pointer()
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                window.focus(&this.focus, cx);
                this.selected[this.tab] = Some(picked);
                if ev.click_count() >= 2 {
                    this.try_start(cx);
                }
                cx.notify();
            }))
            .child(
                div()
                    .w_full()
                    .aspect_ratio(16. / 9.)
                    .rounded_sm()
                    .overflow_hidden()
                    .bg(black())
                    .child(thumb),
            )
            .child(
                div()
                    .text_sm()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(s.title.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(t.muted_foreground)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(s.subtitle.clone()),
            )
    }
}

impl Render for SharePicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_on_open) {
            window.focus(&self.focus, cx);
        }
        let t = cx.theme().clone();
        let screens = self.tab == 0;
        let entries: Vec<_> = self
            .sources
            .iter()
            .enumerate()
            .filter(|(_, s)| s.screen == screens)
            .collect();
        let cols = if window.viewport_size().width < px(700.) { 2 } else { 3 };
        let grid = div()
            .grid()
            .grid_cols(cols)
            .gap_2()
            .children(entries.iter().map(|(i, s)| self.source_card(*i, s, cx)));
        let source = self.current();
        let audio_hint = match (screens, self.audio_choice(cx)) {
            (_, ShareAudio::None) => "仅共享画面",
            (false, ShareAudio::App) if source.is_some_and(|entry| entry.picked.pid.unwrap_or(0) == 0) => {
                "无法单独采集此应用，将只分享画面"
            }
            (false, ShareAudio::App) => "仅分享所选应用的声音",
            _ => "自动排除 loopcast 的语音和直播声音",
        };
        let preview = source.map(|s| format!("{} · {}", s.title, s.subtitle));
        v_flex()
            .w_full()
            .gap_3()
            .track_focus(&self.focus)
            // Enter starts the share only from the source grid (clicking a
            // card focuses the picker itself). On 刷新, a tab or a select it
            // activates that control instead; never let it reach the dialog.
            .on_action(cx.listener(|this, _: &Confirm, window, cx| {
                cx.stop_propagation();
                if this.focus.is_focused(window) {
                    this.try_start(cx);
                }
            }))
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        TabBar::new("share-tabs")
                            .segmented()
                            .selected_index(self.tab)
                            .children(
                                [(Lucide::Monitor, "屏幕"), (Lucide::AppWindow, "窗口")]
                                    .into_iter()
                                    .map(|(icon, label)| {
                                        Tab::new()
                                            .aria_label(label)
                                            .child(h_flex().gap_2().child(Icon::from(icon).small()).child(label))
                                    }),
                            )
                            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                                window.focus(&this.focus, cx);
                                this.tab = *ix;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("refresh")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .tooltip("刷新屏幕和窗口")
                            .loading(self.loading)
                            .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
                    ),
            )
            .when(!self.scanning, |d| {
                if entries.is_empty() {
                    d.child(div().p_4().text_sm().text_color(t.muted_foreground).child(if screens {
                        "没有找到屏幕。连接显示器后可点击刷新。"
                    } else {
                        "没有可共享的窗口。打开应用后可点击刷新。"
                    }))
                } else {
                    d.child(
                        div()
                            .id("source-grid")
                            .max_h(px((f32::from(window.viewport_size().height) - 316.).clamp(152., 410.)))
                            .overflow_y_scroll()
                            .child(grid),
                    )
                }
            })
            .child(
                h_flex()
                    .items_end()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_xs().text_color(t.muted_foreground).child("画质"))
                            .child(Select::new(&self.quality)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_xs().text_color(t.muted_foreground).child("设备声音"))
                            .child(Select::new(if screens { &self.screen_audio } else { &self.audio })),
                    ),
            )
            .child(
                h_flex()
                    .justify_between()
                    .gap_3()
                    .p_3()
                    .rounded_md()
                    .bg(t.secondary)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(preview.unwrap_or_else(|| {
                                        if self.scanning {
                                            "正在扫描屏幕与窗口…".into()
                                        } else {
                                            "请选择要共享的窗口或屏幕".into()
                                        }
                                    })),
                            )
                            .child(div().text_xs().text_color(t.muted_foreground).child(audio_hint)),
                    )
                    .child(
                        Button::new("go-live")
                            .primary()
                            .icon(Lucide::ScreenShare)
                            .label("开始共享")
                            .disabled(source.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.try_start(cx))),
                    ),
            )
    }
}

// Including a launcher (e.g. the terminal that started loopcast) would
// also capture its child, loopcast, and send the room audio back.
fn playback_ancestors(mut pid: u32, parents: &HashMap<u32, u32>) -> HashSet<u32> {
    let mut tree = HashSet::new();
    while pid != 0 && tree.insert(pid) {
        let Some(&parent) = parents.get(&pid) else { break };
        pid = parent;
    }
    tree
}

/// Worker thread: list sources, resolve the encoder, then thumbnails.
fn enumerate(generation: u64, encoder_name: Option<String>, tx: futures::channel::mpsc::UnboundedSender<Msg>) {
    let own = std::process::id();
    let mut list = Vec::new();
    for (i, m) in sources::monitors().into_iter().enumerate() {
        list.push(SourceEntry {
            screen: true,
            primary: m.primary,
            title: format!("屏幕 {}{}", i + 1, if m.primary { "（主屏）" } else { "" }),
            subtitle: format!("{}×{}", m.width, m.height),
            picked: PickedSource {
                target: CaptureTarget::Monitor(m.handle),
                pid: None,
            },
        });
    }
    let parents: HashMap<_, _> = sources::processes().into_iter().map(|p| (p.pid, p.parent)).collect();
    let ancestors = playback_ancestors(own, &parents);
    for w in sources::windows() {
        if w.pid == own {
            continue;
        }
        list.push(SourceEntry {
            screen: false,
            primary: false,
            title: w.title.clone(),
            subtitle: w.exe.clone(),
            picked: PickedSource {
                target: CaptureTarget::Window(w.handle),
                pid: (parents.contains_key(&own) && !ancestors.contains(&w.pid)).then_some(w.pid),
            },
        });
    }
    let encoder = encoder_name.and_then(|name| {
        loopcast_core::encoder::hardware_h264_encoders()
            .ok()?
            .iter()
            .position(|e| e.name == name)
    });
    let targets: Vec<CaptureTarget> = list.iter().map(|s| s.picked.target).collect();
    if tx
        .unbounded_send(Msg::Sources {
            generation,
            list,
            encoder,
        })
        .is_err()
    {
        return;
    }
    match Thumbnailer::new() {
        Ok(mut thumbs) => {
            for (index, target) in targets.into_iter().enumerate() {
                match thumbs.capture(target, THUMB_W, THUMB_H) {
                    Ok(frame) => {
                        if tx
                            .unbounded_send(Msg::Thumb {
                                generation,
                                index,
                                frame,
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(e) => log::debug!("thumbnail {target:?}: {e:#}"),
                }
            }
        }
        Err(e) => warn!("thumbnailer unavailable: {e:#}"),
    }
    let _ = tx.unbounded_send(Msg::Done { generation });
}

#[cfg(test)]
mod tests {
    use super::{HashMap, HashSet, playback_ancestors};
    #[test]
    fn launcher_can_contain_playback() {
        let parents = HashMap::from([(40, 31), (31, 22), (22, 31), (90, 22)]);
        assert_eq!(playback_ancestors(40, &parents), HashSet::from([40, 31, 22]));
    }
}
