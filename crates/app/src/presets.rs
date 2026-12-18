//! Share quality presets and `ShareOptions` construction.

use loopcast_core::audio::AudioTarget;
use loopcast_core::settings::ShareAudio;
use loopcast_core::share::ShareOptions;
use loopcast_core::sources::CaptureTarget;
use loopcast_core::video::VideoOptions;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Preset {
    /// Stored in `ShareSettings::preset`.
    pub key: &'static str,
    pub title: &'static str,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub mbps: f32,
}

pub const PRESETS: [Preset; 8] = [
    Preset {
        key: "720p30",
        title: "720p 30 FPS",
        max_width: 1280,
        max_height: 720,
        fps: 30,
        mbps: 3.0,
    },
    Preset {
        key: "720p60",
        title: "720p 60 FPS",
        max_width: 1280,
        max_height: 720,
        fps: 60,
        mbps: 6.0,
    },
    Preset {
        key: "1080p30",
        title: "1080p 30 FPS",
        max_width: 1920,
        max_height: 1080,
        fps: 30,
        mbps: 6.0,
    },
    Preset {
        key: "1080p60",
        title: "1080p 60 FPS",
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        mbps: 8.0,
    },
    Preset {
        key: "1440p30",
        title: "1440p 30 FPS",
        max_width: 2560,
        max_height: 1440,
        fps: 30,
        mbps: 9.0,
    },
    Preset {
        key: "1440p60",
        title: "1440p 60 FPS",
        max_width: 2560,
        max_height: 1440,
        fps: 60,
        mbps: 14.0,
    },
    Preset {
        key: "source30",
        title: "原始分辨率 30 FPS",
        max_width: 4096,
        max_height: 4096,
        fps: 30,
        mbps: 14.0,
    },
    Preset {
        key: "source60",
        title: "原始分辨率 60 FPS",
        max_width: 4096,
        max_height: 4096,
        fps: 60,
        mbps: 20.0,
    },
];

pub fn preset_index(key: &str) -> usize {
    let key = match key {
        "source" => "source60",
        other => other,
    };
    PRESETS.iter().position(|p| p.key == key).unwrap_or(2)
}

pub const RESOLUTIONS: [&str; 4] = ["720p", "1080p", "1440p", "原始分辨率"];
pub const FRAME_RATES: [u32; 2] = [30, 60];

// Core profiles are ordered by resolution, then by frame rate.
pub fn preset_for(resolution: usize, frame_rate: usize) -> &'static Preset {
    &PRESETS[resolution * FRAME_RATES.len() + frame_rate]
}

pub fn bitrate_cap(preset: &Preset, manual: Option<f32>) -> f32 {
    manual
        .filter(|m| m.is_finite() && *m > 0.1)
        .unwrap_or(preset.mbps)
        .clamp(0.5, 50.)
}

pub fn bitrate_summary(preset: &Preset, manual: Option<f32>) -> String {
    let cap = bitrate_cap(preset, manual);
    let source = if manual.is_some_and(|m| m.is_finite() && m > 0.1) {
        "手动设置"
    } else {
        "自动"
    };
    format!("码率上限 {cap} Mbps（{source}）")
}

pub const AUDIO_CHOICES: [(ShareAudio, &str); 3] = [
    (ShareAudio::App, "应用声音"),
    (ShareAudio::System, "系统声音"),
    (ShareAudio::None, "不共享声音"),
];

pub fn audio_index(a: ShareAudio) -> usize {
    AUDIO_CHOICES.iter().position(|(c, _)| *c == a).unwrap_or(0)
}

/// What the user picked in the share dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PickedSource {
    pub target: CaptureTarget,
    /// Owning process of a window source.
    pub pid: Option<u32>,
}

/// Loopback target: "system" always excludes our own process tree so other
/// people's voices (played by loopcast) are not sent back; "app" captures the
/// window's process tree and falls back to system for monitors.
pub fn audio_target(choice: ShareAudio, source: &PickedSource, own_pid: u32) -> Option<AudioTarget> {
    match choice {
        ShareAudio::None => None,
        ShareAudio::System => Some(AudioTarget::ExcludeTree(own_pid)),
        ShareAudio::App => match source.target {
            CaptureTarget::Monitor(_) => Some(AudioTarget::ExcludeTree(own_pid)),
            // Never widen an app-only selection to the whole desktop.
            CaptureTarget::Window(_) => source
                .pid
                .filter(|&pid| pid != 0 && pid != own_pid)
                .map(AudioTarget::IncludeTree),
        },
    }
}

