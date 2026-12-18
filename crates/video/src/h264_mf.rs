//! Hardware-accelerated H.264 encoding on Windows via Media Foundation's
//! vendor encoder MFTs (Intel Quick Sync, NVIDIA NVENC, AMD AMF).
//!
//! Captured BGRA/RGBA frames are converted to NV12 on the CPU and submitted to
//! an `IMFTransform`. Hardware MFTs are usually asynchronous, so input/output
//! readiness is driven through their event queue. Output is normalized to
//! Annex B with SPS/PPS before every IDR. Any error is returned to
//! [`crate::h264::H264Encoder`], which transparently falls back to OpenH264.
//!
//! The Media Foundation enumeration and asynchronous MFT event-loop approach
//! is adapted from glass-host's Media Foundation encoder
//! (https://github.com/Ntarasiuk/glass, MIT License, Copyright (c) 2026
//! Nathan Tarasiuk); see THIRD_PARTY_NOTICES.md.

#![cfg(windows)]

use crate::error::VideoError;
use crate::h264_util::{hardware_output_size, to_nv12, ParamSets};
use screen_capture::Frame;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::{ComInterface, GUID, PWSTR};
use windows::Win32::Foundation::{VARIANT_BOOL, VARIANT_TRUE};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_High, eAVEncH264VProfile_Main, ICodecAPI,
    IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFNominalRange_16_235, MFSTARTUP_LITE, MFStartup, MFTEnumEx,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFVideoTransferMatrix_BT601, MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION, METransformHaveOutput, METransformNeedInput, CODECAPI_AVEncCommonBufferSize,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};

type MfResult<T> = Result<T, String>;

trait ResultExt<T> {
    fn ctx(self, what: &str) -> MfResult<T>;
}

impl<T> ResultExt<T> for windows::core::Result<T> {
    fn ctx(self, what: &str) -> MfResult<T> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

/// Periodic GOP fallback; the facade also explicitly forces a keyframe every
/// second (matching the OpenH264 path) via `CODECAPI_AVEncVideoForceKeyFrame`.
const MAX_GOP_FRAMES: u32 = 900;
/// How long to wait for a frame's output after the first frame. Hardware MFTs
/// in low-latency mode answer in a few milliseconds, so this only trips when
/// an encoder has stalled.
const OUTPUT_TIMEOUT: Duration = Duration::from_millis(500);
/// The first frame gets longer: some encoders initialize their session while
/// processing it.
const FIRST_OUTPUT_TIMEOUT: Duration = Duration::from_secs(3);
/// Between polls of an asynchronous MFT's event queue. Kept short because a
/// 60 fps frame budget is only 16.7 ms and the MFT posts NeedInput/HaveOutput as
/// separate events.
const EVENT_POLL: Duration = Duration::from_micros(100);
/// Number of NV12 input samples kept alive for reuse. Rotating three samples
/// avoids allocating/copying a new 1080p COM buffer every frame while staying
/// safe if a driver holds an input sample slightly past the output event.
const INPUT_POOL_SIZE: usize = 3;

/// Media Foundation startup is process-wide; keep it alive for the process
/// lifetime (the host uses video encoding until it exits).
fn startup() -> MfResult<()> {
    static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
    STARTED
        .get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|e| format!("MFStartup: {e}")) })
        .clone()
}

/// Joins the calling thread to the multithreaded COM apartment. An existing
/// apartment is left alone if the call reports a mode mismatch.
fn com_init() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    DONE.with(|done| {
        if !done.replace(true) {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
        }
    });
}

