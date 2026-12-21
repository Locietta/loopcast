//! Room selection and invitation prefill.

use loopcast_core::settings::Settings;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

#[cfg(test)]
use super::profile::name_error;
use super::widgets::{brand_mark, small_icon};
use super::{LoopcastApp, relay_server};

/// Recent rooms shown as chips.
const RECENT_CHIPS: usize = 6;

/// A manual override belongs only to the endpoint for which it was configured.
pub(super) fn set_server(settings: &mut Settings, server: &str) {
    if relay_server(&settings.relay_addr).as_deref() != Some(server) {
        settings.relay_cert_sha256 = None;
        settings.last_relay_room.clear();
    }
    server.clone_into(&mut settings.relay_addr);
}

/// Initial join rejections are terminal. Other errors are redacted transport failures.
pub(super) fn join_rejected(error: &str) -> bool {
    error == "房间未设置密码"
        || error == "房间密钥不匹配"
        || error.starts_with("不支持的协议版本")
        || error == "房间名或昵称无效"
        || error.contains("房间名过长")
        || error.contains("昵称过长")
}

pub(super) fn disconnect_message(pending: bool, error: String) -> SharedString {
    if error == "房间未设置密码" {
        return "该房间未设密码。留空加入，或换个房间名创建有密码的房间".into();
    }
    if error == "房间密钥不匹配" {
        return "房间密码不正确".into();
    }
    if pending {
        if join_rejected(&error) {
            return error.into();
        }
        // Transport error chains can include sensitive details.
        if error.contains("超时") {
            "连接服务器超时".into()
        } else if error.contains("无法解析服务器地址") {
            "无法解析服务器地址".into()
        } else {
            "无法连接服务器".into()
        }
    } else {
        error.into()
    }
}

