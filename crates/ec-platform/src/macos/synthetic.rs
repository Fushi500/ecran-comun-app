//! Synthetic NV12 frames for exercising the encoder without screen capture (no TCC
//! permission, runs over ssh): an IOSurface-backed `420v` pixel buffer filled with a
//! moving gradient and a bouncing bar, so delta frames are real work.

use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};

/// A new, zeroed-by-the-system NV12 (video range) buffer backed by an IOSurface, like the
/// ones ScreenCaptureKit delivers.
pub fn new_nv12_buffer(width: usize, height: usize) -> Result<CFRetained<CVPixelBuffer>, i32> {
    let empty = CFDictionary::<CFString, CFType>::empty();
    // SAFETY: valid CoreVideo static key.
    let key = unsafe { kCVPixelBufferIOSurfacePropertiesKey };
    let attrs = CFDictionary::<CFString, CFDictionary<CFString, CFType>>::from_slices(&[key], &[&*empty]);
    let mut out: *mut CVPixelBuffer = ptr::null_mut();
    // SAFETY: valid size and format, `attrs` is a dictionary, `out` is a valid out pointer.
    let status = unsafe {
        CVPixelBufferCreate(
            None,
            width,
            height,
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
            Some(attrs.as_opaque()),
            NonNull::from(&mut out),
        )
    };
    match NonNull::new(out) {
        // SAFETY: CVPixelBufferCreate returns a +1 retained buffer.
        Some(p) if status == 0 => Ok(unsafe { CFRetained::from_raw(p) }),
        _ => Err(status),
    }
}

/// Copies packed NV12 planes (luma, then interleaved Cb Cr; as many bytes per row as the
/// buffer is wide) into `buf`.
pub fn fill_nv12(buf: &CVPixelBuffer, y_plane: &[u8], uv_plane: &[u8]) -> Result<(), i32> {
    let width = objc2_core_video::CVPixelBufferGetWidth(buf);
    let height = objc2_core_video::CVPixelBufferGetHeight(buf);
    if y_plane.len() < width * height || uv_plane.len() < width * (height / 2) {
        return Err(-1);
    }
    // SAFETY: the buffer is locked for the whole write; each row copies `width` bytes into
    // a plane row whose stride CoreVideo reports for this very buffer (at least `width`),
    // and the sources were checked to hold every row.
    unsafe {
        let status = CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags(0));
        if status != 0 {
            return Err(status);
        }
        for (plane, source, rows) in [(0, y_plane, height), (1, uv_plane, height / 2)] {
            let base = CVPixelBufferGetBaseAddressOfPlane(buf, plane).cast::<u8>();
            let stride = CVPixelBufferGetBytesPerRowOfPlane(buf, plane);
            for row in 0..rows {
                ptr::copy_nonoverlapping(source.as_ptr().add(row * width), base.add(row * stride), width);
            }
        }
        CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags(0));
    }
    Ok(())
}

/// Fills `buf` with frame number `t` of the moving pattern.
pub fn fill_moving_pattern(buf: &CVPixelBuffer, t: u32) -> Result<(), i32> {
    // SAFETY: the buffer is locked for the whole write; the plane pointers, strides and
    // sizes come from CoreVideo for this very buffer, and rows are written within
    // `width` bytes of a stride that is at least `width`.
    unsafe {
        let status = CVPixelBufferLockBaseAddress(buf, CVPixelBufferLockFlags(0));
        if status != 0 {
            return Err(status);
        }
        let width = objc2_core_video::CVPixelBufferGetWidth(buf);
        let height = objc2_core_video::CVPixelBufferGetHeight(buf);

        let y_base = CVPixelBufferGetBaseAddressOfPlane(buf, 0).cast::<u8>();
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(buf, 0);
        let bar_x = (t as usize * 24) % width.max(1);
        for y in 0..height {
            let row = std::slice::from_raw_parts_mut(y_base.add(y * y_stride), width);
            let shift = y / 2 + t as usize * 6;
            for (x, px) in row.iter_mut().enumerate() {
                let in_bar = x >= bar_x && x < bar_x + 200 && (y / 40) % 2 == 0;
                *px = if in_bar { 235 } else { 16 + ((x + shift) % 200) as u8 };
            }
        }

        let uv_base = CVPixelBufferGetBaseAddressOfPlane(buf, 1).cast::<u8>();
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(buf, 1);
        for y in 0..height / 2 {
            let row = std::slice::from_raw_parts_mut(uv_base.add(y * uv_stride), width);
            for (i, pair) in row.chunks_exact_mut(2).enumerate() {
                pair[0] = 96 + ((i + t as usize * 3) % 64) as u8; // Cb
                pair[1] = 128 + ((y + t as usize) % 32) as u8; // Cr
            }
        }
        CVPixelBufferUnlockBaseAddress(buf, CVPixelBufferLockFlags(0));
    }
    Ok(())
}
