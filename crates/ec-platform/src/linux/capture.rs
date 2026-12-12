//! Wayland screencopy with a three-buffer pool and a shared-memory fallback.
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   paths  src/platform/linux/wayland.cpp (dmabuf_t and copy_with_damage),
//!          src/platform/linux/wlgrab.cpp (screencopy polling and timeout)
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Here each completed buffer stays read-only while the encoder or its idle
//! repeater holds a reference. One capture request is pending at a time.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ec_linux_media::{ABGR8888, ARGB8888, Dmabuf, XBGR8888, XRGB8888};
use memmap2::{Mmap, MmapOptions};
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_dispatch, delegate_noop,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1};
use wayland_protocols_wlr::screencopy::v1::client::{zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1};

pub use super::wayland::Geometry;
use super::wayland::{self, Output, OutputData, OutputState};

const POOL_SIZE: usize = 3;
const COPY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    width: u32,
    height: u32,
    format: u32,
    stride: u32,
}

impl Layout {
    fn checked(self, geometry: Geometry) -> Result<Self, String> {
        if self.width != u32::from(geometry.width) || self.height != u32::from(geometry.height) {
            return Err(format!(
                "Wayland output mode changed from {}x{} to {}x{}; restart the host",
                geometry.width, geometry.height, self.width, self.height,
            ));
        }
        if !matches!(self.format, XRGB8888 | ARGB8888 | XBGR8888 | ABGR8888) {
            return Err(format!("unsupported capture format {:?}", self.format.to_le_bytes()));
        }
        Ok(self)
    }
}

pub enum Pixels {
    Dmabuf(Dmabuf),
    Shm { data: Mmap, format: u32, stride: u32 },
}

