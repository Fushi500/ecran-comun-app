//! The SDL3 pieces of the Linux station: a fullscreen window with an NV12 texture, and an
//! audio stream (SDL's PipeWire backend on Omarchy).

use std::ffi::{CStr, c_int};
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use sdl3_sys::audio::*;
use sdl3_sys::events::*;
use sdl3_sys::hints::*;
use sdl3_sys::init::*;
use sdl3_sys::mouse::*;
use sdl3_sys::pixels::{SDL_COLORSPACE_BT709_LIMITED, SDL_PIXELFORMAT_NV12};
use sdl3_sys::properties::{SDL_CreateProperties, SDL_DestroyProperties, SDL_SetNumberProperty};
use sdl3_sys::rect::{SDL_FRect, SDL_Rect};
use sdl3_sys::render::*;
use sdl3_sys::video::*;

use ec_platform::cursor_map::{self, Rect};

use super::cursors::CursorHandle;
use super::ffmpeg_sys as ff;
use super::vaapi::{Decoder, Nv12, PrimeFrame};
use super::zero_copy::{Images, Importer};
use crate::audio_worker::{AudioOutput, AudioWorker};
use crate::jitter::{Jitter, Verdict};

pub type Result<T> = std::result::Result<T, String>;

pub(super) fn sdl_error(what: &str) -> String {
    // SAFETY: SDL_GetError returns a valid NUL-terminated string owned by SDL.
    let text = unsafe { CStr::from_ptr(sdl3_sys::error::SDL_GetError()) };
    format!("{what}: {}", text.to_string_lossy())
}

/// SDL itself: initialised on the UI thread, shut down on drop.
pub struct Sdl {
    wake_event: u32,
    /// A wake event is queued and not yet read.
    wake_pending: Arc<AtomicBool>,
}

impl Sdl {
    pub fn init() -> Result<Self> {
        // SAFETY: called once on the main thread before any other SDL call.
        unsafe {
            SDL_SetHint(SDL_HINT_APP_ID, c"ecran-comun".as_ptr());
            // Alt+Tab belongs to the host while the keyboard is grabbed; SDL would otherwise
            // minimise the fullscreen window on it.
            SDL_SetHint(SDL_HINT_ALLOW_ALT_TAB_WHILE_GRABBED, c"0".as_ptr());
            // A warp (the station follows the host's own cursor moves) must move the pointer,
            // not turn relative mode on, which would hide the cursor the station draws.
            SDL_SetHint(SDL_HINT_MOUSE_EMULATE_WARP_WITH_RELATIVE, c"0".as_ptr());
            // Audio is started separately and may fail, so a machine without a working audio
            // backend still gets the picture.
            if !SDL_Init(SDL_INIT_VIDEO) {
                return Err(sdl_error("SDL_Init"));
            }
            // Best effort and kept on: it lists the devices and reports hotplug for the tray.
            if !SDL_InitSubSystem(SDL_INIT_AUDIO) {
                eprintln!("{}", sdl_error("SDL audio (the station runs without sound)"));
            }
            let wake_event = SDL_RegisterEvents(1);
            if wake_event == 0 {
                return Err(sdl_error("SDL_RegisterEvents"));
            }
            Ok(Self { wake_event, wake_pending: Arc::default() })
        }
    }

    pub fn video_driver(&self) -> String {
        // SAFETY: returns a static string or null.
        unsafe { cstr(SDL_GetCurrentVideoDriver()) }
    }

    /// A thread-safe function that wakes [`Sdl::wait`].
    pub fn waker(&self) -> impl Fn() + Send + Sync + 'static {
        let kind = self.wake_event;
        let pending = self.wake_pending.clone();
        move || {
            // One queued wake event is enough; the loop drains everything when it runs.
            if pending.swap(true, Ordering::AcqRel) {
                return;
            }
            // SAFETY: SDL_PushEvent is thread-safe; the event is a plain user event with no
            // pointers. After SDL_Quit it fails and returns false, which is fine.
            unsafe {
                let mut event: SDL_Event = std::mem::zeroed();
                event.user.r#type = kind;
                SDL_PushEvent(&mut event);
            }
        }
    }

    /// Waits up to `timeout_ms` for an event. Wake events clear their pending flag.
    pub fn wait(&self, timeout_ms: i32) -> Option<SDL_Event> {
        // SAFETY: event is written by SDL before we read it.
        unsafe {
            let mut event: SDL_Event = std::mem::zeroed();
            if !SDL_WaitEventTimeout(&mut event, timeout_ms) {
                return None;
            }
            self.clear_wake(&event);
            Some(event)
        }
    }

    pub fn poll(&self) -> Option<SDL_Event> {
        // SAFETY: as above.
        unsafe {
            let mut event: SDL_Event = std::mem::zeroed();
            if !SDL_PollEvent(&mut event) {
                return None;
            }
            self.clear_wake(&event);
            Some(event)
        }
    }

    pub fn is_wake(&self, event: &SDL_Event) -> bool {
        // SAFETY: every event starts with its type.
        unsafe { event.r#type == self.wake_event }
    }

    fn clear_wake(&self, event: &SDL_Event) {
        if self.is_wake(event) {
            self.wake_pending.store(false, Ordering::Release);
        }
    }
}

impl Drop for Sdl {
    fn drop(&mut self) {
        // SAFETY: every SDL object is dropped before Sdl (declared last in the station).
        unsafe { SDL_Quit() };
    }
}

