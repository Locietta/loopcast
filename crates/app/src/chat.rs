//! Chat panel: message list (sender, time, clickable links, copy) and the
//! composer. Interoperates with Meet through `RoomClient` (`lk.chat` text
//! streams).
//!
//! A sent message shows as "发送中…" until the room echoes it back; if the
//! send fails the text goes back into the composer, so nothing typed is lost.

use std::ops::Range;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{ActiveTheme, Disableable, IconName, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::room::{ChatMessage, Command, RoomClient};

/// A new sender header (name + time) after this much silence.
const GROUP_GAP_MS: i64 = 5 * 60 * 1000;

pub enum ChatEvent {
    /// The header's close button.
    Close,
}

impl EventEmitter<ChatEvent> for ChatPanel {}

pub struct ChatPanel {
    client: RoomClient,
    messages: Vec<ChatMessage>,
    /// Sent, waiting for the room's echo.
    pending: Vec<String>,
    input: Entity<InputState>,
    scroll: ScrollHandle,
    /// Messages received while the panel was hidden.
    pub unread: usize,
    pub visible: bool,
    /// Connected (sending is possible).
    online: bool,
    _subscription: Subscription,
}

impl ChatPanel {
    pub fn new(client: RoomClient, visible: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("发送消息…"));
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { shift: false, .. } => this.send(window, cx),
                // The send button's enabled state follows the text.
                InputEvent::Change => cx.notify(),
                _ => {}
            },
        );
        Self {
            client,
            messages: Vec::new(),
            pending: Vec::new(),
            input,
            scroll: ScrollHandle::new(),
            unread: 0,
            visible,
            online: false,
            _subscription: subscription,
        }
    }

    fn draft(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_string()
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.draft(cx);
        // Offline: keep the draft; the composer says why.
        if text.is_empty() || !self.online {
            return;
        }
        self.client.send(Command::SendChat(text.clone()));
        self.pending.push(text);
        self.input.update(cx, |i, cx| i.set_value("", window, cx));
        self.scroll.scroll_to_bottom();
        cx.notify();
    }

    pub fn push(&mut self, msg: ChatMessage, cx: &mut Context<Self>) {
        if let Some(old) = self.messages.iter_mut().find(|m| m.id == msg.id) {
            // Same stream id = an edit.
            old.text = msg.text;
        } else {
            if msg.is_local
                && let Some(ix) = self.pending.iter().position(|p| *p == msg.text)
            {
                self.pending.remove(ix);
            }
            if !self.visible && !msg.is_local {
                self.unread += 1;
            }
            self.messages.push(msg);
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// The room could not send `text`: put it back as the draft (unless the
    /// user already typed something new).
    pub fn send_failed(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.pending.iter().position(|p| *p == text) {
            self.pending.remove(ix);
        }
        if self.draft(cx).is_empty() {
            self.input.update(cx, |i, cx| {
                i.set_value(text, window, cx);
                i.focus(window, cx);
            });
        }
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.messages.clear();
        self.pending.clear();
        self.unread = 0;
        cx.notify();
    }

    pub fn set_online(&mut self, online: bool, cx: &mut Context<Self>) {
        if self.online != online {
            self.online = online;
            cx.notify();
        }
    }

    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible {
            self.unread = 0;
            self.scroll.scroll_to_bottom();
            self.input.update(cx, |i, cx| i.focus(window, cx));
        }
        cx.notify();
    }

    /// Debug builds: sample history for UI testing (`LOOPCAST_DEV_CHAT=fake`).
    pub fn dev_fill(&mut self, local_identity: &str, me: &str, cx: &mut Context<Self>) {
        let now = chrono::Local::now().timestamp_millis();
        let min = 60_000;
        let msg = |id: usize, who: (&str, &str, bool), text: &str, ago: i64| ChatMessage {
            id: format!("dev-{id}"),
            identity: who.0.into(),
            name: who.1.into(),
            text: text.into(),
            timestamp_ms: now - ago,
            is_local: who.2,
        };
        let friend = ("friend-bot__dev", "friend-bot", false);
        let other = ("小明__dev", "小明", false);
        let mine = (local_identity, me, true);
        let history = [
            msg(1, friend, "晚上一起开黑吗", 26 * 60 * min),
            msg(2, other, "我九点后有空", 26 * 60 * min - min),
            msg(
                3,
                mine,
                "好，我开个房间：https://live.example.com/rooms/周末开黑",
                3 * 60 * min,
            ),
            msg(4, friend, "收到，马上来", 3 * 60 * min - 2 * min),
            msg(5, friend, "我先共享一下屏幕看看画质", 3 * 60 * min - 3 * min),
            msg(
                6,
                other,
                "文档在这：https://例子.测试/文档/第一章，看完再说。",
                12 * min,
            ),
            msg(7, mine, "OK", 11 * min),
            msg(8, mine, "我这边声音有点小，等我调一下", 10 * min),
        ];
        for m in history {
            self.push(m, cx);
        }
    }
}

