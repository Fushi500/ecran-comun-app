//! Zero-copy VideoToolbox hardware HEVC decoder for the macOS station.
//!
//! Converts incoming Annex B HEVC access units (VPS/SPS/PPS + VCL slices) to AVCC
//! `CMSampleBuffer`s and decodes directly into Metal-compatible, IOSurface-backed
//! `CVPixelBuffer`s (`420v` NV12) on Apple Silicon without CPU pixel readback.

use std::ffi::{c_int, c_void};
use std::path::Path;
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

use ec_platform::annexb::{self, HEVC_VPS};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFAllocatorNull,
};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMSampleAttachmentKey_DisplayImmediately,
};
use objc2_core_video::{
    CVImageBuffer, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType,
    CVPixelBufferGetWidth, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionOutputCallbackRecord, VTDecompressionSession,
    VTSessionCopyProperty, VTSessionSetProperty, kVTDecompressionPropertyKey_RealTime,
    kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
    kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
    kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
};

/// HEVC SPS, PPS, and Access Unit Delimiter (AUD) NAL unit types.
const HEVC_SPS: u8 = 33;
const HEVC_PPS: u8 = 34;
const HEVC_AUD: u8 = 35;

/// `kVTDecodeInfo_FrameDropped`.
const INFO_FRAME_DROPPED: u32 = 1 << 1;

/// One decoded frame sitting in unified GPU memory (`IOSurface`-backed `CVPixelBuffer`).
pub struct DecodedFrame {
    pub pixel_buffer: CFRetained<CVPixelBuffer>,
    pub width: u32,
    pub height: u32,
    pub full_range: bool,
    pub decode_time: Duration,
}

/// Extracted HEVC parameter sets and AVCC length-prefixed payload for one access unit.
struct ParsedUnit {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    avcc: Vec<u8>,
}

