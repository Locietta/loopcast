//! loopcast core: capture a Windows monitor or window with its process audio,
//! encode with the GPU's H.264 encoder and publish to a LiveKit room.

#![cfg(windows)]

pub use livekit;

pub mod audio;
pub mod capture;
pub mod convert;
pub mod encoder;
pub mod gpu;
pub mod h264;
pub mod room;
pub mod session;
pub mod settings;
pub mod share;
pub mod sources;
pub mod token;
pub mod video;
pub mod view;
pub mod voice;

/// Removes proxy environment variables from this process.
///
/// All loopcast traffic is intranet-only, and LiveKit's signaling honours
/// `HTTPS_PROXY` but not `NO_PROXY`, so a developer/Clash proxy variable would
/// break the connection.
///
/// # Safety
/// Call at startup, before any other thread exists (see [`std::env::remove_var`]).
pub unsafe fn clear_proxy_env() {
    for k in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        unsafe { std::env::remove_var(k) };
    }
}

/// Encoding presets offered to users.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    P1080_30,
    P1080_60,
    P720_60,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::P1080_30, Profile::P720_60, Profile::P1080_60];

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "1080p30" => Some(Self::P1080_30),
            "1080p60" => Some(Self::P1080_60),
            "720p60" => Some(Self::P720_60),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::P1080_30 => "1080p30",
            Self::P1080_60 => "1080p60",
            Self::P720_60 => "720p60",
        }
    }

    /// (max width, max height, fps, default bitrate in bit/s)
    pub fn params(self) -> (u32, u32, u32, u32) {
        match self {
            Self::P1080_30 => (1920, 1080, 30, 6_000_000),
            Self::P1080_60 => (1920, 1080, 60, 8_000_000),
            Self::P720_60 => (1280, 720, 60, 6_000_000),
        }
    }
}
