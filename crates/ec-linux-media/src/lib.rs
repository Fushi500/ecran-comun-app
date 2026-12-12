#![cfg(target_os = "linux")]
#![allow(unsafe_code)]

//! Owned wrappers around the Linux media shim. Native contexts stay on their worker thread.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr::{self, NonNull};

/// The lowest rate the encoder opens with.
pub const MIN_BITRATE_BPS: c_int = 100_000;
const RENDER_NODE: &CStr = c"/dev/dri/renderD128";
pub const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
pub const ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub const XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
pub const ABGR8888: u32 = u32::from_le_bytes(*b"AB24");

fn is_render_node(path: &str) -> bool {
    path.strip_prefix("/dev/dri/renderD")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn select_device(
    explicit: Option<String>,
    mut nodes: impl Iterator<Item = String>,
) -> Result<Option<String>, String> {
    if let Some(path) = explicit {
        if !is_render_node(&path) {
            return Err("EC_VAAPI_DEVICE must point to a DRM render node, e.g. /dev/dri/renderD129".into());
        }
        return Ok(Some(path));
    }
    // Sandboxes can expose just one GPU without renumbering it. With several GPUs,
    // keep the existing platform defaults unless the user selected one.
    let first = nodes.next();
    Ok(first.filter(|_| nodes.next().is_none()))
}

/// Shared by capture, encode and decode. An explicit device is authoritative, even
/// when unavailable. Never silently redirect work to another GPU on failure.
pub fn vaapi_device() -> Result<Option<String>, String> {
    let explicit = std::env::var_os("EC_VAAPI_DEVICE")
        .map(|path| {
            std::fs::canonicalize(&path)
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| format!("EC_VAAPI_DEVICE {path:?}: {e}"))
        })
        .transpose()?;
    let nodes = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| entry.path().to_str().map(str::to_owned))
        .filter(|path| is_render_node(path));
    select_device(explicit, nodes)
}

