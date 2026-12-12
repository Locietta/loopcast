//! In-room layout: status banners, sidebar / stage / chat, and the bottom
//! control bar (self panel, voice controls, room actions).

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::badge::Badge;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::room::{Command, Connection, ShareState};
use loopcast_core::settings::VoiceMode;

use super::LoopcastApp;
use super::sidebar::SIDEBAR_W;
use super::widgets::{avatar, speaking_color, with_hotkey};

const BAR_H: f32 = 64.;
/// Narrower than this: icon-only buttons, narrower chat.
const COMPACT_W: f32 = 1000.;
/// Smallest stage before the sidebar collapses to an avatar rail.
const MIN_STAGE_W: f32 = 440.;

fn banner(icon: impl Into<Icon>, text: String, bg: Hsla, fg: Hsla) -> Div {
    h_flex()
        .flex_none()
        .w_full()
        .min_h(px(36.))
        .px_4()
        .py_1()
        .gap_2()
        .items_center()
        .bg(bg)
        .text_color(fg)
        .text_sm()
        .child(icon.into().small().text_color(fg))
        .child(div().flex_1().min_w_0().child(text))
}

impl LoopcastApp {
    pub(super) fn render_room(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let vw = f32::from(window.viewport_size().width);
        let chat_open = self.settings.ui.chat_open;
        let chat_w = if vw < COMPACT_W { 260. } else { 300. };
        let narrow = vw - SIDEBAR_W - if chat_open { chat_w } else { 0. } < MIN_STAGE_W;
        let rail = narrow || self.sidebar_collapsed.unwrap_or(self.focus.is_some());
        v_flex()
            .size_full()
            .children(self.render_banners(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(rail, narrow, cx))
                    .child(self.render_stage(window, cx))
                    .when(chat_open, |d| {
                        d.child(div().w(px(chat_w)).h_full().flex_none().child(self.chat.clone()))
                    }),
            )
            .child(self.render_bottom_bar(vw < COMPACT_W, cx))
    }

    /// Persistent problems: lost connection, no working microphone.
    fn render_banners(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let t = cx.theme().clone();
        let s = self.state.clone();
        let mut out = Vec::new();
        match s.connection {
            Connection::Reconnecting { attempt } => {
                let text = if attempt == 0 {
                    "网络中断，正在重新连接…".to_string()
                } else {
                    format!("正在重新加入房间（第 {attempt} 次）…")
                };
                out.push(banner(Lucide::RefreshCw, text, t.warning, black()).into_any_element());
            }
            Connection::Connected => {
                let has_mic = s.participant(&s.local_identity).is_some_and(|p| p.has_mic);
                let problem = if !s.voice_ok || (!s.input_ok && !s.output_ok) {
                    Some("音频设备启动失败：你听不到别人，别人也听不到你。")
                } else if !s.input_ok {
                    Some("麦克风不可用：其他人听不到你。")
                } else if !s.output_ok {
                    Some("扬声器不可用：你听不到其他人。")
                } else if !has_mic && !s.mic_publishing {
                    // Not while it is being republished (after a reconnect).
                    Some("麦克风未能发布：其他人听不到你。")
                } else {
                    None
                };
                if let Some(text) = problem {
                    out.push(
                        banner(Lucide::TriangleAlert, text.to_string(), t.danger, white())
                            .child(
                                Button::new("banner-settings")
                                    .xsmall()
                                    .label("检查音频设置")
                                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
                            )
                            .into_any_element(),
                    );
                }
            }
            _ => {}
        }
        out
    }

    fn render_self_panel(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let s = self.state.clone();
        let me = s.participant(&s.local_identity).cloned();
        let (status, color) = if s.deafened {
            ("耳机和麦克风已静音", t.danger)
        } else if s.muted {
            ("麦克风已静音", t.danger)
        } else if !s.input_ok || !s.voice_ok {
            ("麦克风不可用", t.warning)
        } else if self.settings.voice.mode == VoiceMode::AlwaysOn {
            ("麦克风常开", speaking_color())
        } else if self.transmitting {
            ("正在说话", speaking_color())
        } else {
            ("语音激活", t.muted_foreground)
        };
        h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .items_center()
            .children(me.as_ref().map(|p| avatar(p, px(28.), cx)))
            .child(
                v_flex()
                    .min_w_0()
                    .max_w(px(180.))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(me.map(|p| p.name).unwrap_or_default()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(color)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(status),
                    ),
            )
            .child(
                Button::new("settings")
                    .ghost()
                    .icon(IconName::Settings)
                    .tooltip("设置")
                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
            )
    }

