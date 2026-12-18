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

use crate::presets::{
    AUDIO_CHOICES, FRAME_RATES, PickedSource, Preset, RESOLUTIONS, audio_index, bitrate_summary, preset_for,
    preset_index, share_options,
};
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

type ScanSources = dyn Fn(u64, futures::channel::mpsc::UnboundedSender<Msg>) + Send + Sync;

pub enum PickerEvent {
    Start {
        options: ShareOptions,
        preset: String,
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
    loading: bool,
    generation: u64,
    frame_rate: usize,
    resolution: Entity<SelectState<Vec<SharedString>>>,
    audio: Entity<SelectState<Vec<SharedString>>>,
    screen_audio: Entity<SelectState<Vec<SharedString>>>,
    _subscriptions: Vec<Subscription>,
    _task: Option<Task<()>>,
}

impl SharePicker {
    pub fn new(settings: ShareSettings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let gpu = settings.gpu.clone();
        Self::with_scanner(
            settings,
            Arc::new(move |generation, tx| enumerate(generation, tx, gpu.as_deref())),
            window,
            cx,
        )
    }

    fn with_scanner(
        settings: ShareSettings,
        scan: Arc<ScanSources>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let index = preset_index(&settings.preset);
        let frame_rate = index % FRAME_RATES.len();
        let resolution = cx.new(|cx| {
            SelectState::new(
                RESOLUTIONS.into_iter().map(SharedString::from).collect::<Vec<_>>(),
                Some(IndexPath::new(index / FRAME_RATES.len())),
                window,
                cx,
            )
        });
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
        let subscriptions = [&resolution, &audio, &screen_audio]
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
            loading: false,
            generation: 0,
            frame_rate,
            resolution,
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
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Msg>();
        let scan = self.scan.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("loopcast-thumbs".into())
            .spawn(move || scan(generation, tx))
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
            Msg::Sources { generation, list } if generation == self.generation => {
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

    fn preset(&self, cx: &App) -> &'static Preset {
        let row = self.resolution.read(cx).selected_index(cx).map_or(1, |i| i.row);
        preset_for(row, self.frame_rate)
    }

    pub fn try_start(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.current() else {
            return;
        };
        let preset = self.preset(cx);
        let audio = self.audio_choice(cx);
        let options = share_options(
            &source.picked,
            preset,
            self.settings.bitrate_mbps,
            self.settings.cursor,
            audio,
            self.settings.gpu.clone(),
        );
        cx.emit(PickerEvent::Start {
            options,
            preset: preset.key.to_string(),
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
        let viewport = window.viewport_size();
        // A fourth column keeps a full row of thumbnails and both captions
        // visible even at 760 × 520.
        let cols = if viewport.width < px(700.) {
            2
        } else if viewport.height < px(560.) {
            4
        } else {
            3
        };
        let grid = div()
            .grid()
            .grid_cols(cols)
            .gap_2()
            .children(entries.iter().map(|(i, s)| self.source_card(*i, s, cx)));
        let source = self.current();
        let audio_hint = match (screens, self.audio_choice(cx)) {
            (_, ShareAudio::None) => "仅共享画面",
            (false, ShareAudio::App) if source.is_some_and(|entry| entry.picked.pid.unwrap_or(0) == 0) => {
                "应用声音不可用，仅共享画面"
            }
            (false, ShareAudio::App) => "只共享此应用的声音",
            _ => "自动排除 loopcast 的语音和直播声音",
        };
        let mut summary = bitrate_summary(self.preset(cx), self.settings.bitrate_mbps);
        if let Some(source) = source
            && crate::presets::audio_target(self.audio_choice(cx), &source.picked, std::process::id()).is_some()
        {
            summary.push_str(" · 设备声音 Opus 96 kbps");
        }
        let preview = source.map(|s| format!("{} · {}", s.title, s.subtitle));
        v_flex()
            .w_full()
            .gap_2()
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
                            // Only the source grid scrolls. Reserve room for the dialog, controls and start button.
                            .max_h(px((f32::from(viewport.height) - 354.).clamp(116., 410.)))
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
                            .child(div().text_xs().text_color(t.muted_foreground).child("分辨率"))
                            .child(Select::new(&self.resolution)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(t.muted_foreground).child("帧率"))
                            .child(
                                TabBar::new("share-fps")
                                    .segmented()
                                    .selected_index(self.frame_rate)
                                    .children(FRAME_RATES.into_iter().map(|fps| {
                                        let label = format!("{fps} FPS");
                                        Tab::new().aria_label(label.clone()).child(label)
                                    }))
                                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                        this.frame_rate = *ix;
                                        cx.notify();
                                    })),
                            ),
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
            .child(div().text_xs().text_color(t.muted_foreground).child(summary))
            .child(
                h_flex()
                    .justify_between()
                    .gap_3()
                    .p_2()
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

/// Worker thread: list sources, then capture thumbnails.
fn enumerate(generation: u64, tx: futures::channel::mpsc::UnboundedSender<Msg>, preferred_gpu: Option<&str>) {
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
    let targets: Vec<CaptureTarget> = list.iter().map(|s| s.picked.target).collect();
    if tx.unbounded_send(Msg::Sources { generation, list }).is_err() {
        return;
    }
    match Thumbnailer::with_gpu(preferred_gpu) {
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