fn parse_annexb_unit(data: &[u8]) -> ParsedUnit {
    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    let mut avcc = Vec::with_capacity(data.len() + 16);

    for nal in annexb::split_nal_units(data) {
        if nal.is_empty() {
            continue;
        }
        match annexb::hevc_nal_type(nal[0]) {
            HEVC_VPS => vps = Some(nal.to_vec()),
            HEVC_SPS => sps = Some(nal.to_vec()),
            HEVC_PPS => pps = Some(nal.to_vec()),
            HEVC_AUD => {}
            _ => {
                if let Ok(len) = u32::try_from(nal.len()) {
                    avcc.extend_from_slice(&len.to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
            }
        }
    }

    ParsedUnit { vps, sps, pps, avcc }
}

/// Stack-allocated receiver passed to `VTDecompressionSessionDecodeFrame` as `sourceFrameRefCon`
/// for synchronous zero-reorder decode.
struct DecodeOut {
    result: Option<Result<CFRetained<CVPixelBuffer>, String>>,
}

unsafe extern "C-unwind" fn decode_callback(
    _decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: i32,
    info_flags: VTDecodeInfoFlags,
    image_buffer: *mut CVImageBuffer,
    _presentation_timestamp: CMTime,
    _presentation_duration: CMTime,
) {
    if source_frame_ref_con.is_null() {
        return;
    }
    // SAFETY: `source_frame_ref_con` points to the caller's live `DecodeOut` for this
    // synchronous `VTDecompressionSessionDecodeFrame` call.
    let out = unsafe { &mut *source_frame_ref_con.cast::<DecodeOut>() };
    if status != 0 {
        out.result = Some(Err(format!("VideoToolbox decode failed: OSStatus {status}")));
        return;
    }
    if info_flags.0 & INFO_FRAME_DROPPED != 0 {
        out.result = None;
        return;
    }
    let Some(ptr) = NonNull::new(image_buffer) else {
        out.result = Some(Err("VideoToolbox returned a null CVImageBuffer".into()));
        return;
    };
    // SAFETY: VideoToolbox owns `image_buffer` only for the duration of this callback;
    // `CFRetained::retain` increments its retain count so the caller owns a valid reference.
    // On macOS, `CVPixelBuffer` is a type alias for `CVImageBuffer`.
    let retained: CFRetained<CVPixelBuffer> = unsafe { CFRetained::retain(ptr) };
    out.result = Some(Ok(retained));
}

struct Session {
    vt: CFRetained<VTDecompressionSession>,
    format: CFRetained<CMFormatDescription>,
    hardware: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: Wait for any in-flight work before invalidating the session.
        unsafe {
            let _ = self.vt.wait_for_asynchronous_frames();
            self.vt.invalidate();
        }
    }
}

/// Hardware HEVC decoder backed by VideoToolbox (`VTDecompressionSession`).
pub struct VtDecoder {
    session: Option<Session>,
    params: Option<(Vec<u8>, Vec<u8>, Vec<u8>)>,
    logged_backend: bool,
}

impl Default for VtDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VtDecoder {
    pub fn new() -> Self {
        Self { session: None, params: None, logged_backend: false }
    }

    /// Whether the active VideoToolbox session uses the hardware video decoder.
    pub fn is_hardware(&self) -> Option<bool> {
        self.session.as_ref().map(|s| s.hardware)
    }

    /// Flushes any pending decoder state (e.g. on packet loss or host switch).
    pub fn flush(&mut self) {
        if let Some(session) = &self.session {
            // SAFETY: live decompression session.
            unsafe {
                let _ = session.vt.wait_for_asynchronous_frames();
            }
        }
    }

    /// Decodes one Annex B HEVC access unit synchronously into a Metal-compatible `CVPixelBuffer`.
    /// Returns `Ok(None)` when waiting for initial parameter sets or if the access unit has no slice.
    pub fn decode(&mut self, annexb: &[u8]) -> Result<Option<DecodedFrame>, String> {
        let parsed = parse_annexb_unit(annexb);
        if let (Some(vps), Some(sps), Some(pps)) = (parsed.vps, parsed.sps, parsed.pps) {
            let next_params = (vps, sps, pps);
            if self.params.as_ref() != Some(&next_params) || self.session.is_none() {
                let format = create_format_description(&next_params.0, &next_params.1, &next_params.2)?;
                let session = create_session(format)?;
                if !self.logged_backend {
                    self.logged_backend = true;
                    eprintln!(
                        "Video: VideoToolbox HEVC decoder ready (hardware accelerated: {})",
                        if session.hardware { "yes" } else { "no (software fallback)" }
                    );
                }
                self.session = Some(session);
                self.params = Some(next_params);
            }
        }
        if parsed.avcc.is_empty() {
            return Ok(None);
        }
        let Some(session) = &self.session else {
            return Ok(None);
        };

        let started = Instant::now();
        let mut avcc = parsed.avcc;
        let sample_size = avcc.len();

        // SAFETY: `avcc` stays alive and unmodified until after `sample_buffer` and
        // `block_buffer` are dropped at the end of this scope; `kCFAllocatorNull` prevents
        // CoreMedia from freeing `avcc`'s backing buffer.
        let mut block_ptr: *mut CMBlockBuffer = ptr::null_mut();
        let status = unsafe {
            CMBlockBuffer::create_with_memory_block(
                None,
                avcc.as_mut_ptr().cast::<c_void>(),
                sample_size,
                kCFAllocatorNull,
                ptr::null(),
                0,
                sample_size,
                0,
                NonNull::from(&mut block_ptr),
            )
        };
        if status != 0 || block_ptr.is_null() {
            return Err(format!("CMBlockBufferCreateWithMemoryBlock failed: OSStatus {status}"));
        }
        // SAFETY: `CMBlockBufferCreateWithMemoryBlock` returned +1 retained object.
        let block_buffer = unsafe { CFRetained::from_raw(NonNull::new_unchecked(block_ptr)) };

        let mut sample_ptr: *mut CMSampleBuffer = ptr::null_mut();
        let status = unsafe {
            CMSampleBuffer::create_ready(
                None,
                Some(&block_buffer),
                Some(&session.format),
                1,
                0,
                ptr::null(),
                1,
                &sample_size,
                NonNull::from(&mut sample_ptr),
            )
        };
        if status != 0 || sample_ptr.is_null() {
            return Err(format!("CMSampleBufferCreateReady failed: OSStatus {status}"));
        }
        // SAFETY: `CMSampleBufferCreateReady` returned +1 retained object.
        let sample_buffer = unsafe { CFRetained::from_raw(NonNull::new_unchecked(sample_ptr)) };

        // Mark display-immediately so VideoToolbox never buffers frames for B-frame reordering.
        // SAFETY: `sample_buffer` is valid and `kCMSampleAttachmentKey_DisplayImmediately` is static.
        unsafe {
            if let Some(attachments) = sample_buffer.sample_attachments_array(true)
                && attachments.count() > 0
            {
                let dict = attachments.value_at_index(0).cast::<objc2_core_foundation::CFMutableDictionary>();
                if !dict.is_null() {
                    let key: *const CFString = kCMSampleAttachmentKey_DisplayImmediately;
                    let val: *const CFBoolean = CFBoolean::new(true);
                    objc2_core_foundation::CFMutableDictionary::set_value(
                        Some(&*dict),
                        key.cast::<c_void>(),
                        val.cast::<c_void>(),
                    );
                }
            }
        }

        let mut out = DecodeOut { result: None };
        let mut info_flags = VTDecodeInfoFlags(0);
        // Synchronous decode (`VTDecodeFrameFlags(0)`): hardware decodes immediately and invokes
        // `decode_callback` before returning, giving deterministic sub-2ms decode latency.
        // SAFETY: `sample_buffer` is valid, `out` lives on the stack for the whole call.
        let status = unsafe {
            session.vt.decode_frame(
                &sample_buffer,
                VTDecodeFrameFlags(0),
                ptr::from_mut(&mut out).cast::<c_void>(),
                &mut info_flags,
            )
        };
        // Drop sample_buffer and block_buffer explicitly before `avcc` goes out of scope.
        drop(sample_buffer);
        drop(block_buffer);
        drop(avcc);

        if status != 0 {
            return Err(format!("VTDecompressionSessionDecodeFrame failed: OSStatus {status}"));
        }

        let decode_time = started.elapsed();
        match out.result {
            Some(Ok(pixel_buffer)) => {
                let width = CVPixelBufferGetWidth(&pixel_buffer) as u32;
                let height = CVPixelBufferGetHeight(&pixel_buffer) as u32;
                let fmt = CVPixelBufferGetPixelFormatType(&pixel_buffer);
                let full_range = fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
                Ok(Some(DecodedFrame { pixel_buffer, width, height, full_range, decode_time }))
            }
            Some(Err(e)) => Err(e),
            None => Ok(None),
        }
    }
}

fn create_format_description(
    vps: &[u8],
    sps: &[u8],
    pps: &[u8],
) -> Result<CFRetained<CMFormatDescription>, String> {
    let ptrs = [
        NonNull::new(vps.as_ptr().cast_mut()).ok_or("empty VPS")?,
        NonNull::new(sps.as_ptr().cast_mut()).ok_or("empty SPS")?,
        NonNull::new(pps.as_ptr().cast_mut()).ok_or("empty PPS")?,
    ];
    let sizes = [vps.len(), sps.len(), pps.len()];
    let mut format_ptr: *const CMFormatDescription = ptr::null();
    // SAFETY: `ptrs` and `sizes` have 3 valid entries matching `parameter_set_count = 3`.
    let status = unsafe {
        CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            None,
            3,
            NonNull::new_unchecked(ptrs.as_ptr().cast_mut()),
            NonNull::new_unchecked(sizes.as_ptr().cast_mut()),
            4 as c_int,
            None,
            NonNull::from(&mut format_ptr),
        )
    };
    if status != 0 || format_ptr.is_null() {
        return Err(format!("CMVideoFormatDescriptionCreateFromHEVCParameterSets failed: OSStatus {status}"));
    }
    // SAFETY: CoreMedia returned +1 retained CMFormatDescription.
    Ok(unsafe { CFRetained::from_raw(NonNull::new_unchecked(format_ptr.cast_mut())) })
}