unsafe fn cstr(p: *const std::ffi::c_char) -> String {
    if p.is_null() {
        return "none".into();
    }
    // SAFETY (caller): p is a valid NUL-terminated string.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// The fullscreen stream window.
pub struct Window {
    window: *mut SDL_Window,
    renderer: *mut SDL_Renderer,
    tex_state: TextureState,
    size: (usize, usize),
    shown: bool,
    mode: Mode,
    /// Where the last picture was drawn, in output pixels.
    dst: Option<SDL_FRect>,
    /// The rectangle the pointer is confined to (absolute mode: the picture), as last set.
    confined: Option<Rect>,
    /// The EGL import of the zero-copy path, once [`Window::enable_zero_copy`] succeeded.
    importer: Option<Rc<Importer>>,
}

/// Ownership state of the window's video texture(s). Making ownership explicit prevents
/// double-freeing a cached SDL texture or leaking EGLImages across format/pool switches.
enum TextureState {
    None,
    /// CPU-uploaded streaming NV12 texture owned directly by the window.
    Streaming(*mut SDL_Texture),
    /// Fallback single-texture zero-copy mode (for `av_hwframe_map` frames without a stable
    /// VA-API surface pool key).
    PrimeSingle {
        texture: *mut SDL_Texture,
        held: Held,
    },
    /// Cached VA-API surface pool: each DPB surface is exported and imported to EGL/SDL once,
    /// and subsequent frames hitting that surface switch textures in O(1) with zero GL/EGL calls.
    PrimePool(PrimePool),
}

/// One cached VA-API surface imported once into EGL and wrapped by an SDL NV12 texture.
struct CachedSurface {
    surface_id: u32,
    texture: *mut SDL_Texture,
    gl_textures: [u32; 2],
    images: Images,
}

/// Surface-pool cache bound to one FFmpeg `AVHWFramesContext` and frame size.
struct PrimePool {
    pool_id: usize,
    /// Owned `AVBufferRef` keeping the `AVHWFramesContext` alive so `pool_id` cannot alias
    /// a newly allocated pool and cached GEM BOs stay valid until this pool is torn down.
    frames_ctx_ref: *mut ff::AVBufferRef,
    entries: Vec<CachedSurface>,
    active: *mut SDL_Texture,
    /// Kept for redraws. Each draw completes its GL read before returning.
    current: Option<PrimeFrame>,
}

/// What the window does with the pointer and the keyboard. The keyboard is grabbed (which
/// inhibits the compositor's shortcuts) in every mode that captures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Not capturing: the pointer and the keyboard are the desktop's.
    Off,
    /// Relative motion for a host whose cursor is not drawn here (SDL hides the cursor).
    Relative,
    /// The pointer stays in the window and its position goes to the host; SDL shows the
    /// cursor set with [`Window::set_cursor`].
    Absolute,
    /// An extender screen: the pointer is where it is on this screen (absolute positions in
    /// the picture, see [`Window::to_picture`]) and the host's cursor in the picture replaces
    /// the local one, which is hidden.
    Extender,
}

/// The GPU objects behind a single-texture zero-copy fallback.
struct Held {
    /// The GL names the SDL texture wraps; they live as long as the texture.
    textures: [u32; 2],
    /// The images bound to them for the picture on screen.
    images: Images,
    _frame: PrimeFrame,
}

impl Window {
    pub fn new() -> Result<Self> {
        // SAFETY: SDL is initialised; pointers are checked.
        unsafe {
            let window = SDL_CreateWindow(
                c"Ecran comun".as_ptr(),
                1280,
                800,
                // Buffer at the screen's real pixels, so the video maps 1:1 on scaled outputs.
                SDL_WINDOW_FULLSCREEN | SDL_WINDOW_HIDDEN | SDL_WINDOW_HIGH_PIXEL_DENSITY,
            );
            if window.is_null() {
                return Err(sdl_error("SDL_CreateWindow"));
            }
            let renderer = SDL_CreateRenderer(window, ptr::null());
            if renderer.is_null() {
                SDL_DestroyWindow(window);
                return Err(sdl_error("SDL_CreateRenderer"));
            }
            // The station applies the `present_without_vsync` setting when it starts.
            SDL_SetRenderVSync(renderer, 0);
            Ok(Self {
                window,
                renderer,
                tex_state: TextureState::None,
                size: (0, 0),
                shown: false,
                mode: Mode::Off,
                dst: None,
                confined: None,
                importer: None,
            })
        }
    }

    fn active_texture(&self) -> *mut SDL_Texture {
        match &self.tex_state {
            TextureState::None => ptr::null_mut(),
            TextureState::Streaming(t) => *t,
            TextureState::PrimeSingle { texture, .. } => *texture,
            TextureState::PrimePool(pool) => pool.active,
        }
    }

    /// Presents each picture at once (`false`) or on the screen's vertical blank (`true`).
    /// SDL 3 has no hint or property for Wayland's `wp_tearing_control_v1`, so even without
    /// vsync a compositor that does not allow tearing for this window holds the picture to
    /// its refresh (see the README for Hyprland).
    pub fn set_vsync(&mut self, vsync: bool) -> bool {
        // SAFETY: valid renderer.
        unsafe { SDL_SetRenderVSync(self.renderer, c_int::from(vsync)) }
    }

    pub fn renderer_name(&self) -> String {
        // SAFETY: valid renderer.
        unsafe { cstr(SDL_GetRendererName(self.renderer)) }
    }

    pub fn id(&self) -> u32 {
        // SAFETY: valid window.
        unsafe { SDL_GetWindowID(self.window).0 }
    }

    pub fn show(&mut self, on: bool) {
        if self.shown == on {
            return;
        }
        self.shown = on;
        // SAFETY: valid window.
        unsafe {
            if on {
                // Asked again on every show: Hyprland can take fullscreen away while the
                // window is hidden or covered (Omarchy's on_focus_under_fullscreen = 1), and a
                // floating workspace then maps it as a normal window.
                SDL_SetWindowFullscreen(self.window, true);
                SDL_ShowWindow(self.window);
                SDL_RaiseWindow(self.window);
            } else {
                self.set_mode(Mode::Off);
                SDL_HideWindow(self.window);
            }
        }
    }

    /// The size of the screen the window is on, in pixels.
    pub fn screen(&self) -> (u16, u16) {
        // SAFETY: valid window; the mode pointer is owned by SDL and read at once.
        unsafe {
            let mode = SDL_GetDesktopDisplayMode(SDL_GetDisplayForWindow(self.window));
            if mode.is_null() {
                return (0, 0);
            }
            let m = &*mode;
            let px = |v: c_int| ((v as f32) * m.pixel_density.max(1.0)).round().clamp(0.0, 65535.0) as u16;
            (px(m.w), px(m.h))
        }
    }

    /// The compositor took fullscreen away: ask for it again.
    pub fn refullscreen(&mut self) {
        // SAFETY: valid window.
        unsafe { SDL_SetWindowFullscreen(self.window, true) };
    }

    /// Pointer and keyboard grab for `mode` (the keyboard grab inhibits the compositor's
    /// shortcuts). Asked again with the same mode it does nothing.
    pub fn set_mode(&mut self, mode: Mode) {
        self.confine(if mode == Mode::Absolute { self.video_rect() } else { None });
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        // SAFETY: valid window.
        unsafe {
            SDL_SetWindowRelativeMouseMode(self.window, mode == Mode::Relative);
            SDL_SetWindowMouseGrab(self.window, mode == Mode::Absolute);
            SDL_SetWindowKeyboardGrab(self.window, mode != Mode::Off);
            if mode == Mode::Extender {
                SDL_HideCursor();
            } else {
                SDL_ShowCursor();
            }
        }
    }

    /// A window position (SDL event coordinates) as a pixel of the picture shown, with the
    /// picture's size: what an absolute pointer event carries. None outside the picture.
    pub fn to_picture(&self, x: f32, y: f32) -> Option<(u16, u16, u16, u16)> {
        let dst = self.dst?;
        // SAFETY: valid window.
        let density = unsafe { SDL_GetWindowPixelDensity(self.window) }.max(0.01);
        let (px, py) = (x * density, y * density);
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        if w <= 0.0 || h <= 0.0 || dst.w <= 0.0 || dst.h <= 0.0 {
            return None;
        }
        let vx = ((px - dst.x) / dst.w * w).clamp(0.0, w - 1.0);
        let vy = ((py - dst.y) / dst.h * h).clamp(0.0, h - 1.0);
        Some((vx as u16, vy as u16, self.size.0 as u16, self.size.1 as u16))
    }