fn host_device() -> Result<CString, String> {
    match vaapi_device()? {
        Some(path) => CString::new(path).map_err(|e| e.to_string()),
        None => Ok(RENDER_NODE.to_owned()),
    }
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct RawPlane {
    fd: c_int,
    pitch: u32,
    offset: u32,
}

unsafe extern "C" {
    fn ec_gbm_alloc(
        device: *const c_char,
        width: u32,
        height: u32,
        format: u32,
        planes: *mut RawPlane,
        modifier: *mut u64,
    ) -> c_int;
    fn ec_encoder_open(
        device: *const c_char,
        width: c_int,
        height: c_int,
        fps: c_int,
        bitrate: c_int,
        error: *mut c_char,
    ) -> *mut c_void;
    fn ec_encoder_encode(
        encoder: *mut c_void,
        format: u32,
        planes: *const RawPlane,
        count: c_int,
        modifier: u64,
        pixels: *const u8,
        stride: c_int,
        flip: c_int,
        force: c_int,
        data: *mut *const u8,
        error: *mut c_char,
    ) -> c_int;
    fn ec_encoder_free(encoder: *mut c_void);
    fn ec_pulse_open(server: *const c_char, source: *const c_char, error: *mut c_int) -> *mut c_void;
    fn ec_pulse_ready(stream: *mut c_void, error: *mut c_int) -> c_int;
    fn ec_pulse_read(stream: *mut c_void, data: *mut c_void, bytes: usize, error: *mut c_int) -> c_int;
    fn ec_pulse_wait(stream: *mut c_void, timeout_ms: c_int);
    fn ec_pulse_free(stream: *mut c_void);
    fn pa_strerror(error: c_int) -> *const c_char;
    fn ec_xkb_open(fd: c_int, size: usize) -> *mut c_void;
    fn ec_xkb_key(state: *mut c_void, evdev: u32, down: c_int, mods: *mut u32);
    fn xkb_state_unref(state: *mut c_void);
}

#[derive(Debug)]
pub struct Plane {
    pub fd: OwnedFd,
    pub pitch: u32,
    pub offset: u32,
}

#[derive(Debug)]
pub struct Dmabuf {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    pub planes: Vec<Plane>,
}

impl Dmabuf {
    pub fn allocate(width: u32, height: u32, format: u32) -> Result<Self, String> {
        let device = host_device()?;
        let mut planes = [RawPlane::default(); 4];
        let mut modifier = 0;
        // The shim fills at most four entries and transfers ownership only on success.
        let count = unsafe {
            ec_gbm_alloc(device.as_ptr(), width, height, format, planes.as_mut_ptr(), &mut modifier)
        };
        if count < 0 {
            return Err(format!(
                "GBM on {}: {}",
                device.to_string_lossy(),
                std::io::Error::from_raw_os_error(-count)
            ));
        }
        let planes = planes[..count as usize]
            .iter()
            .map(|p| Plane { fd: unsafe { OwnedFd::from_raw_fd(p.fd) }, pitch: p.pitch, offset: p.offset })
            .collect();
        Ok(Self { format, width, height, modifier, planes })
    }
}

pub struct Encoder {
    native: NonNull<c_void>,
    width: u16,
    height: u16,
}

impl Encoder {
    /// `bitrate_bps` is the constant rate the encoder holds; the rate is fixed for the life of
    /// the encoder, so a change means opening a new one (whose first frame is an IDR).
    pub fn open(width: u16, height: u16, fps: u16, bitrate_bps: u32) -> Result<Self, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) || fps == 0 {
            return Err("VA-API requires nonzero even dimensions and a positive frame rate".into());
        }
        let Ok(bitrate) = c_int::try_from(bitrate_bps) else {
            return Err("VA-API bitrate is out of range".into());
        };
        if bitrate < MIN_BITRATE_BPS {
            return Err("VA-API bitrate is below 100 kbit/s".into());
        }
        let device = host_device()?;
        let mut error = [0; 256];
        let native = unsafe {
            ec_encoder_open(
                device.as_ptr(),
                width.into(),
                height.into(),
                fps.into(),
                bitrate,
                error.as_mut_ptr(),
            )
        };
        let native = NonNull::new(native)
            .ok_or_else(|| format!("VA-API on {}: {}", device.to_string_lossy(), message(&error)))?;
        Ok(Self { native, width, height })
    }

    pub fn dmabuf(&mut self, buf: &Dmabuf, force: bool) -> Result<&[u8], String> {
        if buf.width != u32::from(self.width)
            || buf.height != u32::from(self.height)
            || !(1..=4).contains(&buf.planes.len())
        {
            return Err("DMA-BUF does not match the encoder dimensions or plane count".into());
        }
        let mut planes = [RawPlane::default(); 4];
        for (dst, src) in planes.iter_mut().zip(&buf.planes) {
            *dst = RawPlane { fd: src.fd.as_raw_fd(), pitch: src.pitch, offset: src.offset };
        }
        self.encode(buf.format, &planes[..buf.planes.len()], buf.modifier, &[], 0, false, force)
    }

    pub fn rgb(
        &mut self,
        format: u32,
        bytes: &[u8],
        stride: u32,
        flip: bool,
        force: bool,
    ) -> Result<&[u8], String> {
        if stride < u32::from(self.width) * 4
            || stride > i32::MAX as u32
            || u64::from(stride) * u64::from(self.height) > bytes.len() as u64
        {
            return Err("RGB buffer is smaller than the encoder input".into());
        }
        self.encode(format, &[], 0, bytes, stride as c_int, flip, force)
    }

    #[allow(clippy::too_many_arguments)]
    fn encode(
        &mut self,
        format: u32,
        planes: &[RawPlane],
        modifier: u64,
        pixels: &[u8],
        stride: c_int,
        flip: bool,
        force: bool,
    ) -> Result<&[u8], String> {
        let mut data = ptr::null();
        let mut error = [0; 256];
        let plane_ptr = if planes.is_empty() { ptr::null() } else { planes.as_ptr() };
        // The input is read during the call. The returned packet is owned by the encoder
        // until the next call or drop, so the output slice borrows &mut self.
        let len = unsafe {
            ec_encoder_encode(
                self.native.as_ptr(),
                format,
                plane_ptr,
                planes.len() as c_int,
                modifier,
                pixels.as_ptr(),
                stride,
                c_int::from(flip),
                c_int::from(force),
                &mut data,
                error.as_mut_ptr(),
            )
        };
        if len < 0 {
            return Err(message(&error));
        }
        if len == 0 || data.is_null() {
            return Err("VA-API returned an empty HEVC packet".into());
        }
        Ok(unsafe { std::slice::from_raw_parts(data, len as usize) })
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { ec_encoder_free(self.native.as_ptr()) };
    }
}

fn message(error: &[c_char; 256]) -> String {
    // Every shim error is written into this initially zeroed buffer with snprintf.
    unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy().into_owned()
}

pub struct PulseMonitor(NonNull<c_void>);