/// Enumerate registered hardware H.264 encoder MFTs, best first.
fn hardware_encoders() -> MfResult<Vec<(IMFActivate, String)>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let (mut list, mut count): (*mut Option<IMFActivate>, u32) = (std::ptr::null_mut(), 0);
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input as *const _),
            Some(&output as *const _),
            &mut list,
            &mut count,
        )
        .ctx("MFTEnumEx")?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let found = std::slice::from_raw_parts_mut(list, count as usize)
            .iter_mut()
            .filter_map(Option::take)
            .map(|activate| {
                let name = friendly_name(&activate)
                    .unwrap_or_else(|| "hardware H.264 encoder".to_string());
                (activate, name)
            })
            .collect();
        CoTaskMemFree(Some(list as *const _));
        Ok(found)
    }
}

fn friendly_name(activate: &IMFActivate) -> Option<String> {
    let (mut name, mut len) = (PWSTR::null(), 0u32);
    unsafe {
        activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut name, &mut len)
            .ok()?;
        let text = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const _));
        text
    }
}

/// Whether any hardware H.264 encoder MFT is installed. Cached for the process.
pub(crate) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        com_init();
        if let Err(e) = startup() {
            tracing::debug!("Media Foundation unavailable: {e}");
            return false;
        }
        match hardware_encoders() {
            Ok(list) => !list.is_empty(),
            Err(e) => {
                tracing::debug!("Media Foundation hardware encoder enumeration failed: {e}");
                false
            }
        }
    })
}

fn variant_u32(value: u32) -> VARIANT {
    let mut variant = VARIANT::default();
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    variant
}

fn variant_bool(value: bool) -> VARIANT {
    let mut variant = VARIANT::default();
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value {
            VARIANT_TRUE
        } else {
            VARIANT_BOOL(0)
        };
    }
    variant
}

/// Sets an optional encoder property; vendor MFTs treat most of these as hints.
fn set_codec(codec: &ICodecAPI, api: &GUID, value: VARIANT, what: &str) -> bool {
    match unsafe { codec.SetValue(api, &value) } {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!("Hardware H.264 encoder: {what} not set: {e}");
            false
        }
    }
}

/// VBV buffer size: two frames at the target bitrate, so one complex frame
/// cannot spend a whole second of the link budget.
fn buffer_bits(bps: u32, fps: u32) -> u32 {
    (bps / fps.max(1)).max(1).saturating_mul(2)
}

fn pack(hi: u32, lo: u32) -> u64 {
    (hi as u64) << 32 | lo as u64
}

/// An activated hardware H.264 encoder MFT.
pub(crate) struct MfH264Encoder {
    activate: IMFActivate,
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    /// Asynchronous MFTs' event queue; `None` for synchronous ones.
    events: Option<IMFMediaEventGenerator>,
    /// Inputs requested by the MFT (`METransformNeedInput`) not yet supplied.
    wants_input: u32,
    /// True when the MFT allocates output samples; otherwise we provide one.
    provides_samples: bool,
    output_size: u32,
    div: usize,
    out: (usize, usize),
    fps: u32,
    sets: ParamSets,
    started: Instant,
    last_time: i64,
    frames: u64,
    input_pool: Vec<IMFSample>,
    input_cursor: usize,
    name: String,
}

// The encoder is created, driven, and dropped on the dedicated blocking capture
// thread. It is boxed as `dyn VideoEncoder + Send` so Rust requires `Send`, but
// it is never moved between threads after COM activation.
unsafe impl Send for MfH264Encoder {}

