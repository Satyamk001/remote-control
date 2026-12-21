//! Encoder wrappers used by the generic streaming pipeline.
//!
//! The real implementation lives in [`crate::h264::H264Encoder`]: on Windows it
//! prefers Media Foundation hardware encoder MFTs (Intel Quick Sync, NVIDIA
//! NVENC, AMD AMF) and transparently falls back to OpenH264 when hardware is
//! unavailable or fails.

use crate::{error::VideoError, h264::H264Encoder, EncodedFrame, VideoEncoder};
use screen_capture::Frame;

/// H.264 encoder that uses hardware acceleration when available and falls back
/// to OpenH264 automatically.
pub struct HardwareVideoEncoder {
    inner: H264Encoder,
}

impl HardwareVideoEncoder {
    pub fn new() -> Result<Self, VideoError> {
        Ok(Self {
            inner: H264Encoder::new()?,
        })
    }
}

impl VideoEncoder for HardwareVideoEncoder {
    fn encode(&mut self, frame: &Frame) -> Result<EncodedFrame, VideoError> {
        self.inner.encode(frame)
    }

    fn codec_name(&self) -> String {
        self.inner.codec_label()
    }
}

/// Explicit OpenH264 software encoder (no hardware probe).
pub struct SoftwareVideoEncoder {
    inner: H264Encoder,
}

impl SoftwareVideoEncoder {
    pub fn new() -> Result<Self, VideoError> {
        Ok(Self {
            inner: H264Encoder::new_software()?,
        })
    }
}

impl VideoEncoder for SoftwareVideoEncoder {
    fn encode(&mut self, frame: &Frame) -> Result<EncodedFrame, VideoError> {
        self.inner.encode(frame)
    }

    fn codec_name(&self) -> String {
        self.inner.codec_label()
    }
}

/// Build the best available encoder, falling back to MJPEG only if even the
/// software H.264 encoder cannot be initialized.
pub fn create_best_encoder() -> Box<dyn VideoEncoder + Send> {
    match H264Encoder::new() {
        Ok(encoder) => Box::new(encoder),
        Err(error) => {
            tracing::error!(
                "H.264 encoder init failed ({}); falling back to MJPEG.",
                error
            );
            Box::new(crate::jpeg::JpegEncoder::new(70))
        }
    }
}