fn create_session(format: CFRetained<CMFormatDescription>) -> Result<Session, String> {
    // Request Metal-compatible IOSurface-backed NV12 (`420v`) pixel buffers: zero CPU copy.
    // SAFETY: CoreVideo static dictionary keys.
    let dest_attrs = unsafe {
        let empty_iosurface = CFDictionary::<CFString, CFType>::from_slices(&[], &[]);
        let pix_fmt = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
        CFDictionary::<CFString, CFType>::from_slices(
            &[
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferMetalCompatibilityKey,
                kCVPixelBufferIOSurfacePropertiesKey,
            ],
            &[&*pix_fmt, CFBoolean::new(true), &*empty_iosurface],
        )
    };

    let cb = VTDecompressionOutputCallbackRecord {
        decompressionOutputCallback: Some(decode_callback),
        decompressionOutputRefCon: ptr::null_mut(),
    };

    let try_create = |require_hw: bool| -> Result<CFRetained<VTDecompressionSession>, i32> {
        // SAFETY: VideoToolbox static keys.
        let spec = unsafe {
            let key = if require_hw {
                kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder
            } else {
                kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder
            };
            CFDictionary::<CFString, CFBoolean>::from_slices(&[key], &[CFBoolean::new(true)])
        };
        let mut vt_ptr: *mut VTDecompressionSession = ptr::null_mut();
        // SAFETY: all dictionaries and pointers are valid for the call.
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                &format,
                Some(spec.as_opaque()),
                Some(dest_attrs.as_opaque()),
                &cb,
                NonNull::from(&mut vt_ptr),
            )
        };
        match NonNull::new(vt_ptr) {
            Some(p) if status == 0 => Ok(unsafe { CFRetained::from_raw(p) }),
            _ => Err(status),
        }
    };

    let vt = match try_create(true) {
        Ok(vt) => vt,
        Err(hw_status) => {
            eprintln!(
                "Video: VideoToolbox require-hardware decode failed (OSStatus {hw_status}); retrying with fallback"
            );
            try_create(false).map_err(|s| format!("VTDecompressionSessionCreate failed: OSStatus {s}"))?
        }
    };

    // Enable real-time mode for lowest decode latency.
    // SAFETY: live decompression session and valid static key/value.
    unsafe {
        let status =
            VTSessionSetProperty(&vt, kVTDecompressionPropertyKey_RealTime, Some(CFBoolean::new(true)));
        if status != 0 {
            eprintln!("Video: VideoToolbox rejected RealTime decode property: OSStatus {status}");
        }
    }

    // Query whether the created session is actually hardware-accelerated.
    let hardware = unsafe {
        let mut out: *const CFType = ptr::null();
        let status = VTSessionCopyProperty(
            &vt,
            kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
            None,
            ptr::from_mut(&mut out).cast::<c_void>(),
        );
        if status == 0 && !out.is_null() {
            let retained = CFRetained::from_raw(NonNull::new_unchecked(out.cast_mut()));
            retained.downcast_ref::<CFBoolean>().is_some_and(CFBoolean::as_bool)
        } else {
            false
        }
    };

    Ok(Session { vt, format, hardware })
}

