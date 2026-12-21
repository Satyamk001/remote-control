//! H.264 encoding facade: hardware Media Foundation encoder MFTs
//! (NVENC / Quick Sync / AMF) on Windows with automatic OpenH264 software
//! fallback.
//!
//! Takes BGRA frames from the DXGI capturer and produces Annex-B H.264 NAL
//! units. Hardware encoding is attempted lazily on the first frame (its MFT
//! needs the frame dimensions); if no hardware encoder is installed, configured,
//! or usable for the frame size, the encoder falls back to OpenH264. A hardware
//! failure during encoding degrades to OpenH264 for the rest of the encoder's
//! lifetime instead of interrupting the stream.

use crate::{error::VideoError, EncodedFrame, VideoEncoder};
use openh264::encoder::{Encoder, FrameType};
use openh264::formats::{BgraSliceU8, YUVBuffer};
use screen_capture::Frame;
use std::time::{Duration, Instant};

#[cfg(windows)]
const HARDWARE_FPS: u32 = 60;

#[cfg(windows)]
enum HardwareState {
    /// Hardware is available; wait for the first frame to learn its size.
    Pending,
    Ready {
        encoder: crate::h264_mf::MfH264Encoder,
        width: u32,
        height: u32,
    },
    /// No hardware encoder available, disabled, or it failed; use OpenH264.
    Disabled,
}

pub struct H264Encoder {
    software: Option<SoftwareH264Encoder>,
    #[cfg(windows)]
    hardware: HardwareState,
    frame_id: u32,
    /// Wall-clock time of the last forced IDR. Hardware MFTs get an explicit
    /// force-keyframe command at the same cadence as OpenH264's intra refresh.
    last_keyframe: Instant,
    keyframe_period: Duration,
    forced_keyframe: bool,
}

impl H264Encoder {
    /// Create a new encoder. On Windows with a hardware H.264 encoder MFT
    /// available, that path is used and OpenH264 is only initialized if needed
    /// as a fallback. Otherwise OpenH264 is initialized immediately.
    ///
    /// Set `REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER=1` to force software
    /// encoding (useful for compatibility testing or machines with a broken
    /// vendor MFT).
    pub fn new() -> Result<Self, VideoError> {
        let mut encoder = Self::empty();

        #[cfg(windows)]
        {
            if hardware_encoding_disabled() {
                tracing::info!(
                    "Hardware H.264 encoding disabled by REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER; using OpenH264."
                );
            } else if crate::h264_mf::available() {
                tracing::info!(
                    "Media Foundation hardware H.264 encoder detected; it will be initialized on the first frame."
                );
                encoder.hardware = HardwareState::Pending;
                return Ok(encoder);
            } else {
                tracing::info!("No Media Foundation hardware H.264 encoder found; using OpenH264.");
            }
        }

        encoder.software = Some(SoftwareH264Encoder::new()?);
        tracing::info!("OpenH264 software H.264 encoder initialized.");
        Ok(encoder)
    }

    fn empty() -> Self {
        Self {
            software: None,
            #[cfg(windows)]
            hardware: HardwareState::Disabled,
            frame_id: 0,
            // Backdate so the first frame always requests an IDR immediately.
            last_keyframe: Instant::now() - Duration::from_secs(10),
            keyframe_period: Duration::from_millis(1000),
            forced_keyframe: true,
        }
    }

    /// Create an OpenH264-only encoder without probing for hardware MFTs.
    /// This is used by the explicit software-encoder wrapper and tests.
    pub fn new_software() -> Result<Self, VideoError> {
        let mut encoder = Self::empty();
        encoder.software = Some(SoftwareH264Encoder::new()?);
        tracing::info!("OpenH264 software H.264 encoder initialized.");
        Ok(encoder)
    }

    /// Name of the Media Foundation hardware encoder MFT currently in use, if
    /// any. `None` means the OpenH264 software path is active (or hardware is
    /// still waiting for the first frame's dimensions).
    /// Human-readable label for the encoder currently backing this instance.
    pub fn codec_label(&self) -> String {
        if let Some(name) = self.hardware_encoder_name() {
            return format!("H.264 ({})", name);
        }
        if self.software.is_some() {
            return "H.264 (OpenH264)".to_string();
        }
        "H.264 (initializing hardware)".to_string()
    }