/// Characters that end a link: whitespace, quotes/brackets and CJK punctuation.
fn ends_link(c: char) -> bool {
    c.is_whitespace() || "<>\"'`，。！？；：、（）【】《》「」『』“”‘’…—".contains(c)
}

/// Byte ranges of `http(s)://` links in `text` (Unicode paths and hosts are
/// kept; a link ends at whitespace or punctuation).
pub fn find_links(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut from = 0;
    while from < text.len() {
        let rest = &text[from..];
        let start = match (rest.find("http://"), rest.find("https://")) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => break,
        } + from;
        let end = text[start..]
            .char_indices()
            .find(|(_, c)| ends_link(*c))
            .map(|(i, _)| start + i)
            .unwrap_or(text.len());
        // Trailing punctuation usually belongs to the sentence.
        let trimmed = text[start..end].trim_end_matches(['.', ',', ')', ']', '!', '?', ';', ':']);
        let end = start + trimmed.len();
        if trimmed.len() > "https://".len() {
            out.push(start..end);
        }
        from = end.max(start + 1);
    }
    out
}

/// `HH:MM` today, `昨天 HH:MM`, otherwise `M月D日 HH:MM`.
fn format_time(ms: i64) -> String {
    use chrono::{Datelike as _, TimeZone as _};
    let chrono::LocalResult::Single(t) = chrono::Local.timestamp_millis_opt(ms) else {
        return String::new();
    };
    let today = chrono::Local::now().date_naive();
    let day = t.date_naive();
    if day == today {
        t.format("%H:%M").to_string()
    } else if today.pred_opt() == Some(day) {
        format!("昨天 {}", t.format("%H:%M"))
    } else {
        format!("{}月{}日 {}", day.month(), day.day(), t.format("%H:%M"))
    }
}

fn starts_group(prev: Option<&ChatMessage>, m: &ChatMessage) -> bool {
    match prev {
        Some(p) => p.identity != m.identity || m.timestamp_ms - p.timestamp_ms > GROUP_GAP_MS,
        None => true,
    }
}

fn message_text(ix: usize, text: &str, cx: &App) -> AnyElement {
    let links = find_links(text);
    if links.is_empty() {
        return div().text_sm().child(text.to_string()).into_any_element();
    }
    let style = HighlightStyle {
        color: Some(cx.theme().link),
        underline: Some(UnderlineStyle {
            thickness: px(1.),
            ..Default::default()
        }),
        ..Default::default()
    };
    let urls: Vec<String> = links.iter().map(|r| text[r.clone()].to_string()).collect();
    let styled = StyledText::new(text.to_string()).with_highlights(links.iter().map(|r| (r.clone(), style)));
    div()
        .text_sm()
        .child(
            InteractiveText::new(("chat-text", ix), styled).on_click(links, move |i, _, cx| {
                if let Some(url) = urls.get(i) {
                    cx.open_url(url);
                }
            }),
        )
        .into_any_element()
}

