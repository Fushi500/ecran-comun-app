//! VideoToolbox HEVC low-latency encoder.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/vt_encoder.mm
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Kept from Sunshine: hardware encoder required, real-time, no frame reordering (no
//! B-frames), `MaxKeyFrameInterval`
//! at `i32::MAX` so keyframes only come on request, Rec. 709 colour tags, Main profile
//! with automatic level, `kVTEncodeFrameOptionKey_ForceKeyFrame` for keyframes, a
//! format-description change on a non-keyframe forces the next frame to be a keyframe,
//! and the AVCC to Annex B conversion with parameter sets in front of every keyframe.
//! Different from Sunshine: output is delivered by callback instead of blocking one
//! frame in flight, each frame carries the caller's capture timestamp, and H.264 and
//! 10-bit are not offered (this project streams HEVC; H.264 is `Codec::H264` later).
//! Also different: standard rate control only, with no `DataRateLimits`. Sunshine tries
//! `EnableLowLatencyRateControl` first; on an M4 at 2560x1440 that mode encodes inside
//! `VTCompressionSessionEncodeFrame` (the call blocks about 9.8 ms per frame), so it tops
//! out near 100 fps and the capture queue backs up behind it. Standard rate control
//! returns from the call in under 1 ms and pipelines frames (about 8 ms each, two in
//! flight), which holds 144 fps. A one-second `DataRateLimits` window made it blur text
//! and motion (static text SSIM 0.9998 without it, 0.9969 with it) and is not needed for
//! the host's bitrate changes to take effect. Measured with `scripts/quality/run.sh mac mac`
//! (LEDGER.md, phase 1).

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoCodecType, kCMSampleAttachmentKey_NotSync, kCMTimeInvalid,
};
use objc2_core_video::CVPixelBuffer;
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, kVTCompressionPropertyKey_AllowFrameReordering,
    kVTCompressionPropertyKey_AverageBitRate, kVTCompressionPropertyKey_ColorPrimaries,
    kVTCompressionPropertyKey_ExpectedFrameRate, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTCompressionPropertyKey_TransferFunction, kVTCompressionPropertyKey_YCbCrMatrix,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_HEVC_Main_AutoLevel,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};

use crate::annexb;

/// `kCMVideoCodecType_HEVC` ('hvc1').
const CODEC_HEVC: CMVideoCodecType = 0x6876_6331;
/// `kVTEncodeInfo_FrameDropped`.
const INFO_FRAME_DROPPED: u32 = 1 << 1;
/// Default bitrate for 2560x1440 (Mbit/s * 1e6).
pub const DEFAULT_BITRATE_1440P: u32 = 40_000_000;

#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    #[error("VideoToolbox {call} failed: OSStatus {status}")]
    Status { call: &'static str, status: i32 },
    #[error("could not create a hardware HEVC session: OSStatus {status}")]
    NoSession { status: i32 },
    #[error("frame is {got_w}x{got_h} but the session is {want_w}x{want_h}")]
    WrongSize { got_w: usize, got_h: usize, want_w: u32, want_h: u32 },
}

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

impl EncoderConfig {
    /// 2560x1440 at 40 Mbit/s unless said otherwise.
    pub fn new(width: u32, height: u32, fps: u32) -> Self {
        // Scale the 1440p default with the pixel count, never below 8 Mbit/s.
        let scaled = u64::from(DEFAULT_BITRATE_1440P) * u64::from(width) * u64::from(height) / (2560 * 1440);
        EncoderConfig { width, height, fps, bitrate_bps: scaled.clamp(8_000_000, 200_000_000) as u32 }
    }
}

/// One encoded frame, Annex B, ready for packetizing.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    /// Annex B bytes; keyframes start with VPS, SPS, PPS.
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// The timestamp passed to [`HevcEncoder::encode`] (capture time, microseconds).
    pub pts_us: u64,
    /// Time from `encode` to the callback.
    pub encode_time: Duration,
}