    /// Confines the pointer to `rect` (window points), or frees it with `None`. Does nothing
    /// when the rectangle is the one already set.
    fn confine(&mut self, rect: Option<Rect>) {
        if self.confined == rect {
            return;
        }
        self.confined = rect;
        let sdl = rect.map(|r| SDL_Rect { x: r.left, y: r.top, w: r.width(), h: r.height() });
        // SAFETY: valid window; the rectangle is read during the call, null clears it.
        unsafe { SDL_SetWindowMouseRect(self.window, sdl.as_ref().map_or(ptr::null(), ptr::from_ref)) };
    }

    /// Where the picture is on the window, in window points (the unit of SDL's mouse
    /// positions), once a picture is on it. It is the letterbox [`Window::present`] draws.
    pub fn video_rect(&self) -> Option<Rect> {
        if self.active_texture().is_null() {
            return None;
        }
        let (mut w, mut h) = (0, 0);
        // SAFETY: valid window.
        if !unsafe { SDL_GetWindowSize(self.window, &mut w, &mut h) } || w <= 0 || h <= 0 {
            return None;
        }
        Some(cursor_map::fit(self.size.0 as i32, self.size.1 as i32, w as u32, h as u32))
    }

    /// Moves the pointer to a window position (points).
    ///
    /// Motion events already queued name the place the pointer was: they are dropped, or the
    /// station would send them as the user's and pull the host's cursor back. Events still in
    /// the display server's socket are pumped in first, so they are dropped too.
    pub fn warp(&mut self, x: i32, y: i32) {
        // SAFETY: valid window; called on the main thread, as SDL_PumpEvents requires.
        unsafe {
            SDL_PumpEvents();
            SDL_FlushEvent(SDL_EVENT_MOUSE_MOTION.0);
            SDL_WarpMouseInWindow(self.window, x as f32, y as f32);
        }
    }

    /// Shows `cursor` over the window, or SDL's default cursor for `None`.
    pub fn set_cursor(&mut self, cursor: Option<CursorHandle>) {
        // SAFETY: the handle comes from `Cursors` and is alive; the default cursor is SDL's.
        unsafe { SDL_SetCursor(cursor.map_or_else(|| SDL_GetDefaultCursor(), |c| c.0)) };
    }

    /// Prepares the zero-copy path on SDL's OpenGL renderer. The error says why it cannot be
    /// used (not the opengl renderer, not an EGL context, missing extensions).
    pub fn enable_zero_copy(&mut self) -> Result<()> {
        let name = self.renderer_name();
        if name != "opengl" {
            return Err(format!("the SDL renderer is {name:?}, not \"opengl\""));
        }
        self.importer = Some(Rc::new(Importer::new()?));
        Ok(())
    }

    /// Choose the same GPU for decode and display whenever EGL can identify it.
    /// An explicit device is authoritative. Only fall back from automatic selection.
    pub fn open_decoder(&self, zero_copy: bool) -> Result<Decoder> {
        let explicit = ec_platform::linux::vaapi_device()?;
        if zero_copy
            && explicit.is_none()
            && let Some(path) = self.importer.as_ref().and_then(|i| i.render_node())
        {
            match Decoder::for_display(&path) {
                Ok(decoder) => {
                    eprintln!("Video: using the display GPU for VA-API decode ({path})");
                    return Ok(decoder);
                }
                Err(error) => {
                    eprintln!("Video: {path} unavailable ({error}), trying the default VA-API device")
                }
            }
        }
        let device = explicit.as_deref().unwrap_or("default device");
        let decoder =
            Decoder::new(explicit.as_deref(), zero_copy).map_err(|e| format!("VA-API on {device}: {e}"))?;
        eprintln!("Video: using {device} for VA-API decode");
        Ok(decoder)
    }

    /// Whether DRM format modifiers are used for the import (for the log).
    pub fn zero_copy_modifiers(&self) -> Option<bool> {
        self.importer.as_ref().map(|i| i.has_modifiers())
    }

    /// Gives up the zero-copy path for the session; the current texture goes with it.
    pub fn disable_zero_copy(&mut self) {
        self.drop_texture();
        self.importer = None;
    }

    /// Shows a decoded picture without copying it. For direct VA-API surfaces, each surface
    /// in the decoder's pool is exported and imported as EGLImages once and cached on its own
    /// SDL NV12 texture; subsequent frames hitting a cached surface switch in O(1) with zero
    /// GL/EGL/ioctl work. Mapped fallback frames reuse one SDL texture and rebind per frame.
    pub fn show_prime(&mut self, frame: PrimeFrame) -> Result<()> {
        let importer = self.importer.clone().ok_or("zero-copy is off")?;
        let size = (frame.width() as usize, frame.height() as usize);
        if let Some(key) = frame.cache_key() {
            let pool_matches = matches!(
                &self.tex_state,
                TextureState::PrimePool(p) if p.pool_id == key.pool_id && self.size == size
            );
            if !pool_matches {
                self.release_texture();
                let frames_ctx_ref = frame.ref_frames_ctx();
                if frames_ctx_ref.is_null() {
                    return Err("could not retain VA-API surface pool".into());
                }
                self.size = size;
                self.tex_state = TextureState::PrimePool(PrimePool {
                    pool_id: key.pool_id,
                    frames_ctx_ref,
                    entries: Vec::with_capacity(8),
                    active: ptr::null_mut(),
                    current: None,
                });
            }
            if let TextureState::PrimePool(pool) = &mut self.tex_state
                && let Some(entry) = pool.entries.iter().find(|e| e.surface_id == key.surface_id)
            {
                pool.active = entry.texture;
                pool.current = Some(frame);
                return Ok(());
            }
            // Cache miss: export this VA surface once, create its EGLImages and SDL texture.
            // SAFETY: SDL's GL context is current on this thread; flush pending SDL draw ops
            // before raw GL texture creation/binding.
            let (texture, gl_textures, images) = unsafe {
                SDL_FlushRenderer(self.renderer);
                importer.ensure_current(self.window)?;
                let gl_textures = importer.new_textures()?;
                let texture = self.wrap_textures(gl_textures, size);
                if texture.is_null() {
                    let e = sdl_error("SDL_CreateTextureWithProperties NV12");
                    importer.delete_textures(gl_textures);
                    return Err(e);
                }
                match importer.bind(&frame, gl_textures) {
                    Ok(images) => (texture, gl_textures, images),
                    Err(e) => {
                        SDL_DestroyTexture(texture);
                        importer.delete_textures(gl_textures);
                        return Err(e);
                    }
                }
            };
            if let TextureState::PrimePool(pool) = &mut self.tex_state {
                pool.entries.push(CachedSurface { surface_id: key.surface_id, texture, gl_textures, images });
                pool.active = texture;
                pool.current = Some(frame);
            }
            return Ok(());
        }

        // Fallback path for `av_hwframe_map` frames without a surface-pool cache key.
        // SAFETY: SDL's GL context is current on this thread (single window and renderer);
        // the queue is flushed so SDL has no GL work pending while the raw calls run.
        unsafe {
            SDL_FlushRenderer(self.renderer);
            importer.ensure_current(self.window)?;
            let reuse = self.size == size && matches!(self.tex_state, TextureState::PrimeSingle { .. });
            if reuse {
                if let TextureState::PrimeSingle { held, .. } = &mut self.tex_state {
                    let images = importer.bind(&frame, held.textures)?;
                    let old = std::mem::replace(&mut held.images, images);
                    importer.destroy_images(old);
                    held._frame = frame;
                }
            } else {
                self.release_texture();
                let textures = importer.new_textures()?;
                let texture = self.wrap_textures(textures, size);
                if texture.is_null() {
                    let e = sdl_error("SDL_CreateTextureWithProperties NV12");
                    importer.delete_textures(textures);
                    return Err(e);
                }
                match importer.bind(&frame, textures) {
                    Ok(images) => {
                        self.size = size;
                        self.tex_state = TextureState::PrimeSingle {
                            texture,
                            held: Held { textures, images, _frame: frame },
                        };
                    }
                    Err(e) => {
                        SDL_DestroyTexture(texture);
                        importer.delete_textures(textures);
                        return Err(e);
                    }
                }
            }
        }
        Ok(())
    }

