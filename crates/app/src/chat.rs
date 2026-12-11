//! Chat panel: message list (sender, time, clickable links) and input box.
//! Interoperates with Meet through `RoomClient` (`lk.chat` text streams).

use std::ops::Range;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, h_flex, v_flex};
use gpui_kit::*;
use loopcast_core::room::{ChatMessage, Command, RoomClient};

pub struct ChatPanel {
    client: RoomClient,
    messages: Vec<ChatMessage>,
    input: Entity<InputState>,
    scroll: ScrollHandle,
    /// Messages received while the panel was hidden.
    pub unread: usize,
    pub visible: bool,
    _subscription: Subscription,
}

impl ChatPanel {
    pub fn new(client: RoomClient, visible: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("发送消息…"));
        let subscription = cx.subscribe_in(&input, window, |this: &mut Self, input, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { shift: false, .. } = ev {
                let text = input.read(cx).value().to_string();
                if !text.trim().is_empty() {
                    this.client.send(Command::SendChat(text));
                    input.update(cx, |i, cx| i.set_value("", window, cx));
                }
            }
        });
        Self {
            client,
            messages: Vec::new(),
            input,
            scroll: ScrollHandle::new(),
            unread: 0,
            visible,
            _subscription: subscription,
        }
    }

    pub fn push(&mut self, msg: ChatMessage, cx: &mut Context<Self>) {
        if let Some(old) = self.messages.iter_mut().find(|m| m.id == msg.id) {
            // Same stream id = an edit.
            old.text = msg.text;
        } else {
            if !self.visible && !msg.is_local {
                self.unread += 1;
            }
            self.messages.push(msg);
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.messages.clear();
        self.unread = 0;
        cx.notify();
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible {
            self.unread = 0;
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }
}

/// Byte ranges of `http(s)://` links in `text`.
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
            .find(|(_, c)| c.is_whitespace() || !c.is_ascii() || "<>\"'`".contains(*c))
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

fn format_time(ms: i64) -> String {
    use chrono::TimeZone as _;
    match chrono::Local.timestamp_millis_opt(ms) {
        chrono::LocalResult::Single(t) => t.format("%H:%M").to_string(),
        _ => String::new(),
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
        let mut list = v_flex().gap_2().p_3();
        let mut last_sender: Option<&str> = None;
        for (ix, m) in self.messages.iter().enumerate() {
            let grouped = last_sender == Some(m.identity.as_str());
            last_sender = Some(m.identity.as_str());
            let mut item = v_flex().gap_0p5();
            if !grouped {
                item = item.child(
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
                );
            }
            list = list.child(item.child(message_text(ix, &m.text, cx)));
        }
        if self.messages.is_empty() {
            list = list.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("还没有消息。网页端 Meet 的聊天也会显示在这里。"),
            );
        }

        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .border_l_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .h(px(44.))
                    .px_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("聊天"),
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
            .child(div().p_3().child(Input::new(&self.input)))
    }
}

#[cfg(test)]
mod tests {
    use super::find_links;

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
        assert_eq!(links("链接：https://例子"), Vec::<&str>::new());
        assert_eq!(links("no links here"), Vec::<&str>::new());
        assert_eq!(links("https://a.b/中文"), ["https://a.b/"]);
    }
}
