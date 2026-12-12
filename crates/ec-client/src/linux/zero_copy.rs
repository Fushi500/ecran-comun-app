//! GPU-only frame path: a decoded VA-API surface, mapped to DRM PRIME, is imported as two
//! EGLImages (`EGL_LINUX_DMA_BUF_EXT`, plane 0 as R8 and plane 1 as GR88) and bound to GL
//! textures that SDL's OpenGL renderer wraps as one NV12 texture. No pixel crosses the CPU.
//!
//! Plane import adapted from moonlight-qt (GPL-3.0):
//!   repo   https://github.com/moonlight-stream/moonlight-qt
//!   path   app/streaming/video/ffmpeg-renderers/eglimagefactory.cpp (exportVAImages, DRM-PRIME
//!          plane attributes, modifier handling), eglvid.cpp (glEGLImageTargetTexture2DOES)
//!   commit d0ce158513ee2033ae7c80ce37963a4c0ac6934d
//!
//! The functions that build the attribute lists are pure and unit tested; the GL and EGL
//! calls need a GPU and a Wayland session and cannot run in CI.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;

use sdl3_sys::video::{
    SDL_EGL_GetCurrentDisplay, SDL_EGL_GetProcAddress, SDL_GL_GetCurrentContext, SDL_GL_GetProcAddress,
    SDL_GL_MakeCurrent, SDL_GLContext, SDL_Window,
};

use super::drm_sys::{AVDRMFrameDescriptor, AVDRMPlaneDescriptor};
use super::vaapi::PrimeFrame;

const fn fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

const DRM_FORMAT_R8: u32 = fourcc(b'R', b'8', b' ', b' ');
const DRM_FORMAT_GR88: u32 = fourcc(b'G', b'R', b'8', b'8');
const DRM_FORMAT_NV12: u32 = fourcc(b'N', b'V', b'1', b'2');
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = (1 << 56) - 1;

const EGL_NONE: i32 = 0x3038;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_TRUE: i32 = 1;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_DEVICE_EXT: i32 = 0x322C;
const EGL_DRM_RENDER_NODE_FILE_EXT: i32 = 0x3377;
const EGL_IMAGE_PRESERVED_KHR: i32 = 0x30D2;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_BINDING_2D: u32 = 0x8069;
const GL_ACTIVE_TEXTURE: u32 = 0x84E0;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_LINEAR: i32 = 0x2601;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_TEXTURE_SWIZZLE_A: u32 = 0x8E45;
const GL_GREEN: i32 = 0x1904;

/// Cross-API surface sharing is opt-in. An absent or misspelled setting keeps
/// the system-memory presentation path, still with VA-API hardware decode.
pub fn enabled_by(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
}

/// Whether `list` (the space-separated `EGL_EXTENSIONS` string) names `name`. Whole words
/// only: `EGL_EXT_image_dma_buf_import` is a prefix of `..._import_modifiers`.
pub fn has_extension(list: &str, name: &str) -> bool {
    list.split_ascii_whitespace().any(|word| word == name)
}

/// One NV12 plane to import as its own EGLImage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneSpec {
    pub fourcc: u32,
    pub width: i32,
    pub height: i32,
    pub fd: i32,
    pub offset: i64,
    pub pitch: i64,
    pub modifier: u64,
}

