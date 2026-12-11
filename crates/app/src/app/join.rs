//! Join screen (Meet addresses and invite links are parsed in `meet_url`).

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::LoopcastApp;
use super::widgets::{brand_mark, small_icon};

/// Recent rooms shown as chips.
const RECENT_CHIPS: usize = 6;

use crate::meet_url::host_of;
pub use crate::meet_url::{normalize as normalize_meet_url, parse_invite};

impl LoopcastApp {
    pub(super) fn render_join(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let connecting = self.is_joining();
        let first_run = self.settings.meet_url.trim().is_empty();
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
            v_flex()
                .gap_1p5()
                .child(label("Meet 服务器地址"))
                .child(Input::new(&self.meet_input).disabled(connecting))
                .child(
                    div()
                        .text_xs()
                        .text_color(t.muted_foreground)
                        .child("朋友发给你的地址，或直接粘贴邀请链接（…/rooms/房间名）。"),
                )
                .into_any_element()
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

        let target_room = self.room_input.read(cx).value().trim().to_string();
        let join_row = if connecting {
            h_flex()
                .gap_2()
                .child(
                    Button::new("join")
                        .primary()
                        .flex_1()
                        .loading(true)
                        .disabled(true)
                        .label(if target_room.is_empty() {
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
            h_flex().child(
                Button::new("join")
                    .primary()
                    .w_full()
                    .label("加入房间")
                    .on_click(cx.listener(|this, _, window, cx| this.join(window, cx))),
            )
        };

        let card = v_flex()
            .w(px(420.))
            .max_w_full()
            .gap_5()
            .p_6()
            .rounded_xl()
            .border_1()
            .border_color(t.border)
            .bg(t.sidebar)
            .shadow_lg()
            .child(
                h_flex().gap_3().items_center().child(brand_mark(40.)).child(
                    v_flex()
                        .gap_0p5()
                        .child(div().text_xl().font_weight(FontWeight::BOLD).child("loopcast"))
                        .child(
                            div()
                                .text_sm()
                                .text_color(t.muted_foreground)
                                .child("语音聊天与屏幕共享，与网页版 Meet 互通"),
                        ),
                ),
            )
            .when(first_run, |d| {
                d.child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .p_3()
                        .rounded_md()
                        .bg(t.accent)
                        .text_sm()
                        .child(small_icon(Lucide::Info, t.accent_foreground))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child("欢迎！先填写朋友给你的 Meet 服务器地址，只需设置一次。"),
                        ),
                )
            })
            .child(server)
            .child(field("昵称", &self.name_input))
            .child(field("房间", &self.room_input))
            .when(!self.settings.recent_rooms.is_empty(), |d| {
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
            .child(join_row)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_xs().text_color(t.muted_foreground).child("按 Enter 加入"))
                    .child(
                        Button::new("join-settings")
                            .ghost()
                            .small()
                            .icon(IconName::Settings)
                            .label("设置")
                            .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
                    ),
            );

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
