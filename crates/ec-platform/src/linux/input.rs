//! An ordered, asynchronous input worker for one Wayland seat and output.

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ec_linux_media::XkbState;
use ec_proto::input::{Input, InputEvent, KeyAction, MouseButton, WHEEL_DELTA};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_dispatch, delegate_noop,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use super::keymap::evdev;
use super::outputs::{Ipc, Monitor, SocketIpc, lua_quote, parse_monitors, valid_output_name};
use super::wayland::{self, OutputData, OutputState};
use crate::inject::{Point, Rect, land_move};

/// How long a new extender output may take to show up as a Wayland global.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the caller waits for the input thread to answer an attach or detach.
const ACK_TIMEOUT: Duration = Duration::from_secs(5);

mod keyboard_protocol {
    use wayland_client;
    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("src/linux/virtual-keyboard-unstable-v1.xml");
    }
    use self::__interfaces::*;
    use wayland_client::protocol::*;
    wayland_scanner::generate_client_code!("src/linux/virtual-keyboard-unstable-v1.xml");
}
use keyboard_protocol::{zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1};

static KEYBOARD_ACTIVE: AtomicBool = AtomicBool::new(false);

struct KeyboardLease;
impl Drop for KeyboardLease {
    fn drop(&mut self) {
        KEYBOARD_ACTIVE.store(false, Ordering::Release);
    }
}

enum Msg {
    Event(Box<InputEvent>),
    /// A display's output exists now: bind a pointer to it and let the cursor reach it.
    Attach {
        display_id: u8,
        name: String,
        rect: Rect,
        ack: mpsc::SyncSender<Result<(), String>>,
    },
    /// The display is going away: release what the pointer holds, then drop it.
    Detach {
        display_id: u8,
        ack: mpsc::SyncSender<()>,
    },
}

/// The served output's rectangle in the compositor's layout, when Hyprland says.
fn served_rect(output: &str) -> Option<Rect> {
    let ipc = SocketIpc::discover(Duration::from_secs(1))?;
    let monitors = parse_monitors(&ipc.request("j/monitors").ok()?).ok()?;
    monitors.iter().find(|m| m.name == output).map(Monitor::rect)
}