impl MfH264Encoder {
    pub(crate) fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> Result<Self, VideoError> {
        let (out_w, out_h, div) = hardware_output_size(width, height).ok_or_else(|| {
            VideoError::EncodeError(format!(
                "{}x{} is outside Media Foundation hardware encoder limits",
                width, height
            ))
        })?;
        com_init();
        startup().map_err(VideoError::EncodeError)?;
        let encoders = hardware_encoders().map_err(VideoError::EncodeError)?;
        if encoders.is_empty() {
            return Err(VideoError::EncodeError(
                "no hardware H.264 encoder MFT installed".to_string(),
            ));
        }
        let mut errors = Vec::new();
        for (activate, name) in encoders {
            match Self::open(
                activate,
                &name,
                (out_w, out_h),
                div,
                fps.max(1),
                bitrate,
            ) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        Err(VideoError::EncodeError(format!(
            "hardware H.264 encoder init failed: {}",
            errors.join("; ")
        )))
    }

    fn open(
        activate: IMFActivate,
        name: &str,
        out: (usize, usize),
        div: usize,
        fps: u32,
        bitrate: u32,
    ) -> MfResult<Self> {
        let transform: IMFTransform = unsafe { activate.ActivateObject() }.ctx("ActivateObject")?;
        let codec: Option<ICodecAPI> = transform.cast().ok();
        let mut this = Self {
            activate,
            transform: transform.clone(),
            codec,
            events: None,
            wants_input: 0,
            provides_samples: false,
            output_size: 0,
            div,
            out,
            fps,
            sets: ParamSets::default(),
            started: Instant::now(),
            last_time: -1,
            frames: 0,
            input_pool: Vec::with_capacity(INPUT_POOL_SIZE),
            input_cursor: 0,
            name: name.to_string(),
        };

        unsafe {
            if let Ok(attrs) = transform.GetAttributes() {
                // Asynchronous MFTs refuse processing calls until unlocked.
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .ctx("unlocking async MFT")?;
                    this.events = Some(
                        transform
                            .cast::<IMFMediaEventGenerator>()
                            .ctx("async MFT without an event queue")?,
                    );
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
        }

        // Rate control has to be set before media types on some encoders.
        if let Some(codec) = &this.codec {
            set_codec(
                codec,
                &CODECAPI_AVLowLatencyMode,
                variant_bool(true),
                "low latency",
            );
            set_codec(
                codec,
                &CODECAPI_AVEncCommonRateControlMode,
                variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
                "CBR",
            );
            set_codec(
                codec,
                &CODECAPI_AVEncCommonMeanBitRate,
                variant_u32(bitrate),
                "bitrate",
            );
            set_codec(
                codec,
                &CODECAPI_AVEncCommonBufferSize,
                variant_u32(buffer_bits(bitrate, fps)),
                "buffer size",
            );
            set_codec(
                codec,
                &CODECAPI_AVEncMPVGOPSize,
                variant_u32(MAX_GOP_FRAMES),
                "GOP size",
            );
            set_codec(
                codec,
                &CODECAPI_AVEncMPVDefaultBPictureCount,
                variant_u32(0),
                "no B-frames",
            );
        }

        unsafe {
            this.set_output_type(bitrate)?;
            this.set_input_type()?;
        }
        let info = unsafe { transform.GetOutputStreamInfo(0) }.ctx("GetOutputStreamInfo")?;
        let provides_flags =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        this.provides_samples = info.dwFlags & provides_flags != 0;
        this.output_size = info.cbSize.max((out.0 * out.1 * 3 / 2) as u32);
        tracing::debug!(
            "Media Foundation encoder {}: async={} provides_output_samples={} output_buffer_size={}",
            this.name,
            this.events.is_some(),
            this.provides_samples,
            this.output_size
        );
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("begin streaming")?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("start of stream")?;
        }
        Ok(this)
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// H.264 output type: High profile where accepted, then Main, then leave
    /// profile unset to let the MFT choose.
    unsafe fn set_output_type(&self, bitrate: u32) -> MfResult<()> {
        let (w, h) = self.out;
        let mut last = None;
        for profile in [
            Some(eAVEncH264VProfile_High.0),
            Some(eAVEncH264VProfile_Main.0),
            None,
        ] {
            let result = (|| -> MfResult<()> {
                unsafe {
                    let t = MFCreateMediaType().ctx("MFCreateMediaType")?;
                    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                        .ctx("output major type")?;
                    t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                        .ctx("output subtype")?;
                    t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)
                        .ctx("output bitrate")?;
                    t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w as u32, h as u32))
                        .ctx("output frame size")?;
                    t.SetUINT64(&MF_MT_FRAME_RATE, pack(self.fps, 1))
                        .ctx("output frame rate")?;
                    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
                        .ctx("output pixel aspect ratio")?;
                    t.SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    )
                    .ctx("output interlace mode")?;
                    if let Some(profile) = profile {
                        t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile as u32)
                            .ctx("output profile")?;
                    }
                    self.transform
                        .SetOutputType(0, &t, 0)
                        .ctx("SetOutputType (H.264)")
                }
            })();
            match result {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap_or_else(|| "SetOutputType (H.264): no profile negotiated".to_string()))
    }

    /// NV12 input at the negotiated output size. Some MFTs only accept a type
    /// built from their own offered list, so fall back to that when needed.
    unsafe fn set_input_type(&self) -> MfResult<()> {
        let (w, h) = self.out;
        let fill = |t: &IMFMediaType| -> MfResult<()> {
            unsafe {
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w as u32, h as u32))
                    .ctx("input frame size")?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(self.fps, 1))
                    .ctx("input frame rate")?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))
                    .ctx("input pixel aspect ratio")?;
                t.SetUINT32(
                    &MF_MT_INTERLACE_MODE,
                    MFVideoInterlace_Progressive.0 as u32,
                )
                .ctx("input interlace mode")?;
                // Matches the BT.601 limited-range NV12 conversion in h264_util.
                let _ = t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
                let _ = t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT601.0 as u32);
                Ok(())
            }
        };

        unsafe {
            let t = MFCreateMediaType().ctx("MFCreateMediaType")?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .ctx("input major type")?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .ctx("input subtype")?;
            fill(&t)?;
            let first_error = match self.transform.SetInputType(0, &t, 0) {
                Ok(()) => return Ok(()),
                Err(e) => format!("SetInputType (NV12): {e}"),
            };
            for index in 0u32.. {
                let Ok(offered) = self.transform.GetInputAvailableType(0, index) else {
                    break;
                };
                if offered.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    fill(&offered)?;
                    return self
                        .transform
                        .SetInputType(0, &offered, 0)
                        .ctx("SetInputType (offered NV12)");
                }
            }
            Err(first_error)
        }
    }

    /// Encode one frame. `force_keyframe` asks the encoder for an IDR on this
    /// input. Returns `None` when the MFT buffered input without producing an
    /// output access unit yet.
    pub(crate) fn encode(
        &mut self,
        frame: &Frame,
        force_keyframe: bool,
    ) -> MfResult<Option<(Vec<u8>, bool)>> {
        let sample = self.input_sample(frame)?;
        if force_keyframe {
            if let Some(codec) = &self.codec {
                set_codec(
                    codec,
                    &CODECAPI_AVEncVideoForceKeyFrame,
                    variant_u32(1),
                    "force keyframe",
                );
            }
        }
        let timeout = if self.frames == 0 {
            FIRST_OUTPUT_TIMEOUT
        } else {
            OUTPUT_TIMEOUT
        };
        self.frames += 1;
        let data = match self.events.is_some() {
            true => self.encode_async(&sample, timeout)?,
            false => self.encode_sync(&sample)?,
        };
        if data.is_empty() {
            return Ok(None);
        }
        if !self.sets.known() {
            self.learn_sequence_header();
        }
        let (data, keyframe) = self.sets.fix(data);
        Ok(Some((data, keyframe)))
    }

    /// Convert the frame to NV12 inside a pooled Media Foundation memory buffer
    /// and return a wall-clock-timed sample ready for `ProcessInput`.
    fn input_sample(&mut self, frame: &Frame) -> MfResult<IMFSample> {
        let (w, h) = self.out;
        let len = w * h * 3 / 2;
        let mut time = self.started.elapsed().as_nanos() as i64 / 100;
        if time <= self.last_time {
            time = self.last_time + 1;
        }
        self.last_time = time;

        let sample = if self.input_pool.len() < INPUT_POOL_SIZE {
            let buffer = unsafe { MFCreateMemoryBuffer(len as u32) }.ctx("MFCreateMemoryBuffer")?;
            let sample = unsafe { MFCreateSample() }.ctx("MFCreateSample")?;
            unsafe { sample.AddBuffer(&buffer).ctx("AddBuffer")? };
            self.input_pool.push(sample.clone());
            sample
        } else {
            let sample = self.input_pool[self.input_cursor % self.input_pool.len()].clone();
            self.input_cursor = self.input_cursor.wrapping_add(1);
            sample
        };
        let buffer = unsafe { sample.GetBufferByIndex(0) }.ctx("GetBufferByIndex")?;
        let mut ptr = std::ptr::null_mut();
        unsafe { buffer.Lock(&mut ptr, None, None) }.ctx("Lock input buffer")?;
        let convert = if ptr.is_null() {
            Err(VideoError::EncodeError(
                "MFCreateMemoryBuffer returned a null pointer".to_string(),
            ))
        } else {
            let dst = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
            to_nv12(frame, self.div, (w, h), dst)
        };
        let unlock = unsafe { buffer.Unlock() }.ctx("Unlock input buffer");
        convert.map_err(|e| format!("NV12 conversion: {e}"))?;
        unlock?;
        unsafe {
            buffer
                .SetCurrentLength(len as u32)
                .ctx("SetCurrentLength")?;
            sample.SetSampleTime(time).ctx("SetSampleTime")?;
            sample
                .SetSampleDuration(10_000_000 / self.fps as i64)
                .ctx("SetSampleDuration")?;
        }
        Ok(sample)
    }

    fn encode_sync(&mut self, sample: &IMFSample) -> MfResult<Vec<u8>> {
        unsafe { self.transform.ProcessInput(0, sample, 0) }.ctx("ProcessInput")?;
        let mut data = Vec::new();
        while let Some(out) = self.output()? {
            data.extend_from_slice(&out);
        }
        Ok(data)
    }

    /// Drive an asynchronous MFT: wait for `METransformNeedInput`, submit the
    /// sample, then drain output in response to `METransformHaveOutput`.
    fn encode_async(&mut self, sample: &IMFSample, timeout: Duration) -> MfResult<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let mut data = Vec::new();
        let mut given = false;
        loop {
            if !given && self.wants_input > 0 {
                unsafe { self.transform.ProcessInput(0, sample, 0) }.ctx("ProcessInput")?;
                self.wants_input -= 1;
                given = true;
            }
            match self.next_event()? {
                Some(kind) if kind == METransformNeedInput.0 as u32 => self.wants_input += 1,
                Some(kind) if kind == METransformHaveOutput.0 as u32 => {
                    if let Some(out) = self.output()? {
                        data.extend_from_slice(&out);
                    }
                }
                Some(kind) => tracing::debug!("hardware encoder event type {kind}"),
                None if given && !data.is_empty() => return Ok(data),
                None if Instant::now() >= deadline => {
                    return Err(format!(
                        "hardware encoder produced no output within {} ms",
                        timeout.as_millis()
                    ));
                }
                None => std::thread::sleep(EVENT_POLL),
            }
        }
    }

    /// Next event type from an asynchronous MFT's queue, if one is waiting.
    fn next_event(&self) -> MfResult<Option<u32>> {
        let events = self.events.as_ref().expect("async MFT");
        match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => {
                let kind = unsafe { event.GetType() }.ctx("GetType")?;
                if kind == 1 {
                    // MEError (value 1): log the HRESULT for diagnostics; the
                    // enclosing encode will usually fail on the next step.
                    tracing::debug!(
                        "hardware encoder reported MEError status={:?}",
                        unsafe { event.GetStatus() }
                    );
                }
                Ok(Some(kind))
            }
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => Ok(None),
            Err(e) => Err(format!("GetEvent: {e}")),
        }
    }

    /// Read one output sample, handling the MFT's output format settling on the
    /// first frame (`MF_E_TRANSFORM_STREAM_CHANGE`).
    fn output(&mut self) -> MfResult<Option<Vec<u8>>> {
        for _ in 0..2 {
            unsafe {
                let mine = if self.provides_samples {
                    None
                } else {
                    let sample = MFCreateSample().ctx("MFCreateSample (output)")?;
                    let buffer =
                        MFCreateMemoryBuffer(self.output_size).ctx("MFCreateMemoryBuffer (output)")?;
                    sample.AddBuffer(&buffer).ctx("AddBuffer (output)")?;
                    Some(sample)
                };
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(mine),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let sample = ManuallyDrop::take(&mut buffers[0].pSample);
                drop(ManuallyDrop::take(&mut buffers[0].pEvents));
                match result {
                    Ok(()) => return sample.map(|s| read_sample(&s)).transpose(),
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        // The encoder settled its output format (often on the
                        // first frame). Take the newly offered type.
                        let new_type = self
                            .transform
                            .GetOutputAvailableType(0, 0)
                            .ctx("GetOutputAvailableType after stream change")?;
                        self.transform
                            .SetOutputType(0, &new_type, 0)
                            .ctx("SetOutputType after stream change")?;
                        if let Ok(info) = self.transform.GetOutputStreamInfo(0) {
                            let provides_flags = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                                as u32;
                            self.provides_samples = info.dwFlags & provides_flags != 0;
                            self.output_size = info
                                .cbSize
                                .max((self.out.0 * self.out.1 * 3 / 2) as u32);
                        }
                        // Asynchronous MFTs post another METransformHaveOutput
                        // event once the new format is in place; calling
                        // ProcessOutput again inside this event (as synchronous
                        // MFTs need) fails on some drivers such as Intel Quick
                        // Sync with E_UNEXPECTED. Return to the event loop.
                        if self.events.is_some() {
                            return Ok(None);
                        }
                        // Synchronous MFT: loop and retry ProcessOutput.
                    }
                    Err(e) => return Err(format!("ProcessOutput: {e}")),
                }
            }
        }
        Err("hardware encoder output format kept changing".to_string())
    }

    /// Some MFTs expose SPS/PPS only as an output-type blob rather than inline
    /// before the first IDR.
    fn learn_sequence_header(&mut self) {
        unsafe {
            let Ok(output_type) = self.transform.GetOutputCurrentType(0) else {
                return;
            };
            let Ok(size) = output_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
                return;
            };
            if size == 0 {
                return;
            }
            let mut blob = vec![0u8; size as usize];
            if output_type
                .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
                .is_ok()
            {
                self.sets.learn(&blob);
            }
        }
    }
}

