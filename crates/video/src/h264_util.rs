//! Pure helpers for the H.264 encoder paths: hardware frame sizing,
//! BGRA/RGBA -> NV12 conversion, Annex-B NAL parsing, and parameter-set repair
//! for hardware encoders whose output varies between vendors.
//!
//! Kept free of platform APIs so the same logic can be unit-tested on every
//! build target.

#![cfg_attr(not(windows), allow(dead_code))]

use crate::error::VideoError;
use screen_capture::{Frame, PixelFormat};

/// Largest picture side common hardware H.264 encoder MFTs accept (level 5.1).
const MAX_HARDWARE_SIDE: usize = 4096;
/// Smallest picture side hardware encoders reliably accept.
const MIN_HARDWARE_SIDE: usize = 64;

/// Compute the even output size and downscale divisor used by the Media
/// Foundation hardware path. Returns `None` when the frame is too small for
/// hardware encoders or still too large after halving (OpenH264 handles those).
pub(crate) fn hardware_output_size(width: u32, height: u32) -> Option<(usize, usize, usize)> {
    let (w, h) = (width as usize, height as usize);
    if w < MIN_HARDWARE_SIDE || h < MIN_HARDWARE_SIDE {
        return None;
    }
    let div = if w > MAX_HARDWARE_SIDE || h > MAX_HARDWARE_SIDE {
        2
    } else {
        1
    };
    let out_w = (w / div) & !1;
    let out_h = (h / div) & !1;
    if !(MIN_HARDWARE_SIDE..=MAX_HARDWARE_SIDE).contains(&out_w)
        || !(MIN_HARDWARE_SIDE..=MAX_HARDWARE_SIDE).contains(&out_h)
    {
        return None;
    }
    Some((out_w, out_h, div))
}

/// BT.601 limited-range BGRA/RGBA -> NV12 conversion.
///
/// `out` receives the luma plane followed by interleaved U/V pairs
/// (`out_w * out_h * 3 / 2` bytes). `div` is 1 for a full-size frame or 2 to
/// box-downscale it by half. Odd source dimensions are cropped to even output.
pub(crate) fn to_nv12(
    frame: &Frame,
    div: usize,
    (out_w, out_h): (usize, usize),
    out: &mut [u8],
) -> Result<(), VideoError> {
    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    if out_w == 0 || out_h == 0 || out_w % 2 != 0 || out_h % 2 != 0 {
        return Err(VideoError::EncodeError(format!(
            "invalid NV12 target {}x{} (must be even and non-zero)",
            out_w, out_h
        )));
    }
    let needed = out_w
        .checked_mul(out_h)
        .and_then(|pixels| pixels.checked_mul(3))
        .map(|bytes| bytes / 2)
        .ok_or_else(|| VideoError::EncodeError("NV12 target size overflow".to_string()))?;
    let source_needed = src_w
        .checked_mul(src_h)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| VideoError::EncodeError("frame size overflow".to_string()))?;
    if frame.data.len() < source_needed {
        return Err(VideoError::EncodeError(format!(
            "frame buffer too small: {} bytes for {}x{} BGRA",
            frame.data.len(),
            src_w,
            src_h
        )));
    }
    if out.len() < needed {
        return Err(VideoError::EncodeError(format!(
            "NV12 output buffer too small: {} bytes, need {}",
            out.len(),
            needed
        )));
    }
    match div {
        1 => {
            if out_w > src_w || out_h > src_h {
                return Err(VideoError::EncodeError(format!(
                    "NV12 target {}x{} larger than source {}x{}",
                    out_w, out_h, src_w, src_h
                )));
            }
            match frame.pixel_format {
                PixelFormat::Rgba8 => {
                    to_nv12_full::<0, 1, 2>(frame, (out_w, out_h), out);
                }
                PixelFormat::Bgra8 | PixelFormat::Unknown => {
                    to_nv12_full::<2, 1, 0>(frame, (out_w, out_h), out);
                }
            }
        }
        2 => {
            if out_w.saturating_mul(2) > src_w || out_h.saturating_mul(2) > src_h {
                return Err(VideoError::EncodeError(format!(
                    "NV12 half-size target {}x{} larger than source {}x{}",
                    out_w, out_h, src_w, src_h
                )));
            }
            to_nv12_div::<2>(frame, (out_w, out_h), out);
        }
        other => {
            return Err(VideoError::EncodeError(format!(
                "unsupported encoder downscale divisor {}",
                other
            )));
        }
    }
    Ok(())
}