pub struct InputWorker {
    events: Option<mpsc::Sender<Msg>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl InputWorker {
    pub fn start(output: String) -> Result<Self, String> {
        KEYBOARD_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .map_err(|_| "the process already has a Wayland virtual keyboard")?;
        let lease = KeyboardLease;
        let (events, rx) = mpsc::channel::<Msg>();
        let (startup, ready) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("ec-wayland-input".into())
            .spawn(move || {
                let _lease = lease;
                match WaylandSink::open(&output) {
                    Ok((sink, width, height)) => {
                        if startup.send(Ok(())).is_ok() {
                            let rect = served_rect(&output).unwrap_or(Rect {
                                x: 0.0,
                                y: 0.0,
                                w: f64::from(width),
                                h: f64::from(height),
                            });
                            let mut input = Injector::new(sink, rect);
                            loop {
                                match rx.recv_timeout(Duration::from_secs(5)) {
                                    Ok(first) => {
                                        let mut apply = |msg: Msg| match msg {
                                            Msg::Event(event) => input.inject(event.display_id, &event.input),
                                            Msg::Attach { display_id, name, rect, ack } => {
                                                input.attach_acked(display_id, &name, rect, &ack);
                                            }
                                            Msg::Detach { display_id, ack } => {
                                                input.detach(display_id);
                                                let _ = ack.send(());
                                            }
                                        };
                                        apply(first);
                                        // Batch-drain queued input bursts into one Wayland flush.
                                        while let Ok(next) = rx.try_recv() {
                                            apply(next);
                                        }
                                    }
                                    // Periodically drain incoming Wayland events and detect
                                    // compositor disconnects even while idle.
                                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                }
                                if let Err(error) = input.sink.flush() {
                                    tracing::warn!(%error, "Wayland input stopped");
                                    break;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let _ = startup.send(Err(error));
                    }
                }
            })
            .map_err(|err| format!("start Wayland input worker: {err}"))?;
        ready
            .recv_timeout(Duration::from_secs(3))
            .map_err(|err| format!("Wayland input worker startup: {err}"))??;
        Ok(Self { events: Some(events), thread: Some(thread) })
    }

    pub fn inject(&self, event: &InputEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(Msg::Event(Box::new(event.clone())));
        }
    }

    /// Makes display `display_id` (the output `name`, at `rect` in the compositor's layout)
    /// reachable: absolute positions for it land on that output and relative moves can cross
    /// onto it. Returns when the input thread has bound the output.
    pub fn attach(&self, display_id: u8, name: &str, rect: Rect) -> Result<(), String> {
        let (ack, done) = mpsc::sync_channel(1);
        self.send(Msg::Attach { display_id, name: name.to_owned(), rect, ack })?;
        match done.recv_timeout(ACK_TIMEOUT) {
            Ok(result) => result,
            Err(error) => {
                // The input thread may still bind the output after this gives up, and the
                // caller removes the output next. The queue is in order, so this detach runs
                // after that attach and the pointer is gone before the output is.
                drop(done);
                self.detach(display_id);
                Err(format!("Wayland input attach of {name}: {error}"))
            }
        }
    }

    /// Takes display `display_id` out again: what it holds is released, the cursor goes back
    /// to the served output if it was there, and the output's proxies are destroyed. Returns
    /// when the input thread has done it (and the compositor has seen it), so the output can
    /// be removed afterwards.
    pub fn detach(&self, display_id: u8) {
        let (ack, done) = mpsc::sync_channel(1);
        if self.send(Msg::Detach { display_id, ack }).is_ok()
            && let Err(error) = done.recv_timeout(ACK_TIMEOUT)
        {
            tracing::warn!(%error, display_id, "Wayland input detach was not acknowledged");
        }
    }

    fn send(&self, message: Msg) -> Result<(), String> {
        self.events
            .as_ref()
            .ok_or("the Wayland input worker has stopped")?
            .send(message)
            .map_err(|_| "the Wayland input worker has stopped".to_owned())
    }
}

impl Drop for InputWorker {
    fn drop(&mut self) {
        // Close the queue and wait for the held-key and button releases to be sent.
        drop(self.events.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, PartialEq)]
enum Event {
    Key(u32, bool),
    /// A button code, pressed or released, on the pointer of display `.2` (the display the
    /// pointer was on when the button went down).
    Button(u32, bool, u8),
    /// A position on display `.0`, in that display's own pixels: x, y, then the extent they are in.
    Absolute(u8, u32, u32, u32, u32),
    Scroll {
        horizontal: bool,
        notches: i32,
    },
}

trait Sink {
    fn allow_key_down(&mut self) -> bool {
        true
    }

    /// Makes display `display`, the output `output`, a place pointer events can go to.
    fn attach(&mut self, _display: u8, _output: &str) -> Result<(), String> {
        Ok(())
    }

    /// Destroys everything made for display `display`.
    fn detach(&mut self, _display: u8) {}

    fn send(&mut self, event: Event);
}

/// Turns input events into [`Event`]s. The pointer lives in the union of the displays it can
/// reach (the served display 0 and the attached extender displays, all in the compositor's
/// layout coordinates): relative moves cross between displays that touch and clamp at the
/// edge of that union, and nothing else of the compositor's layout is ever reachable.
struct Injector<S: Sink> {
    sink: S,
    keys: Vec<u32>,
    /// Held buttons with the display whose pointer pressed them: the release goes to that
    /// pointer, wherever the cursor has gone since.
    buttons: Vec<(u32, u8)>,
    /// The reachable displays by protocol id; display 0 first, always present.
    displays: Vec<(u8, Rect)>,
    cursor: Point,
    cursor_display: u8,
    scroll: [i32; 2],
    warned_text: bool,
}

impl<S: Sink> Injector<S> {
    fn new(sink: S, main: Rect) -> Self {
        Self {
            sink,
            keys: Vec::new(),
            buttons: Vec::new(),
            displays: vec![(0, main)],
            cursor: Point { x: main.x + (main.w / 2.0).floor(), y: main.y + (main.h / 2.0).floor() },
            cursor_display: 0,
            scroll: [0; 2],
            warned_text: false,
        }
    }

    fn rect_of(&self, display: u8) -> Option<Rect> {
        self.displays.iter().find(|(id, _)| *id == display).map(|(_, rect)| *rect)
    }

    /// The pointer event for global point `at`, which is on display `display`.
    fn absolute(&mut self, display: u8, rect: Rect, at: Point) -> Event {
        self.cursor = at;
        self.cursor_display = display;
        Event::Absolute(display, (at.x - rect.x) as u32, (at.y - rect.y) as u32, rect.w as u32, rect.h as u32)
    }

    /// Display `display` is reachable from now on.
    fn attach(&mut self, display: u8, output: &str, rect: Rect) -> Result<(), String> {
        self.sink.attach(display, output)?;
        self.displays.retain(|(id, _)| *id != display);
        self.displays.push((display, rect));
        Ok(())
    }

    /// Runs [`Self::attach`] and answers on `ack`. When the answer cannot be delivered (the
    /// caller gave up waiting), the display is detached again: nobody will use it.
    fn attach_acked(
        &mut self,
        display: u8,
        output: &str,
        rect: Rect,
        ack: &mpsc::SyncSender<Result<(), String>>,
    ) {
        let result = self.attach(display, output, rect);
        let attached = result.is_ok();
        if ack.send(result).is_err() && attached {
            self.detach(display);
        }
    }

    /// Display `display` is gone: its pointer lets go of every button it holds (wherever the
    /// cursor is), a cursor that was on it goes back to the middle of the served display, then
    /// its pointer is destroyed.
    fn detach(&mut self, display: u8) {
        if display == 0 {
            return;
        }
        let mut released = Vec::new();
        self.buttons.retain(|&(code, owner)| {
            let own = owner == display;
            if own {
                released.push(code);
            }
            !own
        });
        for code in released.into_iter().rev() {
            self.sink.send(Event::Button(code, false, display));
        }
        if self.cursor_display == display
            && let Some(main) = self.rect_of(0)
        {
            let middle = Point { x: main.x + (main.w / 2.0).floor(), y: main.y + (main.h / 2.0).floor() };
            let event = self.absolute(0, main, middle);
            self.sink.send(event);
        }
        self.displays.retain(|(id, _)| *id != display);
        self.sink.detach(display);
    }

    /// `display` is the display the client sent the event for. Releases always pass (also
    /// for a display that is gone); positions for a display that is not attached are dropped.
    fn inject(&mut self, display: u8, input: &Input) {
        let event = match *input {
            Input::Key { key_code, action, .. } => {
                let Some(code) = evdev(key_code) else { return };
                let down = action == KeyAction::Down;
                if down && (self.keys.contains(&code) || !self.sink.allow_key_down()) {
                    return;
                }
                if !set_held(&mut self.keys, code, down) {
                    return;
                }
                Event::Key(code, down)
            }
            Input::MouseButton { button, pressed } => {
                let code = match button {
                    MouseButton::Left => 0x110,   // BTN_LEFT
                    MouseButton::Right => 0x111,  // BTN_RIGHT
                    MouseButton::Middle => 0x112, // BTN_MIDDLE
                    MouseButton::X1 => 0x113,     // BTN_SIDE
                    MouseButton::X2 => 0x114,     // BTN_EXTRA
                };
                let held = self.buttons.iter().position(|&(held, _)| held == code);
                let owner = match (held, pressed) {
                    (None, true) => {
                        self.buttons.push((code, self.cursor_display));
                        self.cursor_display
                    }
                    (Some(index), false) => self.buttons.remove(index).1,
                    _ => return,
                };
                Event::Button(code, pressed, owner)
            }
            Input::MouseMove { dx, dy } => {
                let here = self.cursor;
                let target = Point { x: here.x + f64::from(dx), y: here.y + f64::from(dy) };
                let rects: Vec<Rect> = self.displays.iter().map(|(_, rect)| *rect).collect();
                let landed = land_move(&rects, here, target, self.displays[0].1);
                let (id, rect) = self
                    .displays
                    .iter()
                    .copied()
                    .find(|(_, rect)| rect.contains(landed))
                    .unwrap_or(self.displays[0]);
                self.absolute(id, rect, landed)
            }
            Input::MousePosition { x, y, ref_width, ref_height } if ref_width > 0 && ref_height > 0 => {
                let Some(rect) = self.rect_of(display) else { return };
                let local = (
                    u32::from(x.min(ref_width - 1)) * rect.w as u32 / u32::from(ref_width),
                    u32::from(y.min(ref_height - 1)) * rect.h as u32 / u32::from(ref_height),
                );
                let at = Point { x: rect.x + f64::from(local.0), y: rect.y + f64::from(local.1) };
                self.absolute(display, rect, at)
            }
            Input::Scroll { amount, horizontal } => {
                let carry = &mut self.scroll[usize::from(horizontal)];
                *carry += i32::from(amount);
                let steps = *carry / i32::from(WHEEL_DELTA);
                *carry %= i32::from(WHEEL_DELTA);
                if steps == 0 {
                    return;
                }
                Event::Scroll { horizontal, notches: if horizontal { steps } else { -steps } }
            }
            Input::Text(_) => {
                if !self.warned_text {
                    tracing::warn!("Wayland virtual keyboard skips UTF-8 text events");
                    self.warned_text = true;
                }
                return;
            }
            _ => return,
        };
        self.sink.send(event);
    }
}

fn set_held(held: &mut Vec<u32>, code: u32, down: bool) -> bool {
    match (held.iter().position(|held| *held == code), down) {
        (None, true) => held.push(code),
        (Some(index), false) => {
            held.remove(index);
        }
        _ => return false,
    }
    true
}

impl<S: Sink> Drop for Injector<S> {
    fn drop(&mut self) {
        for code in self.keys.drain(..).rev() {
            self.sink.send(Event::Key(code, false));
        }
        for (code, owner) in self.buttons.drain(..).rev() {
            self.sink.send(Event::Button(code, false, owner));
        }
    }
}

#[derive(Default)]
struct Events {
    seat_keyboard: bool,
    keymap: Option<(OwnedFd, u32)>,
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

impl Dispatch<wl_seat::WlSeat, ()> for Events {
    fn event(
        events: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            events.seat_keyboard = caps.contains(wl_seat::Capability::Keyboard);
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Events {
    fn event(
        events: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = event
        {
            events.keymap = Some((fd, size));
        }
    }
}

delegate_dispatch!(Events: [wl_output::WlOutput: OutputData] => OutputState);
delegate_noop!(Events: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Events: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
delegate_noop!(Events: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(Events: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);

/// A virtual pointer bound to one output, with the proxy of that output it is bound to.
struct DisplayPointer {
    display: u8,
    pointer: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    output: wl_output::WlOutput,
}

impl DisplayPointer {
    fn destroy(self) {
        self.pointer.destroy();
        self.output.release();
    }
}

struct WaylandSink {
    globals: GlobalList,
    queue: EventQueue<Events>,
    events: Events,
    seat: wl_seat::WlSeat,
    pointer_manager: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    keyboard: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    /// One per reachable display; the served display's first.
    pointers: Vec<DisplayPointer>,
    /// The display whose pointer made the last absolute move; buttons and wheel go there.
    active: u8,
    xkb: XkbState,
    focus: OutputFocus,
    mods: [u32; 4],
    start: Instant,
}

impl WaylandSink {
    fn open(name: &str) -> Result<(Self, u16, u16), String> {
        let conn = wayland::connect(name)?;
        let (globals, mut queue) = registry_queue_init(&conn).map_err(|err| err.to_string())?;
        let qh = queue.handle();
        let mut events = Events::default();
        let seat = globals
            .bind::<wl_seat::WlSeat, _, _>(&qh, 4..=7, ())
            .map_err(|err| format!("Wayland seat: {err}"))?;
        let output = wayland::select(name, &globals, &mut queue, &mut events)?;
        let keyboard_manager = globals
            .bind::<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, _, _>(&qh, 1..=1, ())
            .map_err(|err| format!("Wayland virtual keyboard: {err}"))?;
        let pointer_manager = globals
            .bind::<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, _, _>(&qh, 2..=2, ())
            .map_err(|err| format!("Wayland output-bound virtual pointer: {err}"))?;
        if !events.seat_keyboard {
            return Err("Wayland seat has no keyboard from which to copy its layout".into());
        }
        let physical = seat.get_keyboard(&qh, ());
        queue.roundtrip(&mut events).map_err(|err| format!("read Wayland seat keymap: {err}"))?;
        let (fd, size) = events.keymap.take().ok_or("Wayland seat did not send an XKB keymap")?;
        let xkb = XkbState::open(fd.as_fd(), size)?;
        physical.release();

        let keyboard = keyboard_manager.create_virtual_keyboard(&seat, &qh, ());
        keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, fd.as_fd(), size);
        let pointer =
            pointer_manager.create_virtual_pointer_with_output(Some(&seat), Some(&output.proxy), &qh, ());
        queue.roundtrip(&mut events).map_err(|err| format!("create Wayland input devices: {err}"))?;
        let (width, height) = (output.geometry.width, output.geometry.height);
        let sink = Self {
            globals,
            queue,
            events,
            seat,
            pointer_manager,
            keyboard,
            pointers: vec![DisplayPointer { display: 0, pointer, output: output.proxy }],
            active: 0,
            xkb,
            focus: OutputFocus::new(name),
            mods: [0; 4],
            start: Instant::now(),
        };
        Ok((sink, width, height))
    }

    fn flush(&mut self) -> Result<(), String> {
        wayland::wait(&mut self.queue, &mut self.events, Duration::ZERO)
    }
}

impl Sink for WaylandSink {
    fn allow_key_down(&mut self) -> bool {
        self.focus.ensure()
    }

    /// The output of a new extender is a Wayland global that may show up a moment after
    /// Hyprland made it: look for it until `ATTACH_TIMEOUT`.
    fn attach(&mut self, display: u8, name: &str) -> Result<(), String> {
        let deadline = Instant::now() + ATTACH_TIMEOUT;
        let output = loop {
            match wayland::select(name, &self.globals, &mut self.queue, &mut self.events) {
                Ok(output) => break output,
                Err(err) if Instant::now() >= deadline => return Err(err),
                Err(_) => std::thread::sleep(Duration::from_millis(30)),
            }
        };
        let qh = self.queue.handle();
        let pointer = self.pointer_manager.create_virtual_pointer_with_output(
            Some(&self.seat),
            Some(&output.proxy),
            &qh,
            (),
        );
        self.queue
            .roundtrip(&mut self.events)
            .map_err(|err| format!("create the pointer for {name}: {err}"))?;
        if let Some(old) = self.pointers.iter().position(|p| p.display == display) {
            self.pointers.remove(old).destroy();
        }
        self.pointers.push(DisplayPointer { display, pointer, output: output.proxy });
        self.focus.extenders.retain(|(id, _)| *id != display);
        self.focus.extenders.push((display, name.to_owned()));
        Ok(())
    }

    fn detach(&mut self, id: u8) {
        self.focus.extenders.retain(|(display, _)| *display != id);
        if let Some(index) = self.pointers.iter().position(|p| p.display == id) {
            self.pointers.remove(index).destroy();
        }
        if self.active == id {
            self.active = 0;
        }
        // The compositor has seen the destroyed pointer and the released output on return.
        if let Err(error) = self.queue.roundtrip(&mut self.events) {
            tracing::warn!(%error, id, "Wayland input detach roundtrip failed");
        }
    }

    fn send(&mut self, event: Event) {
        let time = self.start.elapsed().as_millis() as u32;
        if let Event::Key(code, down) = event {
            self.keyboard.key(time, code, u32::from(down));
            let mods = self.xkb.key(code, down);
            if mods != self.mods {
                let [depressed, latched, locked, group] = mods;
                self.keyboard.modifiers(depressed, latched, locked, group);
                self.mods = mods;
            }
            return;
        }
        if let Event::Absolute(display, ..) = event {
            self.active = display;
        }
        // A button goes to the pointer that pressed it; everything else to the active one.
        let display = match event {
            Event::Button(.., owner) => owner,
            _ => self.active,
        };
        let Some(pointer) = self.pointers.iter().find(|p| p.display == display).map(|p| &p.pointer) else {
            return;
        };
        match event {
            Event::Key(..) => return,
            Event::Button(code, down, _) => {
                let state =
                    if down { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released };
                pointer.button(time, code, state);
            }
            Event::Absolute(_, x, y, width, height) => pointer.motion_absolute(time, x, y, width, height),
            Event::Scroll { horizontal, notches } => {
                let axis = if horizontal {
                    wl_pointer::Axis::HorizontalScroll
                } else {
                    wl_pointer::Axis::VerticalScroll
                };
                // Hyprland attaches the source to the axis most recently named.
                pointer.axis_discrete(time, axis, f64::from(notches) * 15.0, notches);
                pointer.axis_source(wl_pointer::AxisSource::Wheel);
            }
        }
        pointer.frame();
    }
}

/// Keeps keyboard focus on the outputs the host serves: the served output and the live
/// extender outputs. Focus anywhere else (another program's output) is moved back to the
/// served output before a key goes down.
struct OutputFocus {
    ipc: Option<Box<dyn Ipc>>,
    served: String,
    /// The live extender outputs by display id.
    extenders: Vec<(u8, String)>,
    warned: bool,
}

impl OutputFocus {
    fn new(output: &str) -> Self {
        let ipc = SocketIpc::discover(Duration::from_millis(50)).map(|ipc| Box::new(ipc) as Box<dyn Ipc>);
        Self { ipc, served: output.into(), extenders: Vec::new(), warned: false }
    }

    fn allowed(&self, focused: &str) -> bool {
        focused == self.served || self.extenders.iter().any(|(_, name)| name == focused)
    }

    /// Checked on every key-down: a cached answer could let a key land on another output
    /// when focus moves between two presses.
    fn ensure(&mut self) -> bool {
        let result = match &self.ipc {
            Some(ipc) => self.focus(ipc.as_ref()),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "no Hyprland session socket")),
        };
        match result {
            Ok(()) => true,
            Err(error) => {
                let unavailable =
                    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused);
                if !self.warned {
                    tracing::warn!(%error, %unavailable, output = %self.served, "could not check Hyprland keyboard focus");
                    self.warned = true;
                }
                unavailable
            }
        }
    }

    fn focus(&self, ipc: &dyn Ipc) -> io::Result<()> {
        if focused_monitor(ipc)?.is_some_and(|focused| self.allowed(&focused)) {
            return Ok(());
        }
        if !valid_output_name(&self.served) {
            return Err(io::Error::other(format!("{} is not a usable output name", self.served)));
        }
        let request =
            format!(r#"/eval hl.dispatch(hl.dsp.focus({{ monitor = "{}" }}))"#, lua_quote(&self.served));
        let response = ipc.request(&request)?;
        if response.trim() != "ok" {
            return Err(io::Error::other(response));
        }
        if focused_monitor(ipc)?.as_deref() != Some(self.served.as_str()) {
            return Err(io::Error::other("Hyprland did not focus the served output"));
        }
        Ok(())
    }
}

/// The output that has keyboard focus.
fn focused_monitor(ipc: &dyn Ipc) -> io::Result<Option<String>> {
    let monitors = parse_monitors(&ipc.request("j/monitors")?).map_err(io::Error::other)?;
    Ok(monitors.into_iter().find(|m| m.focused).map(|m| m.name))
}

impl Drop for WaylandSink {
    fn drop(&mut self) {
        self.keyboard.destroy();
        for pointer in self.pointers.drain(..) {
            pointer.destroy();
        }
        let _ = self.queue.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};

    impl Sink for &RefCell<Vec<Event>> {
        fn send(&mut self, event: Event) {
            self.borrow_mut().push(event);
        }
    }

    fn key(key_code: u16, action: KeyAction) -> Input {
        Input::Key { key_code, action, modifiers: 0 }
    }

    fn rect(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x: f64::from(x), y: f64::from(y), w: f64::from(w), h: f64::from(h) }
    }

    fn main_rect() -> Rect {
        rect(0, 0, 1920, 1080)
    }

    #[test]
    fn ordered_input_releases_only_held_keys_and_buttons_on_drop() {
        let events = RefCell::new(Vec::new());
        {
            let mut input = Injector::new(&events, main_rect());
            input.inject(0, &key(0xA0, KeyAction::Down));
            input.inject(0, &key(0x41, KeyAction::Down));
            input.inject(0, &key(0x41, KeyAction::Down));
            input.inject(0, &Input::MouseButton { button: MouseButton::Right, pressed: true });
            input.inject(0, &key(0x41, KeyAction::Up));
        }
        assert_eq!(
            *events.borrow(),
            [
                Event::Key(42, true),
                Event::Key(30, true),
                Event::Button(0x111, true, 0),
                Event::Key(30, false),
                Event::Key(42, false),
                Event::Button(0x111, false, 0),
            ]
        );
    }

    #[test]
    fn absolute_extent_and_wheel_direction_follow_wayland_conventions() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, main_rect());
        input.inject(0, &Input::MousePosition { x: 959, y: 540, ref_width: 1920, ref_height: 1080 });
        input.inject(0, &Input::Scroll { amount: 90, horizontal: false });
        input.inject(0, &Input::Scroll { amount: 30, horizontal: false });
        input.inject(0, &Input::Scroll { amount: 120, horizontal: true });
        assert_eq!(
            *events.borrow(),
            [
                Event::Absolute(0, 959, 540, 1920, 1080),
                Event::Scroll { horizontal: false, notches: -1 },
                Event::Scroll { horizontal: true, notches: 1 },
            ]
        );
    }

    #[test]
    fn relative_motion_starts_at_the_center_and_stays_inside_the_output() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, main_rect());
        input.inject(0, &Input::MouseMove { dx: 10, dy: -10 });
        input.inject(0, &Input::MousePosition { x: 100, y: 50, ref_width: 960, ref_height: 540 });
        input.inject(0, &Input::MouseMove { dx: -3000, dy: 3000 });
        input.inject(0, &Input::MouseMove { dx: 7, dy: -8 });
        assert_eq!(
            *events.borrow(),
            [
                Event::Absolute(0, 970, 530, 1920, 1080),
                Event::Absolute(0, 200, 100, 1920, 1080),
                Event::Absolute(0, 0, 1079, 1920, 1080),
                Event::Absolute(0, 7, 1071, 1920, 1080),
            ]
        );
    }

    /// The served output sits at x=4480 in the compositor's layout, its neighbours (another
    /// program's output on its left, which is never attached) are not reachable.
    fn desk() -> Rect {
        rect(4480, 0, 2560, 1440)
    }

    #[test]
    fn absolute_positions_land_on_the_display_they_are_for() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, desk());
        input.attach(16, "ext-a", rect(7040, 0, 1920, 1080)).unwrap();
        input.inject(16, &Input::MousePosition { x: 480, y: 270, ref_width: 960, ref_height: 540 });
        input.inject(0, &Input::MousePosition { x: 100, y: 100, ref_width: 2560, ref_height: 1440 });
        // A display that is not attached has no place to land.
        input.inject(17, &Input::MousePosition { x: 1, y: 1, ref_width: 2, ref_height: 2 });
        assert_eq!(
            *events.borrow(),
            [Event::Absolute(16, 960, 540, 1920, 1080), Event::Absolute(0, 100, 100, 2560, 1440)]
        );
    }

    #[test]
    fn relative_motion_crosses_onto_the_extender_and_chains_to_a_second_one() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, desk());
        input.attach(16, "ext-a", rect(7040, 0, 1920, 1080)).unwrap();
        // From the middle of the served output (5760, 720), 1300 to the right: past its edge
        // at 7040 by 20, at the same relative height (half) of the extender.
        input.inject(0, &Input::MouseMove { dx: 1300, dy: 0 });
        // And back over the seam, level with the middle of the served output again.
        input.inject(0, &Input::MouseMove { dx: -40, dy: 0 });
        input.attach(17, "ext-b", rect(8960, 0, 1280, 800)).unwrap();
        // One seam at a time: from the served output to the end of the first extender, then
        // from there onto the second, whose far edge is where the pointer stops.
        input.inject(0, &Input::MouseMove { dx: 2000, dy: 0 });
        input.inject(0, &Input::MouseMove { dx: 5000, dy: 0 });
        assert_eq!(
            *events.borrow(),
            [
                Event::Absolute(16, 20, 540, 1920, 1080),
                Event::Absolute(0, 2540, 720, 2560, 1440),
                Event::Absolute(16, 1919, 540, 1920, 1080),
                Event::Absolute(17, 1279, 400, 1280, 800),
            ]
        );
    }

    #[test]
    fn relative_motion_never_leaves_the_served_and_extender_displays() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, desk());
        input.attach(16, "ext-a", rect(7040, 0, 1920, 1080)).unwrap();
        // Far left (where another program's output would be), far up and far down.
        input.inject(0, &Input::MouseMove { dx: -9000, dy: 0 });
        input.inject(0, &Input::MouseMove { dx: 0, dy: -9000 });
        input.inject(0, &Input::MouseMove { dx: 0, dy: 9000 });
        assert_eq!(
            *events.borrow(),
            [
                Event::Absolute(0, 0, 720, 2560, 1440),
                Event::Absolute(0, 0, 0, 2560, 1440),
                Event::Absolute(0, 0, 1439, 2560, 1440),
            ]
        );
    }

    #[test]
    fn detaching_the_display_under_the_pointer_releases_buttons_and_returns_to_the_served_output() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, desk());
        input.attach(16, "ext-a", rect(7040, 0, 1920, 1080)).unwrap();
        input.inject(16, &Input::MousePosition { x: 10, y: 10, ref_width: 1920, ref_height: 1080 });
        input.inject(16, &Input::MouseButton { button: MouseButton::Left, pressed: true });
        input.detach(16);
        // The host's own release for a button that is already up changes nothing.
        input.inject(16, &Input::MouseButton { button: MouseButton::Left, pressed: false });
        input.inject(16, &Input::MousePosition { x: 10, y: 10, ref_width: 1920, ref_height: 1080 });
        assert_eq!(
            *events.borrow(),
            [
                Event::Absolute(16, 10, 10, 1920, 1080),
                Event::Button(0x110, true, 16),
                Event::Button(0x110, false, 16),
                Event::Absolute(0, 1280, 720, 2560, 1440),
            ]
        );
        // The served display cannot be detached.
        input.detach(0);
        input.inject(0, &Input::MousePosition { x: 1, y: 1, ref_width: 2560, ref_height: 1440 });
        assert_eq!(events.borrow().len(), 5);
    }

    #[test]
    fn a_button_is_released_on_the_pointer_that_pressed_it() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, desk());
        input.attach(16, "ext-a", rect(7040, 0, 1920, 1080)).unwrap();
        // Press on the served display, drag onto the extender, let go there.
        input.inject(0, &Input::MouseButton { button: MouseButton::Left, pressed: true });
        input.inject(16, &Input::MousePosition { x: 10, y: 10, ref_width: 1920, ref_height: 1080 });
        input.inject(16, &Input::MouseButton { button: MouseButton::Left, pressed: false });
        assert_eq!(
            *events.borrow(),
            [
                Event::Button(0x110, true, 0),
                Event::Absolute(16, 10, 10, 1920, 1080),
                Event::Button(0x110, false, 0),
            ]
        );
    }

    #[test]
    fn detaching_a_display_releases_the_buttons_its_pointer_holds_even_when_the_cursor_left() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, desk());
        input.attach(16, "ext-a", rect(7040, 0, 1920, 1080)).unwrap();
        input.inject(16, &Input::MousePosition { x: 10, y: 10, ref_width: 1920, ref_height: 1080 });
        input.inject(16, &Input::MouseButton { button: MouseButton::Left, pressed: true });
        input.inject(0, &Input::MousePosition { x: 100, y: 100, ref_width: 2560, ref_height: 1440 });
        input.inject(0, &Input::MouseButton { button: MouseButton::Right, pressed: true });
        input.detach(16);
        // Only the extender's button goes; the cursor was already on the served display.
        input.inject(0, &Input::MouseButton { button: MouseButton::Right, pressed: false });
        assert_eq!(
            *events.borrow(),
            [
                Event::Absolute(16, 10, 10, 1920, 1080),
                Event::Button(0x110, true, 16),
                Event::Absolute(0, 100, 100, 2560, 1440),
                Event::Button(0x111, true, 0),
                Event::Button(0x110, false, 16),
                Event::Button(0x111, false, 0),
            ]
        );
    }

    #[test]
    fn dropping_the_injector_releases_each_button_on_its_own_pointer() {
        let events = RefCell::new(Vec::new());
        {
            let mut input = Injector::new(&events, desk());
            input.attach(16, "ext-a", rect(7040, 0, 1920, 1080)).unwrap();
            input.inject(0, &Input::MouseButton { button: MouseButton::Left, pressed: true });
            input.inject(16, &Input::MousePosition { x: 1, y: 1, ref_width: 1920, ref_height: 1080 });
            input.inject(16, &Input::MouseButton { button: MouseButton::Right, pressed: true });
        }
        let events = events.borrow();
        assert_eq!(
            events[events.len() - 2..],
            [Event::Button(0x111, false, 16), Event::Button(0x110, false, 0)]
        );
    }

    #[test]
    fn an_attach_nobody_waits_for_is_detached_again() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, desk());
        // The caller gave up: the receiving end is gone.
        let (ack, done) = mpsc::sync_channel(1);
        drop(done);
        input.attach_acked(16, "ext-a", rect(7040, 0, 1920, 1080), &ack);
        assert!(input.rect_of(16).is_none());
        // One that is waited for stays.
        let (ack, done) = mpsc::sync_channel(1);
        input.attach_acked(17, "ext-b", rect(8960, 0, 1280, 800), &ack);
        assert_eq!(done.recv().unwrap(), Ok(()));
        assert!(input.rect_of(17).is_some());
    }

    #[test]
    fn key_ups_and_button_ups_pass_for_a_display_that_is_gone() {
        let events = RefCell::new(Vec::new());
        let mut input = Injector::new(&events, desk());
        input.attach(16, "ext-a", rect(7040, 0, 1920, 1080)).unwrap();
        input.inject(16, &key(0x41, KeyAction::Down));
        input.detach(16);
        input.inject(16, &key(0x41, KeyAction::Up));
        assert_eq!(*events.borrow(), [Event::Key(30, true), Event::Key(30, false)]);
    }

    /// Hyprland's answers for the focus check: which output has focus, and what a focus
    /// request does.
    struct FocusIpc {
        focused: Mutex<String>,
        requests: Mutex<Vec<String>>,
    }

    impl Ipc for Arc<FocusIpc> {
        fn request(&self, request: &str) -> io::Result<String> {
            self.requests.lock().unwrap().push(request.to_owned());
            let mut focused = self.focused.lock().unwrap();
            if request == "j/monitors" {
                let list: Vec<_> = ["HDMI-A-1", "ecran-ext-16", "protected-1"]
                    .iter()
                    .map(|name| serde_json::json!({ "name": name, "focused": *name == focused.as_str() }))
                    .collect();
                return Ok(serde_json::Value::Array(list).to_string());
            }
            let name = request.split("monitor = \"").nth(1).and_then(|r| r.split('"').next()).unwrap();
            *focused = name.to_owned();
            Ok("ok".into())
        }
    }

    fn focus_at(current: &str) -> (OutputFocus, Arc<FocusIpc>) {
        let ipc = Arc::new(FocusIpc { focused: Mutex::new(current.into()), requests: Mutex::default() });
        let focus = OutputFocus {
            ipc: Some(Box::new(ipc.clone())),
            served: "HDMI-A-1".into(),
            extenders: vec![(16, "ecran-ext-16".into())],
            warned: false,
        };
        (focus, ipc)
    }

    #[test]
    fn keys_are_accepted_on_the_served_output_or_any_live_extender_and_only_refocused_elsewhere() {
        for ok in ["HDMI-A-1", "ecran-ext-16"] {
            let (mut focus, ipc) = focus_at(ok);
            assert!(focus.ensure());
            assert_eq!(ipc.requests.lock().unwrap().as_slice(), ["j/monitors"], "{ok}: nothing to change");
            assert_eq!(*ipc.focused.lock().unwrap(), ok);
        }
        // Another program's output has focus: it goes back to the served output.
        let (mut focus, ipc) = focus_at("protected-1");
        assert!(focus.ensure());
        assert_eq!(*ipc.focused.lock().unwrap(), "HDMI-A-1");
        assert!(ipc.requests.lock().unwrap().iter().any(|r| r.starts_with("/eval hl.dispatch(hl.dsp.focus")));
        // An extender that is gone no longer counts.
        let (mut focus, ipc) = focus_at("ecran-ext-16");
        focus.extenders.clear();
        assert!(focus.ensure());
        assert_eq!(*ipc.focused.lock().unwrap(), "HDMI-A-1");
    }

    #[test]
    fn a_served_output_name_that_could_split_a_request_is_never_sent() {
        let (mut focus, ipc) = focus_at("protected-1");
        focus.served = "a/b".into();
        assert!(!focus.ensure());
        assert_eq!(ipc.requests.lock().unwrap().as_slice(), ["j/monitors"]);
    }

    #[test]
    fn without_a_compositor_socket_keys_are_not_blocked() {
        let mut focus =
            OutputFocus { ipc: None, served: "HDMI-A-1".into(), extenders: Vec::new(), warned: false };
        assert!(focus.ensure());
    }
}