/// The luma and chroma planes of a DRM PRIME NV12 frame of `width` x `height`, whether the
/// driver exported two layers (R8, GR88) or one composed NV12 layer with two planes.
pub fn plane_specs(desc: &AVDRMFrameDescriptor, width: i32, height: i32) -> Result<[PlaneSpec; 2], String> {
    let layers = usize::try_from(desc.nb_layers).unwrap_or(usize::MAX);
    let objects = usize::try_from(desc.nb_objects).unwrap_or(usize::MAX);
    if layers == 0 || layers > desc.layers.len() || objects == 0 || objects > desc.objects.len() {
        return Err(format!(
            "unusable DRM descriptor ({} layers, {} objects)",
            desc.nb_layers, desc.nb_objects
        ));
    }
    let mut planes = [(0u32, AVDRMPlaneDescriptor::default()); 16];
    let mut plane_count = 0usize;
    for layer in &desc.layers[..layers] {
        let count = usize::try_from(layer.nb_planes).unwrap_or(usize::MAX);
        if count == 0 || count > layer.planes.len() {
            return Err(format!("DRM layer with {} planes", layer.nb_planes));
        }
        for plane in &layer.planes[..count] {
            planes[plane_count] = (layer.format, *plane);
            plane_count += 1;
        }
    }
    let planes = &planes[..plane_count];
    let nv12 = match (layers, planes) {
        (1, [(format, _), _]) => *format == DRM_FORMAT_NV12,
        (2, [(luma, _), (chroma, _)]) => *luma == DRM_FORMAT_R8 && *chroma == DRM_FORMAT_GR88,
        _ => false,
    };
    if !nv12 {
        let formats: Vec<String> = planes.iter().map(|(f, _)| format!("{f:#010x}")).collect();
        return Err(format!("not an NV12 export ({layers} layers, plane formats {})", formats.join(" ")));
    }
    let build = |index: usize, fourcc: u32, w: i32, h: i32| -> Result<PlaneSpec, String> {
        let plane = planes[index].1;
        let object = usize::try_from(plane.object_index)
            .ok()
            .filter(|&o| o < objects)
            .map(|o| desc.objects[o])
            .ok_or_else(|| format!("plane {index} names object {}", plane.object_index))?;
        if object.fd < 0 {
            return Err(format!("plane {index} has no dma-buf fd"));
        }
        Ok(PlaneSpec {
            fourcc,
            width: w,
            height: h,
            fd: object.fd,
            offset: plane.offset as i64,
            pitch: plane.pitch as i64,
            modifier: object.format_modifier,
        })
    };
    if width <= 0 || height <= 0 {
        return Err(format!("frame size {width}x{height}"));
    }
    Ok([
        build(0, DRM_FORMAT_R8, width, height)?,
        build(1, DRM_FORMAT_GR88, (width + 1) / 2, (height + 1) / 2)?,
    ])
}

/// Maximum number of `EGLAttrib` entries produced by [`image_attribs_stack`]:
/// 7 base pairs (14) + 2 modifier pairs (4) + `EGL_NONE` (1) = 19.
const MAX_IMAGE_ATTRIBS: usize = 19;

/// Stack-allocated `eglCreateImage` attribute list for one plane, ending in `EGL_NONE`.
fn image_attribs_stack(
    plane: &PlaneSpec,
    modifiers: bool,
) -> Result<([isize; MAX_IMAGE_ATTRIBS], usize), String> {
    let int = |what: &str, v: i64| {
        u32::try_from(v).map(|v| v as isize).map_err(|_| format!("{what} {v} does not fit EGL"))
    };
    let mut buf = [EGL_NONE as isize; MAX_IMAGE_ATTRIBS];
    let base = [
        EGL_LINUX_DRM_FOURCC_EXT as isize,
        plane.fourcc as isize,
        EGL_WIDTH as isize,
        plane.width as isize,
        EGL_HEIGHT as isize,
        plane.height as isize,
        EGL_IMAGE_PRESERVED_KHR as isize,
        EGL_TRUE as isize,
        EGL_DMA_BUF_PLANE0_FD_EXT as isize,
        plane.fd as isize,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT as isize,
        int("offset", plane.offset)?,
        EGL_DMA_BUF_PLANE0_PITCH_EXT as isize,
        int("pitch", plane.pitch)?,
    ];
    buf[..base.len()].copy_from_slice(&base);
    let mut len = base.len();
    if plane.modifier != DRM_FORMAT_MOD_INVALID {
        if modifiers {
            buf[len] = EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT as isize;
            buf[len + 1] = (plane.modifier & 0xFFFF_FFFF) as isize;
            buf[len + 2] = EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT as isize;
            buf[len + 3] = (plane.modifier >> 32) as isize;
            len += 4;
        } else if plane.modifier != DRM_FORMAT_MOD_LINEAR {
            return Err(format!(
                "the buffer uses format modifier {:#x} and EGL has no EGL_EXT_image_dma_buf_import_modifiers",
                plane.modifier
            ));
        }
    }
    buf[len] = EGL_NONE as isize;
    len += 1;
    Ok((buf, len))
}

