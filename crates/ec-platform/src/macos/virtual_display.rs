//! A virtual display through CoreGraphics' private `CGVirtualDisplay` classes: an extra
//! screen macOS treats like a monitor (windows, the cursor and ScreenCaptureKit see it),
//! with no driver and no permission.
//!
//! Once its mode is applied, macOS removes it only when the creating process exits
//! (measured on macOS 26: releasing the object leaves it listed). So the host keeps each
//! one in a small helper process ([`Helper`]) and ends that process to remove it.
//!
//! Approach ported from DeskPad (MIT):
//!   repo   https://github.com/Stengo/DeskPad
//!   paths  DeskPad/CGVirtualDisplayPrivate.h (the class interfaces),
//!          DeskPad/Frontend/Screen/ScreenViewController.swift (descriptor, settings, modes)
//!   commit c3349f0e237e000cb4826fb3ea1cdd1c44949461
//! Differences: one mode at the requested size instead of a list, its own serial queue
//! instead of the main queue (the host has no main run loop), placement to the right of
//! the main display for this session only, and a wait until CoreGraphics lists it.
//!
//! The classes have no public headers, so the selectors are not checked by the compiler:
//! `dev virtual-display` exercises every one of them on a real Mac.

use std::ffi::c_uint;
use std::time::{Duration, Instant};

use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::msg_send;
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString, CGSize};
use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCompleteDisplayConfiguration, CGConfigureDisplayOrigin,
    CGConfigureDisplayWithDisplayMode, CGConfigureOption, CGDisplayConfigRef, CGDisplayCopyAllDisplayModes,
    CGDisplayMode, CGMainDisplayID, kCGDisplayShowDuplicateLowResolutionModes,
};
use objc2_foundation::{NSArray, NSString};

use super::display;
use crate::inject::Rect;

/// Fixed vendor and product, and a serial made from the size: macOS keeps the last mode
/// (and a ColorSync profile) per identity, so one identity per size never brings back a
/// mode made for another size (a 1024x768 test turned a later 1920x1080 display into
/// 1024x768).
const VENDOR_ID: c_uint = 0x6563; // "ec"
const PRODUCT_ID: c_uint = 0x0501; // piece 5, first variant

/// Extender slots a serial can tell apart (0 through 3).
pub const SLOTS: u8 = 4;

/// Largest width or height of a virtual display.
const MAX_SIDE: u32 = 8192;

/// The serial of the display in extender slot `slot` (0 for the first extender screen, 1 for
/// the second): the slot sits in its own bits, so two screens of the same size are two
/// different monitors to macOS (one never takes over the other's remembered mode, position or
/// profile), and no size of one slot equals a size of another. Bits: height 0 to 13, slot 14
/// and 15, width 16 to 29, Retina 31. Slot 0 keeps the serial of a size alone. `None` for a
/// slot of [`SLOTS`] or more, or a side over 8192, which would spill into another field.
pub fn serial_for(slot: u8, width: u32, height: u32, hidpi: bool) -> Option<c_uint> {
    if slot >= SLOTS || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    Some(width << 16 | c_uint::from(slot) << 14 | height | (c_uint::from(hidpi) << 31))
}

/// The name macOS shows for the display in extender slot `slot` (System Settings, Displays).
pub fn display_name(slot: u8) -> String {
    format!("Ecran comun extender {}", u32::from(slot) + 1)
}

/// Where and how big a virtual display is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spec {
    /// Extender slot (0 or 1): decides the name and the serial number.
    pub slot: u8,
    pub width: u32,
    pub height: u32,
    /// A Retina display (points = pixels / 2).
    pub hidpi: bool,
    /// Top-left corner in global points. `None`: the main display's top-right corner.
    pub origin: Option<(i32, i32)>,
}

/// Refresh rate of every virtual display.
const REFRESH_HZ: f64 = 60.0;

