//! Self-drawn dark title bar (the window uses `appears_transparent`).
//!
//! Windows-specific behaviour comes from gpui's `WM_NCHITTEST` handling:
//! the `Drag` area reports `HTCAPTION` (drag, double-click maximize, Aero
//! snap, system menu on right-click) and the caption buttons report
//! `HTMINBUTTON`/`HTMAXBUTTON`/`HTCLOSE`, so Windows 11 snap layouts appear
//! on the maximize button and close goes through `WM_CLOSE` (our
//! close-to-tray handler). The top ~8 px stay a resize border while restored.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{ActiveTheme, Icon, IconName, Sizable, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::room::{Connection, ShareState};

use super::LoopcastApp;
use super::widgets::{brand_mark, network_color, signal_bars};

/// Same as gpui-component's `TITLE_BAR_HEIGHT`, which notifications and
/// dialogs already keep clear of.
pub const TITLE_BAR_H: Pixels = gpui_kit::component::TITLE_BAR_HEIGHT;
/// Windows 11 caption button width.
const CAPTION_W: f32 = 46.;
const CLOSE_HOVER: u32 = 0xc42b1c;

#[derive(Clone, Copy)]
enum Caption {
    Min,
    Max,
    Close,
}

fn caption_button(kind: Caption, maximized: bool, cx: &App) -> Stateful<Div> {
    let t = cx.theme();
    let (id, icon, area) = match kind {
        Caption::Min => ("caption-min", IconName::WindowMinimize, WindowControlArea::Min),
        Caption::Max if maximized => ("caption-max", IconName::WindowRestore, WindowControlArea::Max),
        Caption::Max => ("caption-max", IconName::WindowMaximize, WindowControlArea::Max),
        Caption::Close => ("caption-close", IconName::WindowClose, WindowControlArea::Close),
    };
    let (hover_bg, hover_fg, active_bg) = match kind {
        Caption::Close => (rgb(CLOSE_HOVER).into(), white(), rgba(0xc42b1ccc).into()),
        _ => (hsla(0., 0., 1., 0.08), t.foreground, hsla(0., 0., 1., 0.05)),
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .w(px(CAPTION_W))
        .h_full()
        .items_center()
        .justify_center()
        .text_color(t.muted_foreground)
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .active(move |s| s.bg(active_bg))
        // Clicks are handled by the OS (non-client hit test), not by gpui.
        .window_control_area(area)
        .child(Icon::new(icon).small())
}

impl LoopcastApp {
    pub(super) fn render_title_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let s = self.state.clone();
        let in_room = matches!(s.connection, Connection::Connected | Connection::Reconnecting { .. });
        let maximized = window.is_maximized();

        let status = in_room.then(|| match s.connection {
            Connection::Reconnecting { .. } => h_flex()
                .flex_none()
                .gap_1p5()
                .items_center()
                .text_xs()
                .text_color(t.warning)
                .child(div().size(px(7.)).rounded_full().bg(t.warning))
                .child("正在重新连接…")
                .into_any_element(),
            _ => match s.network {
                Some(net) => {
                    let color = network_color(net.signal_level(), cx);
                    let tip = SharedString::from(super::widgets::network_summary(net));
                    let label = if net.loss_ppm >= 1_000 {
                        format!("{} ms · 丢包 {:.1}%", net.rtt_ms, net.loss_ppm as f64 / 10_000.0)
                    } else {
                        format!("{} ms", net.rtt_ms)
                    };
                    div()
                        .id("title-bar-network")
                        .flex_none()
                        .tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                        })
                        .child(
                            h_flex()
                                .flex_none()
                                .gap_1p5()
                                .items_center()
                                .text_xs()
                                .text_color(color)
                                .child(signal_bars(net, false, cx))
                                .child(label),
                        )
                        .into_any_element()
                }
                None => h_flex()
                    .flex_none()
                    .gap_1p5()
                    .items_center()
                    .text_xs()
                    .text_color(t.success)
                    .child(div().size(px(7.)).rounded_full().bg(t.success))
                    .child("已连接")
                    .into_any_element(),
            },
        });

        let ready = self
            .updates
            .as_ref()
            .and_then(|updates| match &*updates.status.borrow() {
                crate::update::Status::Ready(version, _) if !self.is_joining() && !in_room => Some(version.to_string()),
                _ => None,
            });

        h_flex()
            .id("title-bar")
            .flex_none()
            .w_full()
            .h(TITLE_BAR_H)
            .bg(t.title_bar)
            .border_b_1()
            .border_color(t.title_bar_border)
            .child(
                // Everything here is display-only: the whole strip drags the
                // window. Interactive children would need `.occlude()`.
                h_flex()
                    .id("title-drag")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl_3()
                    .pr_2()
                    .gap_2()
                    .items_center()
                    .overflow_hidden()
                    .window_control_area(WindowControlArea::Drag)
                    .child(brand_mark(16.))
                    .child(
                        div()
                            .flex_none()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.foreground)
                            .child("loopcast"),
                    )
                    .when(in_room, |d| {
                        d.child(div().flex_none().text_sm().text_color(t.muted_foreground).child("/"))
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .gap_1p5()
                                    .items_center()
                                    .child(div().text_xs().flex_none().text_color(t.muted_foreground).child(
                                        match s.protected {
                                            Some(true) => "有密码",
                                            Some(false) => "无密码",
                                            None => "密码状态未知",
                                        },
                                    ))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .text_sm()
                                            .text_color(t.foreground)
                                            .child(s.room.clone()),
                                    ),
                            )
                            .children(status)
                    }),
            )
            .when(matches!(s.share, ShareState::Starting), |bar| {
                bar.child(div().text_xs().text_color(t.muted_foreground).child("正在准备共享…"))
            })
            .when(matches!(s.share, ShareState::Live { .. }), |bar| {
                bar.child(self.share_status(window.viewport_size().width, cx))
            })
            .when_some(
                {
                    let count = s.participants.iter().filter(|p| p.streaming && !p.is_local).count();
                    (count > 1).then_some(count)
                },
                |bar, count| bar.child(self.stream_switcher(count, cx)),
            )
            .when_some(ready, |bar, version| {
                bar.child(
                    Button::new("restart-update")
                        .small()
                        .ghost()
                        .label(format!("重启更新至 {version}"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if !this.is_joining()
                                && this.client.state().connection == Connection::Idle
                                && let Some(updates) = &this.updates
                                && matches!(*updates.status.borrow(), crate::update::Status::Ready(..))
                            {
                                updates.restart_on_exit();
                                this.quit(cx);
                            }
                        })),
                )
            })
            .child(caption_button(Caption::Min, maximized, cx))
            .child(caption_button(Caption::Max, maximized, cx))
            .child(caption_button(Caption::Close, maximized, cx))
    }
}
