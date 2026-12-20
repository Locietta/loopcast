//! Native stream window. Video and controls are sibling views so painting the
//! next frame can reuse the entire controls subtree.
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Selectable, Sizable, h_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use loopcast_core::view::FrameMailbox;

use crate::video_view::{FrameSize, Presentation, VideoView};
use crate::win32::{self, MIN_CLIENT, StreamAspect};

const IDLE: Duration = Duration::from_millis(2500);
const LEAVE_DELAY: Duration = Duration::from_millis(150);

/// An open pop-out window.
pub struct PopoutWindow {
    pub handle: AnyWindowHandle,
    pub view: Entity<Popout>,
}

pub struct Popout {
    video: Entity<VideoView>,
    controls: Entity<Controls>,
}

impl Popout {
    #[cfg(test)]
    pub(crate) fn test_return_to_main(&self, window: &mut Window, cx: &mut App) {
        self.controls.update(cx, |controls, _| controls.return_to_main(window));
    }

    pub fn return_requested(&self, cx: &App) -> bool {
        self.controls.read(cx).return_requested
    }

    /// Whether the stats overlay toggle is currently enabled.
    pub fn show_stats(&self, cx: &App) -> bool {
        self.controls.read(cx).stats
    }

    /// The stream ended on the streamer's side: drop the last frame, say
    /// "直播已结束" and hide the live badge. Works without focus (the app
    /// calls it directly; the window may be in the background).
    pub fn stream_ended(&mut self, cx: &mut Context<Self>) {
        self.controls.update(cx, |c, cx| {
            c.ended = true;
            cx.notify();
        });
        self.video.update(cx, VideoView::stream_ended);
    }

    #[cfg(test)]
    fn video(&self) -> &Entity<VideoView> {
        &self.video
    }
}

impl Render for Popout {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let layer = StyleRefinement::default().absolute().size_full();
        let controls = div()
            .absolute()
            .size_full()
            // Register Drag on the deferred overlay above VideoView's native
            // DirectComposition surface (which blocks hit-testing into the base
            // layer) and outside Controls' cached subtree so cached paint replay
            // never drops the window-control hitbox.
            .when(!window.is_fullscreen(), |d| {
                d.window_control_area(WindowControlArea::Drag)
            })
            .child(self.controls.clone().cached(layer));
        div()
            .relative()
            .size_full()
            // Recompute the physical video rectangle on DPI-only changes too.
            .child(div().absolute().size_full().child(self.video.clone()))
            .child(deferred(controls).with_priority(0))
    }
}

// Keep the current width on source changes. A portrait source may instead hit
// the available height. Both the viewport and work area are logical pixels.
fn fitted_size(frame: (u32, u32), width: f32, limit: Size<Pixels>) -> Size<Pixels> {
    let ratio = frame.0 as f32 / frame.1 as f32;
    let min_width = (MIN_CLIENT.0 as f32).max(MIN_CLIENT.1 as f32 * ratio);
    let w = width
        .max(min_width)
        .min(limit.width.into())
        .min(f32::from(limit.height) * ratio);
    size(px(w), px(w / ratio))
}

pub fn open(
    name: String,
    mailbox: FrameMailbox,
    local: bool,
    initial_stats: bool,
    cx: &mut App,
) -> Task<anyhow::Result<PopoutWindow>> {
    let frame = mailbox
        .frame_size()
        .filter(|(w, h)| *w > 0 && *h > 0)
        .unwrap_or((16, 9));
    let display = cx.active_display().or_else(|| cx.primary_display());
    let work = display
        .as_ref()
        .map(|d| d.visible_bounds())
        .unwrap_or_else(|| Bounds::centered(None, size(px(1280.), px(720.)), cx));
    let content = fitted_size(frame, 960., work.size.map(|p| p * 0.75));
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered_at(work.center(), content))),
        display_id: display.map(|d| d.id()),
        kind: WindowKind::Normal,
        titlebar: Some(TitlebarOptions {
            title: Some(format!("{name} — loopcast").into()),
            appears_transparent: true,
            ..Default::default()
        }),
        window_min_size: Some(size(px(MIN_CLIENT.0 as f32), px(MIN_CLIENT.1 as f32))),
        is_resizable: true,
        ..Default::default()
    };
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        let video = cx.new(|cx| VideoView::new(mailbox, window, cx));
        let controls = cx.new(|cx| Controls::new(name.into(), local, initial_stats, frame, video.clone(), window, cx));
        cx.new(|cx| {
            let video_for_vis = video.clone();
            cx.observe_window_visibility(window, move |_: &mut Popout, visibility, _, cx| {
                let mode = if visibility.is_visible() {
                    Presentation::Visible
                } else {
                    Presentation::Hidden
                };
                video_for_vis.update(cx, |v, cx| v.set_presentation(mode, cx));
            })
            .detach();
            Popout { video, controls }
        })
    });
    cx.spawn(async move |_| {
        let (handle, view) = opened.await?;
        Ok(PopoutWindow { handle, view })
    })
}

