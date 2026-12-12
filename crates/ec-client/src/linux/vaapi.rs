//! HEVC hardware decode through FFmpeg's VA-API hwaccel, one access unit at a time.
//!
//! Decoder setup adapted from moonlight-qt (GPL-3.0):
//!   repo   https://github.com/moonlight-stream/moonlight-qt
//!   path   app/streaming/video/ffmpeg.cpp (hw device context, low-delay flags)
//!   commit d0ce158513ee2033ae7c80ce37963a4c0ac6934d
//! Frames are either mapped to DRM PRIME for the zero-copy renderer (`zero_copy.rs`) or
//! copied to system memory as NV12.

use std::error::Error;
use std::ffi::{CStr, CString, c_int};
use std::fmt;
use std::ptr;
use std::time::Instant;

use super::drm_sys::{self as drm, AVDRMFrameDescriptor};
use super::ffmpeg_sys as ff;

/// Spare VA surfaces for the displayed picture and pending coalesced export.
const EXTRA_HW_FRAMES: c_int = 6;

/// One decoded picture: NV12 in system memory, or a GPU surface exported as DRM PRIME.
pub enum Picture<'a> {
    Nv12(Nv12<'a>),
    Prime(PrimeFrame),
}

/// Stable identity of a VA-API surface within its `AVHWFramesContext` pool, used to cache
/// the imported EGLImages and SDL texture across frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceKey {
    /// Address of the underlying `AVHWFramesContext` (`(*hw_frames_ctx).data as usize`).
    /// Valid while the cache retains an `AVBufferRef` to the same pool.
    pub pool_id: usize,
    pub surface_id: drm::VASurfaceID,
    pub width: i32,
    pub height: i32,
}

/// A DRM PRIME descriptor exported from a [`PrimeFrame`]. When exported directly through
/// `vaExportSurfaceHandle`, dropping this guard closes the temporary dma-buf file
/// descriptors immediately (EGL keeps its own kernel references after `eglCreateImage`).
pub struct ExportedDescriptor<'a> {
    inner: ExportedDescriptorInner<'a>,
}

#[allow(clippy::large_enum_variant)] // stack-only guard used on cache miss; avoid heap boxing
enum ExportedDescriptorInner<'a> {
    Borrowed(&'a AVDRMFrameDescriptor),
    Owned(AVDRMFrameDescriptor),
}

impl ExportedDescriptor<'_> {
    pub fn as_av_drm(&self) -> &AVDRMFrameDescriptor {
        match &self.inner {
            ExportedDescriptorInner::Borrowed(d) => d,
            ExportedDescriptorInner::Owned(d) => d,
        }
    }
}

impl Drop for ExportedDescriptor<'_> {
    fn drop(&mut self) {
        if let ExportedDescriptorInner::Owned(d) = &mut self.inner {
            let count = usize::try_from(d.nb_objects).unwrap_or(0).min(drm::AV_DRM_MAX_PLANES);
            for obj in &mut d.objects[..count] {
                if obj.fd >= 0 {
                    // SAFETY: owned fd returned by `vaExportSurfaceHandle`.
                    unsafe { drm::close(obj.fd) };
                    obj.fd = -1;
                }
            }
        }
    }
}

enum PrimeKind {
    /// Synchronized VA-API `AVFrame` exported lazily on the first use of a pool slot.
    Direct { va_display: drm::VADisplay, surface_id: drm::VASurfaceID, pool_id: usize },
    /// Fallback `AV_PIX_FMT_DRM_PRIME` frame produced by `av_hwframe_map`.
    Mapped,
}

/// A decoded VA-API surface for the zero-copy renderer. Dropping it releases the FFmpeg
/// frame reference and returns the VA surface to the decoder pool, so keep it alive while
/// the GPU may still be reading from it.
pub struct PrimeFrame {
    frame: *mut ff::AVFrame,
    width: i32,
    height: i32,
    kind: PrimeKind,
}

impl PrimeFrame {
    pub fn width(&self) -> i32 {
        self.width
    }

    pub fn height(&self) -> i32 {
        self.height
    }