impl Render for ChatPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let mut list = v_flex().p_3().pb_1();
        let mut prev: Option<&ChatMessage> = None;
        for (ix, m) in self.messages.iter().enumerate() {
            let header = starts_group(prev, m);
            prev = Some(m);
            let group = SharedString::from(format!("chat-msg-{ix}"));
            let text = m.text.clone();
            let copy = Button::new(("chat-copy", ix))
                .ghost()
                .xsmall()
                .icon(Lucide::Copy)
                .tooltip("复制")
                .on_click(move |_, window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    window.push_notification(Notification::success("已复制消息"), cx);
                });
            list = list.child(
                v_flex()
                    .id(group.clone())
                    .group(group.clone())
                    .relative()
                    .when(header && ix > 0, |d| d.mt_3())
                    .px_1()
                    .py_0p5()
                    .rounded_md()
                    .hover(|s| s.bg(theme.secondary.opacity(0.5)))
                    .when(header, |d| {
                        d.child(
                            h_flex()
                                .gap_2()
                                .items_baseline()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if m.is_local { theme.primary } else { theme.foreground })
                                        .child(m.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(format_time(m.timestamp_ms)),
                                ),
                        )
                    })
                    .child(div().pr_6().child(message_text(ix, &m.text, cx)))
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .opacity(0.)
                            .group_hover(group, |s| s.opacity(1.))
                            .child(copy),
                    ),
            );
        }
        for (ix, text) in self.pending.iter().enumerate() {
            list = list.child(
                h_flex()
                    .id(("chat-pending", ix))
                    .px_1()
                    .py_0p5()
                    .gap_2()
                    .opacity(0.55)
                    .child(div().flex_1().min_w_0().text_sm().child(text.clone()))
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("发送中…"),
                    ),
            );
        }
        if self.messages.is_empty() && self.pending.is_empty() {
            list = list.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("还没有消息。网页端 Meet 的聊天也会显示在这里。"),
            );
        }

        let can_send = self.online && !self.draft(cx).is_empty();
        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .border_l_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .h(px(44.))
                    .flex_none()
                    .pl_3()
                    .pr_1p5()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("聊天"))
                    .child(
                        Button::new("chat-close")
                            .ghost()
                            .small()
                            .icon(IconName::Close)
                            .tooltip("隐藏聊天")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ChatEvent::Close))),
                    ),
            )
            .child(
                div()
                    .id("chat-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(list),
            )
            .child(
                v_flex()
                    .flex_none()
                    .p_3()
                    .gap_1()
                    .when(!self.online, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(theme.warning)
                                .child("连接恢复后才能发送，草稿会保留。"),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(Input::new(&self.input)))
                            .child(
                                Button::new("chat-send")
                                    .when(can_send, |b| b.primary())
                                    .when(!can_send, |b| b.ghost())
                                    .icon(Lucide::Send)
                                    .tooltip("发送（Enter）")
                                    .disabled(!can_send)
                                    .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{find_links, starts_group};
    use loopcast_core::room::ChatMessage;

    fn links(s: &str) -> Vec<&str> {
        find_links(s).into_iter().map(|r| &s[r]).collect::<Vec<_>>()
    }

    #[test]
    fn detects_links() {
        assert_eq!(links("看 https://a.b/c?d=1 这个"), ["https://a.b/c?d=1"]);
        assert_eq!(
            links("x http://x.y/z, and https://q.r."),
            ["http://x.y/z", "https://q.r"]
        );
        assert_eq!(links("no links here"), Vec::<&str>::new());
        // Unicode paths and hosts are part of the link; CJK punctuation is not.
        assert_eq!(links("https://a.b/中文"), ["https://a.b/中文"]);
        assert_eq!(links("链接：https://例子.测试/文档，看看"), ["https://例子.测试/文档"]);
        assert_eq!(links("（https://a.b/c）"), ["https://a.b/c"]);
        assert_eq!(links("「https://a.b」"), ["https://a.b"]);
        assert_eq!(links("https://"), Vec::<&str>::new());
    }

    fn m(identity: &str, ts: i64) -> ChatMessage {
        ChatMessage {
            id: ts.to_string(),
            identity: identity.into(),
            name: identity.into(),
            text: String::new(),
            timestamp_ms: ts,
            is_local: false,
        }
    }

    #[test]
    fn grouping_breaks_on_sender_and_time() {
        let a0 = m("a", 0);
        assert!(starts_group(None, &a0));
        assert!(!starts_group(Some(&a0), &m("a", 60_000)));
        assert!(starts_group(Some(&a0), &m("b", 1)));
        assert!(starts_group(Some(&a0), &m("a", 6 * 60_000)));
    }
}
