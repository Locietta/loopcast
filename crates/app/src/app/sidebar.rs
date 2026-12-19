//! Participants sidebar (full list, or an avatar rail in narrow windows) and
//! the per-person popover (volumes, watch / stop watching).

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::popover::Popover;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::{ActiveTheme, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::room::ParticipantInfo;

use super::LoopcastApp;
use super::widgets::{avatar, network_summary, signal_bars, signal_indicator, small_icon, status_icons};

pub const SIDEBAR_W: f32 = 240.;
pub const RAIL_W: f32 = 64.;
pub const HEADER_H: f32 = 44.;

impl LoopcastApp {
    /// Popover with volume sliders and the watch action for a remote person.
    pub(super) fn participant_popover(
        &self,
        p: &ParticipantInfo,
        trigger: impl Selectable + IntoElement + 'static,
        placement: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(s) = self.sliders.get(&p.identity) else {
            return trigger.into_any_element();
        };
        let (voice, stream) = (s.voice.clone(), s.stream.clone());
        let app = cx.entity().downgrade();
        let identity = p.identity.clone();
        Popover::new(SharedString::from(format!(
            "participant-pop-{placement}-{}",
            p.identity
        )))
        .trigger(trigger)
        .on_open_change(cx.listener({
            let id = identity.clone();
            move |this, open: &bool, _, cx| {
                if placement == "stage" {
                    this.volume_open = open.then(|| id.clone());
                    if *open {
                        this.hovered_stream = Some(id.clone());
                    }
                    if this.focus.as_ref() == Some(&id) {
                        this.reveal_video_controls(cx);
                    }
                    cx.notify();
                }
            }
        }))
        .content(move |_, _, cx| {
            // Read live state: the popover outlives the render that built it.
            let info = app
                .upgrade()
                .and_then(|a| a.read(cx).state.participant(&identity).cloned());
            let Some(p) = info else {
                return div().child("此人已离开房间").into_any_element();
            };
            let t = cx.theme().clone();
            let voice_pct = voice.read(cx).value().start();
            let stream_pct = stream.read(cx).value().start();
            let row = |label: String, pct: f32| {
                h_flex()
                    .justify_between()
                    .text_sm()
                    .child(label)
                    .child(div().text_color(t.muted_foreground).child(format!("{pct:.0}%")))
            };
            let switch = (placement == "sidebar"
                && p.watched
                && app
                    .upgrade()
                    .is_some_and(|a| a.read(cx).focus.as_ref() != Some(&identity)))
            .then(|| {
                let (app, id) = (app.clone(), identity.clone());
                Button::new("switch-stream")
                    .w_full()
                    .small()
                    .primary()
                    .icon(Lucide::Maximize2)
                    .label("切换到此直播")
                    .on_click(move |_, _, cx| {
                        let _ = app.update(cx, |this, cx| this.set_focus(Some(id.clone()), cx));
                    })
            });
            let watch = (p.streaming && placement == "sidebar").then(|| {
                let (app, id, watched) = (app.clone(), p.identity.clone(), p.watched);
                Button::new("pop-watch")
                    .w_full()
                    .small()
                    .when(watched, |b| b.icon(Lucide::ScreenShareOff).label("停止观看"))
                    .when(!watched, |b| b.primary().icon(Lucide::ScreenShare).label("观看直播"))
                    .on_click(move |_, _, cx| {
                        let _ = app.update(cx, |this, cx| {
                            if watched {
                                this.unwatch(&id, cx)
                            } else {
                                this.watch(&id, cx)
                            }
                        });
                    })
            });
            v_flex()
                .w(px(248.))
                .gap_3()
                .child(
                    h_flex().gap_2().items_center().child(avatar(&p, px(28.), cx)).child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(p.name.clone()),
                            )
                            .when_some(p.network, |d, net| {
                                d.child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .text_xs()
                                        .text_color(t.muted_foreground)
                                        .child(signal_bars(net, false, cx))
                                        .child(network_summary(net)),
                                )
                            }),
                    ),
                )
                .children(switch)
                .children(watch)
                .child(
                    v_flex()
                        .gap_1()
                        .child(row("语音音量".into(), voice_pct))
                        .child(Slider::new(&voice)),
                )
                .when(p.streaming && p.stream_audio, |d| {
                    d.child(
                        v_flex()
                            .gap_1()
                            .child(row("直播音量".into(), stream_pct))
                            .child(Slider::new(&stream)),
                    )
                })
                .into_any_element()
        })
        .into_any_element()
    }

    pub(super) fn render_sidebar(
        &mut self,
        rail: bool,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let participants = self.state.participants.clone();
        for p in &participants {
            self.ensure_sliders(p, cx);
        }

        let mut list = v_flex().gap_0p5().p_2().when(rail, |d| d.items_center().gap_2());
        for p in &participants {
            let key = |prefix: &str| SharedString::from(format!("{prefix}-{}", p.identity));
            let item = if rail {
                let mut tip = if p.is_local {
                    format!("{}（我）", p.name)
                } else {
                    p.name.clone()
                };
                if let Some(net) = p.network {
                    tip.push_str(" · ");
                    tip.push_str(&network_summary(net));
                }
                let tip = SharedString::from(tip);
                let face = div()
                    .id(key("rail-face"))
                    .relative()
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .child(avatar(p, px(34.), cx))
                    .when(p.streaming, |d| {
                        // Live: a red dot (the full badge does not fit).
                        d.child(
                            div()
                                .absolute()
                                .bottom(px(-1.))
                                .right(px(-1.))
                                .size(px(13.))
                                .rounded_full()
                                .border_2()
                                .border_color(t.sidebar)
                                .bg(t.danger),
                        )
                    })
                    .when(p.mic_muted || p.deafened, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(-2.))
                                .right(px(-2.))
                                .rounded_full()
                                .bg(t.sidebar)
                                .p(px(1.))
                                .child(small_icon(
                                    if p.deafened {
                                        Lucide::HeadphoneOff
                                    } else {
                                        Lucide::MicOff
                                    },
                                    t.danger,
                                )),
                        )
                    });
                ListItem::new(key("participant")).p_0p5().rounded_full().child(face)
            } else {
                let row = h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(avatar(p, px(28.), cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_sm()
                            .text_color(if p.speaking { t.foreground } else { t.sidebar_foreground })
                            .child(if p.is_local {
                                format!("{}（我）", p.name)
                            } else {
                                p.name.clone()
                            }),
                    )
                    .child(status_icons(p, true, cx))
                    .when_some(p.network, |d, net| {
                        d.child(signal_indicator(key("sidebar-sig"), net, false, cx))
                    });
                ListItem::new(key("participant")).py_1().px_1().rounded_md().child(row)
            };
            list = list.child(if p.is_local {
                item.into_any_element()
            } else {
                self.participant_popover(p, item, "sidebar", cx)
            });
        }

        let count = participants.len();
        v_flex()
            .w(px(if rail { RAIL_W } else { SIDEBAR_W }))
            .h_full()
            .flex_none()
            .bg(t.sidebar)
            .border_r_1()
            .border_color(t.sidebar_border)
            .child(
                h_flex()
                    .h(px(HEADER_H))
                    .flex_none()
                    .px_3()
                    .gap_2()
                    .items_center()
                    .when(rail, |d| d.justify_center().px_0())
                    .border_b_1()
                    .border_color(t.sidebar_border)
                    .when(!rail, |d| {
                        d.child(small_icon(Lucide::Users, t.muted_foreground)).child(
                            div()
                                .flex_1()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("成员 · {count}")),
                        )
                    })
                    .when(narrow, |d| {
                        d.child(small_icon(Lucide::Users, t.muted_foreground))
                            .child(div().text_xs().child(count.to_string()))
                    })
                    .when(!narrow, |d| {
                        d.child(
                            Button::new("toggle-sidebar")
                                .small()
                                .ghost()
                                .icon(if rail {
                                    Lucide::PanelLeftOpen
                                } else {
                                    Lucide::PanelLeftClose
                                })
                                .tooltip(if rail {
                                    "展开成员列表"
                                } else {
                                    "收起成员列表"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.sidebar_collapsed = Some(!rail);
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .id("participants")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(list),
            )
    }
}
