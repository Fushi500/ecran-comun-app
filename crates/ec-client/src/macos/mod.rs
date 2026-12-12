//! macOS station: zero-copy VideoToolbox HEVC decode, Metal BT.709 presentation,
//! isolated CoreAudio playback, Carbon global switch hotkeys, and AppKit input/cursor capture.

#![allow(unsafe_code)]

pub mod audio;
pub use audio::audio_devices;
mod cursors;
mod hotkeys;
pub mod keymap;
pub mod metal;
pub mod station;
pub mod vt_decode;
mod window;
