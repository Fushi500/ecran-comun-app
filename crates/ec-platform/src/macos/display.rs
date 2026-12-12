//! Display listing through CoreGraphics (no permission needed, safe over ssh).
//!
//! Ported from Sunshine (GPL-3.0-only):
//!   repo   https://github.com/SunshineStream/Sunshine
//!   path   src/platform/macos/sc_capture.mm (`displayNames`, mode and pixel size
//!          lookup in `initWithDisplay`), src/platform/macos/display_helpers.mm
//!   commit 433c876056c36f762428921a8b0a7760afe3911f
//! Sunshine reads names from `NSScreen`, which needs AppKit and the main thread; this
//! lists from any thread with CoreGraphics only, so the name is "Built-in display" or
//! "Display <id>".

use ec_proto::msg::DisplayInfo;
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayIsBuiltin, CGDisplayIsMain, CGDisplayMode,
    CGGetActiveDisplayList, CGMainDisplayID,
};

use crate::inject::Rect;

/// Upper bound on displays we list.
const MAX_DISPLAYS: usize = 32;

#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    /// CoreGraphics `CGDirectDisplayID`. Mapping to the protocol's u8 id is the glue's job.
    pub id: u32,
    pub name: String,
    /// Native size in pixels (what ScreenCaptureKit captures), not points.
    pub width: u32,
    pub height: u32,
    /// Refresh rate in Hz; 60 when the display reports none.
    pub refresh_hz: f64,
    pub is_main: bool,
    /// Frame in global points (the coordinate space of injected mouse events).
    pub bounds: Rect,
}

impl Display {
    /// This display as announced in `Capabilities`, under protocol id `id`.
    pub fn info(&self, id: u8) -> DisplayInfo {
        DisplayInfo {
            id,
            name: self.name.clone(),
            width: self.width.min(u32::from(u16::MAX)) as u16,
            height: self.height.min(u32::from(u16::MAX)) as u16,
            refresh_hz: self.refresh_hz.round().clamp(1.0, f64::from(u16::MAX)) as u16,
            is_virtual: false,
        }
    }
}

/// Frame of display `id` in global points.
pub fn bounds(id: u32) -> Rect {
    let r = CGDisplayBounds(id);
    Rect { x: r.origin.x, y: r.origin.y, w: r.size.width, h: r.size.height }
}

fn describe(id: u32) -> Display {
    let mode = CGDisplayCopyDisplayMode(id);
    let (mut width, mut height, mut hz) = (0usize, 0usize, 0.0f64);
    if let Some(mode) = &mode {
        width = CGDisplayMode::pixel_width(Some(mode));
        height = CGDisplayMode::pixel_height(Some(mode));
        hz = CGDisplayMode::refresh_rate(Some(mode));
    }
    let b = bounds(id);
    if width == 0 || height == 0 {
        // Without a mode, fall back to the point size.
        width = b.w as usize;
        height = b.h as usize;
    }
    let name = if CGDisplayIsBuiltin(id) { "Built-in display".to_string() } else { format!("Display {id}") };
    Display {
        id,
        name,
        width: width as u32,
        height: height as u32,
        refresh_hz: if hz > 0.0 { hz } else { 60.0 },
        is_main: CGDisplayIsMain(id),
        bounds: b,
    }
}

/// Active displays, the main display first.
pub fn list() -> Vec<Display> {
    let mut ids = [0u32; MAX_DISPLAYS];
    let mut count = 0u32;
    // SAFETY: `ids` has room for MAX_DISPLAYS entries and `count` is a valid out pointer.
    let err = unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
    if err.0 != 0 {
        tracing::warn!("CGGetActiveDisplayList failed: {}", err.0);
        return Vec::new();
    }
    let main = CGMainDisplayID();
    let mut displays: Vec<Display> =
        ids[..(count as usize).min(MAX_DISPLAYS)].iter().map(|id| describe(*id)).collect();
    displays.sort_by_key(|d| d.id != main);
    displays
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a window server session and no permission; skipped on headless runners.
    #[test]
    fn main_display_is_first_and_has_a_size() {
        let displays = list();
        if displays.is_empty() {
            eprintln!("no active display (headless), skipping");
            return;
        }
        assert!(displays[0].is_main);
        assert!(displays[0].width > 0 && displays[0].height > 0);
        assert!(displays[0].refresh_hz >= 1.0);
        assert_eq!(displays[0].info(0).width as u32, displays[0].width);
    }
}