pub fn share_options(
    source: &PickedSource,
    preset: &Preset,
    bitrate_mbps: Option<f32>,
    cursor: bool,
    audio: ShareAudio,
    gpu: Option<String>,
) -> ShareOptions {
    let mbps = bitrate_cap(preset, bitrate_mbps);
    let max = (mbps * 1_000_000.0) as u32;
    ShareOptions {
        video: VideoOptions {
            target: source.target,
            max_width: preset.max_width,
            max_height: preset.max_height,
            fps: preset.fps,
            max_bitrate_bps: max,
            min_bitrate_bps: 300_000.min(max),
            cursor,
            encoder: None,
            gpu,
        },
        // The QUIC sender encodes screen audio as 96 kbps Opus.
        audio: audio_target(audio, source, std::process::id()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_and_rate_round_trip_all_profiles() {
        for (row, resolution) in RESOLUTIONS.iter().enumerate() {
            for (rate, fps) in FRAME_RATES.iter().enumerate() {
                let preset = preset_for(row, rate);
                let prefix = if row == 3 { "source" } else { resolution };
                assert_eq!(preset.key, format!("{prefix}{fps}"));
                let index = preset_index(preset.key);
                assert_eq!((index / 2, index % 2), (row, rate));
                assert_eq!(preset.fps, *fps);
                assert_eq!(bitrate_cap(preset, None), preset.mbps);
                assert_eq!(bitrate_summary(preset, Some(12.5)), "码率上限 12.5 Mbps（手动设置）");
            }
        }
    }

    #[test]
    fn audio_targets() {
        let window = PickedSource {
            target: CaptureTarget::Window(1),
            pid: Some(42),
        };
        let monitor = PickedSource {
            target: CaptureTarget::Monitor(1),
            pid: None,
        };
        assert_eq!(
            audio_target(ShareAudio::App, &window, 7),
            Some(AudioTarget::IncludeTree(42))
        );
        assert_eq!(
            audio_target(ShareAudio::App, &monitor, 7),
            Some(AudioTarget::ExcludeTree(7))
        );
        assert_eq!(
            audio_target(ShareAudio::System, &window, 7),
            Some(AudioTarget::ExcludeTree(7))
        );
        assert_eq!(audio_target(ShareAudio::None, &window, 7), None);
        // Sharing one of our own windows must not loop our playback back.
        let own = PickedSource {
            target: CaptureTarget::Window(2),
            pid: Some(7),
        };
        assert_eq!(audio_target(ShareAudio::App, &own, 7), None);
        let unknown = PickedSource { pid: None, ..window };
        assert_eq!(audio_target(ShareAudio::App, &unknown, 7), None);
    }

    #[test]
    fn options_from_preset() {
        let src = PickedSource {
            target: CaptureTarget::Monitor(3),
            pid: None,
        };
        let p = &PRESETS[preset_index("720p60")];
        let o = share_options(&src, p, None, false, ShareAudio::None, None);
        assert_eq!((o.video.max_width, o.video.fps), (1280, 60));
        assert_eq!(o.video.max_bitrate_bps, 6_000_000);
        assert_eq!(o.video.encoder, None);
        assert_eq!(o.video.gpu, None);
        assert!(!o.video.cursor && o.audio.is_none());
        let o = share_options(
            &src,
            p,
            Some(12.0),
            true,
            ShareAudio::System,
            Some("NVIDIA GeForce RTX 4070 Laptop GPU".into()),
        );
        assert_eq!(o.video.max_bitrate_bps, 12_000_000);
        assert_eq!(o.video.gpu.as_deref(), Some("NVIDIA GeForce RTX 4070 Laptop GPU"));
        assert_eq!(PRESETS[2].key, "1080p30");
        assert_eq!(preset_index("bogus"), preset_index("1080p30"));
        assert_eq!(preset_index("source"), preset_index("source60"));
        assert_eq!(PRESETS[preset_index("source")].key, "source60");
    }
}

#[cfg(test)]
mod preset_tests {
    use super::PRESETS;
    use loopcast_core::video::Profile;

    #[test]
    fn presets_match_core_profiles() {
        assert_eq!(PRESETS.len(), Profile::ALL.len());
        for (p, expected) in PRESETS.iter().zip(Profile::ALL.iter()) {
            let profile = Profile::parse(p.key).expect("preset key is a core profile label");
            assert_eq!(profile, *expected, "{}", p.key);
            let (w, h, fps, bps) = profile.params();
            assert_eq!((p.max_width, p.max_height, p.fps), (w, h, fps), "{}", p.key);
            assert_eq!((p.mbps * 1_000_000.0) as u32, bps, "{}", p.key);
        }
        assert_eq!(Profile::parse("source"), Some(Profile::Source60));
    }
}