/// The `eglCreateImage` attribute list for one plane, ending in `EGL_NONE`. The modifier is
/// passed when the driver has `EGL_EXT_image_dma_buf_import_modifiers` and the buffer
/// states one; without the extension only a linear or unstated layout can be imported.
///
/// The values are `EGLAttrib` (pointer-sized) for `eglCreateImage`. Each one is a 32-bit
/// quantity widened without sign extension, so a modifier half with bit 31 set stays
/// positive; [`narrow_attribs`] gives the `EGLint` list `eglCreateImageKHR` takes.
#[cfg(test)]
pub fn image_attribs(plane: &PlaneSpec, modifiers: bool) -> Result<Vec<isize>, String> {
    let (buf, len) = image_attribs_stack(plane, modifiers)?;
    Ok(buf[..len].to_vec())
}

/// The same list as `EGLint`s for `eglCreateImageKHR`. A value above `i32::MAX` keeps its
/// 32 bits (the modifier halves and the fourcc are bit patterns there).
#[cfg(test)]
pub fn narrow_attribs(attribs: &[isize]) -> Vec<i32> {
    attribs.iter().map(|&a| a as u32 as i32).collect()
}

type EglImage = *mut c_void;

type QueryDisplayAttrib = unsafe extern "C" fn(*mut c_void, i32, *mut isize) -> u32;
type QueryString = unsafe extern "C" fn(*mut c_void, i32) -> *const c_char;
type CreateImageCore =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const isize) -> EglImage;
type CreateImageKhr =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> EglImage;
type DestroyImage = unsafe extern "C" fn(*mut c_void, EglImage) -> u32;
type GetError = unsafe extern "C" fn() -> i32;
type GlGenTextures = unsafe extern "C" fn(c_int, *mut u32);
type GlDeleteTextures = unsafe extern "C" fn(c_int, *const u32);
type GlBindTexture = unsafe extern "C" fn(u32, u32);
type GlActiveTexture = unsafe extern "C" fn(u32);
type GlTexParameteri = unsafe extern "C" fn(u32, u32, i32);
type GlGetIntegerv = unsafe extern "C" fn(u32, *mut i32);
type GlGetError = unsafe extern "C" fn() -> u32;
type GlImageTarget = unsafe extern "C" fn(u32, EglImage);

enum CreateImage {
    Core(CreateImageCore),
    Khr(CreateImageKhr),
}

/// Looks up an EGL (`egl`) or GL entry point through SDL and casts it to `T`.
///
/// # Safety
/// `T` must be the `extern "C"` function pointer type of the named function, and the
/// matching SDL library (EGL or GL) must be loaded.
unsafe fn load<T: Copy>(name: &CStr, egl: bool) -> Option<T> {
    const { assert!(size_of::<T>() == size_of::<unsafe extern "C" fn()>()) };
    // SAFETY: SDL looks the name up in its loaded library; null becomes None.
    let found = unsafe {
        if egl { SDL_EGL_GetProcAddress(name.as_ptr()) } else { SDL_GL_GetProcAddress(name.as_ptr()) }
    }?;
    // SAFETY (caller): T is a function pointer of the same size as `found`.
    Some(unsafe { std::mem::transmute_copy::<unsafe extern "C" fn(), T>(&found) })
}

/// `glGenTextures` names are non-zero; a zero one means the call did not work.
fn check_names(names: [u32; 2]) -> Result<[u32; 2], String> {
    if names.contains(&0) {
        Err(format!("glGenTextures gave the unusable names {names:?}"))
    } else {
        Ok(names)
    }
}

/// The two EGLImages of one imported frame.
pub struct Images([EglImage; 2]);

