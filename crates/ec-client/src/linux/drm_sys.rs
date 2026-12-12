//! Hand-written FFmpeg and libva bindings for DRM PRIME frames: the descriptor structs of
//! `libavutil/hwcontext_drm.h`, `libavutil/hwcontext_vaapi.h`, `va/va_drmcommon.h`,
//! `av_hwframe_map`, and `vaExportSurfaceHandle`. They are not in `ffmpeg_sys.rs` because
//! that file is generated and a regeneration would replace them; every layout is checked
//! against the real C headers by the tests below.

use std::ffi::{c_int, c_void};

use super::ffmpeg_sys::{AVBufferRef, AVFrame};

/// `AV_DRM_MAX_PLANES`.
pub const AV_DRM_MAX_PLANES: usize = 4;
/// `AV_HWFRAME_MAP_READ`.
pub const AV_HWFRAME_MAP_READ: c_int = 1;

/// `VAStatus`.
pub type VAStatus = c_int;
/// `VASurfaceID`.
pub type VASurfaceID = u32;
/// `VADisplay`.
pub type VADisplay = *mut c_void;

pub const VA_STATUS_SUCCESS: VAStatus = 0;
pub const VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2: u32 = 0x4000_0000;
pub const VA_EXPORT_SURFACE_READ_ONLY: u32 = 0x1;
pub const VA_EXPORT_SURFACE_SEPARATE_LAYERS: u32 = 0x4;
pub const VA_EXPORT_SURFACE_COMPOSED_LAYERS: u32 = 0x8;

/// `AVDRMObjectDescriptor`: one dma-buf.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AVDRMObjectDescriptor {
    pub fd: c_int,
    pub size: usize,
    pub format_modifier: u64,
}

/// `AVDRMPlaneDescriptor`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AVDRMPlaneDescriptor {
    pub object_index: c_int,
    pub offset: isize,
    pub pitch: isize,
}

/// `AVDRMLayerDescriptor`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AVDRMLayerDescriptor {
    pub format: u32,
    pub nb_planes: c_int,
    pub planes: [AVDRMPlaneDescriptor; AV_DRM_MAX_PLANES],
}

/// `AVDRMFrameDescriptor`: what `data[0]` of an `AV_PIX_FMT_DRM_PRIME` frame points to.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AVDRMFrameDescriptor {
    pub nb_objects: c_int,
    pub objects: [AVDRMObjectDescriptor; AV_DRM_MAX_PLANES],
    pub nb_layers: c_int,
    pub layers: [AVDRMLayerDescriptor; AV_DRM_MAX_PLANES],
}

/// Object entry in `VADRMPRIMESurfaceDescriptor` (`va/va_drmcommon.h`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VADRMPRIMEObjectDescriptor {
    pub fd: c_int,
    pub size: u32,
    pub drm_format_modifier: u64,
}

/// Layer entry in `VADRMPRIMESurfaceDescriptor` (`va/va_drmcommon.h`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VADRMPRIMELayerDescriptor {
    pub drm_format: u32,
    pub num_planes: u32,
    pub object_index: [u32; 4],
    pub offset: [u32; 4],
    pub pitch: [u32; 4],
}

/// `VADRMPRIMESurfaceDescriptor` (`va/va_drmcommon.h`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VADRMPRIMESurfaceDescriptor {
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
    pub num_objects: u32,
    pub objects: [VADRMPRIMEObjectDescriptor; 4],
    pub num_layers: u32,
    pub layers: [VADRMPRIMELayerDescriptor; 4],
}

/// Prefix of `AVHWDeviceContext` (`libavutil/hwcontext.h`, libavutil 61), up to `hwctx`.
#[repr(C)]
pub struct AVHWDeviceContextHeader {
    pub av_class: *const c_void,
    pub r#type: c_int,
    pub hwctx: *mut c_void,
}

/// Prefix of `AVVAAPIDeviceContext` (`libavutil/hwcontext_vaapi.h`).
#[repr(C)]
pub struct AVVAAPIDeviceContextHeader {
    pub display: VADisplay,
}

