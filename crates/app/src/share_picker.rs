//! "共享屏幕" dialog: screens / windows with thumbnails, quality preset and
//! audio choice. Enumeration and thumbnails run on a worker thread.

use std::collections::HashMap;
use std::sync::Arc;

use futures::StreamExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Disableable, IconName, IndexPath, Sizable, h_flex, v_flex};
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
    tab: usize,
    sources: Vec<SourceEntry>,
    thumbs: HashMap<usize, Arc<RenderImage>>,
    selected: Option<usize>,
    encoder: Option<usize>,
    loading: bool,
    generation: u64,
    quality: Entity<SelectState<Vec<SharedString>>>,
    audio: Entity<SelectState<Vec<SharedString>>>,
    _task: Option<Task<()>>,
}

impl SharePicker {
    pub fn new(settings: ShareSettings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let quality_labels: Vec<SharedString> = PRESETS.iter().map(|p| p.title.into()).collect();
        let quality_ix = preset_index(&settings.profile);
        let quality = cx.new(|cx| SelectState::new(quality_labels, Some(IndexPath::new(quality_ix)), window, cx));
        let audio_labels: Vec<SharedString> = AUDIO_CHOICES.iter().map(|(_, l)| (*l).into()).collect();
        let audio_ix = audio_index(settings.audio);
        let audio = cx.new(|cx| SelectState::new(audio_labels, Some(IndexPath::new(audio_ix)), window, cx));
        // Closing the dialog by starting a share skips `Dialog::on_close`;
        // release the thumbnails whichever way the picker goes away.
        cx.on_release_in(window, |this: &mut Self, window, _| {
            for image in this.take_images() {
                let _ = window.drop_image(image);
            }
        })
        .detach();
        let mut this = Self {
            settings,
            tab: 0,
            sources: Vec::new(),
            thumbs: HashMap::new(),
            selected: None,
            encoder: None,
            loading: false,
            generation: 0,
            quality,
            audio,
            _task: None,
        };
        this.refresh(window, cx);
        this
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
        let generation = self.generation;
        let encoder_name = self.settings.encoder.clone();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Msg>();
        std::thread::Builder::new()
            .name("loopcast-thumbs".into())
            .spawn(move || enumerate(generation, encoder_name, tx))
            .ok();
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
                // Keep the selection if the same source is still there.
                let previous = self.selected.and_then(|i| self.sources.get(i)).map(|s| s.picked);
                self.sources = list;
                self.encoder = encoder;
                self.selected = previous.and_then(|p| self.sources.iter().position(|s| s.picked == p));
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

    fn start(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.selected.and_then(|i| self.sources.get(i)) else {
            return;
        };
        let q = self.quality.read(cx).selected_index(cx).map(|i| i.row).unwrap_or(2);
        let preset = &PRESETS[q.min(PRESETS.len() - 1)];
        let a = self.audio.read(cx).selected_index(cx).map(|i| i.row).unwrap_or(0);
        let audio = AUDIO_CHOICES[a.min(AUDIO_CHOICES.len() - 1)].0;
        let options = share_options(
            &source.picked,
            preset,
            self.settings.bitrate_mbps,
            self.encoder,
            self.settings.cursor,
            audio,
        );
        cx.emit(PickerEvent::Start {
            options,
            profile: preset.key.to_string(),
            audio,
        });
    }

    fn source_card(&self, index: usize, s: &SourceEntry, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let selected = self.selected == Some(index);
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
            .w(px(220.))
            .gap_1()
            .p_1p5()
            .rounded_md()
            .border_2()
            .border_color(if selected { t.primary } else { t.transparent })
            .hover(|d| d.bg(t.secondary))
            .cursor_pointer()
            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                this.selected = Some(index);
                if ev.click_count() >= 2 {
                    this.start(cx);
                }
                cx.notify();
            }))
            .child(
                div()
                    .w_full()
                    .h(px(118.))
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let screens = self.tab == 0;
        let entries: Vec<(usize, SourceEntry)> = self
            .sources
            .iter()
            .enumerate()
            .filter(|(_, s)| s.screen == screens)
            .map(|(i, s)| (i, s.clone()))
            .collect();
        let mut grid = h_flex().flex_wrap().gap_2();
        for (i, s) in &entries {
            grid = grid.child(self.source_card(*i, s, cx));
        }
        if entries.is_empty() && !self.loading {
            grid = grid.child(div().p_4().text_color(t.muted_foreground).child(if screens {
                "没有找到屏幕"
            } else {
                "没有可共享的窗口"
            }));
        }
        let can_start = self.selected.is_some();
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        TabBar::new("share-tabs")
                            .segmented()
                            .selected_index(self.tab)
                            .child(Tab::new().label("屏幕"))
                            .child(Tab::new().label("窗口"))
                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                this.tab = *ix;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("refresh")
                            .ghost()
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("刷新")
                            .loading(self.loading)
                            .on_click(cx.listener(|this, _, window, cx| this.refresh(window, cx))),
                    ),
            )
            .child(
                div()
                    .id("sources")
                    .h(px(360.))
                    .overflow_y_scroll()
                    .border_1()
                    .border_color(t.border)
                    .rounded_md()
                    .p_2()
                    .child(grid),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_end()
                    .child(
                        v_flex()
                            .gap_1()
                            .w(px(200.))
                            .child(div().text_sm().text_color(t.muted_foreground).child("画质"))
                            .child(Select::new(&self.quality)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .w(px(160.))
                            .child(div().text_sm().text_color(t.muted_foreground).child("声音"))
                            .child(Select::new(&self.audio)),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("go-live")
                            .primary()
                            .label("开始直播")
                            .disabled(!can_start)
                            .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(t.muted_foreground)
                    .child("「系统声音」会排除 loopcast 自己播放的声音，别人不会听到自己的回声；共享整个屏幕时「应用声音」等同于系统声音。"),
            )
    }
}

/// Worker thread: list sources, resolve the encoder, then thumbnails.
fn enumerate(generation: u64, encoder_name: Option<String>, tx: futures::channel::mpsc::UnboundedSender<Msg>) {
    let own = std::process::id();
    let mut list = Vec::new();
    for (i, m) in sources::monitors().into_iter().enumerate() {
        list.push(SourceEntry {
            screen: true,
            title: format!("屏幕 {}{}", i + 1, if m.primary { "（主屏）" } else { "" }),
            subtitle: format!("{}×{}", m.width, m.height),
            picked: PickedSource {
                target: CaptureTarget::Monitor(m.handle),
                pid: None,
            },
        });
    }
    for w in sources::windows() {
        if w.pid == own {
            continue;
        }
        list.push(SourceEntry {
            screen: false,
            title: w.title.clone(),
            subtitle: w.exe.clone(),
            picked: PickedSource {
                target: CaptureTarget::Window(w.handle),
                pid: Some(w.pid),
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