struct Buffer {
    buffer: wl_buffer::WlBuffer,
    layout: Layout,
    pixels: Pixels,
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

pub struct Frame {
    buffer: Arc<Buffer>,
    pub flipped: bool,
}

impl Frame {
    pub fn pixels(&self) -> &Pixels {
        &self.buffer.pixels
    }
}

#[derive(Default)]
struct Events {
    dma_layout: Option<Layout>,
    shm_layout: Option<Layout>,
    offers_complete: bool,
    buffer_created: Option<Result<wl_buffer::WlBuffer, String>>,
    result: Option<Result<bool, String>>,
    flipped: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_dispatch!(Events: [wl_output::WlOutput: OutputData] => OutputState);
delegate_noop!(Events: ignore wl_shm::WlShm);
delegate_noop!(Events: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Events: ignore wl_buffer::WlBuffer);
delegate_noop!(Events: ignore zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1);
delegate_noop!(Events: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()> for Events {
    fn event(
        state: &mut Self,
        params: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_buffer_params_v1::Event;
        match event {
            Event::Created { buffer } => state.buffer_created = Some(Ok(buffer)),
            Event::Failed => state.buffer_created = Some(Err("compositor rejected the GBM DMA-BUF".into())),
            _ => return,
        }
        params.destroy();
    }

    wayland_client::event_created_child!(Events, zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (wl_buffer::WlBuffer, ())
    ]);
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for Events {
    fn event(
        state: &mut Self,
        _: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::{Event, Flags};
        match event {
            Event::Buffer { format, width, height, stride } => {
                let format = match format {
                    WEnum::Value(wl_shm::Format::Xrgb8888) => XRGB8888,
                    WEnum::Value(wl_shm::Format::Argb8888) => ARGB8888,
                    format => format.into(),
                };
                state.shm_layout = Some(Layout { format, width, height, stride });
            }
            Event::LinuxDmabuf { format, width, height } => {
                state.dma_layout = Some(Layout { format, width, height, stride: 0 });
            }
            Event::BufferDone => state.offers_complete = true,
            Event::Flags { flags: WEnum::Value(flags) } => state.flipped = flags.contains(Flags::YInvert),
            Event::Ready { .. } => state.result = Some(Ok(state.flipped)),
            Event::Failed => state.result = Some(Err("Wayland screencopy returned failed".into())),
            _ => {}
        }
    }
}

struct Pending {
    frame: zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    started: Instant,
    with_damage: bool,
    copying: Option<Arc<Buffer>>,
}

pub struct Capture {
    manager: zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    shm: Option<wl_shm::WlShm>,
    output: Output,
    queue: EventQueue<Events>,
    events: Events,
    pending: Option<Pending>,
    pool: Vec<Arc<Buffer>>,
}

/// Available host outputs in the current Wayland session. No screencopy,
/// encoder, audio or input session is started for this query.
pub fn list_outputs() -> Result<Vec<(String, Geometry)>, String> {
    let conn = wayland::session()?;
    let (globals, mut queue) = registry_queue_init(&conn).map_err(|err| err.to_string())?;
    let supported = globals
        .contents()
        .with_list(|list| list.iter().any(|g| g.interface == "zwlr_screencopy_manager_v1" && g.version >= 3));
    if !supported {
        return Err(
            "Screen sharing needs a Wayland compositor with wlr-screencopy v3, such as Hyprland.".into()
        );
    }
    let mut outputs = wayland::list(&globals, &mut queue, &mut Events::default())?;
    let config = super::outputs::Config::from_env("")?;
    outputs.retain(|(name, _)| config.can_offer(name));
    Ok(outputs)
}

impl Capture {
    pub fn open(name: &str) -> Result<Self, String> {
        let conn = wayland::connect(name)?;
        let (globals, mut queue) = registry_queue_init(&conn).map_err(|err| err.to_string())?;
        let mut events = Events::default();
        let output = wayland::select(name, &globals, &mut queue, &mut events)?;
        let qh = queue.handle();
        let manager = globals.bind(&qh, 3..=3, ()).map_err(|err| format!("wlr-screencopy v3: {err}"))?;
        let dmabuf = globals.bind(&qh, 3..=3, ()).ok();
        let shm = globals.bind(&qh, 1..=1, ()).ok();
        if dmabuf.is_none() {
            tracing::warn!("Wayland linux-dmabuf v3 unavailable; using shared memory");
        }
        Ok(Self { manager, dmabuf, shm, output, queue, events, pending: None, pool: Vec::new() })
    }

    pub fn geometry(&self) -> Geometry {
        self.output.geometry
    }

    /// Opens the capture of `name`, retrying until `wait` has passed: a Hyprland output that
    /// was just made shows up as a Wayland global a moment later.
    pub fn open_waiting(name: &str, wait: Duration) -> Result<Self, String> {
        let deadline = Instant::now() + wait;
        loop {
            match Self::open(name) {
                Err(err) if Instant::now() < deadline => {
                    tracing::debug!(%err, output = name, "Wayland output not ready; retrying");
                    std::thread::sleep(Duration::from_millis(50));
                }
                result => return result,
            }
        }
    }

    /// Start the next frame, if there is no outstanding request. Use a full
    /// copy to prime the stream, then wait for damage on subsequent requests.
    pub fn request(&mut self, with_damage: bool) -> Result<(), String> {
        if self.pending.is_none() {
            self.events = Events::default();
            let frame = self.manager.capture_output(1, &self.output.proxy, &self.queue.handle(), ());
            self.pending = Some(Pending { frame, started: Instant::now(), with_damage, copying: None });
            self.queue.flush().map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    /// Drop the outstanding request, if any, so nothing is asked of the compositor (a paused
    /// host). The next `request` starts a fresh frame.
    pub fn cancel(&mut self) -> Result<(), String> {
        if let Some(pending) = self.pending.take() {
            pending.frame.destroy();
            self.queue.flush().map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    /// Wait up to one tick for events. An idle output can hold a damage
    /// request indefinitely, allowing the host to re-encode its kept frame.
    pub fn poll(&mut self, timeout: Duration) -> Result<Option<Frame>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            wayland::wait(&mut self.queue, &mut self.events, remaining)
                .map_err(|err| format!("Wayland screencopy: {err}"))?;
            let Some(pending) = self.pending.as_ref() else { return Ok(None) };
            if let Some(result) = self.events.result.take() {
                let pending = self.pending.take().unwrap();
                pending.frame.destroy();
                if matches!(pending.copying.as_deref().map(|buffer| &buffer.pixels), Some(Pixels::Dmabuf(_)))
                {
                    match &result {
                        Err(err) => {
                            self.use_shm(err)?;
                            return Ok(None);
                        }
                        Ok(true) => {
                            self.use_shm("compositor returned a vertically flipped DMA-BUF")?;
                            return Ok(None);
                        }
                        Ok(false) => {}
                    }
                }
                return result.and_then(|flipped| {
                    pending
                        .copying
                        .map(|buffer| Some(Frame { buffer, flipped }))
                        .ok_or_else(|| "screencopy completed without a buffer".into())
                });
            }
            if pending.started.elapsed() >= COPY_TIMEOUT
                && (!pending.with_damage || pending.copying.is_none())
            {
                return Err("timed out waiting for Wayland screencopy".into());
            }
            if self.events.offers_complete && pending.copying.is_none() {
                let buffer = self.buffer()?;
                let pending = self.pending.as_mut().unwrap();
                if pending.with_damage {
                    pending.frame.copy_with_damage(&buffer.buffer);
                } else {
                    pending.frame.copy(&buffer.buffer);
                }
                pending.copying = Some(buffer);
                self.queue.flush().map_err(|err| err.to_string())?;
                // Continue waiting in this same `poll` call for the compositor's `ready` event
                // instead of forcing an extra outer loop round-trip.
                if Instant::now() < deadline {
                    continue;
                }
            }
            return Ok(None);
        }
    }

    pub fn use_shm(&mut self, reason: &str) -> Result<(), String> {
        if self.dmabuf.is_none() || self.shm.is_none() {
            return Err(reason.to_owned());
        }
        if let Some(pending) = self.pending.take() {
            pending.frame.destroy();
        }
        tracing::warn!(%reason, "Wayland DMA-BUF unavailable; using shared memory");
        self.dmabuf.take().unwrap().destroy();
        self.pool.clear();
        Ok(())
    }

    fn buffer(&mut self) -> Result<Arc<Buffer>, String> {
        if self.dmabuf.is_some() {
            let dma = self
                .events
                .dma_layout
                .ok_or_else(|| "compositor offered no DMA-BUF layout".to_owned())
                .and_then(|layout| layout.checked(self.output.geometry));
            match dma.and_then(|layout| self.get_buffer(layout, true)) {
                Ok(buffer) => return Ok(buffer),
                Err(err) if self.shm.is_some() => {
                    tracing::warn!(%err, "Wayland DMA-BUF allocation failed; using shared memory");
                    self.dmabuf.take().unwrap().destroy();
                    self.pool.clear();
                }
                Err(err) => return Err(err),
            }
        }
        let layout = self
            .events
            .shm_layout
            .ok_or("compositor offered no shared-memory layout")?
            .checked(self.output.geometry)?;
        self.get_buffer(layout, false)
    }

    fn get_buffer(&mut self, layout: Layout, dma: bool) -> Result<Arc<Buffer>, String> {
        if let Some(buffer) = self.pool.iter().find(|b| b.layout == layout && Arc::strong_count(b) == 1) {
            return Ok(buffer.clone());
        }
        if self.pool.len() >= POOL_SIZE {
            // Keep any buffers the encoder or pending copy may still reference.
            self.pool.retain(|b| Arc::strong_count(b) > 1);
            if self.pool.len() >= POOL_SIZE {
                return Err("Wayland capture buffer pool exhausted".into());
            }
        }
        let buffer = Arc::new(if dma { self.new_dmabuf(layout)? } else { self.new_shm(layout)? });
        self.pool.push(buffer.clone());
        Ok(buffer)
    }

    fn new_dmabuf(&mut self, layout: Layout) -> Result<Buffer, String> {
        use std::os::fd::AsFd;
        let dma = Dmabuf::allocate(layout.width, layout.height, layout.format)?;
        let params = self.dmabuf.as_ref().unwrap().create_params(&self.queue.handle(), ());
        for (index, plane) in dma.planes.iter().enumerate() {
            params.add(
                plane.fd.as_fd(),
                index as u32,
                plane.offset,
                plane.pitch,
                (dma.modifier >> 32) as u32,
                dma.modifier as u32,
            );
        }
        params.create(
            layout.width as i32,
            layout.height as i32,
            layout.format,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        self.queue.roundtrip(&mut self.events).map_err(|err| err.to_string())?;
        let buffer = self.events.buffer_created.take().ok_or("no Wayland DMA-BUF allocation response")??;
        Ok(Buffer { buffer, layout, pixels: Pixels::Dmabuf(dma) })
    }

    #[allow(unsafe_code)]
    fn new_shm(&self, layout: Layout) -> Result<Buffer, String> {
        use std::os::fd::AsFd;
        let shm = self.shm.as_ref().ok_or("Wayland wl_shm unavailable")?;
        let size = i32::try_from(u64::from(layout.stride) * u64::from(layout.height))
            .map_err(|_| "Wayland shared-memory buffer exceeds the pool size limit")?;
        if layout.stride < layout.width * 4 {
            return Err("Wayland shared-memory stride is smaller than an RGB row".into());
        }
        let fd = memfd_create("ecran-comun-capture", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)
            .and_then(|fd| {
                ftruncate(&fd, size as u64)?;
                fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW)?;
                Ok(fd)
            })
            .map_err(|err| format!("allocate screen shared memory: {err}"))?;
        // The sealed file cannot shrink. Only Wayland writes it, during an exclusive
        // capture request. Reads start after ready and the pool waits for all readers.
        let data =
            unsafe { MmapOptions::new().len(size as usize).map(&fd) }.map_err(|err| err.to_string())?;
        let qh = self.queue.handle();
        let pool = shm.create_pool(fd.as_fd(), size, &qh, ());
        let format = match layout.format {
            XRGB8888 => wl_shm::Format::Xrgb8888,
            ARGB8888 => wl_shm::Format::Argb8888,
            XBGR8888 => wl_shm::Format::Xbgr8888,
            ABGR8888 => wl_shm::Format::Abgr8888,
            _ => return Err("unsupported shared-memory pixel format".into()),
        };
        let buffer = pool.create_buffer(
            0,
            layout.width as i32,
            layout.height as i32,
            layout.stride as i32,
            format,
            &qh,
            (),
        );
        pool.destroy();
        Ok(Buffer {
            buffer,
            layout,
            pixels: Pixels::Shm { data, format: layout.format, stride: layout.stride },
        })
    }
}

impl Drop for Capture {
    /// Hands everything back to the compositor and waits until it has seen it, so the output
    /// can be removed right after (Hyprland has crashed on output teardown during a copy).
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.frame.destroy();
        }
        self.pool.clear();
        if let Some(dmabuf) = self.dmabuf.take() {
            dmabuf.destroy();
        }
        self.manager.destroy();
        self.output.proxy.release();
        if let Err(error) = self.queue.roundtrip(&mut self.events) {
            tracing::warn!(%error, "Wayland screencopy teardown roundtrip failed");
        }
    }
}
