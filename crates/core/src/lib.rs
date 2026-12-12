//! loopcast core: capture a Windows monitor or window with its process audio,
//! encode with the GPU's H.264 encoder and publish to a LiveKit room.

#![cfg(windows)]

pub use livekit;

pub mod audio;
pub mod capture;
mod com;
pub mod convert;
pub mod encoder;
pub mod gpu;
pub mod h264;
mod p2p;
pub mod room;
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