    /// Cache key for direct VA-API surfaces, allowing the renderer to reuse the imported
    /// EGLImages and SDL texture whenever the decoder cycles back to the same surface.
    pub fn cache_key(&self) -> Option<SurfaceKey> {
        match self.kind {
            PrimeKind::Direct { surface_id, pool_id, .. } => {
                Some(SurfaceKey { pool_id, surface_id, width: self.width, height: self.height })
            }
            PrimeKind::Mapped => None,
        }
    }

    /// Returns a new owned `AVBufferRef` keeping this frame's `AVHWFramesContext` pool alive
    /// so `SurfaceKey::pool_id` and the cached VA surface BOs remain valid.
    pub fn ref_frames_ctx(&self) -> *mut ff::AVBufferRef {
        // SAFETY: `self.frame` is a valid owned AVFrame; `av_buffer_ref` handles null safely.
        unsafe {
            let ctx = (*self.frame).hw_frames_ctx;
            if ctx.is_null() { ptr::null_mut() } else { drm::av_buffer_ref(ctx) }
        }
    }

    /// Exports DRM PRIME descriptors for EGL import. Only called on a surface-pool cache miss
    /// (typically once per DPB surface at stream start) or in fallback mapped mode.
    pub fn export_descriptor(&self) -> Result<ExportedDescriptor<'_>, String> {
        match self.kind {
            PrimeKind::Mapped => {
                // SAFETY: `Decoder::map` checked that `data[0]` is non-null and the frame is
                // `AV_PIX_FMT_DRM_PRIME`.
                let desc = unsafe { &*(*self.frame).data[0].cast::<AVDRMFrameDescriptor>() };
                Ok(ExportedDescriptor { inner: ExportedDescriptorInner::Borrowed(desc) })
            }
            PrimeKind::Direct { va_display, surface_id, .. } => {
                let mut va_desc = drm::VADRMPRIMESurfaceDescriptor::default();
                let base_flags = drm::VA_EXPORT_SURFACE_READ_ONLY;
                // SAFETY: `va_display` is kept alive by the decoder's hw_device_ctx and the
                // cloned `self.frame`'s `hw_frames_ctx`; `va_desc` matches `va/va_drmcommon.h`.
                let mut status = unsafe {
                    drm::vaExportSurfaceHandle(
                        va_display,
                        surface_id,
                        drm::VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                        base_flags | drm::VA_EXPORT_SURFACE_SEPARATE_LAYERS,
                        ptr::from_mut(&mut va_desc).cast(),
                    )
                };
                if status != drm::VA_STATUS_SUCCESS {
                    va_desc = drm::VADRMPRIMESurfaceDescriptor::default();
                    status = unsafe {
                        drm::vaExportSurfaceHandle(
                            va_display,
                            surface_id,
                            drm::VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
                            base_flags | drm::VA_EXPORT_SURFACE_COMPOSED_LAYERS,
                            ptr::from_mut(&mut va_desc).cast(),
                        )
                    };
                }
                if status != drm::VA_STATUS_SUCCESS {
                    return Err(format!("vaExportSurfaceHandle failed: VAStatus {status}"));
                }
                Ok(ExportedDescriptor {
                    inner: ExportedDescriptorInner::Owned(drm::va_desc_to_av_drm(&va_desc)),
                })
            }
        }
    }
}

impl Drop for PrimeFrame {
    fn drop(&mut self) {
        // SAFETY: owned frame; av_frame_free unrefs it and nulls the pointer.
        unsafe { ff::av_frame_free(&mut self.frame) };
    }
}

/// One decoded picture in NV12, valid only during the callback that receives it. The planes
/// are raw pointers: FFmpeg's row padding is not guaranteed to be initialised, so no Rust
/// slice is made over them; the renderer hands the pointers straight to SDL.
pub struct Nv12<'a> {
    pub width: usize,
    pub height: usize,
    pub y: *const u8,
    pub y_stride: c_int,
    pub uv: *const u8,
    pub uv_stride: c_int,
    _frame: std::marker::PhantomData<&'a ff::AVFrame>,
}