    /// An NV12 SDL texture that wraps the GL names `textures`. SDL gives them storage here
    /// (the images are bound afterwards), and the chroma plane is read with the `.rg`
    /// shader, selected by a hint that only matters while the texture is created.
    unsafe fn wrap_textures(&mut self, textures: [u32; 2], size: (usize, usize)) -> *mut SDL_Texture {
        // SAFETY (caller): valid renderer, GL context current.
        unsafe {
            let props = SDL_CreateProperties();
            let number = |name, value: i64| {
                SDL_SetNumberProperty(props, name, value);
            };
            number(SDL_PROP_TEXTURE_CREATE_FORMAT_NUMBER, i64::from(SDL_PIXELFORMAT_NV12.0));
            number(SDL_PROP_TEXTURE_CREATE_COLORSPACE_NUMBER, i64::from(SDL_COLORSPACE_BT709_LIMITED.0));
            number(SDL_PROP_TEXTURE_CREATE_ACCESS_NUMBER, i64::from(SDL_TEXTUREACCESS_STATIC.0));
            number(SDL_PROP_TEXTURE_CREATE_WIDTH_NUMBER, size.0 as i64);
            number(SDL_PROP_TEXTURE_CREATE_HEIGHT_NUMBER, size.1 as i64);
            number(SDL_PROP_TEXTURE_CREATE_OPENGL_TEXTURE_NUMBER, i64::from(textures[0]));
            number(SDL_PROP_TEXTURE_CREATE_OPENGL_TEXTURE_UV_NUMBER, i64::from(textures[1]));
            SDL_SetHint(c"SDL_RENDER_OPENGL_NV12_RG_SHADER".as_ptr(), c"1".as_ptr());
            let texture = SDL_CreateTextureWithProperties(self.renderer, props);
            SDL_ResetHint(c"SDL_RENDER_OPENGL_NV12_RG_SHADER".as_ptr());
            SDL_DestroyProperties(props);
            texture
        }
    }

    /// Destroys all owned SDL texture(s), then what they wrapped: EGLImages, GL textures,
    /// mapped frames, and any held `AVHWFramesContext` pool reference.
    fn release_texture(&mut self) {
        let state = std::mem::replace(&mut self.tex_state, TextureState::None);
        match state {
            TextureState::None => {}
            TextureState::Streaming(texture) => {
                // SAFETY: owned texture; the renderer is alive.
                unsafe { SDL_DestroyTexture(texture) };
            }
            TextureState::PrimeSingle { texture, held } => {
                // SAFETY: owned texture; the renderer is alive and SDL activates its own context.
                unsafe { SDL_DestroyTexture(texture) };
                if let Some(importer) = &self.importer
                    && importer.ensure_current(self.window).is_ok()
                {
                    importer.destroy_images(held.images);
                    importer.delete_textures(held.textures);
                }
            }
            TextureState::PrimePool(mut pool) => {
                // SAFETY: destroy all wrapped SDL textures before destroying their GL/EGL backing.
                unsafe {
                    for entry in &pool.entries {
                        SDL_DestroyTexture(entry.texture);
                    }
                }
                if let Some(importer) = &self.importer
                    && importer.ensure_current(self.window).is_ok()
                {
                    for entry in pool.entries.drain(..) {
                        importer.destroy_images(entry.images);
                        importer.delete_textures(entry.gl_textures);
                    }
                }
                drop(pool.current);
                if !pool.frames_ctx_ref.is_null() {
                    // SAFETY: owned AVBufferRef from `av_buffer_ref`.
                    unsafe { ff::av_buffer_unref(&mut pool.frames_ctx_ref) };
                }
            }
        }
        self.size = (0, 0);
    }