/// The EGL display and entry points of SDL's OpenGL renderer. Every method that touches GL
/// must run on the thread that owns the renderer, with SDL's GL context current.
///
/// SDL's opengl renderer allocates storage for a wrapped texture itself
/// (`glTexImage2D(..., NULL)` in `GL_CreateTexture`), which would unbind an EGLImage bound
/// earlier. So the window creates the SDL texture first on names from [`new_textures`] and
/// binds the images to those names afterwards with [`bind`]; a later frame only binds again.
///
/// [`new_textures`]: Importer::new_textures
/// [`bind`]: Importer::bind
pub struct Importer {
    /// SDL's GL context at creation: the one every raw GL call below must run in.
    context: SDL_GLContext,
    display: *mut c_void,
    modifiers: bool,
    create: CreateImage,
    destroy: DestroyImage,
    egl_error: GetError,
    gen_textures: GlGenTextures,
    delete_textures: GlDeleteTextures,
    bind_texture: GlBindTexture,
    active_texture: GlActiveTexture,
    tex_parameter: GlTexParameteri,
    get_integer: GlGetIntegerv,
    gl_error: GlGetError,
    finish: unsafe extern "C" fn(),
    image_target: GlImageTarget,
}

impl Importer {
    /// Probes SDL's current GL context. The error says why the zero-copy path cannot be used.
    pub fn new() -> Result<Self, String> {
        // SAFETY: SDL_GL_GetCurrentContext only reads the thread's current context; the entry
        // point names below are cast to their documented signatures.
        unsafe {
            let context = SDL_GL_GetCurrentContext();
            if context.is_null() {
                return Err("SDL has no current GL context".into());
            }
            let display = SDL_EGL_GetCurrentDisplay();
            if display.is_null() {
                return Err("SDL's GL context is not an EGL one (X11 GLX session?)".into());
            }
            let query: QueryString = load(c"eglQueryString", true).ok_or("EGL has no eglQueryString")?;
            let text = query(display, EGL_EXTENSIONS);
            let extensions = if text.is_null() {
                std::borrow::Cow::Borrowed("")
            } else {
                CStr::from_ptr(text).to_string_lossy()
            };
            if !has_extension(&extensions, "EGL_EXT_image_dma_buf_import") {
                return Err("EGL lacks EGL_EXT_image_dma_buf_import".into());
            }
            let modifiers = has_extension(&extensions, "EGL_EXT_image_dma_buf_import_modifiers");
            let (create, destroy) = match (
                load::<CreateImageCore>(c"eglCreateImage", true),
                load::<DestroyImage>(c"eglDestroyImage", true),
                load::<CreateImageKhr>(c"eglCreateImageKHR", true),
                load::<DestroyImage>(c"eglDestroyImageKHR", true),
            ) {
                (Some(create), Some(destroy), _, _) => (CreateImage::Core(create), destroy),
                (_, _, Some(create), Some(destroy)) => (CreateImage::Khr(create), destroy),
                _ => return Err("EGL has no eglCreateImage / eglCreateImageKHR".into()),
            };
            macro_rules! need {
                ($name:literal, $egl:expr) => {
                    load($name, $egl).ok_or_else(|| format!("missing {}", $name.to_string_lossy()))?
                };
            }
            Ok(Self {
                context,
                display,
                modifiers,
                create,
                destroy,
                egl_error: need!(c"eglGetError", true),
                gen_textures: need!(c"glGenTextures", false),
                delete_textures: need!(c"glDeleteTextures", false),
                bind_texture: need!(c"glBindTexture", false),
                active_texture: need!(c"glActiveTexture", false),
                tex_parameter: need!(c"glTexParameteri", false),
                get_integer: need!(c"glGetIntegerv", false),
                gl_error: need!(c"glGetError", false),
                finish: need!(c"glFinish", false),
                image_target: need!(c"glEGLImageTargetTexture2DOES", false),
            })
        }
    }

    /// SDL must have submitted the draw first. Complete the read before the
    /// decoder can recycle the surface, even on an immediate switch or hide.
    pub fn finish_read(&self, window: *mut SDL_Window) -> Result<(), String> {
        self.ensure_current(window)?;
        // SAFETY: this is SDL's current context and the GL entry point was loaded on it.
        unsafe { (self.finish)() };
        Ok(())
    }

