//! Create a P2P room, accept an invitation or join a LiveKit server.

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::LoopcastApp;
use super::widgets::small_icon;

/// Recent rooms shown as chips.
const RECENT_CHIPS: usize = 6;

use crate::meet_url::host_of;
pub use crate::meet_url::{normalize as normalize_meet_url, parse_invite};

impl LoopcastApp {
    pub(super) fn render_join(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let connecting = self.is_joining();
        let muted = self.settings.ui.join_muted;
        let label = |text: &'static str| {
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.muted_foreground)
                .child(text)
        };
        let field = |text: &'static str, input: &Entity<InputState>| {
            v_flex()
                .gap_1p5()
                .child(label(text))
                .child(Input::new(input).disabled(connecting))
        };

        // The server is set up once: afterwards it is a one-line summary.
        let server = if self.editing_server {
            field("服务器或邀请链接", &self.meet_input).into_any_element()
        } else {
            // What `join` will use: a pasted invite link may have changed it.
            let raw = self.meet_input.read(cx).value().trim().to_string();
            let host = host_of(&normalize_meet_url(&raw).unwrap_or(raw)).to_string();
            h_flex()
                .gap_2()
                .items_center()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(t.background)
                .border_1()
                .border_color(t.border)
                .child(small_icon(IconName::Globe, t.muted_foreground))
                .child(
                    div()
                        .flex_none()
                        .text_sm()
                        .text_color(t.muted_foreground)
                        .child("服务器"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_sm()
                        .child(host),
                )
                .child(
                    Button::new("edit-server")
                        .ghost()
                        .xsmall()
                        .label("更改")
                        .disabled(connecting)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.editing_server = true;
                            this.meet_input.update(cx, |i, cx| i.focus(window, cx));
                            cx.notify();
                        })),
                )
                .into_any_element()
        };

        let recent: Vec<String> = self.settings.recent_rooms.iter().take(RECENT_CHIPS).cloned().collect();
        let chips = h_flex().flex_wrap().gap_2().children(recent.into_iter().map(|room| {
            let (join_room, forget_room) = (room.clone(), room.clone());
            h_flex()
                .id(SharedString::from(format!("recent-{room}")))
                .max_w(px(260.))
                .h(px(28.))
                .pl_3()
                .pr_1()
                .gap_1()
                .items_center()
                .rounded_full()
                .border_1()
                .border_color(t.border)
                .bg(t.background)
                .text_sm()
                .when(!connecting, |d| {
                    d.cursor_pointer()
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(if muted {
                                "静音加入此房间"
                            } else {
                                "开麦加入此房间"
                            })
                            .build(window, cx)
                        })
                        .hover(|s| s.bg(t.secondary_hover).border_color(t.muted_foreground))
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.join_recent(join_room.clone(), window, cx)),
                        )
                })
                .child(small_icon(Lucide::Volume2, t.muted_foreground).xsmall())
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(room.clone()),
                )
                .child(
                    Button::new(SharedString::from(format!("forget-{room}")))
                        .ghost()
                        .xsmall()
                        .rounded(px(999.))
                        .icon(Icon::new(IconName::Close).xsmall())
                        .tooltip("从列表中移除")
                        .disabled(connecting)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.forget_recent(&forget_room, cx);
                        })),
                )
        }));

        let p2p = self.p2p;
        let invited = p2p && self.peer_input.read(cx).value().trim().starts_with("loopcast:");
        let creating = p2p && !invited;
        let address = self.peer_input.read(cx).value();
        let accepted = address
            .trim()
            .strip_prefix("loopcast://")
            .and_then(|s| s.split_once('/'))
            .and_then(|(addr, _)| addr.parse::<std::net::SocketAddrV4>().ok());
        let mode = h_flex().gap_1().p_1().rounded_md().bg(t.background).children(
            [
                (true, "EasyTier", "P2P 房间，支持直连和中继"),
                (false, "LiveKit", "使用服务器，可与网页版互通"),
            ]
            .into_iter()
            .map(|(peer, text, tip)| {
                Button::new(text)
                    .flex_1()
                    .small()
                    .label(text)
                    .tooltip(tip)
                    .disabled(connecting)
                    .when(p2p != peer, |b| b.ghost())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.p2p = peer;
                        this.join_error = None;
                        this.focus_join_field(window, cx);
                        cx.notify();
                    }))
            }),
        );
        let target_room = if p2p {
            String::new()
        } else {
            self.room_input.read(cx).value().trim().to_string()
        };
        let join_row = if connecting {
            h_flex()
                .gap_2()
                .child(
                    Button::new("join")
                        .primary()
                        .flex_1()
                        .loading(true)
                        .disabled(true)
                        .label(if creating {
                            "正在创建…".to_string()
                        } else if target_room.is_empty() {
                            "正在加入…".to_string()
                        } else {
                            format!("正在加入「{target_room}」…")
                        }),
                )
                .child(
                    Button::new("cancel-join")
                        .label("取消")
                        .tooltip("取消加入（Esc）")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_join(cx))),
                )
        } else {
            h_flex()
                .gap_2()
                .child(
                    Button::new("join-mic")
                        .when(muted, |b| b.danger())
                        .icon(if muted {
                            Icon::from(Lucide::MicOff)
                        } else {
                            Icon::from(IconName::Mic)
                        })
                        .tooltip(if muted {
                            "改为开麦加入"
                        } else {
                            "改为静音加入"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.settings.ui.join_muted = !this.settings.ui.join_muted;
                            this.save_settings(cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("join")
                        .primary()
                        .flex_1()
                        .label(if creating {
                            "创建房间"
                        } else if muted {
                            "静音加入"
                        } else {
                            "开麦加入"
                        })
                        .tooltip(if creating {
                            "创建 P2P 房间（Enter）"
                        } else {
                            "加入房间（Enter）"
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.join(window, cx))),
                )
        };

        let card = v_flex()
            .w(px(420.))
            .max_w_full()
            .gap_4()
            .p_6()
            .rounded_xl()
            .border_1()
            .border_color(t.border)
            .bg(t.sidebar)
            .shadow_lg()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().flex_1().text_xl().font_weight(FontWeight::BOLD).child(if p2p {
                        "创建或加入房间"
                    } else {
                        "加入房间"
                    }))
                    .child(
                        Button::new("join-settings")
                            .ghost()
                            .small()
                            .icon(IconName::Settings)
                            .tooltip("设置")
                            .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
                    ),
            )
            .child(mode)
            .when(!p2p, |d| d.child(server))
            .child(field("昵称", &self.name_input))
            .when(p2p && accepted.is_none(), |d| {
                d.child(field("邀请链接或新房间名", &self.peer_input))
            })
            .when_some(accepted.filter(|_| p2p), |d, addr| {
                d.child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .bg(t.background)
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .child(small_icon(Lucide::Users, t.muted_foreground))
                        .child(div().flex_1().text_sm().child(format!("来自 {} 的邀请", addr.ip())))
                        .child(
                            Button::new("clear-invite")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip("清除邀请")
                                .disabled(connecting)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.peer_input.update(cx, |i, cx| i.set_value("", window, cx));
                                    this.join_error = None;
                                    this.focus_join_field(window, cx);
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(!p2p, |d| d.child(field("房间", &self.room_input)))
            .when(!p2p && !self.settings.recent_rooms.is_empty(), |d| {
                d.child(v_flex().gap_1p5().child(label("最近的房间")).child(chips))
            })
            .children(self.join_error.clone().map(|e| {
                h_flex()
                    .gap_2()
                    .items_start()
                    .text_sm()
                    .text_color(t.danger)
                    .child(small_icon(Lucide::TriangleAlert, t.danger))
                    .child(div().flex_1().min_w_0().child(e))
            }))
            .child(join_row);

        // Scrolls when the window is shorter than the card.
        div().id("join-scroll").size_full().overflow_y_scroll().child(
            v_flex()
                .min_h_full()
                .w_full()
                .items_center()
                .justify_center()
                .p_6()
                .child(card),
        )
    }
}
