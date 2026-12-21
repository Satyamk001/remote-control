use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::{SharedRb, Consumer};
use std::sync::Arc;
use tracing::{info, error};

/// Sample rate of the PCM stream sent to viewers. Device loopback formats vary
/// wildly (192 kHz on many Windows machines); downsampling to 48 kHz cuts the
/// audio data-channel bandwidth by 4x versus streaming the device rate raw.
pub const STREAM_SAMPLE_RATE: u32 = 48_000;
pub const STREAM_CHANNELS: u16 = 2;

pub struct AudioCapture {
    _stream: cpal::Stream,
    pub consumer: Consumer<f32, Arc<SharedRb<f32, Vec<std::mem::MaybeUninit<f32>>>>>,
    pub sample_rate: u32,
    pub channels: u16,
}

/// Streaming stereo converter: interleaved device-rate f32 -> interleaved
/// 48 kHz stereo f32. Linear interpolation with cross-chunk state avoids clicks
/// at buffer boundaries and handles both downsampling (48/96/192 kHz devices)
/// and upsampling (44.1/32 kHz devices).
pub struct StereoResampler {
    in_channels: usize,
    step: f64,
    /// Next output sample position in cumulative input frames.
    pos: f64,
    total_frames: u64,
    prev: Option<[f32; 2]>,
}

impl StereoResampler {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let in_rate = if sample_rate == 0 { STREAM_SAMPLE_RATE } else { sample_rate };
        let in_channels = channels.max(1) as usize;
        Self {
            in_channels,
            step: in_rate as f64 / STREAM_SAMPLE_RATE as f64,
            pos: 0.0,
            total_frames: 0,
            prev: None,
        }
    }

    /// Convert one chunk of interleaved input samples. Returns interleaved
    /// stereo 48 kHz samples. A frame that needs the next chunk for its right
    /// neighbour is deferred, giving one input frame of latency.
    pub fn process(&mut self, samples: &[f32]) -> Vec<f32> {
        let ch = self.in_channels;
        let frame_count = samples.len() / ch;
        if frame_count == 0 {
            return Vec::new();
        }

        let mut stereo = Vec::with_capacity(frame_count);
        for i in 0..frame_count {
            let base = i * ch;
            let l = samples[base];
            let r = if ch >= 2 { samples[base + 1] } else { l };
            stereo.push([l, r]);
        }

        let start = self.total_frames as f64;
        let end = start + frame_count as f64;
        let mut out = Vec::with_capacity(
            ((end - start) / self.step).ceil() as usize * 2 + 2,
        );

        // Output positions p with floor(p) + 1 <= end - 1, i.e. p < end - 1.
        while self.pos < end - 1.0 {
            let floor = self.pos.floor();
            let idx = floor - start;
            let frac = (self.pos - floor) as f32;
            let left = if idx < 0.0 {
                self.prev.unwrap_or(stereo[0])
            } else {
                stereo[idx as usize]
            };
            let right = stereo[(idx + 1.0) as usize];
            out.push(left[0] + (right[0] - left[0]) * frac);
            out.push(left[1] + (right[1] - left[1]) * frac);
            self.pos += self.step;
        }

        self.prev = stereo.last().copied();
        self.total_frames += frame_count as u64;
        out
    }
}

impl AudioCapture {
    pub fn new() -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host.default_output_device()
            .ok_or_else(|| "Failed to find default output device for loopback".to_string())?;

        let config = device.default_output_config()
            .map_err(|e| format!("Failed to get output config: {}", e))?;
            
        info!("Audio capture format: {:?}", config);

        let sample_rate = config.sample_rate().0;
        let channels = config.channels();

        // Ring buffer to pass audio data from the cpal thread to the WebRTC
        // thread. Size for at least a second even at 192 kHz stereo.
        let ring = SharedRb::new((sample_rate as usize).max(48_000) * channels as usize);
        let (mut producer, consumer) = ring.split();

        let stream = match config.sample_format() {
            cpal::SampleFormat::F32 => {
                device.build_input_stream(
                    &config.into(),
                    move |data: &[f32], _: &_| {
                        let _ = producer.push_slice(data);
                    },
                    |err| error!("Audio capture error: {}", err),
                    None
                )
            },
            _ => {
                // To keep the MVP simple, we only support F32, which is the most common for WASAPI loopback
                return Err("Unsupported audio format. Requires F32.".to_string());
            }
        }.map_err(|e| format!("Failed to build stream: {}", e))?;

        stream.play().map_err(|e| format!("Failed to start stream: {}", e))?;

        Ok(Self {
            _stream: stream,
            consumer,
            sample_rate,
            channels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsamples_192k_stereo_to_48k() {
        let mut r = StereoResampler::new(192_000, 2);
        let mut out = Vec::new();
        for chunk in 0..47 {
            let mut samples = Vec::with_capacity(4096 * 2);
            for i in 0..4096 {
                let n = (chunk * 4096 + i) as f32;
                samples.push(n);
                samples.push(-n);
            }
            out.extend(r.process(&samples));
        }
        // 47 * 4096 / 4 = 48128 output frames, minus at most one deferred.
        let frames = out.len() / 2;
        assert!((48_126..=48_128).contains(&frames), "frames={frames}");
        assert!(out[0] == 0.0 && out[1] == 0.0);
        assert!(out[2] == 4.0 && out[3] == -4.0);
        assert!(out[4] == 8.0 && out[5] == -8.0);
    }

    #[test]
    fn downmixes_mono_to_stereo() {
        let mut r = StereoResampler::new(48_000, 1);
        let samples: Vec<f32> = (0..10).map(|i| i as f32).collect();
        // The last input frame is deferred until the next chunk arrives.
        let first = r.process(&samples);
        assert_eq!(first.len() / 2, 9);
        assert_eq!(&first[..4], &[0.0, 0.0, 1.0, 1.0]);
        let second: Vec<f32> = (10..20).map(|i| i as f32).collect();
        let out = r.process(&second);
        assert_eq!(out.len() / 2, 10);
        assert_eq!(&out[..2], &[9.0, 9.0]);
        assert_eq!(&out[out.len() - 2..], &[18.0, 18.0]);
    }

    #[test]
    fn upsamples_44k1_to_48k() {
        let mut r = StereoResampler::new(44_100, 2);
        let mut out = Vec::new();
        for _ in 0..12 {
            let samples = vec![0.5f32; 4100 * 2];
            out.extend(r.process(&samples));
        }
        let frames = out.len() / 2;
        // 49200 input frames at 44.1k -> ~53550 output frames.
        assert!((53_500..=53_600).contains(&frames), "frames={frames}");
    }
}
