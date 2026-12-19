//! Small shared building blocks: avatars, the brand mark, status icons.

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use loopcast_core::room::{NetworkStats, ParticipantInfo, SignalLevel};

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

pub fn network_quality_label(level: SignalLevel) -> &'static str {
    match level {
        SignalLevel::Excellent => "极佳",
        SignalLevel::Good => "良好",
        SignalLevel::Fair => "一般",
        SignalLevel::Poor => "较差",
    }
}

pub fn network_color(level: SignalLevel, cx: &App) -> Hsla {
    let t = cx.theme();
    match level {
        SignalLevel::Excellent | SignalLevel::Good => t.success,
        SignalLevel::Fair => t.warning,
        SignalLevel::Poor => t.danger,
    }
}

/// Human-readable summary for tooltips and popovers, e.g. `"网络极佳 · 24 ms"`
/// or `"网络一般 · 135 ms · 丢包 2.5%"`.
pub fn network_summary(stats: NetworkStats) -> String {
    let label = network_quality_label(stats.signal_level());
    if stats.loss_ppm >= 1_000 {
        format!(
            "网络{label} · {} ms · 丢包 {:.1}%",
            stats.rtt_ms,
            stats.loss_ppm as f64 / 10_000.0
        )
    } else {
        format!("网络{label} · {} ms", stats.rtt_ms)
    }
}

/// Crisp 4-bar signal indicator (bar count + semantic color) using integer
/// pixel dimensions so bars stay sharp at 100% and 150% DPI scaling.
pub fn signal_bars(stats: NetworkStats, on_dark: bool, cx: &App) -> Div {
    let level = stats.signal_level();
    let active = network_color(level, cx);
    let inactive = if on_dark {
        white().opacity(0.28)
    } else {
        cx.theme().muted_foreground.opacity(0.28)
    };
    let bars = stats.bars();
    let heights = [3.0_f32, 6.0, 9.0, 12.0];
    let mut row = h_flex().flex_none().items_end().gap(px(2.)).h(px(12.));
    for (idx, h) in heights.into_iter().enumerate() {
        let lit = (idx as u8) < bars;
        row = row.child(
            div()
                .w(px(2.))
                .h(px(h))
                .rounded(px(1.))
                .bg(if lit { active } else { inactive }),
        );
    }
    row
}

/// Signal bars wrapped with a hover tooltip showing RTT and packet loss.
pub fn signal_indicator(id: impl Into<ElementId>, stats: NetworkStats, on_dark: bool, cx: &App) -> Stateful<Div> {
    let tip = SharedString::from(network_summary(stats));
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
        .child(signal_bars(stats, on_dark, cx))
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
    use super::{network_summary, with_hotkey};
    use loopcast_core::room::NetworkStats;

    #[test]
    fn hotkey_labels() {
        assert_eq!(with_hotkey("静音", Some(&"Ctrl+M".into())), "静音（Ctrl+M）");
        assert_eq!(with_hotkey("静音", Some(&" ".into())), "静音");
        assert_eq!(with_hotkey("静音", None), "静音");
    }

    #[test]
    fn network_summary_formats_quality_rtt_and_loss() {
        assert_eq!(
            network_summary(NetworkStats {
                rtt_ms: 22,
                loss_ppm: 0,
            }),
            "网络极佳 · 22 ms"
        );
        assert_eq!(
            network_summary(NetworkStats {
                rtt_ms: 145,
                loss_ppm: 25_000,
            }),
            "网络一般 · 145 ms · 丢包 2.5%"
        );
        assert_eq!(
            network_summary(NetworkStats {
                rtt_ms: 280,
                loss_ppm: 120_000,
            }),
            "网络较差 · 280 ms · 丢包 12.0%"
        );
    }
}
