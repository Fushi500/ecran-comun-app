//! Input events sent from a client (station or extender) to the host.
//!
//! Ported from moonlight-common-c (GPL-3.0):
//!   repo   https://github.com/moonlight-stream/moonlight-common-c
//!   path   src/Limelight.h (LiSend*Event API and constants)
//!   commit b4ee1cea3d19e13c0b37c26585e6b1ee174effcb
//! The event kinds, key-code space (Windows virtual-key codes), modifier bits,
//! mouse button numbers, high-resolution scroll units (120 per notch) and
//! touch event types follow Moonlight so that Sunshine's host-side injection
//! code can be ported without translation. The encoding is our own (postcard),
//! not the GameStream wire format.

use serde::{Deserialize, Serialize};

/// Modifier bits, same values as Moonlight's `MODIFIER_*`.
pub mod modifier {
    pub const SHIFT: u8 = 0x01;
    pub const CTRL: u8 = 0x02;
    pub const ALT: u8 = 0x04;
    pub const META: u8 = 0x08;
}

/// One notch of a scroll wheel in high-resolution units (Windows `WHEEL_DELTA`).
pub const WHEEL_DELTA: i16 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyAction {
    Down,
    Up,
}

/// Mouse buttons, same numbering as Moonlight's `BUTTON_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left = 1,
    Middle = 2,
    Right = 3,
    X1 = 4,
    X2 = 5,
}

/// Touch event types, same meaning as Moonlight's `LI_TOUCH_EVENT_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchPhase {
    Hover,
    Down,
    Up,
    Move,
    Cancel,
    HoverLeave,
    CancelAll,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Input {
    /// `key_code` is a Windows virtual-key code (as in Moonlight); the host maps it to its OS.
    Key {
        key_code: u16,
        action: KeyAction,
        modifiers: u8,
    },
    /// Relative motion (mouse captured by the client).
    MouseMove {
        dx: i16,
        dy: i16,
    },
    /// Absolute position inside the target display, scaled to a reference size.
    MousePosition {
        x: u16,
        y: u16,
        ref_width: u16,
        ref_height: u16,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    /// High-resolution scroll; `WHEEL_DELTA` per notch. Positive is up/right.
    Scroll {
        amount: i16,
        horizontal: bool,
    },
    /// Text typed through an input method (UTF-8), injected as text.
    Text(String),
    /// Touch or trackpad contact; coordinates normalized to 0.0..=1.0 within the display.
    Touch {
        phase: TouchPhase,
        pointer_id: u32,
        x: f32,
        y: f32,
        pressure: f32,
    },
}

/// An input event addressed to one display of the host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputEvent {
    pub display_id: u8,
    /// Sender clock in microseconds (latency measurement only).
    pub ts_us: u64,
    pub input: Input,
}