#[inline(always)]
fn luma601(r: u32, g: u32, b: u32) -> u8 {
    (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8
}

#[inline(always)]
fn chroma601(r: u32, g: u32, b: u32) -> (u8, u8) {
    let r = r as i32;
    let g = g as i32;
    let b = b as i32;
    let u = ((((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255)) as u8;
    let v = ((((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255)) as u8;
    (u, v)
}

/// Full-resolution BT.601 limited-range conversion. Processes two source rows
/// and two columns at a time so luma and the shared 2x2 chroma sample are
/// computed from the same four pixels without temporary accumulators, inner
/// divisor loops, or per-pixel bounds checks.
fn to_nv12_full<const RI: usize, const GI: usize, const BI: usize>(
    frame: &Frame,
    (out_w, out_h): (usize, usize),
    out: &mut [u8],
) {
    let stride = frame.width as usize * 4;
    let (y_plane, uv_plane) = out.split_at_mut(out_w * out_h);
    let cw = out_w / 2;
    let row_bytes = out_w * 4;
    let data = &frame.data;

    for cy in 0..out_h / 2 {
        let y = cy * 2;
        let src0 = &data[y * stride..y * stride + row_bytes];
        let src1 = &data[(y + 1) * stride..(y + 1) * stride + row_bytes];
        let (y0, y_rest) = y_plane[y * out_w..].split_at_mut(out_w);
        let y1 = &mut y_rest[..out_w];
        let uv = &mut uv_plane[cy * cw * 2..(cy + 1) * cw * 2];

        for (cx, (a, b)) in src0.chunks_exact(8).zip(src1.chunks_exact(8)).enumerate() {
            let (r00, g00, b00) = (a[RI] as u32, a[GI] as u32, a[BI] as u32);
            let (r01, g01, b01) = (a[4 + RI] as u32, a[4 + GI] as u32, a[4 + BI] as u32);
            let (r10, g10, b10) = (b[RI] as u32, b[GI] as u32, b[BI] as u32);
            let (r11, g11, b11) = (b[4 + RI] as u32, b[4 + GI] as u32, b[4 + BI] as u32);
            let x = cx * 2;
            y0[x] = luma601(r00, g00, b00);
            y0[x + 1] = luma601(r01, g01, b01);
            y1[x] = luma601(r10, g10, b10);
            y1[x + 1] = luma601(r11, g11, b11);
            let (u, v) = chroma601(
                (r00 + r01 + r10 + r11) / 4,
                (g00 + g01 + g10 + g11) / 4,
                (b00 + b01 + b10 + b11) / 4,
            );
            uv[x] = u;
            uv[x + 1] = v;
        }
    }
}

fn to_nv12_div<const D: usize>(frame: &Frame, (out_w, out_h): (usize, usize), out: &mut [u8]) {
    let (ri, gi, bi) = match frame.pixel_format {
        PixelFormat::Rgba8 => (0usize, 1usize, 2usize),
        PixelFormat::Bgra8 | PixelFormat::Unknown => (2usize, 1usize, 0usize),
    };
    let src_w = frame.width as usize;
    let stride = src_w * 4;
    let block = (D * D) as u32;
    let (y_plane, uv_plane) = out.split_at_mut(out_w * out_h);
    let cw = out_w / 2;
    let mut acc = vec![[0u32; 3]; cw];

    for cy in 0..out_h / 2 {
        acc.fill([0; 3]);
        for dy in 0..2 {
            let oy = cy * 2 + dy;
            let y_row = &mut y_plane[oy * out_w..(oy + 1) * out_w];
            for ox in 0..out_w {
                let mut r = 0u32;
                let mut g = 0u32;
                let mut b = 0u32;
                let base_x = ox * D;
                let base_y = oy * D;
                for sy in 0..D {
                    let row = (base_y + sy) * stride + base_x * 4;
                    for sx in 0..D {
                        let off = row + sx * 4;
                        r += frame.data[off + ri] as u32;
                        g += frame.data[off + gi] as u32;
                        b += frame.data[off + bi] as u32;
                    }
                }
                let (r, g, b) = (r / block, g / block, b / block);
                let yy = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).min(255);
                y_row[ox] = yy as u8;

                let a = &mut acc[ox / 2];
                a[0] += r;
                a[1] += g;
                a[2] += b;
            }
        }
        let uv_row = &mut uv_plane[cy * cw * 2..(cy + 1) * cw * 2];
        for (cx, a) in acc.iter().enumerate() {
            let r = (a[0] / 4) as i32;
            let g = (a[1] / 4) as i32;
            let b = (a[2] / 4) as i32;
            let u = ((((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255)) as u8;
            let v = ((((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255)) as u8;
            uv_row[cx * 2] = u;
            uv_row[cx * 2 + 1] = v;
        }
    }
}

const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;

/// Split Annex-B byte stream `data` into NAL units (start codes removed).
pub(crate) fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut prefixes = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            prefixes.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(prefixes.len());
    for (n, &prefix) in prefixes.iter().enumerate() {
        let start = prefix + 3;
        let mut end = prefixes.get(n + 1).copied().unwrap_or(data.len());
        if n + 1 < prefixes.len() {
            // Zero bytes before a following start code are Annex-B trailing
            // zero bytes and/or the leading zero of a 4-byte start code.
            while end > start && data[end - 1] == 0 {
                end -= 1;
            }
        }
        if end > start {
            nals.push(&data[start..end]);
        }
    }
    nals
}

/// Convert a 4-byte length-prefixed (AVCC) access unit to Annex B, if `data`
/// parses cleanly as one. Some hardware encoders emit AVCC even though most
/// emit Annex B directly.
pub(crate) fn avcc_to_annex_b(data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return None;
        }
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let body = pos + 4;
        let end = body.checked_add(len)?;
        if len == 0 || end > data.len() {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[body..end]);
        pos = end;
        count += 1;
    }
    (count > 0).then_some(out)
}

fn normalize_annex_b(data: Vec<u8>) -> Vec<u8> {
    if data.is_empty() || !nal_units(&data).is_empty() {
        data
    } else {
        avcc_to_annex_b(&data).unwrap_or(data)
    }
}

/// Latest SPS/PPS seen from an encoder. Viewers decode each keyframe on its
/// own, but Media Foundation encoders differ on whether they repeat parameter
/// sets before every IDR, so missing sets are prepended to keyframes.
#[derive(Debug, Default)]
pub(crate) struct ParamSets {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParamSets {
    pub(crate) fn learn(&mut self, data: &[u8]) {
        let nals = nal_units(data);
        if nals.is_empty() {
            if let Some(annex) = avcc_to_annex_b(data) {
                for nal in nal_units(&annex) {
                    self.record(nal);
                }
            }
            return;
        }
        for nal in nals {
            self.record(nal);
        }
    }

    fn record(&mut self, nal: &[u8]) {
        if nal.is_empty() {
            return;
        }
        match nal[0] & 0x1f {
            NAL_SPS => self.sps = Some(nal.to_vec()),
            NAL_PPS => self.pps = Some(nal.to_vec()),
            _ => {}
        }
    }

    pub(crate) fn known(&self) -> bool {
        self.sps.is_some() && self.pps.is_some()
    }

    /// Normalize one access unit to Annex B, attach stored SPS/PPS before an
    /// IDR when the encoder omitted them, and report whether it is a keyframe.
    pub(crate) fn fix(&mut self, data: Vec<u8>) -> (Vec<u8>, bool) {
        let data = normalize_annex_b(data);
        self.learn(&data);
        let nals = nal_units(&data);
        if nals.is_empty() {
            return (data, false);
        }
        let has = |kind: u8| nals.iter().any(|nal| (nal[0] & 0x1f) == kind);
        let keyframe = has(NAL_IDR);
        let (missing_sps, missing_pps) = (!has(NAL_SPS), !has(NAL_PPS));
        if !keyframe || !(missing_sps || missing_pps) {
            return (data, keyframe);
        }

        let mut out = Vec::with_capacity(data.len() + 64);
        let rest = match nals.first() {
            Some(first) if (first[0] & 0x1f) == NAL_AUD => {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(first);
                &nals[1..]
            }
            _ => &nals[..],
        };
        for (missing, set) in [(missing_sps, &self.sps), (missing_pps, &self.pps)] {
            if missing {
                if let Some(set) = set {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(set);
                }
            }
        }
        for nal in rest {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        (out, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, format: PixelFormat, data: Vec<u8>) -> Frame {
        Frame {
            data,
            width,
            height,
            pixel_format: format,
            timestamp_ms: 0,
            monitor_id: 0,
        }
    }

    fn solid(width: u32, height: u32, pixel: [u8; 4]) -> Frame {
        frame(
            width,
            height,
            PixelFormat::Bgra8,
            pixel.repeat((width * height) as usize),
        )
    }

    #[test]
    fn hardware_sizes_are_even_and_bounded() {
        assert_eq!(hardware_output_size(1920, 1080), Some((1920, 1080, 1)));
        assert_eq!(hardware_output_size(1280, 720), Some((1280, 720, 1)));
        assert_eq!(hardware_output_size(320, 180), Some((320, 180, 1)));
        assert_eq!(hardware_output_size(1921, 1081), Some((1920, 1080, 1)));
        assert_eq!(hardware_output_size(5120, 2880), Some((2560, 1440, 2)));
        assert_eq!(hardware_output_size(8192, 4320), Some((4096, 2160, 2)));
        assert_eq!(hardware_output_size(63, 100), None);
        assert_eq!(hardware_output_size(320, 63), None);
        assert_eq!(hardware_output_size(9000, 5000), None);
    }

    #[test]
    fn nv12_white_and_black_use_limited_range() {
        let mut white = vec![0u8; 2 * 2 * 3 / 2];
        to_nv12(&solid(2, 2, [255, 255, 255, 255]), 1, (2, 2), &mut white).unwrap();
        assert_eq!(&white[..4], &[235, 235, 235, 235]);
        assert_eq!(&white[4..], &[128, 128]);

        let mut black = vec![0u8; 2 * 2 * 3 / 2];
        to_nv12(&solid(2, 2, [0, 0, 0, 255]), 1, (2, 2), &mut black).unwrap();
        assert_eq!(&black[..4], &[16, 16, 16, 16]);
        assert_eq!(&black[4..], &[128, 128]);
    }

    #[test]
    fn nv12_preserves_bgra_and_rgba_red_blue() {
        // 4x2: left half red, right half blue.
        let mut bgra = Vec::new();
        let mut rgba = Vec::new();
        for _ in 0..2 {
            bgra.extend_from_slice(&[0, 0, 255, 255]);
            bgra.extend_from_slice(&[0, 0, 255, 255]);
            bgra.extend_from_slice(&[255, 0, 0, 255]);
            bgra.extend_from_slice(&[255, 0, 0, 255]);
            rgba.extend_from_slice(&[255, 0, 0, 255]);
            rgba.extend_from_slice(&[255, 0, 0, 255]);
            rgba.extend_from_slice(&[0, 0, 255, 255]);
            rgba.extend_from_slice(&[0, 0, 255, 255]);
        }
        let bgra_frame = frame(4, 2, PixelFormat::Bgra8, bgra);
        let rgba_frame = frame(4, 2, PixelFormat::Rgba8, rgba);
        let mut out_bgra = vec![0u8; 4 * 2 * 3 / 2];
        let mut out_rgba = vec![0u8; 4 * 2 * 3 / 2];
        to_nv12(&bgra_frame, 1, (4, 2), &mut out_bgra).unwrap();
        to_nv12(&rgba_frame, 1, (4, 2), &mut out_rgba).unwrap();
        assert_eq!(out_bgra, out_rgba);

        // Chroma layout is U,V per 2x2 block: left red, right blue.
        let uv = &out_bgra[8..];
        assert_eq!(uv, &[90, 240, 240, 110], "red block then blue block chroma");
    }

    #[test]
    fn nv12_div2_box_averages_and_crops() {
        // Each 2x2 output block averages one white and three black source
        // pixels, so every output pixel should have the same neutral luma.
        let mut data = Vec::new();
        for y in 0..4u8 {
            for x in 0..4u8 {
                let white = (x % 2 == 0) && (y % 2 == 0);
                data.extend_from_slice(&if white {
                    [255, 255, 255, 255]
                } else {
                    [0, 0, 0, 255]
                });
            }
        }
        let f = frame(4, 4, PixelFormat::Bgra8, data);
        let mut half = vec![0u8; 2 * 2 * 3 / 2];
        to_nv12(&f, 2, (2, 2), &mut half).unwrap();
        // One white and three black source pixels average to 63 per channel.
        let luma = ((((66 + 129 + 25) * 63) + 128) >> 8) + 16;
        assert!(half[..4].iter().all(|&v| v == luma as u8), "{half:?}");
        assert_eq!(&half[4..], &[128, 128]);

        // Odd source size (3x3) crops to the even 2x2 output.
        let odd = solid(3, 3, [255, 255, 255, 255]);
        let mut crop = vec![0u8; 2 * 2 * 3 / 2];
        to_nv12(&odd, 1, (2, 2), &mut crop).unwrap();
        assert!(crop[..4].iter().all(|&v| v == 235));
    }

    #[test]
    fn nal_units_split_on_three_and_four_byte_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 0];
        assert_eq!(
            nal_units(&data),
            vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 0][..]]
        );
    }

    #[test]
    fn avcc_access_units_are_normalized_to_annex_b() {
        let avcc = [
            0, 0, 0, 3, 0x67, 0xAA, 0x01, 0, 0, 0, 2, 0x68, 0xBB, 0, 0, 0, 3, 0x65, 0x88,
            0x99,
        ];
        let annex = avcc_to_annex_b(&avcc).expect("valid AVCC");
        let nals = nal_units(&annex);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0xAA, 0x01]);
        assert_eq!(nals[1], &[0x68, 0xBB]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x99]);
        assert!(avcc_to_annex_b(&[0, 0, 1, 0x65]).is_none());
        assert!(avcc_to_annex_b(&[0, 0, 0, 9, 0x65]).is_none());
    }

    #[test]
    fn idrs_get_missing_parameter_sets_prepended() {
        let mut sets = ParamSets::default();
        let first = vec![0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x68, 0xBB, 0, 0, 0, 1, 0x65, 1];
        let (out, key) = sets.fix(first.clone());
        assert!(key);
        assert_eq!(out, first, "already complete");

        let (out, key) = sets.fix(vec![0, 0, 1, 0x41, 2]);
        assert!(!key);
        assert_eq!(out, vec![0, 0, 1, 0x41, 2], "P frames pass through");

        let (out, key) = sets.fix(vec![0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x65, 3]);
        assert!(key);
        let types: Vec<u8> = nal_units(&out).iter().map(|n| n[0] & 0x1f).collect();
        assert_eq!(types, [9, 7, 8, 5]);
        assert_eq!(nal_units(&out)[1], &[0x67, 0xAA]);
        assert_eq!(nal_units(&out)[2], &[0x68, 0xBB]);
    }

    #[test]
    fn parameter_sets_can_come_from_sequence_header_or_avcc() {
        let mut sets = ParamSets::default();
        assert!(!sets.known());
        sets.learn(&[0, 0, 0, 1, 0x67, 7, 0, 0, 0, 1, 0x68, 8]);
        assert!(sets.known());
        let (out, _) = sets.fix(vec![0, 0, 0, 1, 0x65, 9]);
        let types: Vec<u8> = nal_units(&out).iter().map(|n| n[0] & 0x1f).collect();
        assert_eq!(types, [7, 8, 5]);

        let mut avcc_sets = ParamSets::default();
        avcc_sets.learn(&[0, 0, 0, 2, 0x67, 0xAA, 0, 0, 0, 2, 0x68, 0xBB]);
        assert!(avcc_sets.known());
        let avcc_idr = [0, 0, 0, 2, 0x65, 0x11];
        let (out, key) = avcc_sets.fix(avcc_idr.to_vec());
        assert!(key);
        let types: Vec<u8> = nal_units(&out).iter().map(|n| n[0] & 0x1f).collect();
        assert_eq!(types, [7, 8, 5]);
    }

    #[test]
    fn invalid_conversion_inputs_are_rejected() {
        let tiny = solid(10, 10, [0, 0, 0, 255]);
        let mut out = vec![0u8; 32];
        assert!(to_nv12(&tiny, 1, (10, 10), &mut out).is_err(), "odd output size");
        assert!(to_nv12(&tiny, 1, (12, 10), &mut out).is_err(), "output larger than source");
        assert!(to_nv12(&tiny, 3, (2, 2), &mut out).is_err(), "unsupported divisor");
        let truncated = frame(2, 2, PixelFormat::Bgra8, vec![0; 4]);
        let mut small_out = vec![0u8; 6];
        assert!(to_nv12(&truncated, 1, (2, 2), &mut small_out).is_err());
    }
}