    /// Uploads one decoded picture to the texture (replacing the previous one).
    pub fn upload(&mut self, frame: &Nv12<'_>) -> Result<()> {
        // SAFETY: the texture matches the frame size; plane pointers and pitches come from
        // the decoder and stay valid during the call.
        unsafe {
            let need_new = self.size != (frame.width, frame.height)
                || !matches!(self.tex_state, TextureState::Streaming(_));
            if need_new {
                self.release_texture();
                let props = SDL_CreateProperties();
                SDL_SetNumberProperty(
                    props,
                    SDL_PROP_TEXTURE_CREATE_FORMAT_NUMBER,
                    i64::from(SDL_PIXELFORMAT_NV12.0),
                );
                SDL_SetNumberProperty(
                    props,
                    SDL_PROP_TEXTURE_CREATE_COLORSPACE_NUMBER,
                    i64::from(SDL_COLORSPACE_BT709_LIMITED.0),
                );
                SDL_SetNumberProperty(
                    props,
                    SDL_PROP_TEXTURE_CREATE_ACCESS_NUMBER,
                    i64::from(SDL_TEXTUREACCESS_STREAMING.0),
                );
                SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_WIDTH_NUMBER, frame.width as i64);
                SDL_SetNumberProperty(props, SDL_PROP_TEXTURE_CREATE_HEIGHT_NUMBER, frame.height as i64);
                let texture = SDL_CreateTextureWithProperties(self.renderer, props);
                SDL_DestroyProperties(props);
                if texture.is_null() {
                    return Err(sdl_error("SDL_CreateTextureWithProperties NV12"));
                }
                self.size = (frame.width, frame.height);
                self.tex_state = TextureState::Streaming(texture);
            }
            let texture = self.active_texture();
            if !SDL_UpdateNVTexture(texture, ptr::null(), frame.y, frame.y_stride, frame.uv, frame.uv_stride)
            {
                return Err(sdl_error("SDL_UpdateNVTexture"));
            }
        }
        Ok(())
    }

    /// Draws the texture letterboxed and presents it.
    pub fn present(&mut self) -> Result<()> {
        let texture = self.active_texture();
        if texture.is_null() {
            return Ok(());
        }
        // SAFETY: valid renderer and texture.
        unsafe {
            let (mut w, mut h) = (0, 0);
            SDL_GetRenderOutputSize(self.renderer, &mut w, &mut h);
            let (tw, th) = (self.size.0 as f32, self.size.1 as f32);
            let scale = (w as f32 / tw).min(h as f32 / th);
            let (dw, dh) = (tw * scale, th * scale);
            let dst = SDL_FRect { x: (w as f32 - dw) / 2.0, y: (h as f32 - dh) / 2.0, w: dw, h: dh };
            self.dst = Some(dst);
            // Skip full-screen clear when the video covers the entire output surface.
            if dst.x > 0.5 || dst.y > 0.5 || dw + 0.5 < w as f32 || dh + 0.5 < h as f32 {
                SDL_SetRenderDrawColor(self.renderer, 0, 0, 0, 255);
                SDL_RenderClear(self.renderer);
            }
            if !SDL_RenderTexture(self.renderer, texture, ptr::null(), &dst) {
                return Err(sdl_error("SDL_RenderTexture"));
            }
            if matches!(self.tex_state, TextureState::PrimePool(_) | TextureState::PrimeSingle { .. }) {
                // A decoded frame may be replaced several times between swaps.
                // Counting frames cannot establish that GL has finished reading.
                if !SDL_FlushRenderer(self.renderer) {
                    return Err(sdl_error("SDL_FlushRenderer"));
                }
                self.importer.as_ref().ok_or("missing EGL importer")?.finish_read(self.window)?;
            }
            if !SDL_RenderPresent(self.renderer) {
                return Err(sdl_error("SDL_RenderPresent"));
            }
        }
        Ok(())
    }

    /// Drops held VA-API frame references when hiding the window (switching to the local
    /// desktop), while keeping the cached `PrimePool` EGLImages/SDL textures warm so switching
    /// back to a host hits the pool on frame 1 with zero import cost.
    pub fn release_frames(&mut self) {
        if let TextureState::PrimePool(pool) = &mut self.tex_state {
            pool.current = None;
            pool.active = ptr::null_mut();
        } else {
            self.release_texture();
        }
    }

    pub fn drop_texture(&mut self) {
        self.release_texture();
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.set_mode(Mode::Off);
        self.drop_texture();
        // SAFETY: owned renderer and window.
        unsafe {
            SDL_DestroyRenderer(self.renderer);
            SDL_DestroyWindow(self.window);
        }
    }
}

/// 48 kHz stereo 16-bit playback, paused while muted, with an adaptive playout delay
/// ([`super::jitter`]): short on the LAN, longer on a bursty internet link.
pub struct Audio {
    stream: *mut SDL_AudioStream,
    playing: bool,
    jitter: Jitter,
    /// The physical device the stream is bound to, or None for the default (which SDL
    /// moves along with the system's default device by itself).
    device: Option<u32>,
}

/// Bytes per millisecond of 48 kHz stereo 16-bit audio.
const BYTES_PER_MS: i32 = 48 * 2 * 2;

/// The names of the playback (or recording) devices SDL sees (PipeWire sinks and sources
/// on Omarchy). Starts SDL's audio subsystem if needed; empty when there is none.
pub fn audio_devices(recording: bool) -> Vec<String> {
    devices_with_ids(recording).into_iter().map(|(_, name)| name).collect()
}

/// Resolves an optional configured playback device name to an SDL audio device ID on the UI
/// thread (never calling `SDL_InitSubSystem` off the main thread). Returns the default device
/// ID and a user-facing note when the requested device is missing.
pub fn resolve_output_device(device: Option<&str>) -> (u32, Option<String>) {
    match device {
        None => (SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK.0, None),
        Some(name) => match devices_with_ids(false).into_iter().find(|(_, n)| n == name) {
            Some((id, _)) => (id.0, None),
            None => (
                SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK.0,
                Some(format!("audio output {name:?} is not available; using the default")),
            ),
        },
    }
}

fn devices_with_ids(recording: bool) -> Vec<(SDL_AudioDeviceID, String)> {
    // SAFETY: called on the UI thread; only initializes/quits audio when called outside Sdl::init.
    unsafe {
        let started_here = if SDL_WasInit(SDL_INIT_AUDIO) == 0 {
            if !SDL_InitSubSystem(SDL_INIT_AUDIO) {
                return Vec::new();
            }
            true
        } else {
            false
        };
        let mut count = 0;
        let ids = if recording {
            SDL_GetAudioRecordingDevices(&mut count)
        } else {
            SDL_GetAudioPlaybackDevices(&mut count)
        };
        let mut out = Vec::new();
        if !ids.is_null() {
            for i in 0..count.max(0) as usize {
                let id = *ids.add(i);
                out.push((id, cstr(SDL_GetAudioDeviceName(id))));
            }
            sdl3_sys::stdinc::SDL_free(ids.cast());
        }
        if started_here {
            SDL_QuitSubSystem(SDL_INIT_AUDIO);
        }
        out
    }
}

// SAFETY: `Audio` is owned exclusively by the single dedicated audio worker thread and
// destroyed on that thread before `Sdl::drop` calls `SDL_Quit()`.
unsafe impl Send for Audio {}

impl Audio {
    /// Opens an audio stream for a pre-resolved `SDL_AudioDeviceID` (resolved on the UI
    /// thread while `SDL_INIT_AUDIO` is active). Never calls `SDL_InitSubSystem`.
    pub fn open_device(device_id: u32) -> Result<Self> {
        // SAFETY: `Sdl::init` initialized `SDL_INIT_AUDIO` on the main thread before any
        // worker started, and `AudioWorker::drop` joins before `SDL_Quit()`.
        unsafe {
            if SDL_WasInit(SDL_INIT_AUDIO) == 0 {
                return Err("SDL audio subsystem is not initialized".into());
            }
            eprintln!("Audio: SDL driver {}", cstr(SDL_GetCurrentAudioDriver()));
            let id = SDL_AudioDeviceID(device_id);
            let spec = SDL_AudioSpec { format: SDL_AUDIO_S16, channels: 2, freq: 48_000 };
            let stream = SDL_OpenAudioDeviceStream(id, &spec, None, ptr::null_mut());
            if stream.is_null() {
                return Err(sdl_error("SDL_OpenAudioDeviceStream"));
            }
            let device = (id != SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK).then_some(id.0);
            Ok(Self { stream, playing: false, jitter: Jitter::new(Instant::now()), device })
        }
    }

