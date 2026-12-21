/// Hardware encoder MFTs may limit the number of concurrent sessions, so
/// Windows tests that activate one serialize on this lock.
#[cfg(all(test, windows))]
pub(crate) static HARDWARE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub mod error;
pub mod packetizer;
pub mod encoder;
pub mod h264;
mod h264_util;
#[cfg(windows)]
pub mod h264_mf;
pub mod jpeg;
pub mod decoder;
pub mod renderer;

use error::VideoError;
use screen_capture::Frame;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub frame_id: u32,
    pub timestamp_ms: u64,
    pub data: Vec<u8>,
    pub is_keyframe: bool,
}

pub trait VideoEncoder {
    fn encode(&mut self, frame: &Frame) -> Result<EncodedFrame, VideoError>;

    /// Human-readable label for the encoder actually in use (for example
    /// "H.264 (Intel® Quick Sync Video H.264 Encoder MFT)" or
    /// "H.264 (OpenH264)"). Used for live diagnostics and host telemetry.
    fn codec_name(&self) -> String {
        "unknown".to_string()
    }
}

pub trait VideoDecoder {
    fn decode(&mut self, encoded_frame: &EncodedFrame) -> Result<Frame, VideoError>;
}

pub trait Renderer {
    fn render(&mut self, frame: &Frame) -> Result<(), VideoError>;
}

#[derive(Debug, Default)]
pub struct Diagnostics {
    pub fps: f64,
    pub bitrate_kbps: f64,
    pub packet_loss_percent: f64,
    pub capture_latency: Duration,
    pub encode_latency: Duration,
    pub network_latency: Duration,
    pub decode_latency: Duration,
    pub render_latency: Duration,
    pub total_latency: Duration,
}