    pub fn hardware_encoder_name(&self) -> Option<&str> {
        #[cfg(windows)]
        {
            if let HardwareState::Ready { encoder, .. } = &self.hardware {
                return Some(encoder.name());
            }
        }
        None
    }

    /// Force the next encoded frame to be an IDR keyframe. Used when a new
    /// viewer attaches and needs SPS/PPS + an intra frame to start decoding.
    pub fn request_keyframe(&mut self) {
        self.last_keyframe = Instant::now() - Duration::from_secs(10);
        self.forced_keyframe = true;
        if let Some(software) = &mut self.software {
            software.request_keyframe();
        }
    }

    fn take_force_keyframe(&mut self) -> bool {
        let force = self.forced_keyframe || self.last_keyframe.elapsed() >= self.keyframe_period;
        if force {
            self.forced_keyframe = false;
            self.last_keyframe = Instant::now();
        }
        force
    }

    fn validate_frame(frame: &Frame) -> Result<(), VideoError> {
        let w = frame.width as usize;
        let h = frame.height as usize;
        if w == 0 || h == 0 || frame.data.len() < w * h * 4 {
            return Err(VideoError::EncodeError(format!(
                "invalid frame {}x{} ({} bytes)",
                frame.width,
                frame.height,
                frame.data.len()
            )));
        }
        Ok(())
    }

    fn finish_frame(&mut self, frame: &Frame, data: Vec<u8>, is_keyframe: bool) -> EncodedFrame {
        self.frame_id = self.frame_id.wrapping_add(1);
        if self.frame_id <= 3 {
            tracing::info!(
                "H264 frame {}: keyframe={} ({} bytes)",
                self.frame_id,
                is_keyframe,
                data.len()
            );
        }
        EncodedFrame {
            frame_id: self.frame_id,
            timestamp_ms: frame.timestamp_ms,
            data,
            is_keyframe,
        }
    }

    fn ensure_software(&mut self) -> Result<(), VideoError> {
        if self.software.is_none() {
            tracing::info!("Initializing OpenH264 software H.264 encoder.");
            self.software = Some(SoftwareH264Encoder::new()?);
        }
        Ok(())
    }
}

impl VideoEncoder for H264Encoder {
    fn codec_name(&self) -> String {
        self.codec_label()
    }

    fn encode(&mut self, frame: &Frame) -> Result<EncodedFrame, VideoError> {
        Self::validate_frame(frame)?;

        #[cfg(windows)]
        {
            if !matches!(self.hardware, HardwareState::Disabled) {
                let needs_init = match &self.hardware {
                    HardwareState::Pending => true,
                    HardwareState::Ready { width, height, .. } => {
                        *width != frame.width || *height != frame.height
                    }
                    HardwareState::Disabled => false,
                };
                if needs_init {
                    if matches!(self.hardware, HardwareState::Ready { .. }) {
                        tracing::info!(
                            "Frame size is now {}x{}; reinitializing hardware H.264 encoder.",
                            frame.width,
                            frame.height
                        );
                        self.forced_keyframe = true;
                    }
                    let bitrate = hardware_bitrate(frame.width, frame.height, HARDWARE_FPS);
                    match crate::h264_mf::MfH264Encoder::new(
                        frame.width,
                        frame.height,
                        HARDWARE_FPS,
                        bitrate,
                    ) {
                        Ok(encoder) => {
                            tracing::info!(
                                "Hardware H.264 encoder initialized: {} ({}x{}, target {:.1} Mbps)",
                                encoder.name(),
                                frame.width,
                                frame.height,
                                bitrate as f64 / 1_000_000.0
                            );
                            self.hardware = HardwareState::Ready {
                                encoder,
                                width: frame.width,
                                height: frame.height,
                            };
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Hardware H.264 encoder unavailable for {}x{} ({}); falling back to OpenH264.",
                                frame.width,
                                frame.height,
                                e
                            );
                            self.hardware = HardwareState::Disabled;
                        }
                    }
                }

                if matches!(self.hardware, HardwareState::Ready { .. }) {
                    let force_keyframe = self.take_force_keyframe();
                    let result = match &mut self.hardware {
                        HardwareState::Ready { encoder, .. } => {
                            encoder.encode(frame, force_keyframe)
                        }
                        _ => unreachable!("hardware state checked above"),
                    };
                    match result {
                        Ok(Some((data, is_keyframe))) => {
                            return Ok(self.finish_frame(frame, data, is_keyframe));
                        }
                        Ok(None) => {
                            // The MFT buffered the input and produced no access
                            // unit yet; the host loop ignores empty frames.
                            return Ok(EncodedFrame {
                                frame_id: self.frame_id,
                                timestamp_ms: frame.timestamp_ms,
                                data: Vec::new(),
                                is_keyframe: false,
                            });
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Hardware H.264 encode failed ({}); falling back to OpenH264.",
                                e
                            );
                            self.hardware = HardwareState::Disabled;
                            self.forced_keyframe = true;
                        }
                    }
                }
            }
        }

        self.ensure_software()?;
        let software = self.software.as_mut().expect("software encoder initialized");
        let (data, is_keyframe) = software.encode(frame)?;
        Ok(self.finish_frame(frame, data, is_keyframe))
    }
}