    /// The bound physical device ID, or 0 for the default playback device.
    fn bound_device_id(&self) -> u32 {
        self.device.unwrap_or(0)
    }

    /// The playout delay now and the stutters so far.
    pub fn jitter(&self) -> (u32, u32) {
        (self.jitter.target_ms(), self.jitter.underruns())
    }

    /// Unmuting does not start the device: the first packets refill the queue first.
    pub fn mute(&mut self, muted: bool) {
        // SAFETY: owned stream.
        unsafe {
            SDL_PauseAudioStreamDevice(self.stream);
            SDL_ClearAudioStream(self.stream);
        }
        self.jitter.restart();
        self.playing = !muted;
    }

    /// Queues one decoded packet of `pcm` (interleaved stereo).
    pub fn play(&mut self, pcm: &[i16]) -> Result<()> {
        if !self.playing {
            return Ok(());
        }
        let packet_ms = (pcm.len() as i32 * 2 / BYTES_PER_MS) as u32;
        // SAFETY: owned stream; the slice is valid for the call and SDL copies it.
        unsafe {
            // Round up so a non-empty queue with <1 ms remaining is never misclassified as
            // an underrun (`queued_ms == 0` strictly means zero queued bytes).
            let queued_bytes = SDL_GetAudioStreamQueued(self.stream).max(0) as u32;
            let queued_ms = queued_bytes.div_ceil(BYTES_PER_MS as u32);
            let resume = match self.jitter.arrive(queued_ms, packet_ms, Instant::now()) {
                Verdict::Drop => return Ok(()),
                Verdict::Refill => {
                    SDL_PauseAudioStreamDevice(self.stream);
                    false
                }
                Verdict::Play { resume } => resume,
            };
            // Queue the refill-completing packet BEFORE resuming the device so PipeWire
            // never pulls an under-filled buffer on the resume edge.
            if !SDL_PutAudioStreamData(self.stream, pcm.as_ptr().cast(), (pcm.len() * 2) as c_int) {
                return Err(sdl_error("SDL_PutAudioStreamData"));
            }
            if resume {
                SDL_ResumeAudioStreamDevice(self.stream);
            }
        }
        Ok(())
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        // SAFETY: owned stream; destroying it closes its device.
        unsafe { SDL_DestroyAudioStream(self.stream) };
    }
}

#[derive(Default)]
struct SdlAudioOutput {
    audio: Option<Audio>,
}

impl AudioOutput for SdlAudioOutput {
    fn default_device_id(&self) -> u32 {
        SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK.0
    }

    fn open(&mut self, device_id: u32) -> Result<u32> {
        self.audio = None;
        let audio = Audio::open_device(device_id)?;
        let bound = audio.bound_device_id();
        self.audio = Some(audio);
        Ok(bound)
    }

    fn close(&mut self) {
        self.audio = None;
    }

    fn is_open(&self) -> bool {
        self.audio.is_some()
    }

    fn mute(&mut self, muted: bool) {
        if let Some(audio) = &mut self.audio {
            audio.mute(muted);
        }
    }

    fn play(&mut self, pcm: &[i16]) -> Result<()> {
        if let Some(audio) = &mut self.audio {
            audio.play(pcm)?;
        }
        Ok(())
    }

    fn jitter(&self) -> Option<(u32, u32)> {
        self.audio.as_ref().map(Audio::jitter)
    }
}

/// Starts the dedicated Linux SDL3/PipeWire audio playback worker.
pub fn start_audio_worker() -> AudioWorker {
    AudioWorker::start_with(SdlAudioOutput::default())
}