/// Converts a `VADRMPRIMESurfaceDescriptor` into the equivalent `AVDRMFrameDescriptor`
/// (borrowing the same dma-buf file descriptors; the caller owns and closes them).
pub fn va_desc_to_av_drm(va: &VADRMPRIMESurfaceDescriptor) -> AVDRMFrameDescriptor {
    let mut dst = AVDRMFrameDescriptor::default();
    let nb_objects = (va.num_objects as usize).min(AV_DRM_MAX_PLANES);
    let nb_layers = (va.num_layers as usize).min(AV_DRM_MAX_PLANES);
    dst.nb_objects = nb_objects as c_int;
    for i in 0..nb_objects {
        dst.objects[i] = AVDRMObjectDescriptor {
            fd: va.objects[i].fd,
            size: va.objects[i].size as usize,
            format_modifier: va.objects[i].drm_format_modifier,
        };
    }
    dst.nb_layers = nb_layers as c_int;
    for i in 0..nb_layers {
        let layer = &va.layers[i];
        let nb_planes = (layer.num_planes as usize).min(AV_DRM_MAX_PLANES);
        dst.layers[i].format = layer.drm_format;
        dst.layers[i].nb_planes = nb_planes as c_int;
        for p in 0..nb_planes {
            dst.layers[i].planes[p] = AVDRMPlaneDescriptor {
                object_index: layer.object_index[p] as c_int,
                offset: layer.offset[p] as isize,
                pitch: layer.pitch[p] as isize,
            };
        }
    }
    dst
}