struct Controls {
    name: SharedString,
    local: bool,
    video: Entity<VideoView>,
    aspect: Option<StreamAspect>,
    focus: FocusHandle,
    pinned: bool,
    stats: bool,
    visible: bool,
    ended: bool,
    return_requested: bool,
    over_buttons: bool,
    keep_controls: bool,
    first_frame: bool,
    pending_fit: Option<(u32, u32)>,
    cursor_hidden: bool,
    deadline: Instant,
    timer: Option<Task<()>>,
}

impl Controls {
    fn new(
        name: SharedString,
        local: bool,
        initial_stats: bool,
        frame: (u32, u32),
        video: Entity<VideoView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let aspect = win32::window_hwnd(window).map(|h| {
            win32::enable_dark_frame(h);
            StreamAspect::install(h, frame.0, frame.1)
        });
        // gpui re-applies the OS theme to the frame right after this
        // callback (`configure_dwm_dark_mode`): ours goes in on the next frame.
        cx.observe_window_appearance(window, |_, window, _| {
            window.on_next_frame(|window, _| {
                if let Some(h) = win32::window_hwnd(window) {
                    win32::enable_dark_frame(h);
                }
            });
        })
        .detach();
        cx.subscribe_in(&video, window, |this, _, &FrameSize(w, h), window, cx| {
            if let Some(aspect) = &this.aspect {
                aspect.set(w, h);
            }
            this.pending_fit = Some((w, h));
            this.fit_window(window, cx);
        })
        .detach();
        cx.observe_window_bounds(window, |this, window, cx| {
            this.fit_window(window, cx);
            if !window.is_fullscreen() {
                this.restore_cursor(window);
            }
            cx.notify();
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            // Losing focus can leave the cursor hidden or a stale button hover
            // when Windows never delivers a mouse-leave event.
            if !window.is_window_active() {
                this.over_buttons = false;
                this.restore_cursor(window);
                this.leave(window, cx);
            } else {
                this.moved(window, cx);
            }
            log::debug!("pop-out active={}", window.is_window_active());
        })
        .detach();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let screenshot = cfg!(debug_assertions) && std::env::var_os("LOOPCAST_DEV_POPOUT_CONTROLS").is_some();
        let stats = initial_stats || screenshot;
        if stats {
            video.update(cx, |v, cx| v.set_show_stats(true, cx));
        }
        let mut this = Self {
            name,
            local,
            video,
            aspect,
            focus,
            pinned: false,
            stats,
            visible: true,
            ended: false,
            return_requested: false,
            over_buttons: false,
            keep_controls: screenshot,
            first_frame: true,
            pending_fit: None,
            cursor_hidden: false,
            deadline: Instant::now() + IDLE,
            timer: None,
        };
        this.arm_timer(window, cx);
        this
    }

