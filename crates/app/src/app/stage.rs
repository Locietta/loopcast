//! The stage: one tile per person (a streaming person's tile *is* their
//! stream), laid out as large 16:9 tiles that fill the available space, or
//! one focused stream with the member rail for switching.

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{ActiveTheme, Icon, IconName, Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::room::{Command, Connection, ParticipantInfo, RoomState, ShareState};

use super::LoopcastApp;
use super::widgets::{live_badge, signal_indicator, small_icon, speaking_color, status_icons};

#[derive(Clone, Copy, PartialEq)]
enum TileMode {
    Grid,
    Focus,
    Fullscreen,
}

const GAP: f32 = 12.;
const PAD: f32 = 12.;
/// Below this the grid scrolls instead of shrinking further.
const MIN_TILE_W: f32 = 176.;

/// Columns and tile size (w, h) that make `n` 16:9 tiles as large as possible
/// in a `w`×`h` area with `gap` between tiles.
pub fn grid_layout(n: usize, w: f32, h: f32, gap: f32) -> (usize, f32, f32) {
    let n = n.max(1);
    let mut best = (1, 0.0_f32);
    for cols in 1..=n {
        let rows = n.div_ceil(cols);
        let cell_w = (w - gap * (cols - 1) as f32) / cols as f32;
        let cell_h = (h - gap * (rows - 1) as f32) / rows as f32;
        let tile_w = cell_w.min(cell_h * 16.0 / 9.0).floor();
        if tile_w > best.1 {
            best = (cols, tile_w);
        }
    }
    let (cols, tile_w) = best;
    (cols, tile_w.max(0.0), (tile_w * 9.0 / 16.0).floor().max(0.0))
}

/// Prefer live encoded dimensions reported in `ShareStats` (reflecting dynamic
/// quality scaling), falling back to initial `ShareInfo` dimensions before the
/// first stats report arrives.
pub(super) fn live_resolution(info_w: u32, info_h: u32, stats_w: u32, stats_h: u32) -> (u32, u32) {
    if stats_w > 0 && stats_h > 0 {
        (stats_w, stats_h)
    } else {
        (info_w, info_h)
    }
}

/// Formats the persistent stats badge for the local broadcaster's inline tile.
pub(super) fn local_stats_label(state: &RoomState) -> Option<String> {
    let ShareState::Live { info, stats } = &state.share else {
        return None;
    };
    let (w, h) = live_resolution(info.width, info.height, stats.width, stats.height);
    let mut text = if state.watchers > 0 {
        format!("{w}×{h} · {:.0} FPS · {:.1} Mbps", stats.fps, stats.video_kbps / 1000.0)
    } else {
        format!("{w}×{h} · 暂无观众")
    };
    if let Some(net) = state.network {
        text.push_str(&format!(" · {} ms", net.rtt_ms));
    }
    Some(text)
}

impl LoopcastApp {
    /// Stage tiles in display order: streams first, then everyone else.
    fn stage_tiles(&self) -> Vec<ParticipantInfo> {
        let (mut streams, mut people): (Vec<_>, Vec<_>) = self
            .state
            .participants
            .iter()
            .cloned()
            .partition(|p| self.is_stream_tile(&p.identity));
        streams.append(&mut people);
        streams
    }

    pub(super) fn stage_reconnecting(&self) -> bool {
        matches!(self.state.connection, Connection::Reconnecting { attempt } if attempt > 0 || self.state.participants.is_empty())
    }

    pub(super) fn render_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let s = self.state.clone();

        // Measure the stage; a change re-renders with the new tile size.
        let cell = self.stage_size.clone();
        let measure = canvas(
            move |bounds, window, _| {
                if cell.get() != Some(bounds.size) {
                    cell.set(Some(bounds.size));
                    window.on_next_frame(|window, _| window.refresh());
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();

        let content = if self.stage_reconnecting() {
            self.render_reconnecting(cx).into_any_element()
        } else if s.participants.len() <= 1 && s.share.is_off() {
            self.render_alone(cx).into_any_element()
        } else {
            let tiles = self.stage_tiles();
            if let Some(p) = tiles.iter().find(|p| Some(&p.identity) == self.focus.as_ref()) {
                let mode = if window.is_fullscreen() {
                    TileMode::Fullscreen
                } else {
                    TileMode::Focus
                };
                self.tile(p, 1000., mode, cx).size_full().into_any_element()
            } else {
                self.render_grid(&tiles, window, cx).into_any_element()
            }
        };
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(t.background)
            .child(measure)
            .child(content)
    }

    fn stage_area(&self, window: &Window) -> (f32, f32) {
        let size = self.stage_size.get().unwrap_or_else(|| {
            // First frame: a rough estimate from the window size.
            let v = window.viewport_size();
            size(v.width - px(560.), v.height - px(110.))
        });
        (
            (f32::from(size.width) - 2. * PAD).max(1.),
            (f32::from(size.height) - 2. * PAD).max(1.),
        )
    }

    fn render_grid(
        &mut self,
        tiles: &[ParticipantInfo],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (w, h) = self.stage_area(window);
        let (cols, tw, th) = grid_layout(tiles.len(), w, h, GAP);
        let (tw, th) = if tw < MIN_TILE_W {
            (MIN_TILE_W, (MIN_TILE_W * 9. / 16.).floor())
        } else {
            (tw, th)
        };
        let cols = if tw <= MIN_TILE_W {
            (((w + GAP) / (tw + GAP)).floor() as usize).max(1)
        } else {
            cols
        };
        let mut rows = v_flex().gap(px(GAP)).items_center();
        for chunk in tiles.chunks(cols) {
            let mut row = h_flex().gap(px(GAP)).justify_center();
            for p in chunk {
                row = row.child(self.tile(p, th, TileMode::Grid, cx).w(px(tw)).h(px(th)).flex_none());
            }
            rows = rows.child(row);
        }
        div().id("grid").size_full().overflow_y_scroll().child(
            v_flex()
                .min_h_full()
                .w_full()
                .p(px(PAD))
                .justify_center()
                .items_center()
                .child(rows),
        )
    }

    fn member_avatar(&self, p: &ParticipantInfo, size: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let face = self.avatar(p, size, cx);
        if !p.is_local {
            return face.into_any_element();
        }
        div()
            .id("my-stage-avatar")
            .relative()
            .group("stage-edit")
            .cursor_pointer()
            .child(face)
            .child(super::widgets::edit_overlay("stage-edit".into(), cx))
            .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new("修改头像和昵称").build(window, cx))
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_profile(window, cx);
            }))
            .into_any_element()
    }

    /// Tile for `p` (its stream if streaming), `h` px tall.
    fn tile(&self, p: &ParticipantInfo, h: f32, mode: TileMode, cx: &mut Context<Self>) -> Stateful<Div> {
        let focused = mode != TileMode::Grid;
        let t = cx.theme().clone();
        let id = SharedString::from(format!("tile-{}", p.identity));
        let frame = div()
            .id(id)
            .relative()
            .when(!focused, |d| d.rounded_lg())
            .overflow_hidden();
        let name = if p.is_local {
            format!("{}（我）", p.name)
        } else {
            p.name.clone()
        };
        if self.is_stream_tile(&p.identity) {
            return self.stream_tile(frame, p, name, h, mode, cx);
        }
        let avatar_size = (h * 0.32).clamp(28., 120.);
        let mut el = frame
            .bg(t.secondary)
            .child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .pb(px(if h < 130. { 18. } else { 0. }))
                    .child(self.member_avatar(p, px(avatar_size), cx)),
            )
            .child(self.caption(p, name, h, mode, cx));
        if p.speaking && !focused {
            el = el.child(Self::speaking_ring(h));
        }
        el
    }

    fn speaking_ring(h: f32) -> Div {
        div()
            .absolute()
            .inset_0()
            .rounded_lg()
            .border(px(if h < 130. { 2. } else { 3. }))
            .border_color(speaking_color())
    }

    /// Name, live badge, audio icon, and member signal bars.
    fn caption(&self, p: &ParticipantInfo, name: String, h: f32, mode: TileMode, cx: &App) -> Div {
        let stream = self.is_stream_tile(&p.identity);
        // The title bar already shows local sharing details outside fullscreen.
        let preview = stream && p.is_local && mode != TileMode::Fullscreen;
        let compact = h < 130.;
        h_flex()
            .absolute()
            .bottom(px(if compact { 4. } else { 8. }))
            .left(px(if compact { 4. } else { 8. }))
            .max_w(relative(0.9))
            .gap_1p5()
            .px_2()
            .py_0p5()
            .items_center()
            .rounded_md()
            .bg(hsla(0., 0., 0., 0.6))
            .text_color(white())
            .when(compact, |d| d.text_xs())
            .when(!compact, |d| d.text_sm())
            .when(stream && !compact && !preview, |d| d.child(live_badge(cx)))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(if preview { "我的预览".to_owned() } else { name }),
            )
            .when(stream && p.is_local && !preview, |d| {
                d.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .child(super::controls::viewer_label(&self.state)),
                )
                .when(!compact, |d| {
                    d.child(div().flex_none().text_xs().child(self.share_audio_labels().0))
                })
            })
            .when(stream && p.is_local && self.state.degraded, |d| {
                d.child(div().flex_none().text_xs().opacity(0.85).child("已降画质"))
            })
            .when(stream && p.stream_audio && p.watched, |d| {
                d.child(
                    small_icon(
                        if self.state.deafened || p.stream_gain(self.audio_focus()) == 0. {
                            Lucide::VolumeX
                        } else {
                            Lucide::Volume2
                        },
                        white(),
                    )
                    .xsmall(),
                )
            })
            .child(status_icons(p, false, cx))
            .when_some(p.network, |d, net| {
                d.child(signal_indicator(
                    SharedString::from(format!("tile-sig-{}", p.identity)),
                    net,
                    true,
                    cx,
                ))
            })
    }

    fn stream_controls_bar(
        &self,
        p: &ParticipantInfo,
        compact: bool,
        mode: TileMode,
        popped: bool,
        has_video: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let focused = mode != TileMode::Grid;
        let full = mode == TileMode::Fullscreen;
        let identity = p.identity.clone();
        let stats_on = self.stream_stats.contains(&identity);
        let action = |name: &str, icon: Icon, tip: SharedString| {
            Button::new(SharedString::from(format!("{name}-{identity}")))
                .ghost()
                .when(compact, |b| b.xsmall())
                .when(!compact, |b| b.small())
                .icon(icon)
                .tooltip(tip)
        };
        let mut actions = h_flex()
            .id(SharedString::from(format!("stream-controls-{identity}")))
            .absolute()
            .top(px(if compact { 4. } else { 8. }))
            .right(px(if compact { 4. } else { 8. }))
            .gap_1()
            .p_1()
            .rounded_lg()
            .bg(rgba(0x16181ee0))
            .text_color(white())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener({
                let id = identity.clone();
                move |this, over, _, cx| {
                    let changed = if *over {
                        let changed = this.over_stream_controls.as_deref() != Some(id.as_str());
                        if changed {
                            this.over_stream_controls = Some(id.clone());
                        }
                        if focused {
                            this.reveal_video_controls(cx);
                        }
                        changed
                    } else if this.over_stream_controls.as_deref() == Some(id.as_str()) {
                        this.over_stream_controls = None;
                        true
                    } else {
                        false
                    };
                    if changed && this.hovered_stream.as_deref() != Some(id.as_str()) {
                        cx.notify();
                    }
                }
            }));
        if !p.is_local {
            if p.watched
                && p.stream_audio
                && let Some(s) = self.sliders.get(&identity)
            {
                let control = s.stream.clone();
                let muted = p.volume.stream == 0.;
                actions = actions.child(
                    action(
                        "mute-stream",
                        Icon::new(if muted { Lucide::VolumeX } else { Lucide::Volume2 }),
                        if muted {
                            "取消此直播静音"
                        } else {
                            "静音此直播"
                        }
                        .into(),
                    )
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        control.toggle_mute(window, cx);
                    }),
                );
            }
            let trigger = action(
                "volume",
                Icon::new(Lucide::SlidersHorizontal),
                "调整语音和直播音量".into(),
            );
            actions = actions.child(self.participant_popover(p, trigger, "stage", cx));
        }
        if has_video && !popped {
            let id = identity.clone();
            let tip = format!(
                "{}{}",
                if stats_on { "隐藏" } else { "显示" },
                if p.is_local { "预览统计" } else { "播放统计" }
            );
            actions = actions.child(
                action("stats", Icon::new(Lucide::ChartNoAxesColumn), tip.into())
                    .selected(stats_on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_stream_stats(&id, cx);
                    })),
            );
        }
        if has_video && !popped && !full {
            let id = identity.clone();
            actions = actions.child(
                action("popout", Icon::new(Lucide::PictureInPicture2), "在新窗口中打开".into()).on_click(cx.listener(
                    move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.pop_out_stream(&id, cx);
                    },
                )),
            );
        }
        if focused && !full {
            actions = actions.child(
                action("grid", Icon::new(Lucide::LayoutGrid), "返回网格（Esc）".into()).on_click(cx.listener(
                    |this, _, _, cx| {
                        cx.stop_propagation();
                        this.set_focus(None, cx);
                    },
                )),
            );
        }
        if has_video && !popped {
            let id = identity.clone();
            let (icon, tip) = if full {
                (Lucide::Minimize2, "退出全屏（Esc）")
            } else {
                (Lucide::Maximize2, "全屏（双击 / F / F11）")
            };
            actions = actions.child(action("fullscreen", Icon::new(icon), tip.into()).on_click(cx.listener(
                move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.toggle_video_fullscreen(&id, window, cx);
                },
            )));
        }
        if !p.is_local {
            let id = identity.clone();
            actions = actions.child(
                action("unwatch", Icon::new(IconName::Close), "停止观看".into()).on_click(cx.listener(
                    move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.unwatch(&id, cx);
                    },
                )),
            );
        }
        actions
    }

    fn stream_tile(
        &self,
        frame: Stateful<Div>,
        p: &ParticipantInfo,
        name: String,
        h: f32,
        mode: TileMode,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let t = cx.theme().clone();
        let identity = p.identity.clone();
        let compact = h < 130.;
        let popped = self.popouts.contains_key(&identity);
        let focused = mode != TileMode::Grid;
        let centered = || v_flex().size_full().items_center().justify_center().gap_2();

        // Not watching yet: the whole tile is the "watch" button.
        if !p.is_local && !p.watched {
            let id = identity.clone();
            let mut el = frame
                .bg(t.secondary)
                .border_1()
                .border_color(t.border)
                .cursor_pointer()
                .hover(|s| s.bg(t.secondary_hover))
                .on_click(cx.listener(move |this, _, _, cx| this.watch(&id, cx)))
                .child(
                    centered()
                        .pb(px(if compact { 18. } else { 0. }))
                        .when(!compact, |d| {
                            d.child(self.avatar(p, px((h * 0.24).clamp(32., 96.)), cx))
                        })
                        .child({
                            let id = identity.clone();
                            Button::new(SharedString::from(format!("watch-{identity}")))
                                .primary()
                                .when(compact, |b| b.xsmall())
                                .when(!compact, |b| b.small())
                                .icon(Lucide::ScreenShare)
                                .label("观看直播")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.watch(&id, cx);
                                }))
                        }),
                )
                .child(self.caption(p, name, h, mode, cx));
            if p.speaking && !focused {
                el = el.child(Self::speaking_ring(h));
            }
            return el;
        }

        let has_video = if p.is_local {
            self.preview.is_some()
        } else {
            self.watched.contains_key(&identity)
        };
        let pinned_controls =
            self.over_stream_controls.as_ref() == Some(&identity) || self.volume_open.as_ref() == Some(&identity);
        let show_controls = if focused {
            self.video_controls_until.is_some() || pinned_controls
        } else {
            self.hovered_stream.as_ref() == Some(&identity) || pinned_controls
        };

        // Popped-out placeholder card: no DirectComposition surface is active in
        // this tile, so normal base-layer hover works directly.
        if popped {
            let id_hover = identity.clone();
            let id_move = identity.clone();
            let id_popin = identity.clone();
            let mut el = frame
                .bg(t.secondary)
                .on_hover(cx.listener(move |this, over, _, cx| {
                    if *over {
                        if this.hovered_stream.as_deref() != Some(id_hover.as_str()) {
                            this.hovered_stream = Some(id_hover.clone());
                            if !focused {
                                cx.notify();
                            }
                        }
                        if focused {
                            this.reveal_video_controls(cx);
                        }
                    } else {
                        let mut changed = false;
                        if this.hovered_stream.as_deref() == Some(id_hover.as_str()) {
                            this.hovered_stream = None;
                            changed = true;
                        }
                        if this.over_stream_controls.as_deref() == Some(id_hover.as_str()) {
                            this.over_stream_controls = None;
                            changed = true;
                        }
                        if focused && this.volume_open.as_deref() != Some(id_hover.as_str()) {
                            this.leave_video_controls();
                        }
                        if changed && !focused {
                            cx.notify();
                        }
                    }
                }))
                .when(focused, |d| {
                    d.on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.hovered_stream.as_deref() != Some(id_move.as_str()) {
                            this.hovered_stream = Some(id_move.clone());
                        }
                        this.reveal_video_controls(cx);
                    }))
                })
                .child(
                    centered()
                        .text_color(t.muted_foreground)
                        .when(!compact, |d| d.text_sm().child("正在独立窗口中播放"))
                        .child(
                            Button::new(SharedString::from(format!("popin-{id_popin}")))
                                .xsmall()
                                .icon(Lucide::PictureInPicture2)
                                .label("在这里显示")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.close_popout(&id_popin, cx);
                                    cx.notify();
                                })),
                        ),
                )
                .child(self.caption(p, name, h, mode, cx));
            if show_controls && (!p.is_local || focused) {
                el = el.child(self.stream_controls_bar(p, compact, mode, true, has_video, cx));
            }
            if p.speaking && !focused {
                el = el.child(Self::speaking_ring(h));
            }
            return el;
        }

        let status_card = |text: &'static str| centered().text_sm().text_color(t.muted_foreground).child(text);
        let el = frame.bg(black());
        let el = if p.is_local {
            match &self.preview {
                Some(pv) => el.child(pv.view.clone()),
                None => el.child(status_card("正在准备直播…")),
            }
        } else if let Some(w) = self.watched.get(&identity) {
            el.child(w.view.clone())
        } else {
            el.child(status_card("正在连接直播…"))
        };

        // Mount hover, click, and controls in a single deferred overlay ABOVE
        // VideoView's native DirectComposition surface (which blocks base-layer
        // hit-testing), matching Popout's layer structure.
        let id_hover = identity.clone();
        let id_move = identity.clone();
        let id_click = identity.clone();
        let local_stats = (p.is_local && self.stream_stats.contains(&identity))
            .then(|| local_stats_label(&self.state))
            .flatten();
        let mut overlay = div()
            .id(SharedString::from(format!("stream-overlay-{identity}")))
            .absolute()
            .inset_0()
            .when(!focused, |d| d.cursor_pointer())
            .on_hover(cx.listener(move |this, over, _, cx| {
                if *over {
                    if this.hovered_stream.as_deref() != Some(id_hover.as_str()) {
                        this.hovered_stream = Some(id_hover.clone());
                        if !focused {
                            cx.notify();
                        }
                    }
                    if focused {
                        this.reveal_video_controls(cx);
                    }
                } else {
                    let mut changed = false;
                    if this.hovered_stream.as_deref() == Some(id_hover.as_str()) {
                        this.hovered_stream = None;
                        changed = true;
                    }
                    if this.over_stream_controls.as_deref() == Some(id_hover.as_str()) {
                        this.over_stream_controls = None;
                        changed = true;
                    }
                    if focused && this.volume_open.as_deref() != Some(id_hover.as_str()) {
                        this.leave_video_controls();
                    }
                    if changed && !focused {
                        cx.notify();
                    }
                }
            }))
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if focused {
                    if this.hovered_stream.as_deref() != Some(id_move.as_str()) {
                        this.hovered_stream = Some(id_move.clone());
                    }
                    this.reveal_video_controls(cx);
                } else if this.hovered_stream.as_deref() != Some(id_move.as_str()) {
                    this.hovered_stream = Some(id_move.clone());
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                window.focus(&this.focus_handle, cx);
                if ev.click_count() == 2 {
                    this.toggle_video_fullscreen(&id_click, window, cx);
                } else {
                    this.set_focus(Some(id_click.clone()), cx);
                    this.reveal_video_controls(cx);
                }
            }));

        if focused && show_controls {
            overlay = overlay.child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h(px(64.))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(rgba(0x101217df), 0.),
                        linear_color_stop(rgba(0x10121700), 1.),
                    )),
            );
        }
        if show_controls {
            overlay = overlay.child(self.stream_controls_bar(p, compact, mode, false, has_video, cx));
        }
        if !focused || show_controls {
            overlay = overlay.child(self.caption(p, name, h, mode, cx));
        }
        if let Some(stats_text) = local_stats
            && !(compact && show_controls)
        {
            let badge = div()
                .absolute()
                .px_2()
                .py_0p5()
                .rounded_md()
                .bg(rgba(0x000000a0))
                .text_color(white())
                .when(compact, |d| d.top_1().left_1().text_xs())
                .when(!compact, |d| d.top_2().left_2().text_sm())
                .child(stats_text);
            overlay = overlay.child(badge);
        }
        if p.speaking && !focused {
            overlay = overlay.child(Self::speaking_ring(h));
        }

        el.child(crate::video_view::clipped_deferred(overlay, 0))
    }

    /// Alone in the room: invite people instead of an empty stage.
    fn render_alone(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let me = self.state.participant(&self.state.local_identity).cloned();
        let copied = self.invite_copied.is_some();
        div().id("alone").size_full().overflow_y_scroll().child(
            v_flex()
                .min_h_full()
                .items_center()
                .justify_center()
                .gap_4()
                .p_6()
                .children(me.map(|p| self.member_avatar(&p, px(88.), cx)))
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("邀请朋友加入房间"),
                )
                .child(
                    Button::new("alone-invite")
                        .primary()
                        .icon(if copied {
                            Icon::from(Lucide::Check)
                        } else {
                            Icon::from(Lucide::Copy)
                        })
                        .label(if copied { "已复制" } else { "复制邀请链接" })
                        .on_click(cx.listener(|this, _, window, cx| this.copy_invite(window, cx))),
                ),
        )
    }

    fn render_reconnecting(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = cx.theme().clone();
        let attempt = match self.state.connection {
            Connection::Reconnecting { attempt } => attempt,
            _ => 0,
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .p_6()
            .child(Icon::new(Lucide::RefreshCw).large().text_color(t.warning))
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("连接中断，正在重新连接…"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(t.muted_foreground)
                    .text_center()
                    .child(if attempt > 0 {
                        format!("第 {attempt} 次尝试重新加入。恢复后语音会自动继续。")
                    } else {
                        "恢复后语音会自动继续。".to_string()
                    }),
            )
            .child(
                Button::new("reconnect-leave")
                    .small()
                    .icon(Lucide::PhoneOff)
                    .label("离开房间")
                    .on_click(cx.listener(|this, _, _, _| this.client.send(Command::Leave))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::grid_layout;

    #[test]
    fn grid_fills_the_area() {
        // One tile: as wide as the height allows.
        assert_eq!(grid_layout(1, 1600., 900., 12.), (1, 1600., 900.));
        assert_eq!(grid_layout(1, 1000., 450., 12.), (1, 800., 450.));
        // Two tiles side by side in a wide area, stacked in a tall one.
        assert_eq!(grid_layout(2, 1600., 450., 12.).0, 2);
        assert_eq!(grid_layout(2, 400., 900., 12.).0, 1);
        // Four in a 16:9 area: 2×2.
        assert_eq!(grid_layout(4, 1600., 900., 12.).0, 2);
        // Never overflows.
        for n in 1..12 {
            let (cols, w, h) = grid_layout(n, 430., 300., 12.);
            let rows = n.div_ceil(cols) as f32;
            assert!(cols as f32 * w + (cols - 1) as f32 * 12. <= 430.);
            assert!(rows * h + (rows - 1.) * 12. <= 300.);
        }
    }
}