unsafe extern "C" {
    pub fn av_hwframe_map(dst: *mut AVFrame, src: *const AVFrame, flags: c_int) -> c_int;
    pub fn av_frame_clone(src: *const AVFrame) -> *mut AVFrame;
    pub fn av_buffer_ref(buf: *mut AVBufferRef) -> *mut AVBufferRef;
    pub fn vaSyncSurface(dpy: VADisplay, surface_id: VASurfaceID) -> VAStatus;
    pub fn vaExportSurfaceHandle(
        dpy: VADisplay,
        surface_id: VASurfaceID,
        mem_type: u32,
        flags: u32,
        descriptor: *mut c_void,
    ) -> VAStatus;
    pub fn close(fd: c_int) -> c_int;
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;

    /// Sizes and offsets printed by a C program that includes `libavutil/hwcontext_drm.h`
    /// (gcc, x86-64, libavutil 61.1.102).
    #[test]
    fn layout_matches_hwcontext_drm_h() {
        assert_eq!(size_of::<AVDRMObjectDescriptor>(), 24);
        assert_eq!(offset_of!(AVDRMObjectDescriptor, fd), 0);
        assert_eq!(offset_of!(AVDRMObjectDescriptor, size), 8);
        assert_eq!(offset_of!(AVDRMObjectDescriptor, format_modifier), 16);
        assert_eq!(size_of::<AVDRMPlaneDescriptor>(), 24);
        assert_eq!(offset_of!(AVDRMPlaneDescriptor, object_index), 0);
        assert_eq!(offset_of!(AVDRMPlaneDescriptor, offset), 8);
        assert_eq!(offset_of!(AVDRMPlaneDescriptor, pitch), 16);
        assert_eq!(size_of::<AVDRMLayerDescriptor>(), 104);
        assert_eq!(offset_of!(AVDRMLayerDescriptor, format), 0);
        assert_eq!(offset_of!(AVDRMLayerDescriptor, nb_planes), 4);
        assert_eq!(offset_of!(AVDRMLayerDescriptor, planes), 8);
        assert_eq!(size_of::<AVDRMFrameDescriptor>(), 528);
        assert_eq!(offset_of!(AVDRMFrameDescriptor, nb_objects), 0);
        assert_eq!(offset_of!(AVDRMFrameDescriptor, objects), 8);
        assert_eq!(offset_of!(AVDRMFrameDescriptor, nb_layers), 104);
        assert_eq!(offset_of!(AVDRMFrameDescriptor, layers), 112);
    }

    /// Sizes and offsets verified against `va/va_drmcommon.h` and `libavutil/hwcontext*.h`.
    #[test]
    fn layout_matches_va_drmcommon_and_hwcontext_vaapi_h() {
        assert_eq!(size_of::<VADRMPRIMEObjectDescriptor>(), 16);
        assert_eq!(offset_of!(VADRMPRIMEObjectDescriptor, fd), 0);
        assert_eq!(offset_of!(VADRMPRIMEObjectDescriptor, size), 4);
        assert_eq!(offset_of!(VADRMPRIMEObjectDescriptor, drm_format_modifier), 8);
        assert_eq!(size_of::<VADRMPRIMELayerDescriptor>(), 56);
        assert_eq!(offset_of!(VADRMPRIMELayerDescriptor, drm_format), 0);
        assert_eq!(offset_of!(VADRMPRIMELayerDescriptor, num_planes), 4);
        assert_eq!(offset_of!(VADRMPRIMELayerDescriptor, object_index), 8);
        assert_eq!(offset_of!(VADRMPRIMELayerDescriptor, offset), 24);
        assert_eq!(offset_of!(VADRMPRIMELayerDescriptor, pitch), 40);
        assert_eq!(size_of::<VADRMPRIMESurfaceDescriptor>(), 312);
        assert_eq!(offset_of!(VADRMPRIMESurfaceDescriptor, fourcc), 0);
        assert_eq!(offset_of!(VADRMPRIMESurfaceDescriptor, width), 4);
        assert_eq!(offset_of!(VADRMPRIMESurfaceDescriptor, height), 8);
        assert_eq!(offset_of!(VADRMPRIMESurfaceDescriptor, num_objects), 12);
        assert_eq!(offset_of!(VADRMPRIMESurfaceDescriptor, objects), 16);
        assert_eq!(offset_of!(VADRMPRIMESurfaceDescriptor, num_layers), 80);
        assert_eq!(offset_of!(VADRMPRIMESurfaceDescriptor, layers), 84);
        assert_eq!(offset_of!(AVHWDeviceContextHeader, hwctx), 16);
        assert_eq!(offset_of!(AVVAAPIDeviceContextHeader, display), 0);
    }

    #[test]
    fn va_descriptor_conversion_preserves_objects_layers_and_planes() {
        let mut va = VADRMPRIMESurfaceDescriptor {
            fourcc: 0x3231_564e,
            width: 2560,
            height: 1440,
            num_objects: 1,
            num_layers: 2,
            ..Default::default()
        };
        va.objects[0] = VADRMPRIMEObjectDescriptor {
            fd: 17,
            size: 6_000_000,
            drm_format_modifier: 0x0200_0000_0000_1803,
        };
        va.layers[0] = VADRMPRIMELayerDescriptor {
            drm_format: 0x2020_3852,
            num_planes: 1,
            object_index: [0, 0, 0, 0],
            offset: [0, 0, 0, 0],
            pitch: [2560, 0, 0, 0],
        };
        va.layers[1] = VADRMPRIMELayerDescriptor {
            drm_format: 0x3838_5247,
            num_planes: 1,
            object_index: [0, 0, 0, 0],
            offset: [2560 * 1440, 0, 0, 0],
            pitch: [2560, 0, 0, 0],
        };
        let av = va_desc_to_av_drm(&va);
        assert_eq!(av.nb_objects, 1);
        assert_eq!(av.objects[0].fd, 17);
        assert_eq!(av.objects[0].size, 6_000_000);
        assert_eq!(av.objects[0].format_modifier, 0x0200_0000_0000_1803);
        assert_eq!(av.nb_layers, 2);
        assert_eq!(av.layers[0].format, 0x2020_3852);
        assert_eq!(av.layers[0].planes[0].pitch, 2560);
        assert_eq!(av.layers[1].format, 0x3838_5247);
        assert_eq!(av.layers[1].planes[0].offset, 2560 * 1440);
    }
}