    fn fit_window(&mut self, window: &mut Window, cx: &App) {
        let Some(frame) = self.pending_fit else { return };
        if window.is_fullscreen() || !win32::window_hwnd(window).is_some_and(win32::can_fit_stream) {
            return;
        }
        let Some(display) = window.display(cx) else { return };
        self.pending_fit = None;
        let work = display.visible_bounds();
        // Window::resize keeps the top-left corner. In particular, a landscape
        // stream rotating to portrait should not grow underneath the taskbar.
        let origin = window.bounds().origin;
        let remaining = size(work.right() - origin.x, work.bottom() - origin.y);
        let ratio = frame.0 as f32 / frame.1 as f32;
        let minimum = size(
            px((MIN_CLIENT.0 as f32).max(MIN_CLIENT.1 as f32 * ratio)),
            px((MIN_CLIENT.1 as f32).max(MIN_CLIENT.0 as f32 / ratio)),
        );
        let room = work.size.min(&remaining.max(&minimum));
        let limit = if std::mem::take(&mut self.first_frame) {
            room.min(&work.size.map(|p| p * 0.75))
        } else {
            room
        };
        let current = window.viewport_size();
        let next = fitted_size(frame, current.width.into(), limit);
        if current.to_device_pixels(window.scale_factor()) != next.to_device_pixels(window.scale_factor()) {
            window.resize(next);
        }
    }

    fn restore_cursor(&mut self, window: &Window) {
        if std::mem::take(&mut self.cursor_hidden) {
            if let Some(aspect) = &self.aspect {
                aspect.set_cursor_hidden(false);
            }
            if let Some(h) = win32::window_hwnd(window) {
                win32::set_cursor_hidden(h, false);
            }
        }
    }

    fn arm_timer(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.keep_controls || self.timer.is_some() || self.over_buttons {
            return;
        }
        let mut delay = self.deadline.saturating_duration_since(Instant::now());
        self.timer = Some(cx.spawn_in(window, async move |weak, cx| {
            loop {
                cx.background_executor().timer(delay).await;
                let next = weak.update_in(cx, |this, window, cx| {
                    let remaining = this.deadline.saturating_duration_since(Instant::now());
                    if !remaining.is_zero() {
                        return Some(remaining);
                    }
                    this.visible = false;
                    if window.is_fullscreen()
                        && window.is_window_active()
                        && window.is_window_hovered()
                        && let Some(h) = win32::window_hwnd(window)
                    {
                        // The subclass keeps it hidden on later WM_SETCURSOR
                        // (gpui would restore its own cursor there).
                        if let Some(aspect) = &this.aspect {
                            aspect.set_cursor_hidden(true);
                        }
                        win32::set_cursor_hidden(h, true);
                        this.cursor_hidden = true;
                    }
                    this.timer = None;
                    cx.notify();
                    None
                });
                match next {
                    Ok(Some(next)) => delay = next,
                    _ => break,
                }
            }
        }));
    }

    fn moved(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.restore_cursor(window);
        if !self.visible {
            self.visible = true;
            cx.notify();
        }
        self.deadline = Instant::now() + IDLE;
        self.arm_timer(window, cx);
    }

    fn leave(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.over_buttons || !self.visible {
            return;
        }
        self.timer = None;
        self.deadline = Instant::now() + LEAVE_DELAY;
        self.arm_timer(window, cx);
    }

    fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.moved(window, cx);
        window.toggle_fullscreen();
    }

    fn return_to_main(&mut self, window: &mut Window) {
        self.return_requested = true;
        window.remove_window();
    }

    fn buttons(&self, fullscreen: bool, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .id("stream-controls")
            .occlude()
            .gap_1()
            .p_1()
            .rounded_lg()
            .bg(rgba(0x16181ee0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_hover(cx.listener(|this, over, window, cx| {
                this.over_buttons = *over;
                if *over {
                    this.timer = None;
                }
                this.moved(window, cx);
            }))
            .child(
                Button::new("pin")
                    .ghost()
                    .small()
                    .selected(self.pinned)
                    .icon(if self.pinned { Lucide::PinOff } else { Lucide::Pin })
                    .tooltip(if self.pinned { "取消置顶" } else { "窗口置顶" })
                    .on_click(cx.listener(|this, _, window, cx| {
                        let pinned = !this.pinned;
                        window.defer(cx, move |window, _| {
                            if let Some(h) = win32::window_hwnd(window) {
                                win32::set_always_on_top(h, pinned);
                            }
                        });
                        this.pinned = pinned;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("stats")
                    .ghost()
                    .small()
                    .selected(self.stats)
                    .icon(Lucide::ChartNoAxesColumn)
                    .tooltip(format!(
                        "{}{}",
                        if self.stats { "隐藏" } else { "显示" },
                        if self.local { "预览统计" } else { "播放统计" }
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stats = !this.stats;
                        this.video.update(cx, |v, cx| v.set_show_stats(this.stats, cx));
                        cx.notify();
                    })),
            )
            .child(
                Button::new("fullscreen")
                    .ghost()
                    .small()
                    .icon(if fullscreen {
                        Lucide::Minimize2
                    } else {
                        Lucide::Maximize2
                    })
                    .tooltip(if fullscreen {
                        "退出全屏（Esc）"
                    } else {
                        "全屏（F）"
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_fullscreen(window, cx))),
            )
            .child(
                Button::new("return-to-main")
                    .ghost()
                    .small()
                    .icon(Lucide::SquareArrowDownLeft)
                    .tooltip(if self.local {
                        "将预览移回主窗口"
                    } else {
                        "移回主窗口，继续观看"
                    })
                    .on_click(cx.listener(|this, _, window, _| this.return_to_main(window))),
            )
    }
}

impl Render for Controls {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let full = window.is_fullscreen();
        div()
            .id("stream-surface")
            .track_focus(&self.focus)
            .size_full()
            .relative()
            .on_mouse_move(cx.listener(|this, _, window, cx| this.moved(window, cx)))
            .on_hover(cx.listener(|this, over, window, cx| {
                if *over {
                    this.moved(window, cx);
                } else {
                    this.leave(window, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    if ev.click_count == 2 {
                        cx.stop_propagation();
                        this.toggle_fullscreen(window, cx);
                    }
                }),
            )
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.modifiers != Modifiers::default() {
                    return;
                }
                match ev.keystroke.key.as_str() {
                    "f" | "f11" => {}
                    "escape" if window.is_fullscreen() => {}
                    _ => return,
                }
                cx.stop_propagation();
                if !ev.is_held {
                    this.toggle_fullscreen(window, cx);
                }
            }))
            .when(self.visible, |d| {
                d.child(
                    h_flex()
                        .absolute()
                        .top_0()
                        .w_full()
                        .items_start()
                        .justify_between()
                        .gap_2()
                        .px_3()
                        .pt(px(12.))
                        .pb(px(32.))
                        .bg(linear_gradient(
                            180.,
                            linear_color_stop(rgba(0x101217ef), 0.),
                            linear_color_stop(rgba(0x10121700), 1.),
                        ))
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_2()
                                .h(px(34.))
                                .text_color(white())
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(self.name.clone()),
                                )
                                .when(!self.ended, |d| {
                                    d.child(
                                        div()
                                            .flex_none()
                                            .rounded_sm()
                                            .px_1p5()
                                            .bg(rgb(0xac3046))
                                            .text_xs()
                                            .child("直播"),
                                    )
                                }),
                        )
                        .child(self.buttons(full, cx)),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{Controls, Popout, fitted_size, open};
    use gpui_kit::{AppContext, Bounds, TitlebarOptions, WindowBounds, WindowKind, WindowOptions, px, size};
    use loopcast_core::view::{FrameMailbox, VideoFrame};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
    use windows::Win32::Graphics::Gdi::ClientToScreen;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, HTCAPTION, HTCLIENT, HTTOP, SendMessageW, WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT,
    };

    // Exercise GPUI's last rendered hitboxes without moving the user's pointer.
    fn check_drag_regions(handle: isize, scale: f32, buttons_visible: bool) -> anyhow::Result<()> {
        let h = HWND(handle as _);
        let packed = |x: i32, y: i32| Some(LPARAM(((x & 0xffff) | (y << 16)) as isize));
        let mut rect = RECT::default();
        let mut origin = POINT::default();
        // SAFETY: the test owns this window, on the current UI thread.
        unsafe {
            GetClientRect(h, &mut rect)?;
            ClientToScreen(h, &mut origin).ok()?;
            let inset = (28. * scale) as i32;
            let corner_expected = if buttons_visible { HTCLIENT } else { HTCAPTION };
            for (x, y, expected) in [
                (rect.right / 2, rect.bottom / 2, HTCAPTION),
                (rect.right - inset, inset, corner_expected),
                (rect.right / 2, 1, HTTOP),
            ] {
                SendMessageW(h, WM_MOUSEMOVE, None, packed(x, y));
                let hit = SendMessageW(h, WM_NCHITTEST, None, packed(origin.x + x, origin.y + y));
                anyhow::ensure!(
                    hit.0 as u32 == expected,
                    "hit at {x},{y}: expected {expected}, got {}",
                    hit.0
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a Windows desktop with DirectComposition"]
    fn direct_composition_popout_keeps_drag_regions() {
        let (sent, result) = mpsc::channel();
        gpui_kit::application()
            .with_assets(crate::assets::AppAssets)
            .run(move |cx| {
                gpui_kit::init(cx);
                let mailbox = FrameMailbox::new_gpu_capable();
                let source = mailbox.clone();
                let content = fitted_size((16, 9), 640., size(px(1280.), px(720.)));
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, content, cx))),
                    kind: WindowKind::Normal,
                    titlebar: Some(TitlebarOptions {
                        title: Some("DComp 拖拽测试".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    window_min_size: Some(size(px(super::MIN_CLIENT.0 as f32), px(super::MIN_CLIENT.1 as f32))),
                    inactive_frame_interval: None,
                    is_resizable: true,
                    focus: false,
                    show: false,
                    ..Default::default()
                };
                let opened = gpui_kit::open_window(options, cx, move |window, cx| {
                    let video = cx.new(|cx| super::VideoView::new(source, window, cx));
                    let controls = cx.new(|cx| {
                        Controls::new(
                            "DComp 拖拽测试".into(),
                            false,
                            false,
                            (16, 9),
                            video.clone(),
                            window,
                            cx,
                        )
                    });
                    cx.new(|_| Popout { video, controls })
                });
                cx.spawn(async move |cx| {
                    let outcome: anyhow::Result<()> = async {
                        let (window, view) = opened.await?;
                        anyhow::ensure!(
                            mailbox.active_direct_surface().is_some(),
                            "DirectComposition surface did not attach"
                        );
                        view.update(cx, |p, cx| {
                            p.controls.update(cx, |controls, cx| {
                                controls.timer = None;
                                controls.keep_controls = true;
                                controls.visible = true;
                                cx.notify();
                            });
                        });
                        // Push GPU frames so DirectComposition becomes visible over the full client area.
                        let (hwnd, scale) = window.update(cx, |_, window, _| {
                            (super::win32::window_hwnd(window).unwrap(), window.scale_factor())
                        })?;
                        let paint = || unsafe {
                            // Hidden windows (`show: false`) do not receive OS WM_PAINT ticks.
                            SendMessageW(HWND(hwnd as _), WM_PAINT, None, None);
                        };
                        for i in 0..4i64 {
                            mailbox.push_gpu_frame(640, 360, i * 16_667);
                            cx.background_executor().timer(Duration::from_millis(50)).await;
                            paint();
                        }
                        let video = view.read_with(cx, |p, _| p.video().clone());
                        anyhow::ensure!(
                            video.read_with(cx, |v, _| v.direct_visible()),
                            "DirectComposition visual was not shown over client area"
                        );
                        check_drag_regions(hwnd, scale, true)?;
                        // Repaint only VideoView (leaving Controls cached) and verify Drag stays active.
                        video.update(cx, |v, cx| v.set_show_stats(true, cx));
                        mailbox.push_gpu_frame(640, 360, 100_000);
                        cx.background_executor().timer(Duration::from_millis(30)).await;
                        paint();
                        check_drag_regions(hwnd, scale, true)?;
                        // Dragging must also keep working after the hover toolbar hides.
                        view.update(cx, |p, cx| {
                            p.controls.update(cx, |controls, cx| {
                                controls.keep_controls = false;
                                controls.visible = false;
                                cx.notify();
                            });
                        });
                        cx.background_executor().timer(Duration::from_millis(30)).await;
                        paint();
                        check_drag_regions(hwnd, scale, false)?;
                        Ok(())
                    }
                    .await;
                    let _ = sent.send(outcome);
                    cx.update(|cx| {
                        for handle in cx.windows() {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        }
                        cx.quit();
                    });
                })
                .detach();
            });
        result.recv().unwrap().unwrap();
    }

    #[test]
    #[ignore = "opens a native window on an interactive Windows desktop"]
    fn native_window_follows_mailbox_resolution() {
        let (sent, result) = mpsc::channel();
        gpui_kit::application()
            .with_assets(crate::assets::AppAssets)
            .run(move |cx| {
                gpui_kit::init(cx);
                let mailbox = FrameMailbox::new();
                let opened = open("画面尺寸测试".into(), mailbox.clone(), false, false, cx);
                cx.spawn(async move |cx| {
                    let outcome: anyhow::Result<()> = async {
                        let popout = opened.await?;
                        let window = popout.handle;
                        let video = popout.view.update(cx, |p, cx| {
                            // A real pointer outside the test window can hide the toolbar
                            // before we probe its hitboxes.
                            p.controls.update(cx, |controls, cx| {
                                controls.timer = None;
                                controls.keep_controls = true;
                                controls.visible = true;
                                cx.notify();
                            });
                            p.video().clone()
                        });
                        for (w, h) in [(480, 360), (360, 480), (640, 360)] {
                            mailbox.push(VideoFrame {
                                width: w,
                                height: h,
                                bgra: vec![128; (w * h * 4) as usize],
                                timestamp_us: 0,
                            });
                            let deadline = Instant::now() + Duration::from_secs(5);
                            loop {
                                cx.background_executor().timer(Duration::from_millis(50)).await;
                                let (cw, ch) = window.update(cx, |_, window, _| {
                                    let client = window.viewport_size().to_device_pixels(window.scale_factor());
                                    (client.width.0, client.height.0)
                                })?;
                                if (cw * h as i32 - ch * w as i32).abs() <= w.max(h) as i32 {
                                    eprintln!("frame {w}×{h}, client {cw}×{ch}");
                                    break;
                                }
                                anyhow::ensure!(Instant::now() < deadline, "frame {w}×{h}, client stayed {cw}×{ch}");
                            }
                        }
                        // Repaint only the video, leaving the controls cached.
                        for _ in 0..3 {
                            mailbox.push(VideoFrame {
                                width: 640,
                                height: 360,
                                bgra: vec![80; 640 * 360 * 4],
                                timestamp_us: 0,
                            });
                            cx.background_executor().timer(Duration::from_millis(80)).await;
                        }
                        let (hwnd, scale) = window.update(cx, |_, window, _| {
                            (super::win32::window_hwnd(window).unwrap(), window.scale_factor())
                        })?;
                        check_drag_regions(hwnd, scale, true)?;
                        // Exercise native activation and deactivation during video playback.
                        // Only this test window receives messages. Do not move the user's focus.
                        use windows::Win32::Foundation::WPARAM;
                        use windows::Win32::UI::WindowsAndMessaging::WM_ACTIVATE;
                        for index in 0..6 {
                            mailbox.push(VideoFrame {
                                width: 640,
                                height: 360,
                                bgra: vec![index; 640 * 360 * 4],
                                timestamp_us: i64::from(index) * 16667,
                            });
                            // SAFETY: this HWND is owned by this test on the current thread.
                            unsafe {
                                SendMessageW(HWND(hwnd as _), WM_ACTIVATE, Some(WPARAM((index % 2) as usize)), None);
                            }
                            cx.background_executor().timer(Duration::from_millis(17)).await;
                        }
                        check_drag_regions(hwnd, scale, true)?;
                        anyhow::ensure!(
                            video.read_with(cx, |v, _| v.info().has_frame),
                            "video lost after activation"
                        );
                        popout.view.update(cx, |p, cx| p.stream_ended(cx));
                        let deadline = Instant::now() + Duration::from_secs(3);
                        while video.read_with(cx, |v, _| v.info().has_frame) {
                            cx.background_executor().timer(Duration::from_millis(50)).await;
                            anyhow::ensure!(Instant::now() < deadline, "ended pop-out kept its last frame");
                        }
                        Ok(())
                    }
                    .await;
                    let _ = sent.send(outcome);
                    cx.update(|cx| {
                        for handle in cx.windows() {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        }
                        cx.quit();
                    });
                })
                .detach();
            });
        result.recv().unwrap().unwrap();
    }
}