    /// On hybrid graphics systems FFmpeg's default device may differ from SDL's.
    /// Importing a tiled surface from the other GPU can fail with EGL_BAD_MATCH.
    /// The device extension is optional, so keep the old default when unavailable.
    pub fn render_node(&self) -> Option<String> {
        // SAFETY: the display is SDL's initialized EGLDisplay. EGLAttrib is pointer-sized.
        // Query strings are borrowed from EGL and copied before returning.
        unsafe {
            let display_attr: QueryDisplayAttrib = load(c"eglQueryDisplayAttribEXT", true)?;
            let device_string: QueryString = load(c"eglQueryDeviceStringEXT", true)?;
            let mut device = 0isize;
            if display_attr(self.display, EGL_DEVICE_EXT, &mut device) == 0 || device == 0 {
                return None;
            }
            let device = device as *mut c_void;
            let extensions = device_string(device, EGL_EXTENSIONS);
            if extensions.is_null()
                || !has_extension(
                    &CStr::from_ptr(extensions).to_string_lossy(),
                    "EGL_EXT_device_drm_render_node",
                )
            {
                return None;
            }
            let path = device_string(device, EGL_DRM_RENDER_NODE_FILE_EXT);
            if path.is_null() {
                return None;
            }
            let path = CStr::from_ptr(path).to_str().ok()?;
            let number = path.strip_prefix("/dev/dri/renderD")?;
            (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then(|| path.to_owned())
        }
    }

    /// Whether the driver takes DRM format modifiers.
    pub fn has_modifiers(&self) -> bool {
        self.modifiers
    }

    /// Makes SDL's GL context current on this thread if something else is (or none is), so
    /// the raw GL and EGL calls run where SDL's renderer draws. Call it after SDL has done
    /// its own work for the frame (the renderer activates its context itself).
    pub fn ensure_current(&self, window: *mut SDL_Window) -> Result<(), String> {
        // SAFETY: reads the thread's current context; `window` is the renderer's window and
        // `context` the GL context SDL created for it, which lives as long as the renderer.
        unsafe {
            if SDL_GL_GetCurrentContext() == self.context {
                return Ok(());
            }
            if SDL_GL_MakeCurrent(window, self.context) {
                Ok(())
            } else {
                Err("SDL_GL_MakeCurrent failed for SDL's GL context".into())
            }
        }
    }

    /// Two fresh GL texture names (luma, chroma) for an SDL texture to wrap. Fails when GL
    /// hands out the reserved name 0, which no texture can use.
    pub fn new_textures(&self) -> Result<[u32; 2], String> {
        let mut names = [0; 2];
        // SAFETY: the GL context is current (see the type's docs); `names` has room for two.
        unsafe { (self.gen_textures)(2, names.as_mut_ptr()) };
        check_names(names).inspect_err(|_| self.delete_textures(names))
    }

    /// Deletes GL texture names (after the SDL texture that wrapped them is destroyed).
    pub fn delete_textures(&self, names: [u32; 2]) {
        // SAFETY: the GL context is current; deleting an unused or already deleted name is a no-op.
        unsafe { (self.delete_textures)(2, names.as_ptr()) };
    }

    /// Imports both planes of `frame` as EGLImages and binds them to `textures`, which SDL
    /// has already given storage. SDL's GL state (active unit and bound 2D texture) is
    /// restored; the caller flushes SDL's command queue first.
    pub fn bind(&self, frame: &PrimeFrame, textures: [u32; 2]) -> Result<Images, String> {
        let exported = frame.export_descriptor()?;
        let specs = plane_specs(exported.as_av_drm(), frame.width(), frame.height())?;
        let mut images = Images([ptr::null_mut(); 2]);
        // SAFETY: GL context current; attribute lists end in EGL_NONE and the fds stay open
        // for the duration of `eglCreateImage` (closed when `exported` drops afterwards).
        let result = unsafe { self.import_planes(&specs, textures, &mut images) };
        if let Err(e) = result {
            self.destroy_images(images);
            return Err(e);
        }
        Ok(images)
    }

    unsafe fn import_planes(
        &self,
        specs: &[PlaneSpec; 2],
        textures: [u32; 2],
        done: &mut Images,
    ) -> Result<(), String> {
        // SAFETY (caller): see `bind`.
        unsafe {
            for (i, spec) in specs.iter().enumerate() {
                let (attribs, len) = image_attribs_stack(spec, self.modifiers)?;
                let image = match self.create {
                    CreateImage::Core(f) => f(
                        self.display,
                        ptr::null_mut(),
                        EGL_LINUX_DMA_BUF_EXT,
                        ptr::null_mut(),
                        attribs.as_ptr(),
                    ),
                    CreateImage::Khr(f) => {
                        let mut narrow = [EGL_NONE; MAX_IMAGE_ATTRIBS];
                        for (dst, &src) in narrow[..len].iter_mut().zip(&attribs[..len]) {
                            *dst = src as u32 as i32;
                        }
                        f(
                            self.display,
                            ptr::null_mut(),
                            EGL_LINUX_DMA_BUF_EXT,
                            ptr::null_mut(),
                            narrow.as_ptr(),
                        )
                    }
                };
                if image.is_null() {
                    return Err(format!("eglCreateImage plane {i}: EGL error {:#x}", (self.egl_error)()));
                }
                done.0[i] = image;
            }
            let (mut unit, mut bound) = (0, 0);
            (self.get_integer)(GL_ACTIVE_TEXTURE, &mut unit);
            (self.active_texture)(GL_TEXTURE0);
            (self.get_integer)(GL_TEXTURE_BINDING_2D, &mut bound);
            for _ in 0..8 {
                if (self.gl_error)() == 0 {
                    break;
                }
            }
            let mut failure = None;
            for (i, &texture) in textures.iter().enumerate() {
                (self.bind_texture)(GL_TEXTURE_2D, texture);
                (self.tex_parameter)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
                (self.tex_parameter)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
                (self.tex_parameter)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                (self.tex_parameter)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                (self.image_target)(GL_TEXTURE_2D, done.0[i]);
                let error = (self.gl_error)();
                if error != 0 {
                    failure = Some(format!("glEGLImageTargetTexture2DOES plane {i}: GL error {error:#x}"));
                    break;
                }
                if i == 1 {
                    // SDL's default NV12 shader reads the chroma plane as luminance-alpha
                    // (`.ra`); a GR88 image has no alpha, so read green there. Harmless to the
                    // `.rg` shader, and not fatal if the driver refuses it.
                    (self.tex_parameter)(GL_TEXTURE_2D, GL_TEXTURE_SWIZZLE_A, GL_GREEN);
                    (self.gl_error)();
                }
            }
            (self.bind_texture)(GL_TEXTURE_2D, bound as u32);
            (self.active_texture)(unit as u32);
            failure.map_or(Ok(()), Err)
        }
    }

    /// Destroys EGLImages that no GL texture is bound to any more (or that are being
    /// replaced by a newer binding). The dma-buf stays alive while the GPU still uses it.
    pub fn destroy_images(&self, images: Images) {
        for image in images.0.into_iter().filter(|i| !i.is_null()) {
            // SAFETY: an image this display created and nobody else owns.
            unsafe { (self.destroy)(self.display, image) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::drm_sys::{AVDRMLayerDescriptor, AVDRMObjectDescriptor, AVDRMPlaneDescriptor};

    const INTEL_Y_TILED: u64 = (0x01 << 56) | 2;

    fn plane(object_index: i32, offset: isize, pitch: isize) -> AVDRMPlaneDescriptor {
        AVDRMPlaneDescriptor { object_index, offset, pitch }
    }

    /// What FFmpeg's VA-API map gives: one object, two layers (R8 then GR88).
    fn separate(modifier: u64) -> AVDRMFrameDescriptor {
        let mut d = AVDRMFrameDescriptor { nb_objects: 1, nb_layers: 2, ..Default::default() };
        d.objects[0] = AVDRMObjectDescriptor { fd: 7, size: 4 << 20, format_modifier: modifier };
        d.layers[0] = AVDRMLayerDescriptor { format: DRM_FORMAT_R8, nb_planes: 1, ..Default::default() };
        d.layers[0].planes[0] = plane(0, 0, 2048);
        d.layers[1] = AVDRMLayerDescriptor { format: DRM_FORMAT_GR88, nb_planes: 1, ..Default::default() };
        d.layers[1].planes[0] = plane(0, 2048 * 1088, 2048);
        d
    }

    /// One composed NV12 layer with two planes.
    fn composed() -> AVDRMFrameDescriptor {
        let mut d = AVDRMFrameDescriptor { nb_objects: 1, nb_layers: 1, ..Default::default() };
        d.objects[0] = AVDRMObjectDescriptor { fd: 9, size: 4 << 20, format_modifier: DRM_FORMAT_MOD_LINEAR };
        d.layers[0] = AVDRMLayerDescriptor { format: DRM_FORMAT_NV12, nb_planes: 2, ..Default::default() };
        d.layers[0].planes[0] = plane(0, 0, 1920);
        d.layers[0].planes[1] = plane(0, 1920 * 1088, 1920);
        d
    }

    #[test]
    fn fourcc_values_match_drm_fourcc_h() {
        assert_eq!(DRM_FORMAT_R8, 0x2020_3852);
        assert_eq!(DRM_FORMAT_GR88, 0x3838_5247);
        assert_eq!(DRM_FORMAT_NV12, 0x3231_564e);
    }

    #[test]
    fn surface_sharing_requires_explicit_opt_in() {
        assert!(!enabled_by(None));
        assert!(enabled_by(Some("1")));
        assert!(enabled_by(Some(" Yes ")));
        assert!(!enabled_by(Some("")));
        assert!(!enabled_by(Some("auto")));
        assert!(!enabled_by(Some("0")));
        assert!(!enabled_by(Some(" Off ")));
        assert!(!enabled_by(Some("FALSE")));
    }

    #[test]
    fn extension_match_is_by_whole_word() {
        let list = "EGL_KHR_image_base EGL_EXT_image_dma_buf_import_modifiers EGL_MESA_foo";
        assert!(has_extension(list, "EGL_EXT_image_dma_buf_import_modifiers"));
        assert!(!has_extension(list, "EGL_EXT_image_dma_buf_import"));
        assert!(has_extension("EGL_EXT_image_dma_buf_import\nEGL_X", "EGL_EXT_image_dma_buf_import"));
        assert!(!has_extension("", "EGL_EXT_image_dma_buf_import"));
    }

    #[test]
    fn separate_layers_give_a_y_and_a_uv_plane() {
        let [y, uv] = plane_specs(&separate(DRM_FORMAT_MOD_INVALID), 1920, 1080).unwrap();
        assert_eq!((y.fourcc, y.width, y.height, y.offset, y.pitch), (DRM_FORMAT_R8, 1920, 1080, 0, 2048));
        assert_eq!(
            (uv.fourcc, uv.width, uv.height, uv.offset, uv.pitch),
            (DRM_FORMAT_GR88, 960, 540, 2048 * 1088, 2048)
        );
        assert_eq!((y.fd, uv.fd), (7, 7));
    }

    #[test]
    fn a_composed_nv12_layer_is_split_into_the_same_two_planes() {
        let [y, uv] = plane_specs(&composed(), 1921, 1081).unwrap();
        assert_eq!((y.fourcc, y.fd, y.width, y.height), (DRM_FORMAT_R8, 9, 1921, 1081));
        assert_eq!((uv.fourcc, uv.width, uv.height, uv.offset), (DRM_FORMAT_GR88, 961, 541, 1920 * 1088));
    }

    #[test]
    fn other_layouts_are_refused() {
        let mut d = composed();
        d.layers[0].format = fourcc(b'P', b'0', b'1', b'0');
        assert!(plane_specs(&d, 1920, 1080).unwrap_err().contains("not an NV12 export"));
        let mut d = separate(0);
        d.layers[1].format = DRM_FORMAT_R8;
        assert!(plane_specs(&d, 1920, 1080).is_err());
        let mut d = composed();
        d.layers[0].nb_planes = 3;
        assert!(plane_specs(&d, 1920, 1080).is_err());
        let mut d = composed();
        d.layers[0].planes[1].object_index = 1;
        assert!(plane_specs(&d, 1920, 1080).unwrap_err().contains("names object 1"));
        let mut d = composed();
        d.objects[0].fd = -1;
        assert!(plane_specs(&d, 1920, 1080).is_err());
        assert!(plane_specs(&AVDRMFrameDescriptor::default(), 1920, 1080).is_err());
        assert!(plane_specs(&composed(), 0, 1080).is_err());
    }

    fn y_plane(modifier: u64) -> PlaneSpec {
        PlaneSpec {
            fourcc: DRM_FORMAT_R8,
            width: 1920,
            height: 1080,
            fd: 5,
            offset: 0,
            pitch: 2048,
            modifier,
        }
    }

    #[test]
    fn attribute_list_without_a_modifier() {
        let a = image_attribs(&y_plane(DRM_FORMAT_MOD_INVALID), true).unwrap();
        assert_eq!(
            a,
            [
                EGL_LINUX_DRM_FOURCC_EXT as isize,
                DRM_FORMAT_R8 as isize,
                EGL_WIDTH as isize,
                1920,
                EGL_HEIGHT as isize,
                1080,
                EGL_IMAGE_PRESERVED_KHR as isize,
                EGL_TRUE as isize,
                EGL_DMA_BUF_PLANE0_FD_EXT as isize,
                5,
                EGL_DMA_BUF_PLANE0_OFFSET_EXT as isize,
                0,
                EGL_DMA_BUF_PLANE0_PITCH_EXT as isize,
                2048,
                EGL_NONE as isize,
            ]
        );
    }

    #[test]
    fn attribute_list_carries_the_modifier_when_the_extension_is_present() {
        let a = image_attribs(&y_plane(INTEL_Y_TILED), true).unwrap();
        let tail = &a[a.len() - 5..];
        assert_eq!(
            tail,
            [
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT as isize,
                2,
                EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT as isize,
                0x0100_0000,
                EGL_NONE as isize
            ]
        );
        // LINEAR is stated too, as moonlight-qt does.
        let linear = image_attribs(&y_plane(DRM_FORMAT_MOD_LINEAR), true).unwrap();
        assert_eq!(linear.len(), a.len());
        assert_eq!(linear[linear.len() - 4], 0);
    }

    #[test]
    fn a_tiled_buffer_without_the_modifier_extension_is_refused_but_linear_is_not() {
        let err = image_attribs(&y_plane(INTEL_Y_TILED), false).unwrap_err();
        assert!(err.contains("EGL_EXT_image_dma_buf_import_modifiers"), "{err}");
        let linear = image_attribs(&y_plane(DRM_FORMAT_MOD_LINEAR), false).unwrap();
        assert_eq!(*linear.last().unwrap(), EGL_NONE as isize);
        assert_eq!(linear.len(), 15);
        assert_eq!(image_attribs(&y_plane(DRM_FORMAT_MOD_INVALID), false).unwrap().len(), 15);
    }

    #[test]
    fn a_modifier_half_with_bit_31_set_is_not_sign_extended() {
        let modifier = 0x0200_0000_8000_1234_u64;
        let a = image_attribs(&y_plane(modifier), true).unwrap();
        let tail = &a[a.len() - 5..];
        assert_eq!(tail[0], EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT as isize);
        assert_eq!(tail[1], 0x8000_1234);
        assert_eq!(tail[2], EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT as isize);
        assert_eq!(tail[3], 0x0200_0000);
        assert!(a.iter().all(|&v| v >= 0), "a negative EGLAttrib in {a:?}");
        // eglCreateImageKHR takes EGLint: the same bits, reinterpreted.
        let narrow = narrow_attribs(&a);
        assert_eq!(narrow[narrow.len() - 4] as u32, 0x8000_1234);
        assert_eq!(narrow[narrow.len() - 2], 0x0200_0000);
        assert_eq!(narrow.len(), a.len());
    }

    #[test]
    fn texture_name_zero_is_rejected() {
        assert_eq!(check_names([3, 4]), Ok([3, 4]));
        assert!(check_names([0, 4]).is_err());
        assert!(check_names([3, 0]).is_err());
        assert!(check_names([0, 0]).is_err());
    }

    #[test]
    fn oversized_offsets_are_refused() {
        let mut p = y_plane(DRM_FORMAT_MOD_INVALID);
        p.offset = 1 << 40;
        assert!(image_attribs(&p, true).is_err());
    }
}
