//! Native macOS AppKit window, event pump, pointer capture, and `CAMetalLayer` host.
//!
//! Creates a borderless fullscreen (or toggleable windowed) `NSWindow` backed directly by
//! a `CAMetalLayer` at physical Retina resolution (`backingScaleFactor`). Keeps all
//! Objective-C / AppKit mechanics encapsulated so [`super::station`] deals only with
//! strongly-typed [`WindowEvent`]s.

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dispatch2::DispatchQueue;
use ec_platform::cursor_map;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationPresentationOptions, NSBackingStoreType,
    NSColor, NSCursor, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSResponder, NSScreen,
    NSView, NSWindow, NSWindowCollectionBehavior, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGAssociateMouseAndMouseCursorPosition, CGDisplayBounds, CGMainDisplayID, CGWarpMouseCursorPosition,
};
use objc2_foundation::{
    NSDate, NSDefaultRunLoopMode, NSInteger, NSNotification, NSObject, NSObjectProtocol, NSString,
};
use objc2_quartz_core::CAMetalLayer;

use super::keymap;
use super::metal::MetalRenderer;
use crate::network::Wake;

/// Subtype marker for our internal wakeup `NSEventType::ApplicationDefined` events.
const WAKE_SUBTYPE: i16 = 0x4543; // 'EC'

/// `NSMainMenuWindowLevel + 1` (covers the menu bar and Dock cleanly in borderless fullscreen).
const FULLSCREEN_WINDOW_LEVEL: NSInteger = 25;

/// Input capture mode of the station window (mirrors Linux `sdl::Mode`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Off,
    Relative,
    Absolute,
    Extender,
}

/// Decoded AppKit events delivered to the macOS station loop.
#[derive(Debug)]
pub enum WindowEvent {
    FocusChanged(bool),
    CloseRequested,
    Resized,
    Key {
        key_code: u16,
        down: bool,
        repeat: bool,
        held_mods: u8,
    },
    FlagsChanged {
        key_code: u16,
        raw_flags: u64,
        held_mods: u8,
    },
    MouseMove {
        /// Window coordinates (points, top-left origin).
        x: f32,
        y: f32,
        /// Relative deltas (points, right/down positive).
        dx: f32,
        dy: f32,
    },
    MouseButton {
        /// Protocol button number: 1=left, 2=middle, 3=right, 4=x1, 5=x2.
        button: u8,
        pressed: bool,
        x: f32,
        y: f32,
    },
    Scroll {
        /// Fractional wheel notches (positive up / right).
        dx: f32,
        dy: f32,
        x: f32,
        y: f32,
    },
}

// Custom `NSWindow` subclass so borderless fullscreen windows can still become key/main
// and receive full keyboard input.
define_class!(
    #[unsafe(super(NSWindow, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "EcStationWindow"]
    struct EcStationWindow;

    impl EcStationWindow {
        #[unsafe(method(canBecomeKeyWindow))]
        fn can_become_key_window(&self) -> bool {
            true
        }

        #[unsafe(method(canBecomeMainWindow))]
        fn can_become_main_window(&self) -> bool {
            true
        }
    }
);

struct DelegateState {
    focus_changed: Cell<Option<bool>>,
    close_requested: Cell<bool>,
    resized: Cell<bool>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "EcStationWindowDelegate"]
    #[ivars = DelegateState]
    struct EcWindowDelegate;

    unsafe impl NSObjectProtocol for EcWindowDelegate {}

    unsafe impl NSWindowDelegate for EcWindowDelegate {
        #[unsafe(method(windowDidBecomeKey:))]
        fn window_did_become_key(&self, _notification: &NSNotification) {
            self.ivars().focus_changed.set(Some(true));
        }

        #[unsafe(method(windowDidResignKey:))]
        fn window_did_resign_key(&self, _notification: &NSNotification) {
            self.ivars().focus_changed.set(Some(false));
        }

        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            self.ivars().close_requested.set(true);
            false
        }

        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            self.ivars().resized.set(true);
        }

        #[unsafe(method(windowDidChangeBackingProperties:))]
        fn window_did_change_backing_properties(&self, _notification: &NSNotification) {
            self.ivars().resized.set(true);
        }
    }
);

