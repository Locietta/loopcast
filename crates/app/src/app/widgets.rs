//! Small shared building blocks: avatars, the brand mark, status icons.

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::room::{ParticipantInfo, Quality};

/// Discord's "speaking" green.
pub const SPEAKING: u32 = 0x23a55a;
/// The app icon's green (see the tray icon).
pub const BRAND: u32 = 0x21b070;

pub fn speaking_color() -> Hsla {
    rgb(SPEAKING).into()
}

/// The app icon (green disc with three bars), drawn so it stays crisp at any
/// size and DPI.
pub fn brand_mark(size: f32) -> Div {
    let s = size / 32.0;
    let bar = |h: f32| {
        div()
            .w(px(3.0 * s))
            .h(px((2.0 * h + 3.0) * s))
            .rounded(px(1.5 * s))
            .bg(white())
    };
    h_flex()
        .flex_none()
        .size(px(size))
        .rounded_full()
        .bg(rgb(BRAND))
        .items_center()
        .justify_center()
        .gap(px(4.0 * s))
        .child(bar(4.))
        .child(bar(9.))
        .child(bar(6.))
}

fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".into())
}

/// Stable per-name avatar color.
pub fn avatar_color(name: &str) -> Hsla {
    const PALETTE: [u32; 8] = [
        0x5865f2, 0x3ba55c, 0xfaa61a, 0xed4245, 0xeb459e, 0x1abc9c, 0x9b59b6, 0x00a8fc,
    ];
    // FNV-1a
    let h = name
        .bytes()
        .fold(0x811c9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x01000193));
    rgb(PALETTE[(h % PALETTE.len() as u32) as usize]).into()
}

/// Round avatar with a green ring while speaking.
pub fn avatar(p: &ParticipantInfo, size: Pixels, cx: &App) -> Div {
    let ring = if p.speaking {
        speaking_color()
    } else {
        cx.theme().transparent
    };
    let ring_w = if size >= px(64.) { px(3.) } else { px(2.) };
    div()
        .flex_none()
        .size(size + ring_w * 2. + px(2.))
        .rounded_full()
        .border(ring_w)
        .border_color(ring)
        .p(px(1.))
        .child(
            div()
                .size_full()
                .rounded_full()
                .bg(avatar_color(&p.name))
                .flex()
                .items_center()
                .justify_center()
                .text_color(white())
                .text_size(size * 0.45)
                .font_weight(FontWeight::SEMIBOLD)
                .child(initial(&p.name)),
        )
}

pub fn small_icon(name: impl Into<Icon>, color: Hsla) -> Icon {
    name.into().small().text_color(color)
}

pub fn quality_icon(q: Quality, cx: &App) -> Option<Icon> {
    let t = cx.theme();
    match q {
        Quality::Excellent => Some(small_icon(Lucide::SignalHigh, t.success)),
        Quality::Good => Some(small_icon(Lucide::SignalMedium, t.success)),
        Quality::Poor => Some(small_icon(Lucide::SignalLow, t.warning)),
        Quality::Lost => Some(small_icon(Lucide::SignalZero, t.danger)),
        Quality::Unknown => None,
    }
}

pub fn quality_text(q: Quality) -> &'static str {
    match q {
        Quality::Excellent => "连接质量：极佳",
        Quality::Good => "连接质量：良好",
        Quality::Poor => "连接质量：较差",
        Quality::Lost => "连接质量：中断",
        Quality::Unknown => "连接质量：未知",
    }
}

/// Red "直播中" pill.
pub fn live_badge(cx: &App) -> Div {
    div()
        .flex_none()
        .px_1p5()
        .rounded(px(4.))
        .bg(cx.theme().danger)
        .text_color(white())
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .child("直播中")
}

/// Mic-off / deafened icons (and the live badge if `live`).
pub fn status_icons(p: &ParticipantInfo, live: bool, cx: &App) -> Div {
    let t = cx.theme();
    h_flex()
        .gap_1()
        .flex_none()
        .when(live && p.streaming, |d| d.child(live_badge(cx)))
        .when(p.mic_muted && !p.deafened, |d| {
            d.child(small_icon(Lucide::MicOff, t.danger))
        })
        .when(p.deafened, |d| d.child(small_icon(Lucide::HeadphoneOff, t.danger)))
}

/// `"静音"` + `Some("Ctrl+Shift+M")` → `"静音（Ctrl+Shift+M）"`.
pub fn with_hotkey(label: &str, key: Option<&String>) -> SharedString {
    match key.map(|k| k.trim()).filter(|k| !k.is_empty()) {
        Some(k) => format!("{label}（{k}）").into(),
        None => label.to_string().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::with_hotkey;

    #[test]
    fn hotkey_labels() {
        assert_eq!(with_hotkey("静音", Some(&"Ctrl+M".into())), "静音（Ctrl+M）");
        assert_eq!(with_hotkey("静音", Some(&" ".into())), "静音");
        assert_eq!(with_hotkey("静音", None), "静音");
    }
}