    fn render_bottom_bar(&mut self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let s = self.state.clone();
        let connected = s.connection == Connection::Connected;
        let hk = self.settings.hotkeys.clone();
        let unread = self.chat.read(cx).unread;
        let chat_open = self.settings.ui.chat_open;

        // The meter shows what others hear: green only while the gate is open.
        let level = if s.muted { 0.0 } else { self.input_level.clamp(0.0, 1.0) };
        let meter_color = if self.transmitting {
            speaking_color()
        } else {
            t.muted_foreground.opacity(0.45)
        };
        let mic_tip = if s.deafened {
            with_hotkey("打开麦克风和耳机", hk.toggle_mute.as_ref())
        } else if s.muted {
            with_hotkey("打开麦克风", hk.toggle_mute.as_ref())
        } else {
            with_hotkey("关闭麦克风", hk.toggle_mute.as_ref())
        };
        let mic = v_flex()
            .items_center()
            .gap_0p5()
            .child(
                Button::new("mic")
                    .when(s.muted, |b| b.danger())
                    .icon(if s.muted {
                        Icon::from(Lucide::MicOff)
                    } else {
                        Icon::from(IconName::Mic)
                    })
                    .tooltip(mic_tip)
                    .on_click(cx.listener(|this, _, _, _| this.client.send(Command::ToggleMute))),
            )
            .child(
                div()
                    .w(px(32.))
                    .h(px(3.))
                    .rounded_full()
                    .bg(t.muted)
                    .child(div().h_full().rounded_full().w(px(32. * level)).bg(meter_color)),
            );
        let deafen = Button::new("deafen")
            .when(s.deafened, |b| b.danger())
            .icon(if s.deafened {
                Lucide::HeadphoneOff
            } else {
                Lucide::Headphones
            })
            .tooltip(if s.deafened {
                with_hotkey("恢复收听", hk.toggle_deafen.as_ref())
            } else {
                with_hotkey("耳机静音（同时关闭麦克风）", hk.toggle_deafen.as_ref())
            })
            .on_click(cx.listener(|this, _, _, _| this.client.send(Command::ToggleDeafen)));

        let share = match &s.share {
            ShareState::Off => Button::new("share")
                .primary()
                .icon(Lucide::ScreenShare)
                .when(!compact, |b| b.label("共享屏幕"))
                .tooltip("共享屏幕或窗口")
                .disabled(!connected)
                .on_click(cx.listener(|this, _, window, cx| this.open_share_picker(window, cx))),
            ShareState::Starting => Button::new("share")
                .when(!compact, |b| b.label("正在开始…"))
                .loading(true)
                .disabled(true),
            ShareState::Live { .. } => Button::new("share")
                .warning()
                .icon(Lucide::ScreenShareOff)
                .when(!compact, |b| b.label("停止共享"))
                .tooltip("停止共享")
                .on_click(cx.listener(|this, _, _, _| this.client.send(Command::StopShare))),
        };

        let copied = self.invite_copied.is_some();
        let invite = Button::new("invite")
            .ghost()
            .icon(if copied {
                Icon::from(Lucide::Check)
            } else {
                Icon::from(Lucide::UserPlus)
            })
            .tooltip(if copied {
                "已复制邀请链接"
            } else {
                "复制邀请链接"
            })
            .on_click(cx.listener(|this, _, window, cx| this.copy_invite(window, cx)));

        let chat_button = Button::new("chat")
            .ghost()
            .selected(chat_open)
            .icon(Lucide::MessageSquare)
            .tooltip(if chat_open { "隐藏聊天" } else { "显示聊天" })
            .on_click(cx.listener(move |this, _, window, cx| this.set_chat_open(!chat_open, window, cx)));
        let chat_button: AnyElement = if unread > 0 && !chat_open {
            Badge::new().count(unread).child(chat_button).into_any_element()
        } else {
            chat_button.into_any_element()
        };

        let leave = Button::new("leave")
            .danger()
            .icon(Lucide::PhoneOff)
            .when(!compact, |b| b.label("离开"))
            .tooltip("离开房间")
            .on_click(cx.listener(|this, _, window, cx| this.request_leave(window, cx)));

        h_flex()
            .h(px(BAR_H))
            .flex_none()
            .px_3()
            .gap_3()
            .items_center()
            .bg(t.sidebar)
            .border_t_1()
            .border_color(t.border)
            .child(self.render_self_panel(cx))
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .items_center()
                    .child(mic)
                    .child(deafen)
                    .child(div().w(px(1.)).h(px(22.)).mx_1().bg(t.border))
                    .child(share),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .justify_end()
                    .child(invite)
                    .child(chat_button)
                    .child(div().w(px(1.)).h(px(22.)).mx_1().bg(t.border))
                    .child(leave),
            )
    }
}