impl EcWindowDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(DelegateState {
            focus_changed: Cell::new(None),
            close_requested: Cell::new(false),
            resized: Cell::new(false),
        });
        // SAFETY: `NSObject::init` on freshly allocated delegate.
        unsafe { msg_send![super(this), init] }
    }
}

/// Converts AppKit window-local point (bottom-left origin) to top-left origin.
pub fn appkit_to_top_left(x: f64, y: f64, content_height: f64) -> (f32, f32) {
    (x as f32, (content_height - y) as f32)
}

/// Converts a top-left window point `(x, y)` inside a window whose AppKit content rect in screen
/// coordinates is `(content_origin_x, content_origin_y, content_w, content_h)` into CoreGraphics
/// global screen coordinates (top-left origin on primary display of height `primary_h`).
pub fn window_top_left_to_cg(
    content_origin_x: f64,
    content_origin_y: f64,
    content_h: f64,
    primary_h: f64,
    x: i32,
    y: i32,
) -> (f64, f64) {
    let appkit_x = content_origin_x + f64::from(x);
    let appkit_y = content_origin_y + (content_h - f64::from(y));
    (appkit_x, primary_h - appkit_y)
}

/// Converts a physical-pixel video rect to logical window points.
pub fn px_rect_to_points(rect: cursor_map::Rect, scale: f64) -> cursor_map::Rect {
    let s = if scale > 0.0 { scale } else { 1.0 };
    cursor_map::Rect {
        left: (f64::from(rect.left) / s).round() as i32,
        top: (f64::from(rect.top) / s).round() as i32,
        right: (f64::from(rect.right) / s).round() as i32,
        bottom: (f64::from(rect.bottom) / s).round() as i32,
    }
}

/// Converts an `NSEvent` scroll wheel delta into protocol fractional wheel notches.
pub fn scroll_notches(delta_x: f64, delta_y: f64, precise: bool) -> (f32, f32) {
    if precise {
        // Trackpad / Magic Mouse: points (~12 pts per wheel notch, smooth sub-unit carry in Capture).
        ((delta_x / 12.0) as f32, (delta_y / 12.0) as f32)
    } else {
        // Discrete mouse wheel: lines (typically 1..3 per detent).
        ((delta_x * 0.5) as f32, (delta_y * 0.5) as f32)
    }
}

/// Native macOS station viewer window + Metal renderer + AppKit event loop owner.
pub struct MacWindow {
    mtm: MainThreadMarker,
    app: Retained<NSApplication>,
    window: Retained<EcStationWindow>,
    delegate: Retained<EcWindowDelegate>,
    metal_layer: Retained<CAMetalLayer>,
    pub renderer: MetalRenderer,
    wake_pending: Arc<AtomicBool>,
    shown: bool,
    fullscreen: bool,
    mode: Mode,
    cursor_hidden: bool,
    mouse_dissociated: bool,
    custom_cursor: Option<Retained<NSCursor>>,
    /// Latest presented video rect in physical pixels.
    video_rect_px: Option<cursor_map::Rect>,
    /// Current backing scale factor (e.g. 2.0 on Retina, 1.0 on non-Retina).
    scale: f64,
}

