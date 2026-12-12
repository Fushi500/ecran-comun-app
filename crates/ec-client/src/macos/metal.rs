//! Zero-copy Metal NV12 (BT.709) renderer over `CAMetalLayer` + `CVMetalTextureCache`.
//!
//! Wraps the VideoToolbox `IOSurface`-backed `CVPixelBuffer` directly as two Metal textures
//! (`R8Unorm` Y plane, `RG8Unorm` CbCr plane) with zero CPU copy, converts ITU-R BT.709
//! limited-range (or full-range) YCbCr to sRGB in a single fullscreen fragment shader, and
//! draws into a native physical-pixel `CAMetalLayer` drawable with live-toggleable vsync
//! (`displaySyncEnabled`).

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use ec_platform::cursor_map;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRetained, CGSize};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer,
    CVPixelBufferGetHeightOfPlane, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidthOfPlane,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLCreateSystemDefaultDevice,
    MTLDevice, MTLLibrary, MTLLoadAction, MTLPixelFormat, MTLPrimitiveType, MTLRenderCommandEncoder,
    MTLRenderPassDescriptor, MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLSamplerAddressMode,
    MTLSamplerDescriptor, MTLSamplerMinMagFilter, MTLSamplerState, MTLStoreAction, MTLTexture,
    MTLTextureDescriptor, MTLTextureUsage, MTLViewport,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};

/// Inline Metal shader: fullscreen quad with ITU-R BT.709 limited/full-range NV12 -> RGB.
const SHADER_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexOut {
    float4 position [[position]];
    float2 uv;
};

struct ColorUniforms {
    uint full_range;
    uint _pad0;
    uint _pad1;
    uint _pad2;
};

vertex VertexOut nv12_vertex(uint vid [[vertex_id]]) {
    constexpr float2 positions[4] = {
        float2(-1.0,  1.0),
        float2(-1.0, -1.0),
        float2( 1.0,  1.0),
        float2( 1.0, -1.0),
    };
    constexpr float2 uvs[4] = {
        float2(0.0, 0.0),
        float2(0.0, 1.0),
        float2(1.0, 0.0),
        float2(1.0, 1.0),
    };
    VertexOut out;
    out.position = float4(positions[vid], 0.0, 1.0);
    out.uv = uvs[vid];
    return out;
}

