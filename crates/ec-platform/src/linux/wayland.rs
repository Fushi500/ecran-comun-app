//! Shared selection of the same named Wayland output for screencopy and input.
//
// Ported from Sunshine (GPL-3.0-only):
//   repo   https://github.com/SunshineStream/Sunshine
//   path   src/platform/linux/wayland.cpp (monitor_t and registry enumeration)
//   commit 433c876056c36f762428921a8b0a7760afe3911f
// Here wl_output v4 supplies the name directly, and only the selected output
// is handed to a capture or input protocol.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec};
use wayland_client::globals::GlobalList;
use wayland_client::protocol::wl_output;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum};

#[derive(Default)]
pub(super) struct OutputState {
    name: String,
    mode: (i32, i32, i32),
    swap_axes: bool,
}

pub(super) type OutputData = Arc<Mutex<OutputState>>;

#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    pub width: u16,
    pub height: u16,
    pub refresh_hz: u16,
}

pub(super) struct Output {
    pub proxy: wl_output::WlOutput,
    pub geometry: Geometry,
}

impl OutputState {
    fn geometry(&self) -> Option<Geometry> {
        let (mut width, mut height, refresh) = self.mode;
        if self.swap_axes {
            std::mem::swap(&mut width, &mut height);
        }
        Some(Geometry {
            width: u16::try_from(width).ok().filter(|w| *w > 0)?,
            height: u16::try_from(height).ok().filter(|h| *h > 0)?,
            refresh_hz: u16::try_from((refresh.saturating_add(500) / 1000).max(1)).unwrap_or(60),
        })
    }
}

impl<D: Dispatch<wl_output::WlOutput, OutputData>> Dispatch<wl_output::WlOutput, OutputData, D>
    for OutputState
{
    fn event(
        _: &mut D,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        data: &OutputData,
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        let mut state = data.lock().unwrap();
        match event {
            wl_output::Event::Name { name } => state.name = name,
            wl_output::Event::Mode { flags: WEnum::Value(flags), width, height, refresh }
                if flags.contains(wl_output::Mode::Current) =>
            {
                state.mode = (width, height, refresh);
            }
            wl_output::Event::Geometry { transform, .. } => {
                state.swap_axes = matches!(
                    transform,
                    WEnum::Value(
                        wl_output::Transform::_90
                            | wl_output::Transform::_270
                            | wl_output::Transform::Flipped90
                            | wl_output::Transform::Flipped270
                    )
                );
            }
            _ => {}
        }
    }
}

pub(super) fn connect(output: &str) -> Result<Connection, String> {
    if output.starts_with("cua-headless") {
        return Err("cua-headless is reserved and cannot be selected".into());
    }
    session()
}

pub(super) fn session() -> Result<Connection, String> {
    Connection::connect_to_env().map_err(|err| {
        format!("Cannot connect to Wayland ({err}). Open Ecran comun in your Wayland session.")
    })
}

fn enumerate<D>(
    globals: &GlobalList,
    queue: &mut EventQueue<D>,
    state: &mut D,
) -> Result<Vec<(wl_output::WlOutput, OutputData)>, String>
where
    D: Dispatch<wl_output::WlOutput, OutputData> + 'static,
{
    let qh = queue.handle();
    let candidates: Vec<_> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output" && g.version >= 4)
            .map(|g| {
                let data = OutputData::default();
                let proxy =
                    globals.registry().bind::<wl_output::WlOutput, _, _>(g.name, 4, &qh, data.clone());
                (proxy, data)
            })
            .collect()
    });
    queue.roundtrip(state).map_err(|err| format!("enumerate Wayland outputs: {err}"))?;
    Ok(candidates)
}

/// Read the same names and modes the capture and input paths will see, without
/// requesting a frame or binding any input devices.
pub(super) fn list<D>(
    globals: &GlobalList,
    queue: &mut EventQueue<D>,
    state: &mut D,
) -> Result<Vec<(String, Geometry)>, String>
where
    D: Dispatch<wl_output::WlOutput, OutputData> + 'static,
{
    let mut outputs = Vec::new();
    for (proxy, data) in enumerate(globals, queue, state)? {
        let info = data.lock().unwrap();
        if let Some(geometry) = info.geometry() {
            outputs.push((info.name.clone(), geometry));
        }
        proxy.release();
    }
    outputs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(outputs)
}

pub(super) fn select<D>(
    name: &str,
    globals: &GlobalList,
    queue: &mut EventQueue<D>,
    state: &mut D,
) -> Result<Output, String>
where
    D: Dispatch<wl_output::WlOutput, OutputData> + 'static,
{
    let mut selected = None;
    let mut names = Vec::new();
    for (proxy, data) in enumerate(globals, queue, state)? {
        let info = data.lock().unwrap();
        if info.name == name {
            let geometry = info
                .geometry()
                .ok_or_else(|| format!("Wayland output {name} has no supported active mode"))?;
            selected = Some(Output { proxy, geometry });
        } else {
            if !info.name.starts_with("cua-headless") {
                names.push(info.name.clone());
            }
            proxy.release();
        }
    }
    selected.ok_or_else(|| format!("Wayland output {name:?} was not found (available: {})", names.join(", ")))
}

pub(super) fn wait<D>(queue: &mut EventQueue<D>, state: &mut D, timeout: Duration) -> Result<(), String> {
    let pending = queue.dispatch_pending(state).map_err(|err| err.to_string())?;
    let mut interests = PollFlags::IN;
    match queue.flush() {
        Ok(()) => {}
        Err(wayland_client::backend::WaylandError::Io(err))
            if err.kind() == std::io::ErrorKind::WouldBlock =>
        {
            interests |= PollFlags::OUT;
        }
        Err(err) => return Err(err.to_string()),
    }
    if pending > 0 {
        return Ok(());
    }
    let Some(read) = queue.prepare_read() else { return Ok(()) };
    let mut fds = [PollFd::from_borrowed_fd(read.connection_fd(), interests)];
    let timeout = Timespec { tv_sec: timeout.as_secs() as i64, tv_nsec: timeout.subsec_nanos().into() };
    match rustix::event::poll(&mut fds, Some(&timeout)) {
        Ok(0) | Err(rustix::io::Errno::INTR) => return Ok(()),
        Err(err) => return Err(err.to_string()),
        Ok(_) => {}
    }
    if fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
        match read.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(err))
                if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err.to_string()),
        }
        queue.dispatch_pending(state).map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_modes_match_rotated_capture_dimensions_and_skip_inactive_outputs() {
        let mut state = OutputState::default();
        assert!(state.geometry().is_none());
        state.mode = (2560, 1440, 143_950);
        state.swap_axes = true;
        let mode = state.geometry().unwrap();
        assert_eq!((mode.width, mode.height, mode.refresh_hz), (1440, 2560, 144));
        state.mode = (0, 1080, 60_000);
        assert!(state.geometry().is_none());
    }
}