/// Decodes an Annex B HEVC file through VideoToolbox (`ecran-comun dev decode-file <file>`)
/// and reports hardware status, dimensions, and per-frame decode latency (p50/p95/p99/max).
pub fn decode_file(path: &Path) -> Result<String, String> {
    let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let units = annexb::split_hevc_access_units(&data);
    if units.is_empty() {
        return Err(format!("{}: no HEVC access units found", path.display()));
    }
    let mut decoder = VtDecoder::new();
    let mut times = Vec::with_capacity(units.len());
    let mut size = (0u32, 0u32);
    let wall = Instant::now();
    for (unit, _) in &units {
        if let Some(frame) = decoder.decode(unit)? {
            size = (frame.width, frame.height);
            times.push(frame.decode_time);
        }
    }
    decoder.flush();
    let wall_elapsed = wall.elapsed();
    if times.is_empty() {
        return Err(format!("{}: decoded 0 frames", path.display()));
    }
    times.sort_unstable();
    let pct = |p: f64| -> f64 {
        let idx = ((times.len() as f64 - 1.0) * p).round() as usize;
        times[idx.min(times.len() - 1)].as_secs_f64() * 1e3
    };
    let avg = times.iter().sum::<Duration>().as_secs_f64() * 1e3 / times.len() as f64;
    let hw = if decoder.is_hardware() == Some(true) { "hardware" } else { "software" };
    Ok(format!(
        "VideoToolbox ({hw}): decoded {} frames ({}x{}) in {:.2} s; decode latency avg {:.2} ms, p50 {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, max {:.2} ms",
        times.len(),
        size.0,
        size.1,
        wall_elapsed.as_secs_f64(),
        avg,
        pct(0.50),
        pct(0.95),
        pct(0.99),
        pct(1.00),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use ec_platform::macos::encode::{EncoderConfig, EncoderEvent, HevcEncoder};
    use ec_platform::macos::synthetic;

    use super::*;

    #[test]
    fn parses_annexb_parameter_sets_and_avcc_lengths() {
        let mut unit = Vec::new();
        // VPS (type 32 -> 0x40), SPS (type 33 -> 0x42), PPS (type 34 -> 0x44), IDR (type 19 -> 0x26)
        unit.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0xAA]);
        unit.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0xBB, 0xCC]);
        unit.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xDD]);
        unit.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0x11, 0x22, 0x33]);
        let parsed = parse_annexb_unit(&unit);
        assert_eq!(parsed.vps.as_deref(), Some(&[0x40, 0x01, 0xAA][..]));
        assert_eq!(parsed.sps.as_deref(), Some(&[0x42, 0x01, 0xBB, 0xCC][..]));
        assert_eq!(parsed.pps.as_deref(), Some(&[0x44, 0x01, 0xDD][..]));
        assert_eq!(parsed.avcc, [0, 0, 0, 5, 0x26, 0x01, 0x11, 0x22, 0x33]);
    }

    #[test]
    fn hardware_videotoolbox_roundtrips_encoded_hevc_frames() {
        let (w, h) = (1280usize, 720usize);
        let cfg = EncoderConfig::new(w as u32, h as u32, 60);
        let (tx, rx) = mpsc::channel();
        let encoder = HevcEncoder::new(
            cfg,
            Box::new(move |ev| {
                let _ = tx.send(ev);
            }),
        )
        .unwrap();
        let buf = synthetic::new_nv12_buffer(w, h).unwrap();
        let mut decoder = VtDecoder::new();
        let mut decoded = 0u32;
        for i in 0..10u32 {
            synthetic::fill_moving_pattern(&buf, i).unwrap();
            encoder.encode(&buf, u64::from(i) * 16_667).unwrap();
            let EncoderEvent::Frame(encoded) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
                panic!("expected encoded frame");
            };
            let frame = decoder.decode(&encoded.data).unwrap().expect("decoded pixel buffer");
            assert_eq!((frame.width, frame.height), (w as u32, h as u32));
            decoded += 1;
        }
        assert_eq!(decoded, 10);
        assert_eq!(decoder.is_hardware(), Some(true), "expected hardware HEVC decoder on Apple Silicon");
    }
}