impl MacWindow {
    pub fn new(present_without_vsync: bool) -> Result<Self, String> {
        let mtm = MainThreadMarker::new().ok_or("macOS station must run on the main thread")?;
        let app = NSApplication::sharedApplication(mtm);
        // Accessory policy: no extra Dock icon while running quietly in background.
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.finishLaunching();

        let renderer = MetalRenderer::new()?;
        let screen_frame = Self::target_screen_frame(mtm);

        let style = NSWindowStyleMask::Borderless;
        // SAFETY: `EcStationWindow` inherits `NSWindow`'s designated initializer on main thread.
        let window: Retained<EcStationWindow> = unsafe {
            let alloc = mtm.alloc::<EcStationWindow>();
            msg_send![
                alloc,
                initWithContentRect: screen_frame,
                styleMask: style,
                backing: NSBackingStoreType::Buffered,
                defer: false
            ]
        };
        let title = NSString::from_str("Ecran comun");
        window.setTitle(&title);
        window.setBackgroundColor(Some(&NSColor::blackColor()));
        window.setOpaque(true);
        window.setAcceptsMouseMovedEvents(true);
        window.setIgnoresMouseEvents(false);
        window.setLevel(FULLSCREEN_WINDOW_LEVEL);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
        // SAFETY: disable release-when-closed so `Retained<EcStationWindow>` stays valid.
        unsafe {
            window.setReleasedWhenClosed(false);
        }

        let delegate = EcWindowDelegate::new(mtm);
        let proto: &ProtocolObject<dyn NSWindowDelegate> = ProtocolObject::from_ref(&*delegate);
        window.setDelegate(Some(proto));

        let metal_layer = CAMetalLayer::layer();
        renderer.configure_layer(&metal_layer, present_without_vsync);
        let scale = window.backingScaleFactor().max(1.0);
        metal_layer.setContentsScale(scale);

        let content_bounds = CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: screen_frame.size };
        let view = NSView::initWithFrame(mtm.alloc::<NSView>(), content_bounds);
        // AppKit requires `setLayer:` BEFORE `setWantsLayer:YES` to create a layer-hosting view.
        view.setLayer(Some(&metal_layer));
        view.setWantsLayer(true);
        window.setContentView(Some(&view));