#[cfg(test)]
impl<'a> Nv12<'a> {
    pub(super) fn from_slices(width: usize, height: usize, y: &'a [u8], uv: &'a [u8]) -> Self {
        assert!(y.len() >= width * height);
        assert!(uv.len() >= width * height / 2);
        Self {
            width,
            height,
            y: y.as_ptr(),
            y_stride: width as c_int,
            uv: uv.as_ptr(),
            uv_stride: width as c_int,
            _frame: std::marker::PhantomData,
        }
    }
}

#[derive(Debug)]
pub struct AvError {
    what: &'static str,
    code: c_int,
}

impl fmt::Display for AvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0 as std::ffi::c_char; 128];
        // SAFETY: buf is writable for its length and av_strerror NUL-terminates it.
        let text = unsafe {
            ff::av_strerror(self.code, buf.as_mut_ptr(), buf.len());
            CStr::from_ptr(buf.as_ptr())
        };
        write!(f, "{}: {} ({})", self.what, text.to_string_lossy(), self.code)
    }
}

impl Error for AvError {}

fn check(what: &'static str, code: c_int) -> Result<c_int, AvError> {
    if code < 0 { Err(AvError { what, code }) } else { Ok(code) }
}

/// `AVERROR(EAGAIN)`.
const EAGAIN: c_int = -11;

/// Fails unless the FFmpeg libraries loaded at run time have the major versions the
/// bindings were generated from; struct layouts change between majors.
pub fn check_versions() -> Result<(), String> {
    // SAFETY: plain version getters.
    let (codec, util) = unsafe { (ff::avcodec_version() >> 16, ff::avutil_version() >> 16) };
    if codec != ff::LIBAVCODEC_VERSION_MAJOR || util != ff::LIBAVUTIL_VERSION_MAJOR {
        return Err(format!(
            "FFmpeg libavcodec {codec} / libavutil {util} is installed, but this build expects {} / {}; \
             run scripts/linux/ffmpeg-bindings.sh and rebuild",
            ff::LIBAVCODEC_VERSION_MAJOR,
            ff::LIBAVUTIL_VERSION_MAJOR
        ));
    }
    Ok(())
}

pub struct Decoder {
    ctx: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    hw: *mut ff::AVFrame,
    staging: *mut ff::AVFrame,
    sw: *mut ff::AVFrame,
    /// True when `hw` holds a decoded surface waiting for [`Self::export_pending`].
    has_pending: bool,
    /// Hand out [`Picture::Prime`] frames instead of copying to system memory.
    zero_copy: bool,
    /// A display GPU selected by EGL has not proved it can decode this stream yet.
    probing_display: bool,
    /// When the last picture left the decoder (before the GPU wait of the map or copy).
    frame_out: Option<Instant>,
}

impl Decoder {
    /// Opening a VA device can succeed even on a GPU that cannot decode the
    /// incoming HEVC profile. Keep the default device as a fallback until the
    /// station exports its first frame.
    pub(super) fn for_display(path: &str) -> Result<Self, Box<dyn Error>> {
        let mut decoder = Self::new(Some(path), true)?;
        decoder.probing_display = true;
        Ok(decoder)
    }

    pub(super) fn probing_display(&self) -> bool {
        self.probing_display
    }