pub use sdl3_sys::events::SDL_Event as Event;
pub use sdl3_sys::events::{
    SDL_EVENT_AUDIO_DEVICE_ADDED as AUDIO_ADDED, SDL_EVENT_AUDIO_DEVICE_REMOVED as AUDIO_REMOVED,
    SDL_EVENT_KEY_DOWN as KEY_DOWN, SDL_EVENT_KEY_UP as KEY_UP, SDL_EVENT_MOUSE_BUTTON_DOWN as BUTTON_DOWN,
    SDL_EVENT_MOUSE_BUTTON_UP as BUTTON_UP, SDL_EVENT_MOUSE_MOTION as MOTION, SDL_EVENT_MOUSE_WHEEL as WHEEL,
    SDL_EVENT_QUIT as QUIT, SDL_EVENT_WINDOW_CLOSE_REQUESTED as CLOSE,
    SDL_EVENT_WINDOW_FOCUS_GAINED as FOCUS_GAINED, SDL_EVENT_WINDOW_FOCUS_LOST as FOCUS_LOST,
    SDL_EVENT_WINDOW_LEAVE_FULLSCREEN as LEAVE_FULLSCREEN,
    SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED as PIXEL_SIZE_CHANGED, SDL_EVENT_WINDOW_RESIZED as RESIZED,
};
pub use sdl3_sys::mouse::SDL_MOUSEWHEEL_FLIPPED as WHEEL_FLIPPED;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::linux::vaapi::{Decoder, Picture};

    /// The renderer's output as bytes (RGBA-ish, whatever SDL reads back) with its size.
    fn read_pixels(window: &Window) -> (Vec<u8>, i32, i32) {
        // SAFETY: valid renderer; the surface is SDL's, copied and destroyed here.
        unsafe {
            let surface = SDL_RenderReadPixels(window.renderer, ptr::null());
            assert!(!surface.is_null(), "{}", sdl_error("SDL_RenderReadPixels"));
            let s = &*surface;
            let bytes = std::slice::from_raw_parts(s.pixels.cast::<u8>(), (s.pitch * s.h) as usize).to_vec();
            let out = (bytes, s.w, s.h);
            sdl3_sys::surface::SDL_DestroySurface(surface);
            out
        }
    }

    /// Draws the 10th picture of an Annex B HEVC file through the zero-copy path and through
    /// the copy path in SDL's opengl renderer, and requires the same picture from both.
    /// Needs a VA-API GPU, EGL, and no desktop:
    /// `SDL_VIDEODRIVER=offscreen EC_TEST_HEVC=sample.h265 cargo test -- --ignored same_picture`.
    #[test]
    #[ignore = "needs a VA-API GPU, EC_TEST_HEVC and SDL_VIDEODRIVER=offscreen"]
    fn zero_copy_draws_the_same_picture_as_the_copy_path() {
        let data = std::fs::read(std::env::var("EC_TEST_HEVC").expect("EC_TEST_HEVC")).unwrap();
        let units: Vec<_> =
            ec_platform::annexb::split_hevc_access_units(&data).into_iter().take(10).collect();
        let _sdl = Sdl::init().unwrap();
        let mut window = Window::new().unwrap();
        eprintln!("renderer {}, video driver {}", window.renderer_name(), _sdl.video_driver());
        window.enable_zero_copy().unwrap();

        let mut zero_copy = window.open_decoder(true).unwrap();
        for (unit, _) in &units {
            // Exercise the same delayed export and GPU selection as the station.
            zero_copy.decode_only(unit).unwrap();
            zero_copy
                .export_pending(|picture| match picture {
                    Picture::Prime(frame) => {
                        window.show_prime(frame).unwrap();
                        true
                    }
                    Picture::Nv12(_) => panic!("the decoder copied instead of mapping"),
                })
                .unwrap();
        }
        assert!(!zero_copy.probing_display(), "no successful export from the display GPU");
        window.present().unwrap();
        let (zc, w, h) = read_pixels(&window);

        let mut copy = Decoder::new(None, false).unwrap();
        for (unit, _) in &units {
            copy.push(unit, |picture| match picture {
                Picture::Nv12(frame) => {
                    window.upload(&frame).unwrap();
                    true
                }
                Picture::Prime(_) => panic!("unexpected PRIME frame"),
            })
            .unwrap();
        }
        window.present().unwrap();
        let (cp, w2, h2) = read_pixels(&window);

        assert_eq!((w, h), (w2, h2));
        assert_eq!(zc.len(), cp.len());
        let total: u64 = zc.iter().zip(&cp).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        let mean = total as f64 / zc.len() as f64;
        let mean_level = zc.iter().map(|&v| u64::from(v)).sum::<u64>() as f64 / zc.len() as f64;
        eprintln!("{w}x{h}: mean absolute difference {mean:.3} of 255, mean level {mean_level:.1}");
        assert!(mean_level > 8.0, "the zero-copy picture is black");
        assert!(mean < 3.0, "zero-copy and copy pictures differ: {mean}");
    }

    /// Verifies `Window::upload` uses BT.709 limited range (Y=16->0, Y=235->255), NOT SDL's
    /// default BT.601 full-range JPEG matrix (which washes Y=235 to 235 and Y=16 to 16).
    /// Run: `SDL_VIDEODRIVER=offscreen cargo test -p ec-client -- --ignored bt709_limited`
    #[test]
    #[ignore = "needs SDL_VIDEODRIVER=offscreen"]
    fn nv12_upload_uses_bt709_limited_colorspace() {
        let _sdl = Sdl::init().unwrap();
        let mut window = Window::new().unwrap();
        let (w, h) = (1280usize, 800usize);
        let mut y = vec![16u8; w * h];
        // Right half = BT.709 limited white (Y=235, UV=128); left half = limited black (Y=16, UV=128).
        for row in 0..h {
            for col in (w / 2)..w {
                y[row * w + col] = 235;
            }
        }
        let uv = vec![128u8; w * h / 2];
        let nv12 = Nv12::from_slices(w, h, &y, &uv);
        window.upload(&nv12).unwrap();
        window.present().unwrap();
        let (px, rw, rh) = read_pixels(&window);
        let rw = rw as usize;
        let rh = rh as usize;
        let bpp = px.len() / (rw * rh);
        let sample = |cx: usize, cy: usize| {
            let off = (cy * rw + cx) * bpp;
            (px[off], px[off + 1], px[off + 2])
        };
        let black = sample(rw / 4, rh / 2);
        let white = sample(rw * 3 / 4, rh / 2);
        eprintln!("offscreen BT.709 limited sample: black={black:?}, white={white:?} (bpp={bpp})");
        assert!(
            black.0 <= 3 && black.1 <= 3 && black.2 <= 3,
            "limited black (Y=16) was not mapped to ~0: {black:?}"
        );
        assert!(
            white.0 >= 252 && white.1 >= 252 && white.2 >= 252,
            "limited white (Y=235) was washed out instead of ~255: {white:?}"
        );
    }

    /// Renders a 2560x1440 yuv420p decoded quality frame (`EC_TEST_YUV`) through SDL's real
    /// BT.709 NV12 texture shader on an offscreen 2560x1440 window and writes P6 PPM to
    /// `EC_OUT_PPM` so `ecran-comun dev quality-shot --decoded` can score `T8`.
    #[test]
    #[ignore = "needs SDL_VIDEODRIVER=offscreen, EC_TEST_YUV, and EC_OUT_PPM"]
    fn render_yuv_to_ppm_for_quality_shot() {
        let yuv = std::fs::read(std::env::var("EC_TEST_YUV").expect("EC_TEST_YUV")).unwrap();
        let out_path = std::env::var("EC_OUT_PPM").expect("EC_OUT_PPM");
        let (w, h) = (2560usize, 1440usize);
        assert_eq!(yuv.len(), w * h * 3 / 2);
        let y = &yuv[..w * h];
        let u = &yuv[w * h..w * h + w * h / 4];
        let v = &yuv[w * h + w * h / 4..];
        let mut uv = Vec::with_capacity(w * h / 2);
        for (&cu, &cv) in u.iter().zip(v) {
            uv.push(cu);
            uv.push(cv);
        }
        let _sdl = Sdl::init().unwrap();
        // Create an exact 2560x1440 non-fullscreen offscreen window so SDL's renderer
        // matches the pattern's native 1:1 dimensions (offscreen fullscreen caps at 1280x800).
        let mut window = unsafe {
            let win = SDL_CreateWindow(c"Ecran comun".as_ptr(), w as c_int, h as c_int, SDL_WINDOW_HIDDEN);
            assert!(!win.is_null(), "{}", sdl_error("SDL_CreateWindow"));
            let renderer = SDL_CreateRenderer(win, ptr::null());
            assert!(!renderer.is_null(), "{}", sdl_error("SDL_CreateRenderer"));
            Window {
                window: win,
                renderer,
                tex_state: TextureState::None,
                size: (0, 0),
                shown: false,
                mode: Mode::Off,
                dst: None,
                confined: None,
                importer: None,
            }
        };
        let nv12 = Nv12::from_slices(w, h, y, &uv);
        window.upload(&nv12).unwrap();
        window.present().unwrap();
        // SAFETY: valid renderer; read back RGB24 surface directly for PPM output.
        let rgb = unsafe {
            let surface = SDL_RenderReadPixels(window.renderer, ptr::null());
            assert!(!surface.is_null(), "{}", sdl_error("SDL_RenderReadPixels"));
            let conv =
                sdl3_sys::surface::SDL_ConvertSurface(surface, sdl3_sys::pixels::SDL_PIXELFORMAT_RGB24);
            sdl3_sys::surface::SDL_DestroySurface(surface);
            assert!(!conv.is_null(), "{}", sdl_error("SDL_ConvertSurface"));
            let s = &*conv;
            assert_eq!((s.w as usize, s.h as usize), (w, h));
            let mut rgb = Vec::with_capacity(w * h * 3);
            let base = s.pixels.cast::<u8>();
            for row in 0..h {
                let row_slice = std::slice::from_raw_parts(base.add(row * s.pitch as usize), w * 3);
                rgb.extend_from_slice(row_slice);
            }
            sdl3_sys::surface::SDL_DestroySurface(conv);
            rgb
        };
        let mut file = std::fs::File::create(&out_path).unwrap();
        use std::io::Write;
        write!(file, "P6\n{w} {h}\n255\n").unwrap();
        file.write_all(&rgb).unwrap();
    }

    /// Real GPU benchmark & colorimetry check for the zero-copy VA-API surface-pool path.
    /// Decodes `EC_TEST_HEVC` through `vaapi::Decoder` + `Window::show_prime` + `Window::present`,
    /// prints p50/p95/p99 decode/import/present times, and optionally dumps a PPM screenshot
    /// (`EC_SHOT_OUT`) for `dev quality-shot --decoded`.
    #[test]
    #[ignore = "needs a Wayland/OpenGL GPU and EC_TEST_HEVC=<Annex B HEVC file>"]
    fn zero_copy_prime_pool_bench_and_shot() {
        let hevc_path = std::env::var("EC_TEST_HEVC").expect("EC_TEST_HEVC");
        let data = std::fs::read(&hevc_path).unwrap();
        let units = ec_platform::annexb::split_hevc_access_units(&data);
        let pace_us: u64 = std::env::var("EC_PACE_US").ok().and_then(|s| s.parse().ok()).unwrap_or(7_000);
        let shot_frame: Option<usize> = std::env::var("EC_SHOT_FRAME").ok().and_then(|s| s.parse().ok());
        let shot_out = std::env::var("EC_SHOT_OUT").ok();

        let _sdl = Sdl::init().unwrap();
        let (w, h) = (2560usize, 1440usize);
        let mut window = unsafe {
            let win = SDL_CreateWindow(c"Ecran comun".as_ptr(), w as c_int, h as c_int, SDL_WINDOW_HIDDEN);
            assert!(!win.is_null(), "{}", sdl_error("SDL_CreateWindow"));
            let renderer = SDL_CreateRenderer(win, c"opengl".as_ptr());
            assert!(!renderer.is_null(), "{}", sdl_error("SDL_CreateRenderer"));
            SDL_SetRenderVSync(renderer, 0);
            Window {
                window: win,
                renderer,
                tex_state: TextureState::None,
                size: (0, 0),
                shown: false,
                mode: Mode::Off,
                dst: None,
                confined: None,
                importer: None,
            }
        };
        window.enable_zero_copy().unwrap();
        let mut decoder = window.open_decoder(true).unwrap();

        let (mut dec_us, mut imp_us, mut pres_us, mut tot_us) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut captured_ppm = false;
        let max_frames: usize =
            std::env::var("EC_MAX_FRAMES").ok().and_then(|s| s.parse().ok()).unwrap_or(200);
        for (idx, (unit, _)) in units.into_iter().take(max_frames).enumerate() {
            if pace_us > 0 {
                std::thread::sleep(std::time::Duration::from_micros(pace_us));
            }
            let t0 = Instant::now();
            let produced = decoder.decode_only(unit).unwrap();
            let t1 = Instant::now();
            if produced {
                let mut ok = false;
                decoder
                    .export_pending(|pic| match pic {
                        crate::linux::vaapi::Picture::Prime(frame) => {
                            window.show_prime(frame).unwrap();
                            ok = true;
                            true
                        }
                        crate::linux::vaapi::Picture::Nv12(_) => panic!("fell back to NV12"),
                    })
                    .unwrap();
                assert!(ok);
                let t2 = Instant::now();
                window.present().unwrap();
                let t3 = Instant::now();
                if idx >= 10 {
                    dec_us.push(t1.duration_since(t0).as_micros() as f64 / 1000.0);
                    imp_us.push(t2.duration_since(t1).as_micros() as f64 / 1000.0);
                    pres_us.push(t3.duration_since(t2).as_micros() as f64 / 1000.0);
                    tot_us.push(t3.duration_since(t0).as_micros() as f64 / 1000.0);
                }
                if let (Some(out_path), Some(target)) = (&shot_out, shot_frame)
                    && idx == target
                {
                    let rgb = unsafe {
                        let surface = SDL_RenderReadPixels(window.renderer, ptr::null());
                        assert!(!surface.is_null(), "{}", sdl_error("SDL_RenderReadPixels"));
                        let conv = sdl3_sys::surface::SDL_ConvertSurface(
                            surface,
                            sdl3_sys::pixels::SDL_PIXELFORMAT_RGB24,
                        );
                        sdl3_sys::surface::SDL_DestroySurface(surface);
                        assert!(!conv.is_null(), "{}", sdl_error("SDL_ConvertSurface"));
                        let s = &*conv;
                        assert_eq!((s.w as usize, s.h as usize), (w, h));
                        let mut rgb = Vec::with_capacity(w * h * 3);
                        let base = s.pixels.cast::<u8>();
                        for row in 0..h {
                            let row_slice =
                                std::slice::from_raw_parts(base.add(row * s.pitch as usize), w * 3);
                            rgb.extend_from_slice(row_slice);
                        }
                        sdl3_sys::surface::SDL_DestroySurface(conv);
                        rgb
                    };
                    let mut file = std::fs::File::create(out_path).unwrap();
                    use std::io::Write;
                    write!(file, "P6\n{w} {h}\n255\n").unwrap();
                    file.write_all(&rgb).unwrap();
                    captured_ppm = true;
                }
            }
        }
        assert!(decoder.zero_copy());
        let pool_entries = match &window.tex_state {
            TextureState::PrimePool(p) => p.entries.len(),
            _ => panic!("expected PrimePool"),
        };
        let stats = |mut v: Vec<f64>| {
            v.sort_by(f64::total_cmp);
            let at = |q: f64| v[((v.len() as f64 * q) as usize).min(v.len() - 1)];
            (at(0.50), at(0.95), at(0.99), *v.last().unwrap())
        };
        let (d50, d95, d99, _) = stats(dec_us);
        let (i50, i95, i99, imax) = stats(imp_us);
        let (p50, p95, p99, _) = stats(pres_us);
        let (t50, t95, t99, tmax) = stats(tot_us);
        eprintln!(
            "PrimePool(entries={pool_entries}) decode p50={d50:.3}ms p95={d95:.3}ms p99={d99:.3}ms | \
             import p50={i50:.3}ms p95={i95:.3}ms p99={i99:.3}ms max={imax:.3}ms | \
             present p50={p50:.3}ms p95={p95:.3}ms p99={p99:.3}ms | \
             TOTAL p50={t50:.3}ms p95={t95:.3}ms p99={t99:.3}ms max={tmax:.3}ms"
        );
        assert!(i95 < 0.25, "import p95 too high: {i95:.3} ms");
        if pace_us > 0 {
            assert!(t95 < 1.0, "decode+import+present p95 too high: {t95:.3} ms");
        }
        if shot_out.is_some() && shot_frame.is_some() {
            assert!(captured_ppm, "shot frame was not captured");
        }
    }
}