        Ok(Self {
            mtm,
            app,
            window,
            delegate,
            metal_layer,
            renderer,
            wake_pending: Arc::new(AtomicBool::new(false)),
            shown: false,
            fullscreen: true,
            mode: Mode::Off,
            cursor_hidden: false,
            mouse_dissociated: false,
            custom_cursor: None,
            video_rect_px: None,
            scale,
        })
    }

    fn target_screen_frame(mtm: MainThreadMarker) -> CGRect {
        NSScreen::mainScreen(mtm).map(|s| s.frame()).unwrap_or(CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize { width: 1920.0, height: 1080.0 },
        })
    }

    /// Thread-safe wakeup callback that immediately wakes `wait_and_drain` from any thread.
    pub fn waker(&self) -> Wake {
        let pending = self.wake_pending.clone();
        Arc::new(move || {
            if pending.swap(true, Ordering::AcqRel) {
                return;
            }
            let pending_cb = pending.clone();
            DispatchQueue::main().exec_async(move || {
                // Clear `wake_pending` right before posting so any concurrent `wake()` schedules a
                // fresh dispatch even if the drain loop immediately dequeues this wake event.
                pending_cb.store(false, Ordering::Release);
                let Some(mtm) = MainThreadMarker::new() else { return };
                let app = NSApplication::sharedApplication(mtm);
                if let Some(ev) = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                    NSEventType::ApplicationDefined,
                    CGPoint { x: 0.0, y: 0.0 },
                    NSEventModifierFlags::empty(),
                    0.0,
                    0,
                    None,
                    WAKE_SUBTYPE,
                    0,
                    0,
                ) {
                    app.postEvent_atStart(&ev, false);
                }
            });
        })
    }

    pub fn renderer_name(&self) -> String {
        format!("Metal ({})", self.renderer.device_name())
    }

    /// Physical pixel size of the main screen (for `VideoLimits` `Resolution::Screen`).
    pub fn screen(&self) -> (u16, u16) {
        if let Some(main) = ec_platform::macos::display::list().into_iter().next() {
            let w = main.width.clamp(1, u32::from(u16::MAX)) as u16;
            let h = main.height.clamp(1, u32::from(u16::MAX)) as u16;
            return (w, h);
        }
        let f = Self::target_screen_frame(self.mtm);
        let w = (f.size.width * self.scale).round().clamp(1.0, f64::from(u16::MAX)) as u16;
        let h = (f.size.height * self.scale).round().clamp(1.0, f64::from(u16::MAX)) as u16;
        (w, h)
    }

    pub fn set_vsync(&self, vsync: bool) {
        MetalRenderer::set_vsync(&self.metal_layer, vsync);
    }

    pub fn show(&mut self, visible: bool) {
        if visible == self.shown {
            return;
        }
        self.shown = visible;
        if visible {
            self.apply_window_geometry();
            self.window.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            self.app.activateIgnoringOtherApps(true);
            if self.fullscreen {
                self.app.setPresentationOptions(
                    NSApplicationPresentationOptions::AutoHideDock
                        | NSApplicationPresentationOptions::AutoHideMenuBar,
                );
            }
        } else {
            self.set_mode(Mode::Off);
            self.set_cursor(None);
            self.app.setPresentationOptions(NSApplicationPresentationOptions::Default);
            self.window.orderOut(None);
        }
    }

    /// Toggles between borderless fullscreen and a movable/resizable desktop window.
    pub fn toggle_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        if self.shown {
            self.apply_window_geometry();
            if self.fullscreen {
                self.app.setPresentationOptions(
                    NSApplicationPresentationOptions::AutoHideDock
                        | NSApplicationPresentationOptions::AutoHideMenuBar,
                );
            } else {
                self.app.setPresentationOptions(NSApplicationPresentationOptions::Default);
            }
        }
        eprintln!("Station: switched to {} mode", if self.fullscreen { "fullscreen" } else { "windowed" });
    }

    fn apply_window_geometry(&mut self) {
        let screen = Self::target_screen_frame(self.mtm);
        if self.fullscreen {
            self.window.setStyleMask(NSWindowStyleMask::Borderless);
            self.window.setLevel(FULLSCREEN_WINDOW_LEVEL);
            self.window.setFrame_display(screen, true);
        } else {
            self.window.setStyleMask(
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable,
            );
            self.window.setLevel(0);
            let w = (screen.size.width * 0.80).round().max(640.0);
            let h = (screen.size.height * 0.80).round().max(400.0);
            let frame = CGRect {
                origin: CGPoint {
                    x: screen.origin.x + ((screen.size.width - w) / 2.0).round(),
                    y: screen.origin.y + ((screen.size.height - h) / 2.0).round(),
                },
                size: CGSize { width: w, height: h },
            };
            self.window.setFrame_display(frame, true);
        }
        self.sync_layer_scale();
    }

    fn sync_layer_scale(&mut self) {
        let scale = self.window.backingScaleFactor().max(1.0);
        if (scale - self.scale).abs() > 0.01 {
            self.scale = scale;
            self.metal_layer.setContentsScale(scale);
        }
        if let Some(view) = self.window.contentView() {
            self.metal_layer.setFrame(view.bounds());
        }
    }

    fn content_size_points(&self) -> (f64, f64) {
        let rect = self.window.contentRectForFrameRect(self.window.frame());
        (rect.size.width.max(1.0), rect.size.height.max(1.0))
    }

    /// Presents the currently imported frame to the `CAMetalLayer` at exact physical pixel resolution.
    pub fn present(&mut self) -> Result<(), String> {
        self.sync_layer_scale();
        let (pt_w, pt_h) = self.content_size_points();
        let px_w = (pt_w * self.scale).round().max(1.0) as u32;
        let px_h = (pt_h * self.scale).round().max(1.0) as u32;
        if let Some(rect_px) = self.renderer.present_to_layer(&self.metal_layer, px_w, px_h)? {
            self.video_rect_px = Some(rect_px);
        }
        Ok(())
    }

    pub fn drop_frame(&mut self) {
        self.renderer.drop_frame();
        self.video_rect_px = None;
    }

    /// Where the host's picture sits on the window in logical points (top-left origin).
    pub fn video_rect(&self) -> Option<cursor_map::Rect> {
        self.video_rect_px.map(|r| px_rect_to_points(r, self.scale))
    }

    /// Maps a window point `(x, y)` (top-left origin) to host picture coordinates (for extenders).
    pub fn to_picture(&self, x: f32, y: f32) -> Option<(u16, u16, u16, u16)> {
        let (tw, th) = self.renderer.current_size()?;
        let rect = self.video_rect()?;
        let w = u16::try_from(tw).ok()?;
        let h = u16::try_from(th).ok()?;
        let p = cursor_map::window_to_host(rect, w, h, x.floor() as i32, y.floor() as i32)?;
        Some((p.x, p.y, p.ref_width, p.ref_height))
    }

    /// Sets the pointer capture / cursor visibility mode.
    pub fn set_mode(&mut self, mode: Mode) {
        if mode == self.mode {
            return;
        }
        let want_relative = mode == Mode::Relative;
        let want_hidden = mode == Mode::Relative;

        if want_relative != self.mouse_dissociated {
            let _ = CGAssociateMouseAndMouseCursorPosition(!want_relative);
            self.mouse_dissociated = want_relative;
        }
        if want_hidden != self.cursor_hidden {
            if want_hidden {
                NSCursor::hide();
            } else {
                NSCursor::unhide();
            }
            self.cursor_hidden = want_hidden;
        }
        if mode == Mode::Off {
            self.set_cursor(None);
        } else if mode == Mode::Absolute
            && let Some(cursor) = &self.custom_cursor
        {
            cursor.set();
        }
        self.mode = mode;
    }

    /// Sets (or resets to arrow) the custom host cursor shape.
    pub fn set_cursor(&mut self, cursor: Option<Retained<NSCursor>>) {
        match cursor {
            Some(c) => {
                if !self.cursor_hidden {
                    c.set();
                }
                self.custom_cursor = Some(c);
            }
            None => {
                if self.custom_cursor.take().is_some() {
                    NSCursor::arrowCursor().set();
                }
            }
        }
    }

    /// Warps the macOS pointer to window-local top-left point `(x, y)` (for host cursor reconcile).
    pub fn warp(&self, x: i32, y: i32) {
        let content_rect = self.window.contentRectForFrameRect(self.window.frame());
        let primary_h = CGDisplayBounds(CGMainDisplayID()).size.height;
        let (gx, gy) = window_top_left_to_cg(
            content_rect.origin.x,
            content_rect.origin.y,
            content_rect.size.height,
            primary_h,
            x,
            y,
        );
        let _ = CGWarpMouseCursorPosition(CGPoint { x: gx, y: gy });
    }

    /// Blocks up to `timeout_ms` for the first AppKit event (or wakeup), then drains up to
    /// `budget` queued events into `out`.
    pub fn wait_and_drain(&mut self, timeout_ms: i32, budget: usize, out: &mut Vec<WindowEvent>) {
        out.clear();
        let until = if timeout_ms <= 0 {
            Some(NSDate::distantPast())
        } else {
            Some(NSDate::dateWithTimeIntervalSinceNow(f64::from(timeout_ms) / 1000.0))
        };
        let mut count = 0usize;
        // SAFETY: `NSDefaultRunLoopMode` is a Foundation static string; called on main thread.
        let mode = unsafe { NSDefaultRunLoopMode };
        let first = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            until.as_deref(),
            mode,
            true,
        );

        let mut next_ev = first;
        while let Some(ev) = next_ev {
            self.handle_nsevent(&ev, out);
            count += 1;
            if count >= budget {
                break;
            }
            next_ev =
                self.app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, None, mode, true);
        }

        // Pull window delegate notifications accumulated during event dispatch.
        if let Some(focused) = self.delegate.ivars().focus_changed.take() {
            out.push(WindowEvent::FocusChanged(focused));
        }
        if self.delegate.ivars().close_requested.replace(false) {
            out.push(WindowEvent::CloseRequested);
        }
        if self.delegate.ivars().resized.replace(false) {
            self.sync_layer_scale();
            out.push(WindowEvent::Resized);
        }
    }

    fn handle_nsevent(&mut self, ev: &NSEvent, out: &mut Vec<WindowEvent>) {
        let kind = ev.r#type();
        if kind == NSEventType::ApplicationDefined && ev.subtype().0 == WAKE_SUBTYPE {
            return;
        }

        let (content_w, content_h) = self.content_size_points();
        let loc = ev.locationInWindow();
        let (x, y) = appkit_to_top_left(loc.x, loc.y, content_h);
        let own_window = ev.window(self.mtm).is_some_and(|w| w.windowNumber() == self.window.windowNumber());
        let in_content =
            own_window && x >= 0.0 && y >= 0.0 && f64::from(x) < content_w && f64::from(y) < content_h;

        match kind {
            NSEventType::KeyDown | NSEventType::KeyUp => {
                let down = kind == NSEventType::KeyDown;
                let key_code = ev.keyCode();
                let repeat = down && ev.isARepeat();
                let raw_flags = ev.modifierFlags().0 as u64;
                let held_mods = keymap::mac_mods(raw_flags);
                out.push(WindowEvent::Key { key_code, down, repeat, held_mods });
                // Do not pass key events to `NSApp.sendEvent` while shown/focused so AppKit
                // never plays the system alert beep on unhandled keys or hijacks Cmd shortcuts.
                if !self.shown {
                    self.app.sendEvent(ev);
                }
            }
            NSEventType::FlagsChanged => {
                let key_code = ev.keyCode();
                let raw_flags = ev.modifierFlags().0 as u64;
                let held_mods = keymap::mac_mods(raw_flags);
                out.push(WindowEvent::FlagsChanged { key_code, raw_flags, held_mods });
                if !self.shown {
                    self.app.sendEvent(ev);
                }
            }
            NSEventType::MouseMoved
            | NSEventType::LeftMouseDragged
            | NSEventType::RightMouseDragged
            | NSEventType::OtherMouseDragged => {
                if !self.shown || (!self.fullscreen && !in_content) {
                    self.app.sendEvent(ev);
                    if !self.fullscreen && kind == NSEventType::MouseMoved {
                        return;
                    }
                }
                if self.shown && (self.fullscreen || in_content) {
                    let dx = ev.deltaX() as f32;
                    let dy = ev.deltaY() as f32;
                    out.push(WindowEvent::MouseMove { x, y, dx, dy });
                }
            }
            NSEventType::LeftMouseDown | NSEventType::LeftMouseUp => {
                let pressed = kind == NSEventType::LeftMouseDown;
                if !self.shown || (!self.fullscreen && !in_content) {
                    // Window chrome (titlebar drag, close/minimize, resize borders): let AppKit
                    // handle it without leaking a click to the host. Still emit MouseUp when shown
                    // so a drag that started inside content and ended outside releases cleanly.
                    if self.shown && !pressed {
                        out.push(WindowEvent::MouseButton { button: 1, pressed: false, x, y });
                    }
                    self.app.sendEvent(ev);
                    return;
                }
                if pressed && !self.window.isKeyWindow() {
                    self.window.makeKeyAndOrderFront(None);
                }
                out.push(WindowEvent::MouseButton { button: 1, pressed, x, y });
            }
            NSEventType::RightMouseDown | NSEventType::RightMouseUp => {
                let pressed = kind == NSEventType::RightMouseDown;
                if !self.shown || (!self.fullscreen && !in_content) {
                    if self.shown && !pressed {
                        out.push(WindowEvent::MouseButton { button: 3, pressed: false, x, y });
                    }
                    self.app.sendEvent(ev);
                    return;
                }
                if pressed && !self.window.isKeyWindow() {
                    self.window.makeKeyAndOrderFront(None);
                }
                out.push(WindowEvent::MouseButton { button: 3, pressed, x, y });
            }
            NSEventType::OtherMouseDown | NSEventType::OtherMouseUp => {
                let pressed = kind == NSEventType::OtherMouseDown;
                let button = match ev.buttonNumber() {
                    2 => Some(2), // Middle
                    3 => Some(4), // X1 (Back)
                    4 => Some(5), // X2 (Forward)
                    _ => None,
                };
                if !self.shown || (!self.fullscreen && !in_content) {
                    if self.shown
                        && !pressed
                        && let Some(button) = button
                    {
                        out.push(WindowEvent::MouseButton { button, pressed: false, x, y });
                    }
                    self.app.sendEvent(ev);
                    return;
                }
                if pressed && !self.window.isKeyWindow() {
                    self.window.makeKeyAndOrderFront(None);
                }
                if let Some(button) = button {
                    out.push(WindowEvent::MouseButton { button, pressed, x, y });
                }
            }
            NSEventType::ScrollWheel => {
                if !self.shown || (!self.fullscreen && !in_content) {
                    self.app.sendEvent(ev);
                    return;
                }
                let precise = ev.hasPreciseScrollingDeltas();
                let (dx, dy) = scroll_notches(ev.scrollingDeltaX(), ev.scrollingDeltaY(), precise);
                out.push(WindowEvent::Scroll { dx, dy, x, y });
            }
            _ => {
                self.app.sendEvent(ev);
            }
        }
    }
}