    /// Opens an HEVC decoder on a VA-API device. `device` is a DRM render node such as
    /// `/dev/dri/renderD128`; `None` lets FFmpeg pick the default one. With `zero_copy`,
    /// pictures are mapped to DRM PRIME; if that fails once, the decoder falls back to
    /// copying for good.
    pub fn new(device: Option<&str>, zero_copy: bool) -> Result<Self, Box<dyn Error>> {
        check_versions()?;
        let device = device.map(CString::new).transpose()?;
        // SAFETY: every pointer comes from the FFmpeg allocator and is checked before use;
        // `Drop` frees whatever was allocated if a later step fails.
        unsafe {
            ff::av_log_set_level(ff::AV_LOG_ERROR as c_int);
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_HEVC);
            if codec.is_null() {
                return Err("this FFmpeg has no HEVC decoder".into());
            }
            let this = Self {
                ctx: ff::avcodec_alloc_context3(codec),
                packet: ff::av_packet_alloc(),
                hw: ff::av_frame_alloc(),
                staging: ff::av_frame_alloc(),
                sw: ff::av_frame_alloc(),
                has_pending: false,
                zero_copy,
                probing_display: false,
                frame_out: None,
            };
            if this.ctx.is_null()
                || this.packet.is_null()
                || this.hw.is_null()
                || this.staging.is_null()
                || this.sw.is_null()
            {
                return Err("FFmpeg allocation failed".into());
            }
            let mut hw_device = ptr::null_mut();
            check(
                "VA-API device",
                ff::av_hwdevice_ctx_create(
                    &mut hw_device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    device.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
                    ptr::null_mut(),
                    0,
                ),
            )?;
            // The context takes this reference; avcodec_free_context releases it.
            (*this.ctx).hw_device_ctx = hw_device;
            (*this.ctx).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            // A hardware decoder needs no frame threads, and they add a frame of delay.
            (*this.ctx).thread_count = 1;
            if zero_copy {
                (*this.ctx).extra_hw_frames = EXTRA_HW_FRAMES;
            }
            check("open HEVC decoder", ff::avcodec_open2(this.ctx, codec, ptr::null_mut()))?;
            Ok(this)
        }
    }

    /// Whether pictures still come out as DRM PRIME.
    pub fn zero_copy(&self) -> bool {
        self.zero_copy
    }

    /// Switches to the CPU copy for the rest of this decoder's life.
    pub fn disable_zero_copy(&mut self) {
        self.zero_copy = false;
    }

    /// When the last picture came out of the decoder, before the wait for the GPU.
    pub fn frame_out(&self) -> Option<Instant> {
        self.frame_out
    }

    /// Forgets the current stream; the next access unit must be a keyframe.
    pub fn flush(&mut self) {
        self.has_pending = false;
        // SAFETY: an open codec context and owned frames.
        unsafe {
            ff::av_frame_unref(self.hw);
            ff::av_frame_unref(self.staging);
            ff::avcodec_flush_buffers(self.ctx);
        }
    }

    /// Decodes one complete access unit into the decoder's pending surface without mapping
    /// or copying it yet. Any earlier unexported pending surface is released immediately so
    /// bursty wakes only pay `av_hwframe_map` / EGL import / CPU download once before present.
    /// Returns whether at least one picture was decoded.
    pub fn decode_only(&mut self, access_unit: &[u8]) -> Result<bool, AvError> {
        let size = c_int::try_from(access_unit.len())
            .map_err(|_| AvError { what: "access unit size", code: -22 })?;
        // SAFETY: the packet borrows `access_unit` only during send_packet. With `buf` null,
        // FFmpeg copies the data into its own padded buffer before returning.
        unsafe {
            (*self.packet).data = access_unit.as_ptr().cast_mut();
            (*self.packet).size = size;
            (*self.packet).buf = ptr::null_mut();
            let sent = ff::avcodec_send_packet(self.ctx, self.packet);
            (*self.packet).data = ptr::null_mut();
            (*self.packet).size = 0;
            check("send HEVC packet", sent)?;
            let mut produced = false;
            loop {
                let got = ff::avcodec_receive_frame(self.ctx, self.staging);
                if got == EAGAIN {
                    return Ok(produced);
                }
                check("decode HEVC", got)?;
                std::mem::swap(&mut self.hw, &mut self.staging);
                ff::av_frame_unref(self.staging);
                self.has_pending = true;
                self.frame_out = Some(Instant::now());
                produced = true;
            }
        }
    }

    /// Exports the latest surface decoded by [`Self::decode_only`], mapping to DRM PRIME or
    /// copying to NV12 once. Returns whether a pending surface was exported.
    pub fn export_pending(&mut self, mut on_frame: impl FnMut(Picture<'_>) -> bool) -> Result<bool, AvError> {
        if !self.has_pending {
            return Ok(false);
        }
        self.has_pending = false;
        // SAFETY: `self.hw` holds the decoded surface captured by `decode_only`.
        unsafe {
            let result = self.download(&mut on_frame);
            ff::av_frame_unref(self.hw);
            result?;
        }
        self.probing_display = false;
        Ok(true)
    }

    /// Decodes one complete access unit and calls `on_frame` for each picture it yields.
    /// A low-delay stream yields exactly one.
    ///
    /// `on_frame` returns whether it took the picture. Only a [`Picture::Prime`] one can be
    /// refused (`false`, the renderer could not import it): the decoder then switches to
    /// copying for good and calls `on_frame` again with the same picture as NV12.
    pub fn push(
        &mut self,
        access_unit: &[u8],
        mut on_frame: impl FnMut(Picture<'_>) -> bool,
    ) -> Result<(), AvError> {
        let size = c_int::try_from(access_unit.len())
            .map_err(|_| AvError { what: "access unit size", code: -22 })?;
        // SAFETY: the packet borrows `access_unit` only during send_packet. With `buf` null,
        // FFmpeg copies the data into its own padded buffer before returning.
        unsafe {
            if self.has_pending {
                self.has_pending = false;
                ff::av_frame_unref(self.hw);
            }
            (*self.packet).data = access_unit.as_ptr().cast_mut();
            (*self.packet).size = size;
            (*self.packet).buf = ptr::null_mut();
            let sent = ff::avcodec_send_packet(self.ctx, self.packet);
            (*self.packet).data = ptr::null_mut();
            (*self.packet).size = 0;
            check("send HEVC packet", sent)?;
            loop {
                let got = ff::avcodec_receive_frame(self.ctx, self.hw);
                if got == EAGAIN {
                    return Ok(());
                }
                check("decode HEVC", got)?;
                self.frame_out = Some(Instant::now());
                let result = self.download(&mut on_frame);
                ff::av_frame_unref(self.hw);
                result?;
            }
        }
    }

    /// Returns the underlying `VADisplay` from `ctx->hw_device_ctx`, if available.
    unsafe fn va_display(&self) -> Option<drm::VADisplay> {
        unsafe {
            let dev_ref = (*self.ctx).hw_device_ctx;
            if dev_ref.is_null() || (*dev_ref).data.is_null() {
                return None;
            }
            let dev_ctx = (*dev_ref).data.cast::<drm::AVHWDeviceContextHeader>();
            let hwctx = (*dev_ctx).hwctx;
            if hwctx.is_null() {
                return None;
            }
            let display = (*hwctx.cast::<drm::AVVAAPIDeviceContextHeader>()).display;
            if display.is_null() { None } else { Some(display) }
        }
    }

    /// Prepares a zero-copy [`PrimeFrame`] for the decoded VA-API surface. Prefers a direct
    /// refcounted VA-API handle. Falls back to FFmpeg's `av_hwframe_map` if no
    /// `VADisplay` / pool exists.
    unsafe fn prepare_prime(&mut self) -> Result<PrimeFrame, AvError> {
        // SAFETY (caller): `hw` holds a decoded VA-API frame.
        unsafe {
            if let Some(va_display) = self.va_display() {
                let frames_ctx = (*self.hw).hw_frames_ctx;
                // Note: VASurfaceID 0 is valid on some VA-API drivers; only u32::MAX
                // (`VA_INVALID_SURFACE`) is invalid.
                let surface_id = (*self.hw).data[3] as usize as drm::VASurfaceID;
                if !frames_ctx.is_null()
                    && !(*frames_ctx).data.is_null()
                    && surface_id != drm::VASurfaceID::MAX
                {
                    // Export does not synchronize VA writes. Even an already-imported
                    // surface contains a new decode on every reuse. Wait once for the
                    // selected frame, after coalescing any superseded frames.
                    let status = drm::vaSyncSurface(va_display, surface_id);
                    if status != drm::VA_STATUS_SUCCESS {
                        eprintln!("Video: vaSyncSurface failed with VAStatus {status}");
                        return Err(AvError { what: "synchronize VA-API frame", code: -5 });
                    }
                    let cloned = drm::av_frame_clone(self.hw);
                    if cloned.is_null() {
                        return Err(AvError { what: "clone VA-API frame", code: -12 });
                    }
                    let (width, height) = ((*self.hw).width, (*self.hw).height);
                    return Ok(PrimeFrame {
                        frame: cloned,
                        width,
                        height,
                        kind: PrimeKind::Direct {
                            va_display,
                            surface_id,
                            pool_id: (*frames_ctx).data as usize,
                        },
                    });
                }
            }
            self.map()
        }
    }

    /// Fallback: maps the decoded VA-API surface to DRM PRIME through FFmpeg.
    unsafe fn map(&mut self) -> Result<PrimeFrame, AvError> {
        // SAFETY (caller): `hw` holds a decoded VA-API frame.
        unsafe {
            let mut dst = ff::av_frame_alloc();
            if dst.is_null() {
                return Err(AvError { what: "allocate DRM PRIME frame", code: -12 });
            }
            (*dst).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME.0;
            let mapped = check(
                "map VA-API surface to DRM PRIME",
                drm::av_hwframe_map(dst, self.hw, drm::AV_HWFRAME_MAP_READ),
            );
            let usable = mapped.is_ok()
                && (*dst).format == ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME.0
                && !(*dst).data[0].is_null();
            if !usable {
                ff::av_frame_free(&mut dst);
                return Err(mapped
                    .err()
                    .unwrap_or(AvError { what: "mapped frame is not DRM PRIME", code: -22 }));
            }
            let (width, height) = ((*self.hw).width, (*self.hw).height);
            (*dst).width = width;
            (*dst).height = height;
            Ok(PrimeFrame { frame: dst, width, height, kind: PrimeKind::Mapped })
        }
    }

    /// Hands the decoded VA-API surface to `on_frame`: zero-copy DRM PRIME when enabled,
    /// else copied into system memory as NV12. A PRIME picture that `on_frame` refuses
    /// is copied the same way, so the frame is not lost.
    unsafe fn download(&mut self, on_frame: &mut impl FnMut(Picture<'_>) -> bool) -> Result<(), AvError> {
        // SAFETY (caller): `hw` holds a decoded frame; `sw` is ours and reset here.
        unsafe {
            if self.zero_copy && (*self.hw).format == ff::AVPixelFormat::AV_PIX_FMT_VAAPI.0 {
                match self.prepare_prime() {
                    Ok(prime) => {
                        if on_frame(Picture::Prime(prime)) {
                            return Ok(());
                        }
                        // `hw` is still the decoded surface: copy it below.
                        self.zero_copy = false;
                    }
                    Err(e) => {
                        eprintln!(
                            "Video: zero-copy is off for this session: {e}; copying frames to system memory"
                        );
                        self.zero_copy = false;
                    }
                }
            }
            ff::av_frame_unref(self.sw);
            (*self.sw).format = ff::AVPixelFormat::AV_PIX_FMT_NV12.0;
            let src: *const ff::AVFrame = if (*self.hw).format == ff::AVPixelFormat::AV_PIX_FMT_VAAPI.0 {
                check("download VA-API surface", ff::av_hwframe_transfer_data(self.sw, self.hw, 0))?;
                self.sw
            } else {
                self.hw
            };
            let f = &*src;
            if f.format != ff::AVPixelFormat::AV_PIX_FMT_NV12.0 {
                return Err(AvError { what: "decoded picture is not 8-bit NV12", code: -22 });
            }
            if f.width <= 0
                || f.height <= 0
                || f.data[0].is_null()
                || f.data[1].is_null()
                || f.linesize[0] < f.width
                || f.linesize[1] < f.width
            {
                return Err(AvError { what: "decoded NV12 picture has an unusable layout", code: -22 });
            }
            // An NV12 picture is always taken; a failed upload is the caller's to report.
            let _ = on_frame(Picture::Nv12(Nv12 {
                width: f.width as usize,
                height: f.height as usize,
                y: f.data[0],
                y_stride: f.linesize[0],
                uv: f.data[1],
                uv_stride: f.linesize[1],
                _frame: std::marker::PhantomData,
            }));
            ff::av_frame_unref(self.sw);
        }
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: each free function accepts a pointer to a null or owned pointer.
        unsafe {
            ff::av_frame_free(&mut self.sw);
            ff::av_frame_free(&mut self.staging);
            ff::av_frame_free(&mut self.hw);
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

/// Decodes an Annex B HEVC file one access unit at a time, as the station does, and
/// reports the time per frame from access unit in to NV12 in system memory.
pub fn decode_file(path: &std::path::Path) -> Result<String, Box<dyn Error>> {
    let data = std::fs::read(path)?;
    let device = ec_platform::linux::vaapi_device()?;
    let mut decoder = Decoder::new(device.as_deref(), false)?;
    let units = ec_platform::annexb::split_hevc_access_units(&data);
    let (mut frames, mut size, mut times) = (0u32, (0, 0), Vec::with_capacity(units.len()));
    let total = std::time::Instant::now();
    for (unit, _keyframe) in units {
        let start = std::time::Instant::now();
        let before = frames;
        decoder.push(unit, |picture| {
            if let Picture::Nv12(frame) = picture {
                frames += 1;
                size = (frame.width, frame.height);
            }
            true
        })?;
        if frames > before {
            times.push(start.elapsed());
        }
    }
    if frames == 0 {
        return Err("the HEVC file produced no frames".into());
    }
    times.sort();
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    let at = |q: f64| times[((times.len() as f64 * q) as usize).min(times.len() - 1)];
    Ok(format!(
        "Decoded {frames} HEVC frames ({}x{}) with VA-API to NV12 in {:.1} ms; per frame (access unit in to NV12 in memory, {} samples): median {:.2} ms, p95 {:.2} ms, max {:.2} ms",
        size.0,
        size.1,
        ms(total.elapsed()),
        times.len(),
        ms(at(0.5)),
        ms(at(0.95)),
        ms(times[times.len() - 1]),
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn runtime_ffmpeg_matches_the_bindings() {
        super::check_versions().unwrap();
    }

    /// Decodes an Annex B HEVC file with the zero-copy decoder, keeping two mapped frames
    /// alive as the renderer does, and checks every export is a plane layout the EGL import
    /// accepts. Run: `EC_TEST_HEVC=sample.h265 cargo test -- --ignored maps_decoded`.
    #[test]
    #[ignore = "needs a VA-API GPU and EC_TEST_HEVC=<Annex B HEVC file>"]
    fn maps_decoded_frames_to_drm_prime() {
        let data = std::fs::read(std::env::var("EC_TEST_HEVC").expect("EC_TEST_HEVC")).unwrap();
        let mut decoder = super::Decoder::new(None, true).unwrap();
        let (mut mapped, mut held) = (0, std::collections::VecDeque::new());
        for (unit, _) in ec_platform::annexb::split_hevc_access_units(&data) {
            decoder
                .push(unit, |picture| {
                    let super::Picture::Prime(frame) = picture else { return true };
                    {
                        let exported = frame.export_descriptor().unwrap();
                        let [y, uv] = crate::linux::zero_copy::plane_specs(
                            exported.as_av_drm(),
                            frame.width(),
                            frame.height(),
                        )
                        .unwrap();
                        assert!(y.fd >= 0 && uv.fd >= 0 && y.pitch >= i64::from(frame.width()));
                        if mapped == 0 {
                            eprintln!("first frame {}x{}: {y:?} {uv:?}", frame.width(), frame.height());
                        }
                    }
                    mapped += 1;
                    held.push_back(frame);
                    if held.len() > 2 {
                        held.pop_front();
                    }
                    true
                })
                .unwrap();
        }
        assert!(decoder.zero_copy(), "the decoder fell back to copying");
        assert!(mapped > 0);
    }

    /// Needs a VA-API device with HEVC decode.
    #[test]
    #[ignore = "needs a VA-API GPU"]
    fn opens_a_vaapi_decoder() {
        super::Decoder::new(None, false).unwrap();
    }
}
