//! In-room layout: status banners, sidebar / stage / chat, and the bottom
//! control bar (self panel, voice controls, room actions).

use crate::presets::{FRAME_RATES, PRESETS, RESOLUTIONS, bitrate_cap, preset_for, preset_index};
use crate::settings_view::SettingsTab;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::badge::Badge;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::audio::AudioTarget;
use loopcast_core::room::{Command, Connection, RoomState, ShareState};
use loopcast_core::settings::VoiceMode;

use super::LoopcastApp;
use super::sidebar::SIDEBAR_W;
use super::widgets::{live_badge, network_quality_label, signal_bars, speaking_color, with_hotkey};

const BAR_H: f32 = 64.;
/// Narrower than this: icon-only buttons, narrower chat.
const COMPACT_W: f32 = 1000.;
/// Smallest stage before the sidebar collapses to an avatar rail.
const MIN_STAGE_W: f32 = 440.;

pub(super) fn viewer_label(state: &RoomState) -> String {
    let count = state.watchers;
    if count == 0 {
        "暂无观众".to_owned()
    } else {
        format!("{count} 人观看")
    }
}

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
            Connection::Reconnecting { .. } if !self.stage_reconnecting() => {
                out.push(
                    banner(Lucide::RefreshCw, "网络中断，正在重新连接…".into(), t.warning, black()).into_any_element(),
                );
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
                    Some("语音发送失败，其他人听不到你。")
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
        } else if s.mic_muted {
            ("麦克风已静音", t.danger)
        } else if !s.input_ok || !s.voice_ok {
            ("麦克风不可用", t.warning)
        } else if self.settings.audio.mode == VoiceMode::AlwaysOn {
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
            .child(
                h_flex()
                    .id("edit-profile")
                    .group("self-edit")
                    .rounded_lg()
                    .hover(|d| d.bg(t.secondary))
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .cursor_pointer()
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new("修改头像和昵称").build(window, cx)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_profile(window, cx);
                    }))
                    .children(me.as_ref().map(|p| {
                        div()
                            .relative()
                            .flex_none()
                            .child(self.avatar(p, px(28.), cx))
                            .child(super::widgets::edit_overlay("self-edit".into(), cx))
                    }))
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

    pub(super) fn share_audio_labels(&self) -> (&'static str, &'static str) {
        let enabled = self.state.participant(&self.state.local_identity).map_or_else(
            || matches!(&self.state.share, ShareState::Live { stats, .. } if stats.audio),
            |p| p.stream_audio,
        );
        match (enabled, self.share_audio_target) {
            (false, _) => ("仅画面", "未共享"),
            (true, Some(AudioTarget::IncludeTree(_))) => ("应用声音", "仅所选应用"),
            (true, Some(AudioTarget::ExcludeTree(_))) => ("系统声音", "系统声音（排除 loopcast）"),
            (true, None) => ("设备声音已开", "已开启"),
        }
    }

    pub(super) fn stream_switcher(&self, count: usize, cx: &mut Context<Self>) -> Popover {
        let app = cx.entity().downgrade();
        Popover::new("stream-switcher")
            .trigger(
                Button::new("streams")
                    .small()
                    .ghost()
                    .label(format!("直播 {count}"))
                    .icon(Lucide::ChevronDown)
                    .tooltip("切换直播与收听方式"),
            )
            .content(move |_, _, cx| {
                let Some(entity) = app.upgrade() else { return div() };
                let this = entity.read(cx);
                let focused = this.settings.ui.focus_audio;
                let mut rows = v_flex().gap_1();
                for p in this.state.participants.iter().filter(|p| p.streaming && !p.is_local) {
                    let id = p.identity.clone();
                    let target = app.clone();
                    let status = if this.popouts.contains_key(&id) {
                        "移回主窗口"
                    } else if this.focus.as_ref() == Some(&id) {
                        "当前"
                    } else if p.watched {
                        "切换"
                    } else {
                        "观看"
                    };
                    let audio = if !p.stream_audio {
                        "仅画面"
                    } else if !p.watched {
                        "有声音"
                    } else if this.state.deafened || p.stream_gain(this.audio_focus()) == 0. {
                        "已静音"
                    } else {
                        "收听中"
                    };
                    rows = rows.child(
                        Button::new(SharedString::from(format!("select-stream-{id}")))
                            .ghost()
                            .small()
                            .w_full()
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .child(p.name.clone()),
                                    )
                                    .child(div().flex_none().text_xs().child(format!("{audio} · {status}"))),
                            )
                            .on_click(cx.listener(move |popover, _, window, cx| {
                                popover.dismiss(window, cx);
                                let _ = target.update(cx, |this, cx| this.select_stream(&id, cx));
                            })),
                    );
                }
                let target = app.clone();
                div().child(
                    v_flex()
                        .w(px(264.))
                        .gap_2()
                        .child(div().id("streams-list").max_h(px(246.)).overflow_y_scroll().child(rows))
                        .child(
                            Button::new("focus-audio")
                                .small()
                                .selected(focused)
                                .label(if focused {
                                    "只听当前直播 · 已开启"
                                } else {
                                    "只听当前直播 · 已关闭"
                                })
                                .tooltip("聚焦时静音其他直播，返回网格后恢复。语音聊天不受影响")
                                .on_click(move |_, _, cx| {
                                    let _ = target.update(cx, |this, cx| {
                                        this.settings.ui.focus_audio = !this.settings.ui.focus_audio;
                                        this.sync_audio_focus();
                                        this.save_settings(cx);
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
    }

    pub(super) fn apply_share_quality(&self) {
        let Some(share_id) = self.state.live_share_id else {
            return;
        };
        let index = preset_index(&self.settings.share.preset);
        let max = bitrate_cap(&PRESETS[index], self.settings.share.bitrate_mbps);
        self.client.send(Command::SetShareQuality {
            share_id,
            profile: loopcast_core::video::Profile::ALL[index],
            max_bitrate_bps: (max * 1_000_000.) as u32,
        });
    }

    fn select_share_quality(&mut self, resolution: Option<usize>, fps: Option<usize>, cx: &mut Context<Self>) {
        let index = preset_index(&self.settings.share.preset);
        let preset = preset_for(
            resolution.unwrap_or(index / FRAME_RATES.len()),
            fps.unwrap_or(index % FRAME_RATES.len()),
        );
        self.settings.share.preset = preset.key.to_owned();
        self.apply_share_quality();
        self.save_settings(cx);
        cx.notify();
    }

    pub(super) fn share_status(&self, width: Pixels, cx: &mut Context<Self>) -> Popover {
        let app = cx.entity().downgrade();
        let source = self.share_source.as_deref().unwrap_or("共享画面");
        let (audio, _) = self.share_audio_labels();
        let viewers = viewer_label(&self.state);
        let show_quality = width >= px(1000.);
        let source_width = (width - px(if show_quality { 720. } else { 670. })).clamp(px(90.), px(260.));
        Popover::new("share-status")
            .trigger(
                Button::new("share-status-toggle")
                    .ghost()
                    .small()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .child(live_badge(cx))
                            .child(
                                div()
                                    .max_w(source_width)
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(source.to_owned()),
                            )
                            .child(div().flex_none().child(viewers))
                            .child(div().flex_none().text_color(cx.theme().muted_foreground).child(audio))
                            .when(show_quality, |d| d.child("画质"))
                            .child(Icon::new(Lucide::ChevronDown).xsmall()),
                    )
                    .tooltip(format!("{source} · 调整画质和查看直播详情")),
            )
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                if !open {
                    this.share_details = false;
                    cx.notify();
                }
            }))
            .content(move |_, _, cx| {
                let Some(app) = app.upgrade() else {
                    return div();
                };
                let this = app.read(cx);
                let state = &this.state;
                let ShareState::Live { info, stats } = &state.share else {
                    return div().child("直播已结束");
                };
                let details = this.share_details;
                let (w, h) = super::stage::live_resolution(info.width, info.height, stats.width, stats.height);
                let target = if stats.target_fps > 0 {
                    stats.target_fps
                } else {
                    info.fps
                };
                let (_, audio) = this.share_audio_labels();
                let t = cx.theme().clone();
                let row = |label: &'static str, value: String| {
                    h_flex()
                        .gap_3()
                        .items_start()
                        .justify_between()
                        .child(div().flex_none().text_color(t.muted_foreground).child(label))
                        .child(div().min_w_0().child(value))
                };
                let toggle = app.downgrade();
                let settings = app.downgrade();
                let switch = app.downgrade();
                let resolution = app.downgrade();
                let fps = app.downgrade();
                let index = preset_index(&this.settings.share.preset);
                let body = v_flex()
                    .w(px(344.))
                    .gap_2()
                    .text_sm()
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_between()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child("直播状态"))
                            .child(viewer_label(state)),
                    )
                    .when_some(this.share_source.clone(), |d, title| {
                        d.child(
                            div()
                                .text_sm()
                                .text_color(t.muted_foreground)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(title),
                        )
                    })
                    .when(!state.viewer_names.is_empty(), |d| {
                        d.child(
                            div()
                                .id("viewer-list")
                                .max_h(px(64.))
                                .overflow_y_scroll()
                                .child(row("正在观看", state.viewer_names.join("、"))),
                        )
                    })
                    .child(row("设备声音", audio.to_owned()))
                    .child(row("当前目标", format!("{w}×{h} · {target} FPS")))
                    .child(
                        TabBar::new("live-resolution")
                            .segmented()
                            .selected_index(index / FRAME_RATES.len())
                            .children(
                                RESOLUTIONS
                                    .into_iter()
                                    .map(|label| Tab::new().aria_label(label).child(label)),
                            )
                            .on_click(move |ix: &usize, _, cx| {
                                let _ =
                                    resolution.update(cx, |this, cx| this.select_share_quality(Some(*ix), None, cx));
                            }),
                    )
                    .child(
                        TabBar::new("live-fps")
                            .segmented()
                            .selected_index(index % FRAME_RATES.len())
                            .children(FRAME_RATES.into_iter().map(|rate| {
                                let label = format!("{rate} FPS");
                                Tab::new().aria_label(label.clone()).child(label)
                            }))
                            .on_click(move |ix: &usize, _, cx| {
                                let _ = fps.update(cx, |this, cx| this.select_share_quality(None, Some(*ix), cx));
                            }),
                    )
                    .child(
                        Button::new("switch-share")
                            .small()
                            .label("切换共享内容")
                            .tooltip("确认后结束当前共享，观众需重新点击观看")
                            .on_click(cx.listener(move |popover, _, window, cx| {
                                popover.dismiss(window, cx);
                                let _ = switch.update(cx, |this, cx| this.open_share_picker(window, cx));
                            })),
                    )
                    .when(state.degraded, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .rounded_md()
                                .px_2()
                                .py_1()
                                .bg(t.warning.opacity(0.12))
                                .text_color(t.warning)
                                .child("已自动降低画质"),
                        )
                    })
                    .when(state.watchers == 0, |d| {
                        d.child(row("发送状态", "等待观众，已暂停编码".into()))
                    })
                    .when_some(state.network, |d, net| {
                        let label = network_quality_label(net.signal_level());
                        let detail = if details {
                            format!(
                                "{label} · {} ms · 丢包 {:.1}%",
                                net.rtt_ms,
                                net.loss_ppm as f64 / 10_000.0
                            )
                        } else {
                            label.to_owned()
                        };
                        d.child(
                            h_flex()
                                .gap_3()
                                .items_center()
                                .justify_between()
                                .child(div().flex_none().text_color(t.muted_foreground).child("当前网络"))
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .gap_1p5()
                                        .items_center()
                                        .child(signal_bars(net, false, cx))
                                        .child(detail),
                                ),
                        )
                    })
                    .child(
                        Button::new("encoding-details")
                            .ghost()
                            .small()
                            .icon(if details {
                                Lucide::ChevronDown
                            } else {
                                Lucide::ChevronRight
                            })
                            .label("网络与编码详情")
                            .on_click(move |_, _, cx| {
                                let _ = toggle.update(cx, |this, cx| {
                                    this.share_details = !this.share_details;
                                    cx.notify();
                                });
                            }),
                    )
                    .when(details, |d| {
                        d.child(row(
                            "初始画质",
                            format!("{}×{} · {} FPS", info.width, info.height, info.fps),
                        ))
                        .child(row(
                            "实际发送",
                            format!("{:.1} FPS · {:.1} Mbps", stats.fps, stats.video_kbps / 1000.),
                        ))
                        .child(row(
                            "视频编码",
                            stats.codec.map_or_else(
                                || "等待编码数据".to_owned(),
                                |codec| format!("{} · 硬件编码", codec.name()),
                            ),
                        ))
                        .child(row("GPU", info.gpu.clone()))
                        .child(row("编码器", info.encoder.clone()))
                    })
                    .child(
                        Button::new("next-share-settings")
                            .small()
                            .icon(IconName::Settings)
                            .label("直播设置")
                            .on_click(cx.listener(move |popover, _, window, cx| {
                                popover.dismiss(window, cx);
                                let _ = settings
                                    .update(cx, |this, cx| this.open_settings_tab(SettingsTab::Share, window, cx));
                            })),
                    );
                div().child(
                    div()
                        .id("share-status-scroll")
                        .max_h(px(410.))
                        .overflow_y_scroll()
                        .child(body),
                )
            })
    }

    fn render_bottom_bar(&mut self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let s = self.state.clone();
        let connected = s.connection == Connection::Connected;
        let hk = self.settings.hotkeys.clone();
        let unread = self.chat.read(cx).unread;
        let chat_open = self.settings.ui.chat_open;

        // The meter shows what others hear: green only while the gate is open.
        let level = if s.mic_muted {
            0.0
        } else {
            self.input_level.clamp(0.0, 1.0)
        };
        let meter_color = if self.transmitting {
            speaking_color()
        } else {
            t.muted_foreground.opacity(0.45)
        };
        let mic_tip = if s.deafened {
            with_hotkey("打开麦克风和耳机", hk.toggle_mute.as_ref())
        } else if s.mic_muted {
            with_hotkey("打开麦克风", hk.toggle_mute.as_ref())
        } else {
            with_hotkey("关闭麦克风", hk.toggle_mute.as_ref())
        };
        let mic = v_flex()
            .items_center()
            .gap_0p5()
            .child(
                Button::new("mic")
                    .when(s.mic_muted, |b| b.danger())
                    .icon(if s.mic_muted {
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
                .when(!compact, |b| b.label("正在准备…"))
                .loading(true)
                .disabled(true),
            ShareState::Live { .. } => Button::new("share")
                .warning()
                .icon(Lucide::ScreenShareOff)
                .label("停止共享")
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

        let failed = !chat_open && self.chat.read(cx).has_failed();
        let chat_button = Button::new("chat")
            .ghost()
            .selected(chat_open)
            .when(failed, |b| b.danger())
            .icon(Lucide::MessageSquare)
            .when(failed, |b| b.label("!"))
            .tooltip(if failed {
                "有消息发送失败，打开聊天重试"
            } else if chat_open {
                "隐藏聊天"
            } else {
                "显示聊天"
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.set_chat_open(!chat_open, window, cx);
                if failed {
                    this.chat.update(cx, |c, cx| c.jump_to_latest(cx));
                }
            }));
        let chat_button: AnyElement = if unread > 0 && !chat_open {
            Badge::new().count(unread).child(chat_button).into_any_element()
        } else {
            chat_button.into_any_element()
        };

        let leave = Button::new("leave")
            .danger()
            .icon(Lucide::PhoneOff)
            .label("离开")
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
