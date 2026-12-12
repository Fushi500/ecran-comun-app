//! System-wide macOS switch hotkeys via Carbon `RegisterEventHotKey` (HIToolbox).
//!
//! Works while the station's viewer window is hidden (showing the Mac's own desktop) and
//! requires zero Accessibility or Input Monitoring permissions. Registered chords are
//! unregistered cleanly on `clear()` and `Drop`.

use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc as std_mpsc;
use std::time::Instant;

use super::keymap;
use crate::config::Hotkey;
use crate::network::Wake;

const K_EVENT_CLASS_KEYBOARD: u32 = 0x6b65_7962; // 'keyb'
const K_EVENT_HOT_KEY_PRESSED: u32 = 6;
const K_EVENT_PARAM_DIRECT_OBJECT: u32 = 0x2d2d_2d2d; // '----'
const TYPE_EVENT_HOT_KEY_ID: u32 = 0x686b_6964; // 'hkid'
const HOTKEY_SIGNATURE: u32 = 0x4543_5357; // 'ECSW'

type EventTargetRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHotKeyRef = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

type EventHandlerProcPtr = unsafe extern "C-unwind" fn(EventHandlerCallRef, EventRef, *mut c_void) -> i32;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C-unwind" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        in_target: EventTargetRef,
        in_handler: EventHandlerProcPtr,
        in_num_types: u32,
        in_list: *const EventTypeSpec,
        in_user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> i32;
    fn RemoveEventHandler(in_handler_ref: EventHandlerRef) -> i32;
    fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> i32;
    fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> i32;
    fn GetEventParameter(
        in_event: EventRef,
        in_name: u32,
        in_desired_type: u32,
        out_actual_type: *mut u32,
        in_buffer_size: u32,
        out_actual_size: *mut u32,
        out_data: *mut c_void,
    ) -> i32;
}

struct HandlerCtx {
    tx: std_mpsc::Sender<(u8, Instant)>,
    wake: Wake,
}

unsafe extern "C-unwind" fn hotkey_callback(
    _next: EventHandlerCallRef,
    event: EventRef,
    user_data: *mut c_void,
) -> i32 {
    if user_data.is_null() || event.is_null() {
        return -9874; // eventNotHandledErr
    }
    let mut hkid = EventHotKeyID { signature: 0, id: 0 };
    // SAFETY: `event` is a valid Carbon EventRef; `hkid` matches `TYPE_EVENT_HOT_KEY_ID`.
    let status = unsafe {
        GetEventParameter(
            event,
            K_EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            ptr::null_mut(),
            std::mem::size_of::<EventHotKeyID>() as u32,
            ptr::null_mut(),
            ptr::from_mut(&mut hkid).cast::<c_void>(),
        )
    };
    if status != 0 || hkid.signature != HOTKEY_SIGNATURE {
        return -9874;
    }
    if let Ok(slot) = u8::try_from(hkid.id) {
        // SAFETY: `user_data` points to `HandlerCtx` owned by `GlobalHotkeys` until `RemoveEventHandler`.
        let ctx = unsafe { &*user_data.cast::<HandlerCtx>() };
        if ctx.tx.send((slot, Instant::now())).is_ok() {
            (ctx.wake)();
        }
    }
    0
}

/// Manages system-wide Carbon hotkeys for slot switching on macOS.
/// Must be used on the main thread (where AppKit pumps Carbon events).
pub struct GlobalHotkeys {
    handler: EventHandlerRef,
    ctx: *mut HandlerCtx,
    registered: Vec<EventHotKeyRef>,
}

impl GlobalHotkeys {
    pub fn new(tx: std_mpsc::Sender<(u8, Instant)>, wake: Wake) -> Self {
        let ctx = Box::into_raw(Box::new(HandlerCtx { tx, wake }));
        let spec = EventTypeSpec { event_class: K_EVENT_CLASS_KEYBOARD, event_kind: K_EVENT_HOT_KEY_PRESSED };
        let mut handler: EventHandlerRef = ptr::null_mut();
        // SAFETY: main-thread Carbon event target; `ctx` lives until `Drop` removes `handler`.
        let status = unsafe {
            InstallEventHandler(
                GetApplicationEventTarget(),
                hotkey_callback,
                1,
                &spec,
                ctx.cast::<c_void>(),
                &mut handler,
            )
        };
        if status != 0 {
            eprintln!("Station: could not install global hotkey handler (OSStatus {status})");
            handler = ptr::null_mut();
        }
        Self { handler, ctx, registered: Vec::new() }
    }

    /// Replaces the currently registered global hotkeys with `bindings` (`(slot, Hotkey)`).
    /// Returns human-readable warnings for any chord macOS refused to register.
    pub fn bind(&mut self, bindings: impl IntoIterator<Item = (u8, Hotkey)>) -> Vec<String> {
        self.clear();
        if self.handler.is_null() {
            return Vec::new();
        }
        let mut problems = Vec::new();
        // SAFETY: `GetApplicationEventTarget()` is valid on the main thread.
        let target = unsafe { GetApplicationEventTarget() };
        for (slot, hk) in bindings {
            let Some((keycode, mods)) = keymap::carbon_hotkey(hk) else {
                continue;
            };
            let id = EventHotKeyID { signature: HOTKEY_SIGNATURE, id: u32::from(slot) };
            let mut hk_ref: EventHotKeyRef = ptr::null_mut();
            // SAFETY: valid Carbon hotkey registration.
            let status = unsafe { RegisterEventHotKey(keycode, mods, id, target, 0, &mut hk_ref) };
            if status == 0 && !hk_ref.is_null() {
                self.registered.push(hk_ref);
            } else {
                problems.push(format!(
                    "could not register global hotkey for slot {slot} (OSStatus {status}); it works while the stream window is focused"
                ));
            }
        }
        problems
    }

    pub fn clear(&mut self) {
        for hk in self.registered.drain(..) {
            // SAFETY: each handle came from `RegisterEventHotKey`.
            unsafe {
                let _ = UnregisterEventHotKey(hk);
            }
        }
    }
}

impl Drop for GlobalHotkeys {
    fn drop(&mut self) {
        self.clear();
        // SAFETY: remove handler before reclaiming `ctx`.
        unsafe {
            if !self.handler.is_null() {
                let _ = RemoveEventHandler(self.handler);
                self.handler = ptr::null_mut();
            }
            if !self.ctx.is_null() {
                drop(Box::from_raw(self.ctx));
                self.ctx = ptr::null_mut();
            }
        }
    }
}