/// Top-left corner for a new extender screen: right of the main display and of every other
/// active display (real, extender, or one still being removed; their current frames), top
/// edges aligned with the main display. With none, the main display's right edge; after a gap
/// (one of two left) the next one goes behind the one that stayed, so two frames never overlap.
pub fn next_origin(main: Rect, others: &[Rect]) -> (i32, i32) {
    let right = others.iter().map(|r| r.x + r.w).fold(main.x + main.w, f64::max);
    (right.round() as i32, main.y.round() as i32)
}

/// Top-left corner for a new extender screen `width` points wide on `side` of the main
/// display: [`next_origin`] on the right; on the left, left of the main display and of every
/// other active display, top edges aligned with the main display.
pub fn origin_beside(main: Rect, others: &[Rect], width: u32, side: ec_proto::msg::Side) -> (i32, i32) {
    match side {
        ec_proto::msg::Side::Right => next_origin(main, others),
        ec_proto::msg::Side::Left => {
            let left = others.iter().map(|r| r.x).fold(main.x, f64::min);
            ((left - f64::from(width)).round() as i32, main.y.round() as i32)
        }
    }
}

/// How long macOS may take to list a new display or drop a released one.
const APPEAR_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum VirtualDisplayError {
    #[error("this macOS has no {0} class (CGVirtualDisplay is private API and may be gone)")]
    MissingClass(&'static str),
    #[error("CGVirtualDisplay {0} failed")]
    Call(&'static str),
    #[error("the virtual display {0} did not appear in CoreGraphics within {1:?}")]
    NotListed(u32, Duration),
    #[error("bad size {0}x{1}")]
    BadSize(u32, u32),
    #[error("bad extender slot {0} (0 through 3)")]
    BadSlot(u8),
}

/// An extra display, removed when this value is dropped.
pub struct VirtualDisplay {
    /// Taken (released) in `drop`, which then waits for CoreGraphics to drop the display.
    display: Option<Retained<AnyObject>>,
    _queue: DispatchRetained<DispatchQueue>,
    id: u32,
    width: u32,
    height: u32,
    /// Points per pixel divisor: 2 for a Retina display, else 1.
    scale: u32,
}

// SAFETY: the CGVirtualDisplay object is only kept alive here and released on drop; the
// framework calls back on its own queue. Nothing reads it from two threads at once.
unsafe impl Send for VirtualDisplay {}

/// Whether this macOS has the private classes (checked without creating anything).
pub fn available() -> bool {
    [c"CGVirtualDisplayDescriptor", c"CGVirtualDisplay", c"CGVirtualDisplaySettings", c"CGVirtualDisplayMode"]
        .iter()
        .all(|name| AnyClass::get(name).is_some())
}

fn class(
    name: &'static str,
    cname: &'static std::ffi::CStr,
) -> Result<&'static AnyClass, VirtualDisplayError> {
    AnyClass::get(cname).ok_or(VirtualDisplayError::MissingClass(name))
}

impl VirtualDisplay {
    /// Creates the display `spec` describes at 60 Hz, places it (to the right of the main
    /// display with the top edges aligned, unless the spec has an origin) for this login
    /// session, and waits until CoreGraphics lists it.
    pub fn create(spec: &Spec) -> Result<Self, VirtualDisplayError> {
        let Spec { slot, width, height, hidpi, origin } = *spec;
        let name = display_name(slot);
        let refresh_hz = REFRESH_HZ;
        if !(320..=MAX_SIDE).contains(&width) || !(240..=MAX_SIDE).contains(&height) {
            return Err(VirtualDisplayError::BadSize(width, height));
        }
        let serial = serial_for(slot, width, height, hidpi).ok_or(VirtualDisplayError::BadSlot(slot))?;
        let descriptor_class = class("CGVirtualDisplayDescriptor", c"CGVirtualDisplayDescriptor")?;
        let display_class = class("CGVirtualDisplay", c"CGVirtualDisplay")?;
        let settings_class = class("CGVirtualDisplaySettings", c"CGVirtualDisplaySettings")?;
        let mode_class = class("CGVirtualDisplayMode", c"CGVirtualDisplayMode")?;
        let queue = DispatchQueue::new("app.ecrancomun.virtual-display", DispatchQueueAttr::SERIAL);
        // SAFETY: messages to the private classes with the argument types the runtime reports
        // (checked by objc2 in debug builds on macOS 26: the mode's width and height are
        // `unsigned int`, not the `NSUInteger` of DeskPad's header). Every object returned is retained and checked before use.
        let (display, id) = unsafe {
            let descriptor: Option<Retained<AnyObject>> = msg_send![descriptor_class, new];
            let descriptor = descriptor.ok_or(VirtualDisplayError::Call("descriptor init"))?;
            let queue_ptr: *mut AnyObject = DispatchRetained::as_ptr(&queue).as_ptr().cast();
            let _: () = msg_send![&*descriptor, setDispatchQueue: queue_ptr];
            let _: () = msg_send![&*descriptor, setName: &*NSString::from_str(&name)];
            let _: () = msg_send![&*descriptor, setMaxPixelsWide: width as c_uint];
            let _: () = msg_send![&*descriptor, setMaxPixelsHigh: height as c_uint];
            // About 96 dpi, so macOS picks a sensible default scale.
            let mm =
                CGSize { width: f64::from(width) * 25.4 / 96.0, height: f64::from(height) * 25.4 / 96.0 };
            let _: () = msg_send![&*descriptor, setSizeInMillimeters: mm];
            let _: () = msg_send![&*descriptor, setVendorID: VENDOR_ID];
            let _: () = msg_send![&*descriptor, setProductID: PRODUCT_ID];
            let _: () = msg_send![&*descriptor, setSerialNum: serial];

            let allocated: Allocated<AnyObject> = msg_send![display_class, alloc];
            let display: Option<Retained<AnyObject>> = msg_send![allocated, initWithDescriptor: &*descriptor];
            let display = display.ok_or(VirtualDisplayError::Call("initWithDescriptor"))?;

            let allocated: Allocated<AnyObject> = msg_send![mode_class, alloc];
            let mode: Option<Retained<AnyObject>> = msg_send![
                allocated,
                initWithWidth: width as c_uint,
                height: height as c_uint,
                refreshRate: refresh_hz
            ];
            let mode = mode.ok_or(VirtualDisplayError::Call("mode init"))?;
            let settings: Option<Retained<AnyObject>> = msg_send![settings_class, new];
            let settings = settings.ok_or(VirtualDisplayError::Call("settings init"))?;
            let _: () = msg_send![&*settings, setHiDPI: c_uint::from(hidpi)];
            let modes = NSArray::from_retained_slice(&[mode]);
            let _: () = msg_send![&*settings, setModes: &*modes];
            let applied: bool = msg_send![&*display, applySettings: &*settings];
            if !applied {
                return Err(VirtualDisplayError::Call("applySettings"));
            }
            let id: u32 = msg_send![&*display, displayID];
            (display, id)
        };
        let scale = if hidpi { 2 } else { 1 };
        let this = Self { display: Some(display), _queue: queue, id, width, height, scale };
        this.wait_listed(true)?;
        this.arrange(origin);
        // Pixels and points (bounds), so a scale macOS picked on its own shows up too.
        let listed = display::list()
            .into_iter()
            .find(|d| d.id == id)
            .map(|d| (d.width, d.height, d.bounds.w.round() as u32, d.bounds.h.round() as u32));
        let want = (width, height, width / scale, height / scale);
        if listed != Some(want) {
            tracing::warn!("virtual display {id} runs at {listed:?} (pixels, points), not {want:?}");
        }
        Ok(this)
    }

    /// CoreGraphics' id of the display (what capture and input use).
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn wait_listed(&self, listed: bool) -> Result<(), VirtualDisplayError> {
        let start = Instant::now();
        while display::list().iter().any(|d| d.id == self.id) != listed {
            if start.elapsed() > APPEAR_TIMEOUT {
                return Err(VirtualDisplayError::NotListed(self.id, APPEAR_TIMEOUT));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// Sets the display's mode to its own size (macOS may otherwise start it in a mode it
    /// remembers) and puts its top-left corner at `origin`, or at the main display's top-right
    /// corner, for this login session only (not saved in the display preferences). Only this
    /// display is configured: the main display is not touched. Logs and leaves it as macOS
    /// made it if that fails.
    fn arrange(&self, origin: Option<(i32, i32)>) {
        let (x, y) = origin.unwrap_or_else(|| next_origin(display::bounds(CGMainDisplayID()), &[]));
        let mut config: CGDisplayConfigRef = std::ptr::null_mut();
        // SAFETY: a configuration transaction on a live display id; `config` is written by
        // CGBeginDisplayConfiguration before it is used and consumed by Complete.
        let result = unsafe {
            let begin = CGBeginDisplayConfiguration(&mut config);
            if begin.0 != 0 {
                begin
            } else {
                // The mode with exactly this display's pixel size and its point size (scale 1,
                // or 2 for Retina). Low-resolution duplicates are listed so the scale 1 mode
                // of a size that also has a Retina variant is there. `modes` lives until the
                // transaction completes.
                let pixels = (self.width as usize, self.height as usize);
                let points = ((self.width / self.scale) as usize, (self.height / self.scale) as usize);
                let options = CFDictionary::<CFString, CFBoolean>::from_slices(
                    &[kCGDisplayShowDuplicateLowResolutionModes],
                    &[CFBoolean::new(true)],
                );
                let modes = CGDisplayCopyAllDisplayModes(self.id, Some(options.as_opaque()));
                let found = modes.as_ref().and_then(|modes| {
                    (0..modes.count())
                        .filter_map(|index| (modes.value_at_index(index) as *const CGDisplayMode).as_ref())
                        .find(|mode| {
                            let mode = Some(*mode);
                            (CGDisplayMode::pixel_width(mode), CGDisplayMode::pixel_height(mode)) == pixels
                                && (CGDisplayMode::width(mode), CGDisplayMode::height(mode)) == points
                        })
                });
                match found {
                    Some(mode) => {
                        let set = CGConfigureDisplayWithDisplayMode(config, self.id, Some(mode), None);
                        if set.0 != 0 {
                            tracing::warn!("setting the virtual display mode failed: {}", set.0);
                        }
                    }
                    None => tracing::warn!(
                        "virtual display {}: no mode with {pixels:?} pixels and {points:?} points",
                        self.id
                    ),
                }
                let origin = CGConfigureDisplayOrigin(config, self.id, x, y);
                if origin.0 != 0 {
                    objc2_core_graphics::CGCancelDisplayConfiguration(config);
                    origin
                } else {
                    CGCompleteDisplayConfiguration(config, CGConfigureOption::ForSession)
                }
            }
        };
        if result.0 != 0 {
            tracing::warn!("placing virtual display {} at {x},{y} failed: {}", self.id, result.0);
        }
    }
}

impl Drop for VirtualDisplay {
    fn drop(&mut self) {
        // The display itself stays until this process exits (see the module comment).
        drop(self.display.take());
    }
}

/// The command line of the helper process (after the executable) for `spec`.
fn helper_args(spec: &Spec) -> Vec<String> {
    let mut args: Vec<String> = [
        "dev",
        "virtual-display",
        "--slot",
        &spec.slot.to_string(),
        "--width",
        &spec.width.to_string(),
        "--height",
        &spec.height.to_string(),
    ]
    .map(String::from)
    .into();
    if spec.hidpi {
        args.push("--hidpi".into());
    }
    if let Some((x, y)) = spec.origin {
        args.extend(["--x".into(), x.to_string(), "--y".into(), y.to_string()]);
    }
    args
}

/// A virtual display kept by a child process running `<exe> dev virtual-display` in hold
/// mode. Dropping it closes the child's stdin, waits for the child to exit and for
/// CoreGraphics to drop the display.
pub struct Helper {
    child: std::process::Child,
    id: u32,
}

impl Helper {
    /// Starts the helper and waits (up to 10 s) for the display it made.
    pub fn spawn(exe: &std::path::Path, spec: &Spec) -> Result<Self, String> {
        use std::io::BufRead;
        use std::process::{Command, Stdio};
        let mut command = Command::new(exe);
        command.args(helper_args(spec));
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("start virtual display helper: {e}"))?;
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(id) = line.strip_prefix("ready ").and_then(|rest| rest.split_whitespace().next())
                {
                    let _ = tx.send(id.parse::<u32>().ok());
                    return;
                }
            }
            let _ = tx.send(None);
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Some(id)) => Ok(Self { child, id }),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                Err(match other {
                    Err(_) => "the virtual display helper did not answer in 10 s".into(),
                    _ => "the virtual display helper could not make the display".into(),
                })
            }
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // Closing stdin asks the helper to exit; kill it if it has not after 2 s.
        drop(self.child.stdin.take());
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let start = Instant::now();
        while display::list().iter().any(|d| d.id == self.id) && start.elapsed() < APPEAR_TIMEOUT {
            std::thread::sleep(Duration::from_millis(50));
        }
        if display::list().iter().any(|d| d.id == self.id) {
            tracing::warn!("virtual display {} is still listed after its helper exited", self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x, y, w, h }
    }

    const MAIN: Rect = Rect { x: 0.0, y: 0.0, w: 1512.0, h: 982.0 };

    #[test]
    fn the_first_extender_goes_right_of_the_main_display() {
        assert_eq!(next_origin(MAIN, &[]), (1512, 0));
        // The top edge follows the main display, wherever it is.
        assert_eq!(next_origin(rect(-100.0, 40.0, 1000.0, 800.0), &[]), (900, 40));
    }

    #[test]
    fn the_second_extender_goes_right_of_the_first() {
        let first = rect(1512.0, 0.0, 1920.0, 1080.0);
        assert_eq!(next_origin(MAIN, &[first]), (3432, 0));
    }

    #[test]
    fn a_new_extender_after_one_left_never_overlaps_the_one_that_stayed() {
        // The first left; the second stays where it was, behind the gap the first left.
        let second = rect(3432.0, 0.0, 1280.0, 720.0);
        assert_eq!(next_origin(MAIN, &[second]), (4712, 0));
        // Both gone: back to the main display's edge.
        assert_eq!(next_origin(MAIN, &[]), (1512, 0));
    }

    #[test]
    fn a_real_monitor_to_the_right_pushes_the_extender_behind_it() {
        let right_monitor = rect(1512.0, -100.0, 2560.0, 1440.0);
        assert_eq!(next_origin(MAIN, &[right_monitor]), (4072, 0));
        // A monitor on the left of the main display changes nothing.
        let left_monitor = rect(-1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!(next_origin(MAIN, &[left_monitor]), (1512, 0));
        // The main display's own frame in the list is harmless.
        assert_eq!(next_origin(MAIN, &[MAIN, right_monitor]), (4072, 0));
    }

    #[test]
    fn the_extender_order_in_the_list_does_not_matter() {
        let a = rect(1512.0, 0.0, 1920.0, 1080.0);
        let b = rect(3432.0, 0.0, 1920.0, 1080.0);
        assert_eq!(next_origin(MAIN, &[a, b]), next_origin(MAIN, &[b, a]));
    }

    #[test]
    fn left_extenders_go_left_of_the_main_display_one_after_the_other() {
        use ec_proto::msg::Side::{Left, Right};
        assert_eq!(origin_beside(MAIN, &[], 1920, Left), (-1920, 0));
        let first = rect(-1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!(origin_beside(MAIN, &[first], 1280, Left), (-3200, 0));
        // A right extender is not in the way of a left one, nor the other way round.
        let right = rect(1512.0, 0.0, 1920.0, 1080.0);
        assert_eq!(origin_beside(MAIN, &[right], 1280, Left), (-1280, 0));
        assert_eq!(origin_beside(MAIN, &[first], 1280, Right), (1512, 0));
        // A real monitor on the left pushes it behind that monitor; the top follows the main.
        let left_monitor = rect(-2560.0, -200.0, 2560.0, 1440.0);
        assert_eq!(origin_beside(rect(0.0, 40.0, 1512.0, 982.0), &[left_monitor], 1920, Left), (-4480, 40));
    }

    #[test]
    fn each_slot_has_its_own_name_and_serial() {
        assert_eq!(display_name(0), "Ecran comun extender 1");
        assert_eq!(display_name(1), "Ecran comun extender 2");
        for (w, h, hidpi) in
            [(1920, 1080, false), (1280, 720, false), (2560, 1440, true), (8192, 8192, false)]
        {
            let first = serial_for(0, w, h, hidpi);
            let second = serial_for(1, w, h, hidpi);
            assert_ne!(first, second, "{w}x{h}: two screens of one size are two monitors");
            assert_eq!(first, serial_for(0, w, h, hidpi), "stable across runs");
        }
        // The first slot keeps the identity macOS already knows for a size.
        assert_eq!(serial_for(0, 1920, 1080, false), Some(1920 * 65_536 + 1080));
        // A size still has its own serial inside one slot.
        assert_ne!(serial_for(1, 1920, 1080, false), serial_for(1, 1280, 720, false));
    }

    #[test]
    fn no_two_slots_and_sizes_share_a_serial() {
        // The pair a plain per-slot offset collided on: 1920x1080 in slot 0, 1664x1079 in slot 1.
        assert_ne!(serial_for(0, 1920, 1080, false), serial_for(1, 1664, 1079, false));
        // Every (slot, size, Retina) over the whole allowed range has its own serial: sides
        // from both ends and a stride through the middle, and the neighbours of each.
        let mut sides: Vec<u32> = (320..=MAX_SIDE).step_by(7).collect();
        sides.extend([321, 1079, 1080, 1664, 1919, 1920, 8191, MAX_SIDE]);
        sides.sort_unstable();
        sides.dedup();
        let mut heights: Vec<u32> = sides.iter().copied().step_by(11).collect();
        heights.extend([240, 1079, 1080, 8191, MAX_SIDE]);
        heights.sort_unstable();
        heights.dedup();
        let mut seen = std::collections::HashMap::new();
        for slot in 0..SLOTS {
            for hidpi in [false, true] {
                for &w in &sides {
                    for &h in &heights {
                        let serial = serial_for(slot, w, h, hidpi).unwrap();
                        let was = seen.insert(serial, (slot, w, h, hidpi));
                        assert_eq!(was, None, "{serial:#x}: {was:?} and {:?}", (slot, w, h, hidpi));
                    }
                }
            }
        }
    }

    #[test]
    fn a_slot_or_side_that_would_spill_into_another_field_has_no_serial() {
        assert_eq!(serial_for(SLOTS, 1920, 1080, false), None);
        assert_eq!(serial_for(u8::MAX, 1920, 1080, false), None);
        assert_eq!(serial_for(0, MAX_SIDE + 1, 1080, false), None);
        assert_eq!(serial_for(0, 1920, MAX_SIDE + 1, false), None);
        assert!(serial_for(SLOTS - 1, MAX_SIDE, MAX_SIDE, true).is_some());
    }

    #[test]
    fn the_helper_gets_the_slot_the_size_and_the_origin() {
        let spec = Spec { slot: 1, width: 1920, height: 1080, hidpi: false, origin: Some((3432, -20)) };
        assert_eq!(
            helper_args(&spec),
            [
                "dev",
                "virtual-display",
                "--slot",
                "1",
                "--width",
                "1920",
                "--height",
                "1080",
                "--x",
                "3432",
                "--y",
                "-20"
            ]
        );
        let plain = Spec { slot: 0, width: 1280, height: 720, hidpi: true, origin: None };
        assert_eq!(
            helper_args(&plain),
            ["dev", "virtual-display", "--slot", "0", "--width", "1280", "--height", "720", "--hidpi"]
        );
    }
}