impl PulseMonitor {
    /// Records the named source, or `@DEFAULT_MONITOR@` when `source` is None.
    pub fn open(runtime_dir: &std::path::Path, source: Option<&str>) -> Result<Self, String> {
        use std::os::unix::ffi::OsStrExt;
        let mut server = b"unix:".to_vec();
        server.extend(runtime_dir.join("pulse/native").as_os_str().as_bytes());
        let server = CString::new(server).map_err(|err| err.to_string())?;
        let name = source.unwrap_or("@DEFAULT_MONITOR@");
        let source = source.map(CString::new).transpose().map_err(|err| err.to_string())?;
        let mut error = 0;
        let handle = unsafe {
            ec_pulse_open(
                server.as_ptr(),
                source.as_ref().map_or(ptr::null(), |source| source.as_ptr()),
                &mut error,
            )
        };
        NonNull::new(handle).map(Self).ok_or_else(|| format!("open Pulse {name}: {}", pulse_error(error)))
    }

    pub fn ready(&mut self) -> Result<bool, String> {
        let mut error = 0;
        let status = unsafe { ec_pulse_ready(self.0.as_ptr(), &mut error) };
        if status < 0 { Err(format!("Pulse recording: {}", pulse_error(error))) } else { Ok(status > 0) }
    }

    pub fn read(&mut self, samples: &mut [f32]) -> Result<usize, String> {
        let mut error = 0;
        let status = unsafe {
            ec_pulse_read(
                self.0.as_ptr(),
                samples.as_mut_ptr().cast(),
                std::mem::size_of_val(samples),
                &mut error,
            )
        };
        if status < 0 {
            Err(format!("read Pulse monitor: {}", pulse_error(error)))
        } else {
            let bytes = status as usize;
            if !bytes.is_multiple_of(size_of::<f32>()) {
                return Err("Pulse read ended in the middle of a float sample".into());
            }
            Ok(bytes / size_of::<f32>())
        }
    }

    /// Blocks until Pulse delivers audio (or changes state) or `timeout` elapses.
    pub fn wait(&mut self, timeout: std::time::Duration) {
        let ms = c_int::try_from(timeout.as_millis()).unwrap_or(c_int::MAX).max(1);
        unsafe { ec_pulse_wait(self.0.as_ptr(), ms) };
    }
}

impl Drop for PulseMonitor {
    fn drop(&mut self) {
        unsafe { ec_pulse_free(self.0.as_ptr()) };
    }
}

fn pulse_error(error: c_int) -> String {
    unsafe { CStr::from_ptr(pa_strerror(error)) }.to_string_lossy().into_owned()
}

pub struct XkbState(NonNull<c_void>);

impl XkbState {
    pub fn open(fd: BorrowedFd<'_>, size: u32) -> Result<Self, String> {
        let fd = fd.try_clone_to_owned().map_err(|err| err.to_string())?;
        let file = std::fs::File::from(fd);
        if u64::from(size) > file.metadata().map_err(|err| err.to_string())?.len() {
            return Err("Wayland seat keymap is truncated".into());
        }
        let state = unsafe { ec_xkb_open(file.as_raw_fd(), size as usize) };
        NonNull::new(state).map(Self).ok_or_else(|| "could not parse the Wayland seat keymap".into())
    }

    pub fn key(&mut self, evdev: u32, down: bool) -> [u32; 4] {
        let mut mods = [0; 4];
        unsafe { ec_xkb_key(self.0.as_ptr(), evdev, c_int::from(down), mods.as_mut_ptr()) };
        mods
    }
}

impl Drop for XkbState {
    fn drop(&mut self) {
        unsafe { xkb_state_unref(self.0.as_ptr()) };
    }
}

// SAFETY: The FFmpeg/VA-API handles belong to one encoder. Moving that handle
// between threads is supported, and all access to it requires &mut self.
unsafe impl Send for Encoder {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_visible_gpu_needs_no_alias_or_override() {
        let path = "/dev/dri/renderD129";
        assert_eq!(select_device(None, [path.into()].into_iter()).unwrap().as_deref(), Some(path));
        assert_eq!(select_device(None, std::iter::empty()).unwrap(), None);
    }

    #[test]
    fn multi_gpu_default_and_explicit_device_are_distinct() {
        let nodes = ["/dev/dri/renderD128".to_owned(), "/dev/dri/renderD129".to_owned()];
        assert_eq!(select_device(None, nodes.clone().into_iter()).unwrap(), None);
        let explicit = Some(nodes[1].clone());
        assert_eq!(select_device(explicit.clone(), nodes.into_iter()).unwrap(), explicit);
    }

    #[test]
    fn invalid_override_cannot_fall_back_to_the_display() {
        for bad in ["", "/dev/dri/card0", "/dev/dri/renderD", "/dev/dri/renderD129x", "/tmp/renderD129"] {
            let nodes = ["/dev/dri/renderD128".into()].into_iter();
            assert!(select_device(Some(bad.into()), nodes).is_err());
        }
    }
}