impl Drop for MacWindow {
    fn drop(&mut self) {
        self.show(false);
        if self.mouse_dissociated {
            let _ = CGAssociateMouseAndMouseCursorPosition(true);
            self.mouse_dissociated = false;
        }
        if self.cursor_hidden {
            NSCursor::unhide();
            self.cursor_hidden = false;
        }
        self.app.setPresentationOptions(NSApplicationPresentationOptions::Default);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_appkit_and_coregraphics_coordinates_accurately() {
        // Window of height 1440 at (0, 0) on a 1440-tall primary screen:
        // AppKit bottom-left (100, 1440) is top-left (100, 0).
        assert_eq!(appkit_to_top_left(100.0, 1440.0, 1440.0), (100.0, 0.0));
        assert_eq!(appkit_to_top_left(100.0, 0.0, 1440.0), (100.0, 1440.0));
        // Top-left (100, 200) -> CG global (100, 200) on main display.
        assert_eq!(window_top_left_to_cg(0.0, 0.0, 1440.0, 1440.0, 100, 200), (100.0, 200.0));
        // Window offset by (50, 100) in AppKit coords (100 pts up from bottom), height 800 on 1440 screen:
        // Top of window is at AppKit y = 900 -> CG y = 540. Point y=20 down from top -> CG y = 560.
        assert_eq!(window_top_left_to_cg(50.0, 100.0, 800.0, 1440.0, 30, 20), (80.0, 560.0));
    }

    #[test]
    fn scales_physical_pixel_rect_to_retina_points() {
        let px = cursor_map::Rect { left: 0, top: 120, right: 5120, bottom: 2760 };
        let pts = px_rect_to_points(px, 2.0);
        assert_eq!(pts, cursor_map::Rect { left: 0, top: 60, right: 2560, bottom: 1380 });
    }

    #[test]
    fn converts_precise_and_discrete_scroll_deltas() {
        assert_eq!(scroll_notches(0.0, 12.0, true), (0.0, 1.0));
        assert_eq!(scroll_notches(-6.0, 0.0, true), (-0.5, 0.0));
        assert_eq!(scroll_notches(0.0, 2.0, false), (0.0, 1.0));
    }
}
