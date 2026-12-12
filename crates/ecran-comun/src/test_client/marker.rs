//! Reads the quality pattern's marker from the received stream as it arrives, so the test
//! client can time its packet loss on the host's timeline (the phase the picture shows)
//! instead of on the arrival of the first frame. ffmpeg decodes every access unit and
//! returns only the marker strip, in gray.

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ec_quality::{MARKER_CELL, MARKER_X, MARKER_Y, Marker};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::Result;

/// Ends a picture right away (see the test client's decoder).
const ACCESS_UNIT_DELIMITER: [u8; 7] = [0, 0, 0, 1, 0x46, 0x01, 0x50];
const STRIP_WIDTH: usize = 32 * MARKER_CELL;
const STRIP_HEIGHT: usize = MARKER_CELL;
/// Access units waiting for ffmpeg; it decodes the strip several times faster than real time.
const QUEUE: usize = 256;

pub(super) struct MarkerWatch {
    input: mpsc::Sender<bytes::Bytes>,
    /// Arrival times of the access units handed to ffmpeg and not yet decoded, in order.
    arrivals: Arc<Mutex<VecDeque<Instant>>>,
    /// Each decoded frame's arrival time and marker (`None` when it cannot be read).
    pub markers: mpsc::UnboundedReceiver<(Instant, Option<Marker>)>,
    _task: JoinHandle<()>,
}

impl MarkerWatch {
    pub fn start() -> Result<Self> {
        let crop = format!("crop={STRIP_WIDTH}:{STRIP_HEIGHT}:{MARKER_X}:{MARKER_Y},format=gray");
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-probesize", "32"])
            .args(["-analyzeduration", "0", "-flags", "low_delay", "-f", "hevc", "-i", "pipe:0"])
            .args(["-map", "0:v:0", "-an", "-fps_mode", "passthrough", "-vf", &crop])
            .args(["-f", "rawvideo", "-flush_packets", "1", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("could not start ffmpeg to read the pattern marker: {error}"))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let (input, mut units) = mpsc::channel::<bytes::Bytes>(QUEUE);
        let (found, markers) = mpsc::unbounded_channel();
        let arrivals: Arc<Mutex<VecDeque<Instant>>> = Arc::default();
        let pending = arrivals.clone();
        let task = tokio::spawn(async move {
            let write = async move {
                while let Some(unit) = units.recv().await {
                    stdin.write_all(&unit).await?;
                    stdin.write_all(&ACCESS_UNIT_DELIMITER).await?;
                }
                stdin.shutdown().await
            };
            let read = async move {
                let mut strip = vec![0u8; STRIP_WIDTH * STRIP_HEIGHT];
                // ffmpeg gives one picture per access unit, in order.
                while stdout.read_exact(&mut strip).await.is_ok() {
                    let Some(arrived) = pending.lock().expect("arrivals lock").pop_front() else { break };
                    if found.send((arrived, Marker::read_at(&strip, STRIP_WIDTH, 0, 0))).is_err() {
                        break;
                    }
                }
            };
            let _ = tokio::join!(write, read);
            let _ = child.wait().await;
        });
        Ok(Self { input, arrivals, markers, _task: task })
    }

    /// Hands a received access unit, which arrived at `arrived`, to ffmpeg.
    pub fn submit(&mut self, unit: bytes::Bytes, arrived: Instant) -> Result<()> {
        self.arrivals.lock().expect("arrivals lock").push_back(arrived);
        self.input.try_send(unit).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => "ffmpeg cannot keep up reading the pattern marker".into(),
            mpsc::error::TrySendError::Closed(_) => "ffmpeg stopped reading the pattern marker".into(),
        })
    }
}
