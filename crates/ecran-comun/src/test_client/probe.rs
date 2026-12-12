use std::str::FromStr;
use std::time::{Duration, Instant};

use ec_core::client::Client;
use ec_core::proto::input::{Input, KeyAction};

use crate::Result;

const PRESS_INTERVAL: Duration = Duration::from_millis(500);
const TOGGLE_TIMEOUT: Duration = Duration::from_secs(3);
const BASELINE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy)]
pub struct Rect {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

impl FromStr for Rect {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        fn parse(value: &str) -> Option<Rect> {
            let mut values = value.split(',').map(|part| part.trim().parse::<usize>().ok());
            let [x, y, w, h] = [values.next()??, values.next()??, values.next()??, values.next()??];
            (values.next().is_none() && w > 0 && h > 0).then_some(Rect { x, y, w, h })
        }

        parse(value).ok_or("expected x,y,w,h with nonzero width and height")
    }
}

impl Rect {
    pub(super) fn mean(self, gray: &[u8], width: usize, height: usize) -> Result<u8> {
        if self.x.saturating_add(self.w) > width || self.y.saturating_add(self.h) > height {
            return Err(format!("probe rectangle {self:?} exceeds decoded frame {width}x{height}").into());
        }
        let sum: u64 = gray
            .chunks_exact(width)
            .skip(self.y)
            .take(self.h)
            .flat_map(|row| &row[self.x..self.x + self.w])
            .map(|&pixel| u64::from(pixel))
            .sum();
        Ok((sum / (self.w * self.h) as u64) as u8)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ProbeOptions {
    pub samples: u32,
    pub rect: Rect,
    pub key_code: u16,
}

#[derive(Default)]
struct ToggleDetector {
    white: Option<bool>,
}

impl ToggleDetector {
    fn observe(&mut self, luma: u8) -> bool {
        let white = match luma {
            0..=63 => false,
            192..=255 => true,
            _ => return false,
        };
        self.white.replace(white).is_some_and(|previous| previous != white)
    }
}

pub(super) struct Probe {
    options: ProbeOptions,
    detector: ToggleDetector,
    started: Instant,
    last_press: Option<Instant>,
    pending: bool,
    pub samples: Vec<u128>,
}

impl Probe {
    pub fn new(options: ProbeOptions) -> Self {
        Self {
            options,
            detector: ToggleDetector::default(),
            started: Instant::now(),
            last_press: None,
            pending: false,
            samples: Vec::new(),
        }
    }

    pub fn observe(&mut self, luma: u8, at: Instant) {
        if self.detector.observe(luma)
            && self.pending
            && let Some(elapsed) = self.last_press.and_then(|pressed| at.checked_duration_since(pressed))
        {
            self.samples.push(elapsed.as_micros());
            self.pending = false;
        }
    }

    pub fn complete(&self) -> bool {
        self.samples.len() == self.options.samples as usize
    }

    pub fn tick(&mut self, client: &Client) -> Result<()> {
        if self.detector.white.is_none() {
            if self.started.elapsed() >= BASELINE_TIMEOUT {
                return Err(
                    "no black or white probe baseline within 8s; check the test window and --probe-rect"
                        .into(),
                );
            }
        } else if self.pending {
            if self.last_press.is_some_and(|sent| sent.elapsed() >= TOGGLE_TIMEOUT) {
                return Err("no luma toggle within 3s of the probe key press".into());
            }
        } else if !self.complete() && self.last_press.is_none_or(|sent| sent.elapsed() >= PRESS_INTERVAL) {
            self.last_press = Some(Instant::now());
            self.pending = true;
            for action in [KeyAction::Down, KeyAction::Up] {
                client.send_input(0, Input::Key { key_code: self.options.key_code, action, modifiers: 0 });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_grayscale_patch_toggles_once_per_transition() {
        let rect: Rect = "1,1,2,2".parse().unwrap();
        let mut detector = ToggleDetector::default();
        for (patch, toggle) in
            [(100, false), (16, false), (50, false), (127, false), (235, true), (200, false), (16, true)]
        {
            let mut gray = [127; 16];
            gray[5..7].fill(patch);
            gray[9..11].fill(patch);
            assert_eq!(detector.observe(rect.mean(&gray, 4, 4).unwrap()), toggle);
        }
        assert!(rect.mean(&[0; 4], 2, 2).is_err());
    }
}