/// What the encoder reports.
#[derive(Debug)]
pub enum EncoderEvent {
    Frame(EncodedFrame),
    /// VideoToolbox dropped the frame (rate control). The encoder knows it did, so later
    /// frames never reference it: no keyframe is needed for a dropped delta frame. For a
    /// dropped requested keyframe (`keyframe_lost`) the caller must ask again.
    Dropped {
        pts_us: u64,
        keyframe_lost: bool,
    },
    Failed {
        pts_us: u64,
        message: String,
    },
}

pub type EventCallback = Box<dyn Fn(EncoderEvent) + Send + Sync + 'static>;

struct FrameCtx {
    pts_us: u64,
    submitted: Instant,
    /// This frame carried `ForceKeyFrame`: if VideoToolbox drops it, the request must be
    /// made again (with an endless GOP no keyframe would come by itself).
    want_keyframe: bool,
}

/// Shared with the VideoToolbox output thread through the refcon pointer.
struct Shared {
    on_event: EventCallback,
    force_keyframe: AtomicBool,
    /// Address of the last format description, compared only, never dereferenced.
    last_format: AtomicU64,
}

pub struct HevcEncoder {
    session: CFRetained<VTCompressionSession>,
    /// Leaked from a `Box` and handed to VideoToolbox as the refcon; freed in `Drop`, after
    /// the session is invalidated. A raw pointer, so moving the encoder never invalidates it.
    shared: NonNull<Shared>,
    cfg: EncoderConfig,
    frame_index: AtomicU64,
    /// Serializes `encode` so frame indexes and timestamps stay monotonic.
    submit: Mutex<()>,
}

// SAFETY: VTCompressionSession calls are documented as thread-safe, and the output
// callback state is `Sync` (`Fn + Send + Sync`, atomics). `submit` orders the encodes.
unsafe impl Send for HevcEncoder {}
// SAFETY: see above; every method takes `&self` and only uses thread-safe calls.
unsafe impl Sync for HevcEncoder {}

fn ok(call: &'static str, status: i32) -> Result<(), EncodeError> {
    if status == 0 { Ok(()) } else { Err(EncodeError::Status { call, status }) }
}

fn set_property(session: &VTCompressionSession, key: &CFString, value: &CFType, name: &str) -> bool {
    // SAFETY: `session` is a live compression session and `value` is a CF type the
    // key accepts (checked by VideoToolbox, which returns an error status otherwise).
    let status = unsafe { objc2_video_toolbox::VTSessionSetProperty(session, key, Some(value)) };
    if status != 0 {
        tracing::warn!("VideoToolbox rejected {name}: OSStatus {status}");
    }
    status == 0
}

fn set_int(session: &VTCompressionSession, key: &CFString, value: i32, name: &str) -> bool {
    set_property(session, key, &CFNumber::new_i32(value), name)
}

fn create_session(
    cfg: &EncoderConfig,
    shared: *mut c_void,
) -> Result<CFRetained<VTCompressionSession>, EncodeError> {
    // The software HEVC encoder is far too slow for 1440p, so hardware is required.
    // SAFETY: the key is a valid static of the VideoToolbox framework.
    let require_hw = unsafe { kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder };
    let spec = CFDictionary::<CFString, CFBoolean>::from_slices(&[require_hw], &[CFBoolean::new(true)]);
    let mut out: *mut VTCompressionSession = ptr::null_mut();
    // SAFETY: `spec` is a valid dictionary, `output_callback` matches the callback
    // type, `shared` outlives the session (see `Drop`), and `out` is a valid out pointer.
    let status = unsafe {
        VTCompressionSession::create(
            None,
            cfg.width as i32,
            cfg.height as i32,
            CODEC_HEVC,
            Some(spec.as_opaque()),
            None,
            None,
            Some(output_callback),
            shared,
            NonNull::from(&mut out),
        )
    };
    match NonNull::new(out) {
        Some(p) if status == 0 => {
            // SAFETY: VTCompressionSessionCreate returns a +1 retained session.
            Ok(unsafe { CFRetained::from_raw(p) })
        }
        _ => Err(EncodeError::NoSession { status }),
    }
}