/// `REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER=1/true/yes/on` forces OpenH264.
#[cfg(windows)]
fn hardware_encoding_disabled() -> bool {
    std::env::var("REMOTE_CONTROL_DISABLE_HARDWARE_ENCODER")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Target CBR bitrate for the hardware encoder: about 10 Mbps at 1080p60,
/// clamped to [1, 16] Mbps. The sample timestamps are wall-clock based, so
/// lower actual frame rates simply produce fewer bits per second.
#[cfg(windows)]
fn hardware_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    let pixels = (width as u64).saturating_mul(height as u64);
    let bps = pixels
        .saturating_mul(fps.max(1) as u64)
        .checked_div(12)
        .unwrap_or(0);
    bps.clamp(1_000_000, 16_000_000) as u32
}

/// OpenH264 software encoder. OpenH264 picks up the resolution from the first
/// frame and re-initializes automatically if it changes.
struct SoftwareH264Encoder {
    encoder: Encoder,
    last_keyframe: Instant,
    keyframe_period: Duration,
}

impl SoftwareH264Encoder {
    fn new() -> Result<Self, VideoError> {
        let encoder = Encoder::new().map_err(|e| VideoError::EncodeError(e.to_string()))?;
        Ok(Self {
            encoder,
            last_keyframe: Instant::now() - Duration::from_secs(10),
            keyframe_period: Duration::from_millis(1000),
        })
    }

    fn request_keyframe(&mut self) {
        self.last_keyframe = Instant::now() - Duration::from_secs(10);
    }

