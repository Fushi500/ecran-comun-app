//! Linux (Hyprland) station: VA-API decode, SDL3 window and audio, Hyprland binds.

#![allow(unsafe_code)]

pub mod control;
mod cursors;
mod drm_sys;
mod ffmpeg_sys;
mod keymap;
mod sdl;
pub use sdl::audio_devices;
pub mod station;
mod tray;
pub mod vaapi;
mod zero_copy;