impl HevcEncoder {
    /// Creates a hardware HEVC session. `on_event` runs on a VideoToolbox thread.
    pub fn new(cfg: EncoderConfig, on_event: EventCallback) -> Result<Self, EncodeError> {
        let shared = NonNull::from(Box::leak(Box::new(Shared {
            on_event,
            force_keyframe: AtomicBool::new(false),
            last_format: AtomicU64::new(0),
        })));
        let refcon = shared.as_ptr().cast::<c_void>();
        let session = match create_session(&cfg, refcon) {
            Ok(session) => session,
            Err(error) => {
                // SAFETY: no session exists, so VideoToolbox holds no reference to `shared`.
                drop(unsafe { Box::from_raw(shared.as_ptr()) });
                return Err(error);
            }
        };

        // SAFETY: the keys and values below are VideoToolbox / CoreVideo statics.
        unsafe {
            set_property(&session, kVTCompressionPropertyKey_RealTime, CFBoolean::new(true), "RealTime");
            set_property(
                &session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                CFBoolean::new(false),
                "AllowFrameReordering",
            );
            set_property(
                &session,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_HEVC_Main_AutoLevel,
                "ProfileLevel",
            );
            set_int(
                &session,
                kVTCompressionPropertyKey_AverageBitRate,
                cfg.bitrate_bps as i32,
                "AverageBitRate",
            );
            set_int(
                &session,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                cfg.fps as i32,
                "ExpectedFrameRate",
            );
            set_int(&session, kVTCompressionPropertyKey_MaxKeyFrameInterval, i32::MAX, "MaxKeyFrameInterval");
            // Rec. 709, the usual tags for SDR desktop content.
            set_property(
                &session,
                kVTCompressionPropertyKey_ColorPrimaries,
                objc2_core_video::kCVImageBufferColorPrimaries_ITU_R_709_2,
                "ColorPrimaries",
            );
            set_property(
                &session,
                kVTCompressionPropertyKey_TransferFunction,
                objc2_core_video::kCVImageBufferTransferFunction_ITU_R_709_2,
                "TransferFunction",
            );
            set_property(
                &session,
                kVTCompressionPropertyKey_YCbCrMatrix,
                objc2_core_video::kCVImageBufferYCbCrMatrix_ITU_R_709_2,
                "YCbCrMatrix",
            );
            let status = session.prepare_to_encode_frames();
            if status != 0 {
                tracing::warn!("VTCompressionSessionPrepareToEncodeFrames failed: {status}");
            }
        }

        Ok(HevcEncoder { session, shared, cfg, frame_index: AtomicU64::new(0), submit: Mutex::new(()) })
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.cfg
    }

    fn shared(&self) -> &Shared {
        // SAFETY: `shared` points at the leaked box, which lives until `Drop` frees it.
        unsafe { self.shared.as_ref() }
    }

    /// The next submitted frame becomes a keyframe (IDR) with VPS, SPS and PPS in front.
    pub fn force_keyframe(&self) {
        self.shared().force_keyframe.store(true, Ordering::SeqCst);
    }

