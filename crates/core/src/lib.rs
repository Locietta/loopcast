//! Windows capture, hardware video, voice and QUIC rooms.

#![cfg(windows)]

pub mod audio;
pub mod bitstream;
pub mod capture;
mod com;
pub mod convert;
pub mod decoder;
pub mod encoder;
pub mod gpu;
pub mod h264;
pub mod quic;
pub mod room;
pub mod settings;
pub mod share;
pub mod sources;
pub(crate) mod timer;
pub mod video;
pub mod view;
pub mod voice;