/// Copy all buffers of an output sample into one contiguous vector.
fn read_sample(sample: &IMFSample) -> MfResult<Vec<u8>> {
    unsafe {
        let buffer = sample
            .ConvertToContiguousBuffer()
            .ctx("ConvertToContiguousBuffer")?;
        let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
        let len_ptr: *mut u32 = &mut len;
        buffer
            .Lock(&mut ptr, None, Some(len_ptr))
            .ctx("Lock output buffer")?;
        if ptr.is_null() {
            let _ = buffer.Unlock();
            return Ok(Vec::new());
        }
        let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock().ctx("Unlock output buffer")?;
        Ok(data)
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use screen_capture::PixelFormat;

    fn test_frame(width: u32, height: u32, phase: u8) -> Frame {
        let mut data = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let i = ((y * width + x) * 4) as usize;
                data[i] = (x.wrapping_mul(3) as u8).wrapping_add(phase);
                data[i + 1] = (y.wrapping_mul(5) as u8).wrapping_add(phase);
                data[i + 2] = ((x ^ y).wrapping_mul(7) as u8).wrapping_add(phase);
                data[i + 3] = 255;
            }
        }
        Frame {
            data,
            width,
            height,
            pixel_format: PixelFormat::Bgra8,
            timestamp_ms: phase as u64,
            monitor_id: 0,
        }
    }

    #[test]
    fn hardware_encoder_encodes_annex_b_when_available() {
        let _guard = crate::HARDWARE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !available() {
            eprintln!("no Media Foundation hardware H.264 encoder MFT; skipping");
            return;
        }
        let (w, h) = (640u32, 360u32);
        let mut encoder =
            MfH264Encoder::new(w, h, 60, 4_000_000).expect("hardware H.264 encoder init");
        eprintln!("hardware encoder: {}", encoder.name());

        let frame = test_frame(w, h, 0);
        let (first, keyframe) = encoder
            .encode(&frame, true)
            .expect("first hardware encode")
            .expect("first frame should produce an access unit");
        eprintln!(
            "first hardware frame: {} bytes, keyframe={}, nals={:?}",
            first.len(),
            keyframe,
            crate::h264_util::nal_units(&first)
                .iter()
                .map(|nal| nal[0] & 0x1f)
                .collect::<Vec<_>>()
        );
        assert!(keyframe, "first frame must be an IDR");
        let types: Vec<u8> = crate::h264_util::nal_units(&first)
            .iter()
            .map(|nal| nal[0] & 0x1f)
            .collect();
        assert!(
            types.contains(&7) && types.contains(&8) && types.contains(&5),
            "expected SPS/PPS/IDR NAL units, got {types:?}"
        );

        // The hardware access unit must be decodable by the software H.264 decoder.
        let mut decoder = openh264::decoder::Decoder::new().expect("decoder init");
        assert!(
            decoder.decode(&first).expect("decode hardware H.264").is_some(),
            "decoded frame should be present"
        );

        // A second frame exercises the steady-state path; the MFT may buffer,
        // so either an output access unit or None is acceptable here.
        let frame2 = test_frame(w, h, 3);
        let second = encoder.encode(&frame2, false).expect("second hardware encode");
        eprintln!(
            "second hardware frame: {:?}",
            second.as_ref().map(|(bytes, key)| (bytes.len(), *key))
        );
        if let Some((bytes, _)) = second {
            assert!(!bytes.is_empty());
        }

        // An explicit keyframe request mid-stream must yield an IDR.
        let third = encoder
            .encode(&test_frame(w, h, 6), true)
            .expect("third hardware encode")
            .expect("forced frame should produce an access unit");
        assert!(third.1, "force-keyframe should produce an IDR");
        assert!(!third.0.is_empty());
    }

    #[test]
    fn hardware_encoder_supports_1080p() {
        let _guard = crate::HARDWARE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !available() {
            return;
        }
        let (w, h) = (1920u32, 1080u32);
        let frame = test_frame(w, h, 0);
        let mut encoder =
            MfH264Encoder::new(w, h, 60, 10_400_000).expect("1080p hardware encoder init");
        let start = Instant::now();
        let mut summary = Vec::new();
        let frames = 20u32;
        for index in 0..frames {
            let (bytes, keyframe) = encoder
                .encode(&frame, index == 0)
                .expect("1080p hardware encode")
                .expect("1080p access unit");
            assert!(!bytes.is_empty());
            if index == 0 {
                assert!(keyframe, "first 1080p frame must be an IDR");
            }
            summary.push((bytes.len(), keyframe));
        }
        let elapsed = start.elapsed();
        eprintln!(
            "{} encoded {}x {}x{} frames in {:?} ({:.2} ms/frame): first={:?} last={:?}",
            encoder.name(),
            frames,
            w,
            h,
            elapsed,
            elapsed.as_secs_f64() * 1000.0 / frames as f64,
            summary.first(),
            summary.last()
        );
    }
}