    /// Submits one frame. `pts_us` comes back in the [`EncodedFrame`]. The frame is
    /// retained by VideoToolbox until encoded, so the caller may release its reference.
    pub fn encode(&self, frame: &CVPixelBuffer, pts_us: u64) -> Result<(), EncodeError> {
        let (w, h) =
            (objc2_core_video::CVPixelBufferGetWidth(frame), objc2_core_video::CVPixelBufferGetHeight(frame));
        if w != self.cfg.width as usize || h != self.cfg.height as usize {
            return Err(EncodeError::WrongSize {
                got_w: w,
                got_h: h,
                want_w: self.cfg.width,
                want_h: self.cfg.height,
            });
        }
        let _order = self.submit.lock().unwrap_or_else(|e| e.into_inner());
        let index = self.frame_index.fetch_add(1, Ordering::SeqCst);
        let want_keyframe = self.shared().force_keyframe.swap(false, Ordering::SeqCst);
        let props = want_keyframe.then(|| {
            // SAFETY: valid VideoToolbox static key.
            let key = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            CFDictionary::<CFString, CFBoolean>::from_slices(&[key], &[CFBoolean::new(true)])
        });
        let ctx = Box::into_raw(Box::new(FrameCtx { pts_us, submitted: Instant::now(), want_keyframe }));
        // SAFETY: `frame` is a live pixel buffer of the session's size; `ctx` is reclaimed
        // in `output_callback` (once per submitted frame), or below on failure.
        let status = unsafe {
            self.session.encode_frame(
                frame,
                CMTime::new(index as i64, self.cfg.fps as i32),
                kCMTimeInvalid,
                props.as_ref().map(|p| p.as_opaque()),
                ctx.cast::<c_void>(),
                ptr::null_mut(),
            )
        };
        if status != 0 {
            // SAFETY: on failure VideoToolbox never calls back for this frame.
            drop(unsafe { Box::from_raw(ctx) });
            if want_keyframe {
                // The request was not delivered; keep it for the next frame.
                self.shared().force_keyframe.store(true, Ordering::SeqCst);
            }
            return Err(EncodeError::Status { call: "VTCompressionSessionEncodeFrame", status });
        }
        Ok(())
    }

    /// Changes the average bitrate of the running session (VideoToolbox applies it to the
    /// following frames; measured to work under standard rate control: a run capped at
    /// 8 Mbit/s averaged 8.05 Mbit/s in the scroll). False if refused.
    pub fn set_bitrate(&self, bps: u32) -> bool {
        // SAFETY: valid VideoToolbox static key on a live session.
        unsafe {
            set_int(
                &self.session,
                kVTCompressionPropertyKey_AverageBitRate,
                bps.min(i32::MAX as u32) as i32,
                "AverageBitRate",
            )
        }
    }

    /// Waits until every submitted frame has been delivered to the callback.
    pub fn flush(&self) -> Result<(), EncodeError> {
        // SAFETY: live session; kCMTimeInvalid means "all frames".
        let status = unsafe { self.session.complete_frames(kCMTimeInvalid) };
        ok("VTCompressionSessionCompleteFrames", status)
    }
}

impl Drop for HevcEncoder {
    fn drop(&mut self) {
        // SAFETY: after Invalidate returns no further callbacks run, so `shared` (the
        // refcon, from `Box::leak` in `new`) is freed exactly once, right after.
        unsafe {
            let _ = self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            drop(Box::from_raw(self.shared.as_ptr()));
        }
    }
}

/// Reads the NotSync attachment: a frame is a sync (key) frame unless it says otherwise.
fn is_sync_frame(sample: &CMSampleBuffer) -> bool {
    // SAFETY: `sample` is a live sample buffer; the attachments array and its first
    // dictionary are owned by it and only read here.
    unsafe {
        let Some(attachments) = sample.sample_attachments_array(false) else {
            return true;
        };
        if attachments.count() <= 0 {
            return true;
        }
        let dict = attachments.value_at_index(0).cast::<CFDictionary>();
        if dict.is_null() {
            return true;
        }
        let key: *const CFString = kCMSampleAttachmentKey_NotSync;
        let not_sync = (*dict).value(key.cast::<c_void>());
        if not_sync.is_null() {
            return true;
        }
        !(*not_sync.cast::<CFBoolean>()).as_bool()
    }
}