impl LoopcastApp {
    pub(super) fn finish_server_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(server) = relay_server(&self.relay_input.read(cx).value()) {
            set_server(&mut self.settings, &server);
            self.relay_before_edit = None;
            self.join_error = None;
            self.save_settings(cx);
            self.focus_join_field(window, cx);
        } else {
            self.join_error = Some("请输入有效的服务器地址".into());
            self.relay_input.update(cx, |i, cx| i.focus(window, cx));
        }
        cx.notify();
    }

    pub(super) fn cancel_join_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.relay_input.read(cx).focus_handle(cx).is_focused(window)
            && let Some(previous) = self.relay_before_edit.take()
        {
            self.relay_input.update(cx, |i, cx| i.set_value(previous, window, cx));
        } else {
            return false;
        }
        self.join_error = None;
        self.focus_join_field(window, cx);
        cx.notify();
        true
    }

    pub(super) fn render_join(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let compact = window.viewport_size().height < px(640.);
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
            let input = Input::new(input).disabled(connecting);
            if compact {
                h_flex()
                    .gap_2()
                    .child(label(text).w(px(48.)).flex_none())
                    .child(div().flex_1().min_w_0().child(input))
            } else {
                v_flex().gap_1p5().child(label(text)).child(input)
            }
        };

        let host = relay_server(&self.relay_input.read(cx).value());
        let editing = self.relay_before_edit.is_some() || host.is_none();
        let server = h_flex()
            .gap_2()
            .h(px(32.))
            .items_center()
            .child(small_icon(IconName::Globe, t.muted_foreground))
            .child(label("服务器").flex_none())
            .when(editing, |row| {
                row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.relay_input).disabled(connecting)),
                )
            })
            .when(!editing, |row| {
                row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_sm()
                        .child(host.clone().unwrap_or_default()),
                )
            })
            .child(
                Button::new("edit-server")
                    .ghost()
                    .xsmall()
                    .label(if editing { "完成" } else { "更改" })
                    .disabled(connecting || (editing && host.is_none()))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if editing {
                            this.finish_server_edit(window, cx);
                        } else {
                            this.relay_before_edit = Some(this.relay_input.read(cx).value());
                            this.relay_input.update(cx, |i, cx| i.focus(window, cx));
                        }
                        cx.notify();
                    })),
            );
        let name = self.settings.display_name.trim();
        let edit = |this: &mut Self, _: &ClickEvent, w: &mut Window, cx: &mut Context<Self>| {
            this.open_profile(w, cx);
        };
        let avatar = super::widgets::face(name, self.join_photo.as_ref(), px(if compact { 44. } else { 80. }));
        let nickname = div()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .font_weight(FontWeight::SEMIBOLD)
            .border_b_1()
            .border_color(t.border)
            .pb_0p5()
            .group_hover("join-nickname", |d| d.border_color(t.foreground))
            .child(if name.is_empty() { "设置昵称" } else { name }.to_owned());
        #[cfg(test)]
        let (avatar, nickname) = (
            super::smoke::check_center(avatar, "avatar"),
            super::smoke::check_center(nickname, "nickname"),
        );
        let identity = v_flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .id("join-avatar")
                    .relative()
                    .rounded_full()
                    .child(avatar)
                    .when(!connecting, |d| {
                        d.group("join-avatar")
                            .cursor_pointer()
                            .child(super::widgets::edit_overlay("join-avatar".into(), cx))
                            .on_click(cx.listener(edit))
                    }),
            )
            .child(
                // Symmetric padding keeps the name centered and the pencil clickable.
                h_flex()
                    .id("join-nickname")
                    .relative()
                    .max_w_full()
                    .px(px(20.))
                    .when(!connecting, |d| {
                        d.group("join-nickname").cursor_pointer().on_click(cx.listener(edit))
                    })
                    .child(nickname)
                    .when(!connecting, |d| {
                        d.child(
                            h_flex()
                                .absolute()
                                .right_0()
                                .top_0()
                                .bottom_0()
                                .items_center()
                                .opacity(0.6)
                                .group_hover("join-nickname", |d| d.opacity(1.))
                                .child(small_icon(Lucide::Pencil, t.foreground).xsmall()),
                        )
                    }),
            );

        let recent = &self.settings.recent_relay_rooms;
        let current = self.room_input.read(cx).value();
        let chips = div()
            .grid()
            .grid_cols(2)
            .gap_1p5()
            .children(recent.iter().take(RECENT_CHIPS).map(|entry| {
                let (join_room, forget_room) = (entry.clone(), entry.clone());
                let room = &entry.room;
                let server = &entry.server;
                let same_server = host.as_ref() == Some(server);
                let selected = same_server && current.trim() == room;
                let action = if muted { "静音进入" } else { "开麦进入" };
                h_flex()
                    .min_w_0()
                    .h(px(30.))
                    .items_center()
                    .pr_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if selected { t.primary } else { t.border })
                    .bg(if selected { t.secondary } else { t.background })
                    .when(!connecting, |d| d.hover(|s| s.border_color(t.muted_foreground)))
                    .child(
                        Button::new(SharedString::from(format!("recent-{server}/{room}")))
                            .ghost()
                            .small()
                            .flex_1()
                            .min_w_0()
                            .disabled(connecting)
                            .tooltip(format!("{room} · {server} · 单击填入，双击{action}"))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(room.clone()),
                            )
                            .when(!same_server, |button| {
                                button.child(
                                    div()
                                        .max_w(px(94.))
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(t.muted_foreground)
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(server.clone()),
                                )
                            })
                            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                                this.join_recent(&join_room, ev.click_count() == 2, window, cx)
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("forget-{server}/{room}")))
                            .ghost()
                            .xsmall()
                            .flex_none()
                            .icon(Icon::new(IconName::Close).xsmall())
                            .tooltip(format!("从最近列表移除「{room} · {server}」"))
                            .disabled(connecting)
                            .on_click(
                                cx.listener(move |this, _, window, cx| this.forget_recent(&forget_room, window, cx)),
                            ),
                    )
            }));

        let join_row = if connecting {
            h_flex()
                .gap_2()
                .child(
                    Button::new("join")
                        .primary()
                        .flex_1()
                        .loading(true)
                        .disabled(true)
                        .label("正在进入…"),
                )
                .child(
                    Button::new("cancel-join")
                        .label("取消")
                        .tooltip("取消进入（Esc）")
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
                            "改为开麦进入"
                        } else {
                            "改为静音进入"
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
                        .label(if muted { "静音进入" } else { "开麦进入" })
                        .tooltip("进入或创建房间（Enter）")
                        .on_click(cx.listener(|this, _, window, cx| this.join(window, cx))),
                )
        };

        let error_banner = |message: &SharedString| {
            h_flex()
                .gap_2()
                .items_center()
                .text_sm()
                .text_color(t.danger)
                .child(small_icon(Lucide::TriangleAlert, t.danger))
                .child(div().flex_1().min_w_0().child(message.clone()))
        };
        let card = v_flex()
            .w(px(492.))
            .max_w_full()
            .gap_4()
            .p_6()
            .when(compact, |card| card.gap_1p5().p_3())
            .rounded_xl()
            .border_1()
            .border_color(t.border)
            .bg(t.sidebar)
            .shadow_lg()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(brand_mark(24.))
                    .child(
                        div()
                            .flex_1()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("加入房间"),
                    )
                    .child(if compact && let Some(message) = &self.join_error {
                        div().w(px(264.)).child(error_banner(message))
                    } else {
                        div()
                            .text_xs()
                            .text_color(t.muted_foreground)
                            .child("房间不存在时自动创建，首位成员设置密码")
                    })
                    .child(
                        Button::new("join-settings")
                            .ghost()
                            .small()
                            .icon(IconName::Settings)
                            .tooltip("设置")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_settings_tab(super::SettingsTab::General, window, cx)
                            })),
                    ),
            )
            .child(identity)
            .child(field("房间", &self.room_input))
            .child(field("密码", &self.relay_secret))
            .when(!compact, |card| {
                card.children(self.join_error.as_ref().map(error_banner))
            })
            .child(join_row)
            .when(!recent.is_empty(), |d| {
                d.child(v_flex().gap_1p5().child(label("最近的房间")).child(chips))
            })
            .child(div().border_t_1().border_color(t.border).pt_2().child(server));

        // Scrolls when the window is shorter than the card.
        div()
            .id("join-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.join_scroll)
            .child(
                v_flex()
                    .min_h_full()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .p_3()
                    .child(card),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Settings, disconnect_message, set_server};

    #[test]
    fn nickname_validation_matches_the_join_limit() {
        assert_eq!(super::name_error("  "), Some("请填写昵称"));
        let longest = "a".repeat(loopcast_core::quic::MAX_DISPLAY_NAME_BYTES);
        assert_eq!(super::name_error(&format!(" {longest} ")), None);
        assert!(super::name_error(&format!("{longest}名")).is_some());
    }

    #[test]
    fn manual_override_stays_with_its_server() {
        let mut settings = Settings {
            relay_addr: "https://Example.org:7885/".into(),
            relay_cert_sha256: Some("ab".repeat(32)),
            last_relay_room: "周末".into(),
            ..Settings::default()
        };
        set_server(&mut settings, "example.org");
        assert!(settings.relay_cert_sha256.is_some());
        assert_eq!(settings.last_relay_room, "周末");
        set_server(&mut settings, "example.org:8443");
        assert!(settings.relay_cert_sha256.is_none());
        assert!(settings.last_relay_room.is_empty());
        set_server(&mut settings, "example.org:8443");
        assert!(settings.relay_cert_sha256.is_none());
    }

    #[test]
    fn retry_only_preserves_password_for_transport_errors() {
        assert!(super::join_rejected("房间未设置密码"));
        for reason in ["房间密钥不匹配", "不支持的协议版本 3", "房间名或昵称无效", "昵称过长"]
        {
            assert!(super::join_rejected(reason));
        }
        for reason in ["连接中继超时", "无法解析服务器地址", "连接被重置"] {
            assert!(!super::join_rejected(reason));
        }
    }

    #[test]
    fn redacts_transport_details_during_initial_join() {
        assert_eq!(disconnect_message(false, "错误".into()).as_ref(), "错误");
        assert_eq!(
            disconnect_message(true, "房间密钥不匹配".into()).as_ref(),
            "房间密码不正确"
        );
        assert_eq!(
            disconnect_message(false, "房间密钥不匹配".into()).as_ref(),
            "房间密码不正确"
        );
        assert_eq!(
            disconnect_message(true, "不支持的协议版本 3，服务器需要 v4".into()).as_ref(),
            "不支持的协议版本 3，服务器需要 v4"
        );
        assert_eq!(
            disconnect_message(true, "无法解析服务器地址：dns err".into()).as_ref(),
            "无法解析服务器地址"
        );
        assert_eq!(
            disconnect_message(true, "连接中继超时".into()).as_ref(),
            "连接服务器超时"
        );
        assert_eq!(
            disconnect_message(true, "TLS internal details".into()).as_ref(),
            "无法连接服务器"
        );
    }
}