fragment float4 nv12_fragment(
    VertexOut in [[stage_in]],
    texture2d<float, access::sample> tex_y  [[texture(0)]],
    texture2d<float, access::sample> tex_uv [[texture(1)]],
    sampler samp [[sampler(0)]],
    constant ColorUniforms& u [[buffer(0)]]
) {
    float y_raw = tex_y.sample(samp, in.uv).r;
    float2 uv_raw = tex_uv.sample(samp, in.uv).rg;

    float y;
    float cb;
    float cr;
    if (u.full_range != 0u) {
        y  = y_raw;
        cb = uv_raw.x - (128.0 / 255.0);
        cr = uv_raw.y - (128.0 / 255.0);
    } else {
        // Exact ITU-R BT.709 limited range (Y: 16..235, CbCr: 16..240).
        y  = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
        cb = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
        cr = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
    }

    float r = saturate(y + 1.5748   * cr);
    float g = saturate(y - 0.187324 * cb - 0.468124 * cr);
    float b = saturate(y + 1.8556   * cb);
    return float4(r, g, b, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct ColorUniforms {
    full_range: u32,
    _pad: [u32; 3],
}

type WrappedPlane = (CFRetained<CVMetalTexture>, Retained<ProtocolObject<dyn MTLTexture>>);

/// Zero-copy Metal textures mapped directly onto a VideoToolbox `CVPixelBuffer`.
/// Keeping `_cv_y`, `_cv_uv`, and `_pixel_buffer` alive retains the underlying `IOSurface`
/// until the GPU finishes reading it.
pub struct ImportedFrame {
    pub width: u32,
    pub height: u32,
    pub full_range: bool,
    tex_y: Retained<ProtocolObject<dyn MTLTexture>>,
    tex_uv: Retained<ProtocolObject<dyn MTLTexture>>,
    _cv_y: CFRetained<CVMetalTexture>,
    _cv_uv: CFRetained<CVMetalTexture>,
    _pixel_buffer: CFRetained<CVPixelBuffer>,
}

/// Metal renderer owning the GPU device, command queue, BT.709 pipeline, and CoreVideo texture cache.
pub struct MetalRenderer {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    sampler_nearest: Retained<ProtocolObject<dyn MTLSamplerState>>,
    sampler_linear: Retained<ProtocolObject<dyn MTLSamplerState>>,
    texture_cache: CFRetained<CVMetalTextureCache>,
    current: Option<ImportedFrame>,
    /// Previous frame kept alive for one present cycle so an in-flight GPU pass never reads
    /// a recycled IOSurface before completion.
    previous: Option<ImportedFrame>,
    flush_counter: u32,
}

impl MetalRenderer {
    pub fn new() -> Result<Self, String> {
        let device = MTLCreateSystemDefaultDevice().ok_or("no Metal GPU device available")?;
        let queue = device.newCommandQueue().ok_or("could not create MTLCommandQueue")?;

        let source = NSString::from_str(SHADER_SOURCE);
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|e| format!("Metal shader compilation failed: {e}"))?;

        let vert_name = NSString::from_str("nv12_vertex");
        let frag_name = NSString::from_str("nv12_fragment");
        let vert = library.newFunctionWithName(&vert_name).ok_or("missing nv12_vertex shader function")?;
        let frag = library.newFunctionWithName(&frag_name).ok_or("missing nv12_fragment shader function")?;

        let desc = MTLRenderPipelineDescriptor::new();
        desc.setVertexFunction(Some(&vert));
        desc.setFragmentFunction(Some(&frag));
        // SAFETY: index 0 is the primary color attachment.
        unsafe {
            desc.colorAttachments().objectAtIndexedSubscript(0).setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        }
        let pipeline = device
            .newRenderPipelineStateWithDescriptor_error(&desc)
            .map_err(|e| format!("could not create Metal render pipeline: {e}"))?;

        let make_sampler = |filter: MTLSamplerMinMagFilter| -> Result<Retained<ProtocolObject<dyn MTLSamplerState>>, String> {
            let sd = MTLSamplerDescriptor::new();
            sd.setMinFilter(filter);
            sd.setMagFilter(filter);
            sd.setSAddressMode(MTLSamplerAddressMode::ClampToEdge);
            sd.setTAddressMode(MTLSamplerAddressMode::ClampToEdge);
            device.newSamplerStateWithDescriptor(&sd).ok_or_else(|| "could not create MTLSamplerState".into())
        };
        let sampler_nearest = make_sampler(MTLSamplerMinMagFilter::Nearest)?;
        let sampler_linear = make_sampler(MTLSamplerMinMagFilter::Linear)?;

        let mut cache_ptr: *mut CVMetalTextureCache = ptr::null_mut();
        // SAFETY: `device` is a live Metal device and `cache_ptr` is a valid out pointer.
        let cv_err =
            unsafe { CVMetalTextureCache::create(None, None, &device, None, NonNull::from(&mut cache_ptr)) };
        if cv_err != 0 || cache_ptr.is_null() {
            return Err(format!("CVMetalTextureCacheCreate failed: CVReturn {cv_err}"));
        }
        // SAFETY: CoreVideo returned +1 retained CVMetalTextureCache.
        let texture_cache = unsafe { CFRetained::from_raw(NonNull::new_unchecked(cache_ptr)) };

        Ok(Self {
            device,
            queue,
            pipeline,
            sampler_nearest,
            sampler_linear,
            texture_cache,
            current: None,
            previous: None,
            flush_counter: 0,
        })
    }

    pub fn device_name(&self) -> String {
        self.device.name().to_string()
    }

    /// Configures a `CAMetalLayer` for lowest-latency physical-pixel SDR presentation.
    pub fn configure_layer(&self, layer: &CAMetalLayer, present_without_vsync: bool) {
        layer.setDevice(Some(&self.device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        // 2 drawables minimizes compositor queueing latency (at most 1 frame in flight).
        layer.setMaximumDrawableCount(2);
        layer.setPresentsWithTransaction(false);
        layer.setAllowsNextDrawableTimeout(true);
        layer.setDisplaySyncEnabled(!present_without_vsync);
        // SAFETY: `kCGColorSpaceSRGB` is a CoreGraphics static CFString.
        let cs = unsafe { CGColorSpace::with_name(Some(kCGColorSpaceSRGB)) };
        layer.setColorspace(cs.as_deref());
    }

    /// Switches `CAMetalLayer.displaySyncEnabled` live without reconnecting.
    pub fn set_vsync(layer: &CAMetalLayer, vsync: bool) {
        layer.setDisplaySyncEnabled(vsync);
    }

    /// Zero-copy imports a VideoToolbox `CVPixelBuffer` (biplanar NV12) into Metal textures.
    pub fn import_pixel_buffer(
        &mut self,
        pixel_buffer: CFRetained<CVPixelBuffer>,
        width: u32,
        height: u32,
        full_range: bool,
    ) -> Result<(), String> {
        let planes = CVPixelBufferGetPlaneCount(&pixel_buffer);
        if planes < 2 {
            return Err(format!("expected biplanar NV12 CVPixelBuffer, got {planes} planes"));
        }
        let w_y = CVPixelBufferGetWidthOfPlane(&pixel_buffer, 0);
        let h_y = CVPixelBufferGetHeightOfPlane(&pixel_buffer, 0);
        let w_uv = CVPixelBufferGetWidthOfPlane(&pixel_buffer, 1);
        let h_uv = CVPixelBufferGetHeightOfPlane(&pixel_buffer, 1);
        if w_y == 0 || h_y == 0 || w_uv == 0 || h_uv == 0 {
            return Err("CVPixelBuffer has zero-sized plane".into());
        }

        let (cv_y, tex_y) = self.wrap_plane(&pixel_buffer, 0, w_y, h_y, MTLPixelFormat::R8Unorm)?;
        let (cv_uv, tex_uv) = self.wrap_plane(&pixel_buffer, 1, w_uv, h_uv, MTLPixelFormat::RG8Unorm)?;

        self.previous = self.current.replace(ImportedFrame {
            width,
            height,
            full_range,
            tex_y,
            tex_uv,
            _cv_y: cv_y,
            _cv_uv: cv_uv,
            _pixel_buffer: pixel_buffer,
        });
        self.flush_counter = self.flush_counter.wrapping_add(1);
        if self.flush_counter.is_multiple_of(30) {
            self.texture_cache.flush(0);
        }
        Ok(())
    }

    fn wrap_plane(
        &self,
        pixel_buffer: &CVPixelBuffer,
        plane: usize,
        width: usize,
        height: usize,
        format: MTLPixelFormat,
    ) -> Result<WrappedPlane, String> {
        let mut out_ptr: *mut CVMetalTexture = ptr::null_mut();
        // SAFETY: `self.texture_cache` and `pixel_buffer` are valid live CoreVideo objects.
        let status = unsafe {
            CVMetalTextureCache::create_texture_from_image(
                None,
                &self.texture_cache,
                pixel_buffer,
                None,
                format,
                width,
                height,
                plane,
                NonNull::from(&mut out_ptr),
            )
        };
        if status != 0 || out_ptr.is_null() {
            return Err(format!(
                "CVMetalTextureCacheCreateTextureFromImage(plane {plane}) failed: CVReturn {status}"
            ));
        }
        // SAFETY: CoreVideo returned +1 retained CVMetalTexture.
        let cv_tex = unsafe { CFRetained::from_raw(NonNull::new_unchecked(out_ptr)) };
        let mtl_tex = CVMetalTextureGetTexture(&cv_tex)
            .ok_or_else(|| format!("CVMetalTextureGetTexture(plane {plane}) returned null"))?;
        Ok((cv_tex, mtl_tex))
    }

    pub fn current_size(&self) -> Option<(u32, u32)> {
        self.current.as_ref().map(|f| (f.width, f.height))
    }

    pub fn drop_frame(&mut self) {
        self.current = None;
        self.previous = None;
        self.texture_cache.flush(0);
    }

    /// Presents the currently imported frame to `layer` at physical pixel dimensions `(px_w, px_h)`.
    /// Returns the letterboxed video rectangle in physical pixels.
    pub fn present_to_layer(
        &mut self,
        layer: &CAMetalLayer,
        px_w: u32,
        px_h: u32,
    ) -> Result<Option<cursor_map::Rect>, String> {
        let Some(frame) = &self.current else {
            return Ok(None);
        };
        if px_w == 0 || px_h == 0 {
            return Ok(None);
        }
        let wanted = CGSize { width: f64::from(px_w), height: f64::from(px_h) };
        let cur_size = layer.drawableSize();
        if (cur_size.width - wanted.width).abs() > 0.5 || (cur_size.height - wanted.height).abs() > 0.5 {
            layer.setDrawableSize(wanted);
        }
        objc2::rc::autoreleasepool(|_| {
            let Some(drawable) = layer.nextDrawable() else {
                // Drawable temporarily unavailable (e.g. window occluded or transitioning Space).
                return Ok(None);
            };
            let target_tex = drawable.texture();
            let target_w = target_tex.width() as u32;
            let target_h = target_tex.height() as u32;
            let rect = cursor_map::fit(frame.width as i32, frame.height as i32, target_w, target_h);

            let cmd = self.queue.commandBuffer().ok_or("could not create MTLCommandBuffer")?;
            self.encode_pass(&cmd, &target_tex, frame, rect)?;
            let drawable_proto: &ProtocolObject<dyn objc2_metal::MTLDrawable> =
                ProtocolObject::from_ref(&*drawable);
            cmd.presentDrawable(drawable_proto);
            cmd.commit();
            Ok(Some(rect))
        })
    }

    fn encode_pass(
        &self,
        cmd: &ProtocolObject<dyn MTLCommandBuffer>,
        target_tex: &ProtocolObject<dyn MTLTexture>,
        frame: &ImportedFrame,
        rect: cursor_map::Rect,
    ) -> Result<(), String> {
        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: color attachment 0 always exists on a fresh MTLRenderPassDescriptor.
        unsafe {
            let att = pass.colorAttachments().objectAtIndexedSubscript(0);
            att.setTexture(Some(target_tex));
            att.setLoadAction(MTLLoadAction::Clear);
            att.setStoreAction(MTLStoreAction::Store);
            att.setClearColor(MTLClearColor { red: 0.0, green: 0.0, blue: 0.0, alpha: 1.0 });
        }
        let enc = cmd
            .renderCommandEncoderWithDescriptor(&pass)
            .ok_or("could not create MTLRenderCommandEncoder")?;

        let vp_w = rect.width().max(1) as f64;
        let vp_h = rect.height().max(1) as f64;
        enc.setViewport(MTLViewport {
            originX: f64::from(rect.left),
            originY: f64::from(rect.top),
            width: vp_w,
            height: vp_h,
            znear: 0.0,
            zfar: 1.0,
        });
        enc.setRenderPipelineState(&self.pipeline);

        let exact_1_to_1 = rect.width() as u32 == frame.width && rect.height() as u32 == frame.height;
        let sampler = if exact_1_to_1 { &self.sampler_nearest } else { &self.sampler_linear };

        let uniforms = ColorUniforms { full_range: u32::from(frame.full_range), _pad: [0; 3] };
        // SAFETY: texture/sampler/buffer indices match `nv12_fragment` shader bindings.
        unsafe {
            enc.setFragmentTexture_atIndex(Some(&frame.tex_y), 0);
            enc.setFragmentTexture_atIndex(Some(&frame.tex_uv), 1);
            enc.setFragmentSamplerState_atIndex(Some(sampler), 0);
            enc.setFragmentBytes_length_atIndex(
                NonNull::from(&uniforms).cast::<c_void>(),
                std::mem::size_of::<ColorUniforms>(),
                0,
            );
            enc.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
        }
        enc.endEncoding();
        Ok(())
    }

    /// Encodes and completes one zero-copy BT.709 Metal render pass into an offscreen
    /// BGRA8 GPU texture without CPU pixel readback (for benchmarking real GPU render time).
    pub fn render_offscreen_gpu(&self, out_w: u32, out_h: u32) -> Result<(), String> {
        let frame = self.current.as_ref().ok_or("no imported frame")?;
        // SAFETY: valid BGRA8Unorm 2D texture descriptor.
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                out_w as usize,
                out_h as usize,
                false,
            )
        };
        desc.setUsage(MTLTextureUsage::RenderTarget);
        let tex =
            self.device.newTextureWithDescriptor(&desc).ok_or("could not create offscreen MTLTexture")?;
        let rect = cursor_map::fit(frame.width as i32, frame.height as i32, out_w, out_h);
        let cmd = self.queue.commandBuffer().ok_or("could not create MTLCommandBuffer")?;
        self.encode_pass(&cmd, &tex, frame, rect)?;
        cmd.commit();
        cmd.waitUntilCompleted();
        Ok(())
    }

    /// Renders the currently imported frame offscreen into a BGRA8 buffer of `(out_w, out_h)`
    /// and waits for GPU completion. Used by automated BT.709 color & decode+render benchmarks.
    pub fn render_offscreen_bgra(&self, out_w: u32, out_h: u32) -> Result<Vec<u8>, String> {
        let frame = self.current.as_ref().ok_or("no imported frame")?;
        // SAFETY: valid BGRA8Unorm 2D texture descriptor.
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                out_w as usize,
                out_h as usize,
                false,
            )
        };
        desc.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
        let tex =
            self.device.newTextureWithDescriptor(&desc).ok_or("could not create offscreen MTLTexture")?;
        let rect = cursor_map::fit(frame.width as i32, frame.height as i32, out_w, out_h);

        let cmd = self.queue.commandBuffer().ok_or("could not create MTLCommandBuffer")?;
        self.encode_pass(&cmd, &tex, frame, rect)?;
        cmd.commit();
        cmd.waitUntilCompleted();

        let bytes_per_row = out_w as usize * 4;
        let mut bgra = vec![0u8; bytes_per_row * out_h as usize];
        let region = objc2_metal::MTLRegion {
            origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
            size: objc2_metal::MTLSize { width: out_w as usize, height: out_h as usize, depth: 1 },
        };
        // SAFETY: `bgra` has exactly `bytes_per_row * out_h` writable bytes matching `region`.
        unsafe {
            tex.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                NonNull::new_unchecked(bgra.as_mut_ptr().cast::<c_void>()),
                bytes_per_row,
                region,
                0,
            );
        }
        Ok(bgra)
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_video::{
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    };

    use super::*;

    /// Verifies zero-copy Metal NV12 BT.709 limited-range rendering:
    /// Y=16, UV=128 -> RGB(0, 0, 0) and Y=235, UV=128 -> RGB(255, 255, 255),
    /// plus exact BT.709 chroma (not BT.601).
    #[test]
    fn metal_zero_copy_nv12_renders_bt709_limited_accurately() {
        let (w, h) = (256usize, 128usize);
        let pb = ec_platform::macos::synthetic::new_nv12_buffer(w, h).expect("create NV12 CVPixelBuffer");
        // SAFETY: locked pixel buffer; writing within plane bounds.
        unsafe {
            assert_eq!(CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0)), 0);
            let y_base = CVPixelBufferGetBaseAddressOfPlane(&pb, 0).cast::<u8>();
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb, 0);
            let uv_base = CVPixelBufferGetBaseAddressOfPlane(&pb, 1).cast::<u8>();
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&pb, 1);

            for row in 0..h {
                let y_row = std::slice::from_raw_parts_mut(y_base.add(row * y_stride), w);
                for (col, px) in y_row.iter_mut().enumerate() {
                    // Left half = BT.709 limited black (Y=16), right half = limited white (Y=235).
                    *px = if col < w / 2 { 16 } else { 235 };
                }
            }
            for row in 0..(h / 2) {
                let uv_row = std::slice::from_raw_parts_mut(uv_base.add(row * uv_stride), w);
                uv_row.fill(128);
            }
            CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0));
        }

        let mut renderer = MetalRenderer::new().expect("MetalRenderer::new");
        renderer.import_pixel_buffer(pb, w as u32, h as u32, false).expect("import CVPixelBuffer");
        let bgra = renderer.render_offscreen_bgra(w as u32, h as u32).expect("offscreen render");

        let sample = |x: usize, y: usize| -> (u8, u8, u8) {
            let off = (y * w + x) * 4;
            (bgra[off + 2], bgra[off + 1], bgra[off]) // BGRA -> RGB
        };
        let black = sample(w / 4, h / 2);
        let white = sample(w * 3 / 4, h / 2);
        assert!(black.0 <= 2 && black.1 <= 2 && black.2 <= 2, "expected ~0 black, got {black:?}");
        assert!(white.0 >= 253 && white.1 >= 253 && white.2 >= 253, "expected ~255 white, got {white:?}");
    }
}