/// Converts a sample buffer to Annex B (parameter sets first on keyframes).
fn sample_to_annexb(sample: &CMSampleBuffer, sync: bool, shared: &Shared) -> Result<Vec<u8>, String> {
    // SAFETY: all CoreMedia calls below read from the live `sample`; out pointers are
    // valid locals, and the parameter set pointers stay valid while `format` lives.
    unsafe {
        let format = sample.format_description().ok_or("sample buffer has no format description")?;
        // A new format on a delta frame would never reach the client (parameter sets
        // are only sent with keyframes), so make the next frame a keyframe.
        let addr = CFRetained::as_ptr(&format).as_ptr() as u64;
        let prev = shared.last_format.swap(addr, Ordering::SeqCst);
        if !sync && prev != 0 && prev != addr {
            tracing::warn!("format description changed without a keyframe; forcing a keyframe");
            shared.force_keyframe.store(true, Ordering::SeqCst);
        }

        let mut count = 0usize;
        let mut nal_len: i32 = 4;
        let mut p: *const u8 = ptr::null();
        let mut size = 0usize;
        let status = objc2_core_media::CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
            &format,
            0,
            &mut p,
            &mut size,
            &mut count,
            &mut nal_len,
        );
        if status != 0 {
            return Err(format!("parameter set query failed: {status}"));
        }
        let mut sets: Vec<&[u8]> = Vec::new();
        if sync {
            for i in 0..count {
                let (mut p, mut size) = (ptr::null(), 0usize);
                let status = objc2_core_media::CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    &format,
                    i,
                    &mut p,
                    &mut size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                if status != 0 || p.is_null() || size == 0 {
                    return Err(format!("parameter set {i} query failed: {status}"));
                }
                sets.push(std::slice::from_raw_parts(p, size));
            }
            if let Some(first) = sets.first()
                && annexb::hevc_nal_type(first[0]) != annexb::HEVC_VPS
            {
                tracing::error!("leading parameter set is not a VPS");
            }
        }

        let block = sample.data_buffer().ok_or("sample buffer has no data buffer")?;
        let (mut at, mut total) = (0usize, 0usize);
        let mut data: *mut std::ffi::c_char = ptr::null_mut();
        let status = block.data_pointer(0, &mut at, &mut total, &mut data);
        if status != 0 || at < total || data.is_null() {
            return Err(format!("block buffer is not contiguous (status {status}, {at} of {total})"));
        }
        let bytes = std::slice::from_raw_parts(data.cast::<u8>(), total);
        let mut out = Vec::with_capacity(total + 128);
        annexb::append_annexb(bytes, nal_len as usize, &sets, &mut out).map_err(|e| e.to_string())?;
        Ok(out)
    }
}