    fn encode(&mut self, frame: &Frame) -> Result<(Vec<u8>, bool), VideoError> {
        let w = frame.width as usize;
        let h = frame.height as usize;
        if w == 0 || h == 0 || frame.data.len() < w * h * 4 {
            return Err(VideoError::EncodeError(format!(
                "invalid frame {}x{} ({} bytes)",
                frame.width,
                frame.height,
                frame.data.len()
            )));
        }

        // Force an IDR on the first frame and once per keyframe_period so any
        // viewer (including one joining mid-stream, even on a static screen)
        // can begin decoding promptly.
        if self.last_keyframe.elapsed() >= self.keyframe_period {
            self.encoder.force_intra_frame();
            self.last_keyframe = Instant::now();
        }

        // DXGI delivers BGRA8; OpenH264's BgraSliceU8 handles the channel order
        // and converts to the I420 the encoder expects.
        let bgra = BgraSliceU8::new(&frame.data[..w * h * 4], (w, h));
        let yuv = YUVBuffer::from_rgb_source(bgra);
        let bitstream = self
            .encoder
            .encode(&yuv)
            .map_err(|e| VideoError::EncodeError(e.to_string()))?;
        let frame_type = bitstream.frame_type();
        let is_keyframe = matches!(frame_type, FrameType::IDR | FrameType::I);
        Ok((bitstream.to_vec(), is_keyframe))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use screen_capture::PixelFormat;

    fn test_frame(width: u32, height: u32, phase: u8) -> Frame {
        let data = (0..width * height)
            .flat_map(|i| {
                [
                    255u8,
                    ((i % 64) as u8).wrapping_add(phase),
                    ((i % 251) as u8).wrapping_add(phase),
                    255u8,
                ]
            })
            .collect();
        Frame {
            data,
            width,
            height,
            pixel_format: PixelFormat::Bgra8,
            timestamp_ms: 1234 + phase as u64,
            monitor_id: 0,
        }
    }

    #[test]
    fn software_encoder_emits_decodable_annex_b_keyframe() {
        let mut encoder = SoftwareH264Encoder::new().unwrap();
        let (w, h) = (64u32, 64u32);
        let data = (0..w * h)
            .flat_map(|i| [0u8, (i % 251) as u8, 200u8, 255u8])
            .collect();
        let frame = Frame {
            data,
            width: w,
            height: h,
            pixel_format: PixelFormat::Bgra8,
            timestamp_ms: 42,
            monitor_id: 0,
        };
        let (bytes, keyframe) = encoder.encode(&frame).unwrap();
        assert!(keyframe);
        assert!(bytes.starts_with(&[0, 0, 0, 1]));
        let nals = crate::h264_util::nal_units(&bytes);
        let types: Vec<u8> = nals.iter().map(|nal| nal[0] & 0x1f).collect();
        assert!(
            types.contains(&7) && types.contains(&8) && types.contains(&5),
            "expected SPS/PPS/IDR, got {types:?}"
        );
    }

    #[test]
    fn encoder_facade_emits_framed_keyframe() {
        #[cfg(windows)]
        let _guard = crate::HARDWARE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut encoder = H264Encoder::new().unwrap();
        let frame = test_frame(128, 64, 0);
        let encoded = encoder.encode(&frame).unwrap();
        assert_eq!(encoded.frame_id, 1);
        assert_eq!(encoded.timestamp_ms, 1234);
        assert!(encoded.is_keyframe);
        assert!(!encoded.data.is_empty());
        assert!(!crate::h264_util::nal_units(&encoded.data).is_empty());

        #[cfg(windows)]
        if !hardware_encoding_disabled() && crate::h264_mf::available() {
            let name = encoder
                .hardware_encoder_name()
                .expect("hardware encoder should be auto-selected when available");
            eprintln!("H264Encoder selected hardware MFT: {name}");
        }

        // Explicit keyframe requests must produce an IDR on both backends.
        encoder.request_keyframe();
        let forced = encoder.encode(&frame).unwrap();
        assert!(forced.frame_id > encoded.frame_id);
        assert!(forced.is_keyframe, "request_keyframe should force an IDR");
        assert!(!forced.data.is_empty());
    }

    #[test]
    fn small_frame_falls_back_to_software() {
        #[cfg(windows)]
        let _guard = crate::HARDWARE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut encoder = H264Encoder::new().unwrap();
        // Hardware MFTs reject tiny pictures; the facade must transparently
        // use OpenH264 instead.
        let frame = test_frame(32, 32, 0);
        let encoded = encoder.encode(&frame).unwrap();
        assert!(encoded.is_keyframe);
        assert!(!encoded.data.is_empty());
        #[cfg(windows)]
        assert!(encoder.hardware_encoder_name().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn hardware_facade_reinitializes_on_resolution_change() {
        let _guard = crate::HARDWARE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if hardware_encoding_disabled() || !crate::h264_mf::available() {
            return;
        }
        let mut encoder = H264Encoder::new().unwrap();
        let first = encoder.encode(&test_frame(320, 180, 0)).unwrap();
        assert!(first.is_keyframe);
        let name = encoder
            .hardware_encoder_name()
            .expect("hardware encoder")
            .to_string();

        let second = encoder.encode(&test_frame(640, 360, 8)).unwrap();
        assert!(second.is_keyframe, "new resolution must start with an IDR");
        assert!(!second.data.is_empty());
        assert_eq!(encoder.hardware_encoder_name(), Some(name.as_str()));
        eprintln!("{name} reinitialized cleanly for 320x180 -> 640x360");
    }

    #[cfg(windows)]
    #[test]
    fn hardware_bitrate_targets_1080p60_within_bounds() {
        let bps = hardware_bitrate(1920, 1080, 60);
        assert!((9_000_000..=11_000_000).contains(&bps), "{bps}");
        assert_eq!(hardware_bitrate(64, 64, 60), 1_000_000);
        assert_eq!(hardware_bitrate(8192, 4320, 60), 16_000_000);
    }
}