unsafe extern "C-unwind" fn output_callback(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: i32,
    flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: `refcon` is the `Shared` box owned by the encoder, which outlives all
    // callbacks; `frame_refcon` is the `FrameCtx` leaked by `encode`, reclaimed here once.
    let (shared, ctx) =
        unsafe { (&*refcon.cast::<Shared>(), *Box::from_raw(frame_refcon.cast::<FrameCtx>())) };
    let pts_us = ctx.pts_us;
    if status != 0 {
        (shared.on_event)(EncoderEvent::Failed {
            pts_us,
            message: format!("VideoToolbox encode failed: OSStatus {status}"),
        });
        return;
    }
    // SAFETY: a non-null sample is valid for the duration of the callback.
    let sample = unsafe { sample.as_ref() };
    let Some(sample) = sample.filter(|_| flags.0 & INFO_FRAME_DROPPED == 0) else {
        // No keyframe here: a frame the encoder dropped itself is not a reference for the
        // following ones. Forcing one made a storm at a low bitrate: the keyframe was over
        // the per-frame budget, so the encoder dropped the next frame, which forced another
        // keyframe (every frame a keyframe at 2 Mbit/s, 24 Nov). A dropped frame that was
        // the requested keyframe is reported as such; the caller asks again (one owner of
        // the retry, so a retry is never doubled).
        (shared.on_event)(EncoderEvent::Dropped { pts_us, keyframe_lost: ctx.want_keyframe });
        return;
    };
    let keyframe = is_sync_frame(sample);
    match sample_to_annexb(sample, keyframe, shared) {
        Ok(data) => (shared.on_event)(EncoderEvent::Frame(EncodedFrame {
            data,
            keyframe,
            pts_us,
            encode_time: ctx.submitted.elapsed(),
        })),
        Err(message) => {
            shared.force_keyframe.store(true, Ordering::SeqCst);
            (shared.on_event)(EncoderEvent::Failed { pts_us, message });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use objc2_core_video::{
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    };

    use super::*;
    use crate::macos::synthetic;

    /// Fills the luma plane with fresh noise (incompressible), so a tiny bitrate makes the
    /// encoder drop frames.
    fn fill_noise(buf: &CVPixelBuffer, seed: u32) {
        // SAFETY: the buffer is locked for the whole write; plane pointer, stride and height
        // come from CoreVideo for this buffer, and each row is written within its width.
        unsafe {
            assert_eq!(CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags(0)), 0);
            let width = objc2_core_video::CVPixelBufferGetWidth(buf);
            let height = objc2_core_video::CVPixelBufferGetHeight(buf);
            let base = CVPixelBufferGetBaseAddressOfPlane(buf, 0).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buf, 0);
            let mut x = seed.wrapping_mul(2_654_435_761).max(1);
            for y in 0..height {
                let row = std::slice::from_raw_parts_mut(base.add(y * stride), width);
                for px in row.iter_mut() {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    *px = (x >> 24) as u8;
                }
            }
            CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags(0));
        }
    }

    /// At a bitrate far below what the picture needs, the following frames must not turn
    /// into keyframes (the 24 Nov storm: every frame a keyframe at 2 Mbit/s), delta frames
    /// keep coming, and a keyframe request still produces exactly one keyframe. Standard
    /// rate control without `DataRateLimits` overshoots instead of dropping; if VideoToolbox
    /// does drop, a dropped delta frame must not force a keyframe either. Noise, then a still
    /// picture so the budget refills. Real VideoToolbox, no permission needed.
    #[test]
    fn a_starved_bitrate_makes_no_keyframe_storm() {
        let mut cfg = EncoderConfig::new(1920, 1080, 60);
        cfg.bitrate_bps = 300_000;
        let (tx, rx) = mpsc::channel::<EncoderEvent>();
        let encoder = HevcEncoder::new(
            cfg,
            Box::new(move |event| {
                let _ = tx.send(event);
            }),
        )
        .unwrap();
        let buffer = synthetic::new_nv12_buffer(1920, 1080).unwrap();
        let (mut keyframes, mut dropped, mut deltas_after_noise, mut bytes) = (0u32, 0u32, 0u32, 0usize);
        let mut requested_at = None;
        let mut keyframes_after_request = 0u32;
        for i in 0..300u32 {
            if i < 120 {
                fill_noise(&buffer, i + 1);
            } else {
                synthetic::fill_moving_pattern(&buffer, 0).unwrap();
            }
            if i == 240 {
                encoder.force_keyframe();
                requested_at = Some(i);
            }
            encoder.encode(&buffer, u64::from(i) * 16_667).unwrap();
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                EncoderEvent::Frame(f) => {
                    keyframes += u32::from(f.keyframe);
                    bytes += f.data.len();
                    if requested_at.is_some() {
                        keyframes_after_request += u32::from(f.keyframe);
                    } else if i >= 120 && !f.keyframe {
                        deltas_after_noise += 1;
                    }
                }
                EncoderEvent::Dropped { keyframe_lost, .. } => {
                    if requested_at.is_none() {
                        assert!(!keyframe_lost, "no keyframe was requested yet");
                    } else if keyframe_lost {
                        // The caller's job: ask again (the host pipeline does).
                        encoder.force_keyframe();
                    }
                    dropped += 1;
                }
                EncoderEvent::Failed { message, .. } => panic!("encode failed: {message}"),
            }
        }
        eprintln!(
            "keyframes {keyframes}, dropped by the encoder {dropped}, delta frames after the noise {deltas_after_noise}, keyframes after the request {keyframes_after_request}, {:.2} Mbit/s against 0.3",
            bytes as f64 * 8.0 * 60.0 / 300.0 / 1e6
        );
        assert!(deltas_after_noise > 0, "no delta frame came out after the noise");
        assert_eq!(
            keyframes - keyframes_after_request,
            1,
            "only the first frame was a keyframe before the request"
        );
        assert_eq!(keyframes_after_request, 1, "the requested keyframe came out exactly once");
    }
}
